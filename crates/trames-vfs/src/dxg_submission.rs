// SPDX-License-Identifier: GPL-3.0-or-later
//! Captured command and HW queue calls. Numeric guest handles/CPU addresses
//! are resolved before effects; potentially blocking submissions reuse GPU jobs.
use super::*;
use trames_platform::dxg::{Command, CommandTarget, GpuCall, HwQueue, HwQueueSync, Submission};
pub(super) fn handles(operation: Operation) -> bool {
    matches!(
        operation,
        Operation::CreateHwQueue
            | Operation::DestroyHwQueue
            | Operation::SubmitCommand
            | Operation::SubmitCommandToHwQueue
            | Operation::SubmitSignalSyncObjectsToHwQueue
            | Operation::SubmitWaitForSyncObjectsToHwQueue
    )
}
fn private(memory: &impl CpuMemory, pointer: u64, size: u32) -> Result<Vec<u8>> {
    if size > 128 * 1024 {
        return Err(Errno(22));
    }
    let mut bytes = vec![0; size as usize];
    if size != 0 {
        memory.read(pointer, &mut bytes).map_err(|_| Errno(14))?;
    }
    Ok(bytes)
}
fn allocation(control: &mut Control, device: u32, handle: u32) -> Result<Arc<dyn Allocation>> {
    match control.object(handle)? {
        Object::Allocation {
            device: owner,
            native,
            ..
        } if device == owner => Ok(native),
        _ => Err(Errno(22)),
    }
}
fn queue(control: &mut Control, handle: u32) -> Result<(u32, Arc<dyn HwQueue>)> {
    match control.object(handle)? {
        Object::HwQueue { device, native, .. } => Ok((device, native)),
        _ => Err(Errno(22)),
    }
}
pub(super) fn prepare(
    file: &File,
    control: &mut Control,
    operation: Operation,
    address: u64,
    memory: &impl CpuMemory,
    output: &mut CopiedOutput,
) -> Result<u64> {
    let mut input = vec![0; ((operation as u32 >> 16) & 0x3fff) as usize];
    memory.read(address, &mut input).map_err(|_| Errno(14))?;
    if operation == Operation::DestroyHwQueue {
        file.remove_tree(control, u32_at(&input, 0), |o| {
            matches!(o, Object::HwQueue { .. })
        })?;
        return Ok(0);
    }
    if operation == Operation::CreateHwQueue {
        let parent = u32_at(&input, 0);
        let (device, original) = match control.object(parent)? {
            Object::Context { device, native } => (device, native),
            _ => return Err(Errno(22)),
        };
        let pointer = u64_at(&input, 16);
        let mut bytes = private(memory, pointer, u32_at(&input, 8))?;
        let flags = u32_at(&input, 4);
        let info = if let Some((id, _, _)) = trames_platform::dxg::nvidia::queue_ring(&bytes) {
            let ring = allocation(control, device, id)?;
            original
                .clone()
                .create_hw_queue_with_ring(flags, &mut bytes, ring)
        } else {
            original.clone().create_hw_queue(flags, &mut bytes)
        }
        .map_err(Errno)?;
        let status = info.status;
        let first = file
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(2))
            .map_err(|_| Errno(24))?;
        let mapping = Arc::new(Published::new());
        file.objects.edit(|objects| {
            if !matches!(objects.get(&parent), Some(Object::Context { native, .. }) if Arc::ptr_eq(native, &original))
            {
                return Err(Errno(22));
            }
            objects.insert(
                first,
                Object::HwQueue {
                    context: parent,
                    device,
                    native: info.queue.clone(),
                    mapping: mapping.clone(),
                },
            );
            objects.insert(
                first + 1,
                Object::Synchronization {
                    parent: first,
                    native: info.fence.clone(),
                    mapping: None,
                    notification: None,
                },
            );
            Ok(())
        })?;
        control.unpublished.extend([first, first + 1]);
        output.push_scalar(
            address.checked_add(24).ok_or(Errno(14))?,
            &first.to_le_bytes(),
        );
        output.push_scalar(
            address.checked_add(28).ok_or(Errno(14))?,
            &(first + 1).to_le_bytes(),
        );
        let mut after = vec![(
            address.checked_add(40).ok_or(Errno(14))?,
            info.gpu_address.to_le_bytes().to_vec(),
        )];
        if !bytes.is_empty() {
            after.push((pointer, bytes));
        }
        control.imports.push(MappingImport {
            native: info.memory,
            owner: mapping,
            output: address.checked_add(32).ok_or(Errno(14))?,
            after,
            whole: None,
        });
        return Ok(u64::from(status));
    }
    let call = if matches!(
        operation,
        Operation::SubmitCommand | Operation::SubmitCommandToHwQueue
    ) {
        let (device, target) = if operation == Operation::SubmitCommand {
            let count = u32_at(&input, 24) as usize;
            if count == 0 || count > 64 {
                return Err(Errno(22));
            }
            let mut device = None;
            let mut contexts = Vec::with_capacity(count);
            for i in 0..count {
                match control.object(u32_at(&input, 28 + i * 4))? {
                    Object::Context {
                        device: owner,
                        native,
                    } => {
                        if device.is_some_and(|d| d != owner) {
                            return Err(Errno(22));
                        }
                        device = Some(owner);
                        contexts.push(native);
                    }
                    _ => return Err(Errno(22)),
                }
            }
            (device.unwrap(), CommandTarget::Contexts(contexts))
        } else {
            let (device, queue) = queue(control, u32_at(&input, 0))?;
            (device, CommandTarget::Queue(queue))
        };
        let legacy = operation == Operation::SubmitCommand;
        let count = u32_at(&input, if legacy { 300 } else { 40 }) as usize;
        if count > if legacy { 16 } else { 128 * 1024 / 4 } {
            return Err(Errno(22));
        }
        let handles = if legacy {
            (0..count).map(|i| u32_at(&input, 304 + i * 4)).collect()
        } else if count == 0 {
            Vec::new()
        } else {
            read_u32s(memory, u64_at(&input, 48), count)?
        };
        let primaries = handles
            .into_iter()
            .map(|h| allocation(control, device, h))
            .collect::<Result<_>>()?;
        let mut histories = Vec::new();
        if legacy {
            let count = u32_at(&input, 368) as usize;
            if count > 1024 {
                return Err(Errno(22));
            }
            if count != 0 {
                for h in read_u32s(memory, u64_at(&input, 376), count)? {
                    histories.push(allocation(control, device, h)?);
                }
            }
        }
        Submission::Command(Command {
            target,
            address: u64_at(&input, if legacy { 0 } else { 16 }),
            length: u32_at(&input, if legacy { 8 } else { 24 }),
            flags: if legacy { u32_at(&input, 12) } else { 0 },
            present: if legacy { u64_at(&input, 16) } else { 0 },
            fence: if legacy { 0 } else { u64_at(&input, 8) },
            private: private(
                memory,
                u64_at(&input, if legacy { 288 } else { 32 }),
                u32_at(&input, if legacy { 296 } else { 28 }),
            )?,
            primaries,
            histories,
            ranges: gpuva::ranges(file),
        })
    } else {
        let wait = operation == Operation::SubmitWaitForSyncObjectsToHwQueue;
        let mut queues = Vec::new();
        let mut device = None;
        let handles = if wait {
            vec![u32_at(&input, 0)]
        } else {
            let count = u32_at(&input, 4) as usize;
            if count == 0 || count > 64 {
                return Err(Errno(22));
            }
            read_u32s(memory, u64_at(&input, 8), count)?
        };
        for h in handles {
            let (owner, native) = queue(control, h)?;
            if device.is_some_and(|d| d != owner) {
                return Err(Errno(22));
            }
            device = Some(owner);
            queues.push(native);
        }
        let count = u32_at(&input, if wait { 4 } else { 16 }) as usize;
        if count == 0 || count > 32 {
            return Err(Errno(22));
        }
        let objects = read_u32s(memory, u64_at(&input, if wait { 8 } else { 24 }), count)?
            .into_iter()
            .map(|h| match control.object(h)? {
                Object::Synchronization { native, .. } if native.monitored() => Ok(native),
                _ => Err(Errno(22)),
            })
            .collect::<Result<_>>()?;
        Submission::Synchronize(HwQueueSync {
            wait,
            queues,
            objects,
            values: read_u64s(memory, u64_at(&input, if wait { 16 } else { 32 }), count)?,
            flags: if wait { 0 } else { u32_at(&input, 0) },
        })
    };
    gpuva::submit(
        file,
        control,
        GpuCall::Submission(call),
        gpuva::Plan::Status,
    )
}
