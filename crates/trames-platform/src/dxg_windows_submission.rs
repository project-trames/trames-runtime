// SPDX-License-Identifier: GPL-3.0-or-later
//! Typed native command/HW queue submissions. Potential queue-pressure waits
//! run on the original file blocking pool; captured handles never get relooked up.
use super::*;

struct NativeHwQueue {
    handle: u32,
    context: Arc<NativeContext>,
    ring: Option<Ring>,
}
struct Ring {
    _allocation: Arc<allocations::NativeAllocation>,
    range: Arc<dyn GpuRange>,
    mapping: Arc<allocations::RingMap>,
}
impl HwQueue for NativeHwQueue {}
impl Drop for NativeHwQueue {
    fn drop(&mut self) {
        if let Some(call) = api().public.get(&Operation::DestroyHwQueue) {
            let mut args = Close {
                handle: self.handle,
            };
            if status(unsafe { call(std::ptr::from_mut(&mut args).cast()) }).is_err() {
                std::mem::forget((self.context.clone(), self.ring.take()));
            }
        }
    }
}
pub(super) fn create(
    context: Arc<NativeContext>,
    flags: u32,
    private: &mut [u8],
    allocation: Option<Arc<dyn Allocation>>,
) -> Result<HwQueueInfo> {
    if flags & !1 != 0 {
        return Err(1); // Other SDK flags are reserved in the pinned Linux ABI.
    }
    if !private.is_empty() && !context._device._adapter.nvidia() {
        return Err(1);
    }
    let mut ring = None;
    let mut original = 0;
    if let Some(allocation) = allocation {
        let (id, address, entries) = nvidia::queue_ring(private).ok_or(1u32)?;
        let allocation = (allocation as Arc<dyn Any + Send + Sync>)
            .downcast::<allocations::NativeAllocation>()
            .map_err(|_| 22u32)?;
        if !Arc::ptr_eq(&context._device, &allocation.resource.device) {
            return Err(22);
        }
        let length = u64::from(entries) * 8;
        let mapping = {
            let state = allocation
                .resource
                .buffer
                .as_ref()
                .and_then(|b| b.ring.as_ref())
                .ok_or(22u32)?
                .lock()
                .unwrap();
            let mapping = state.as_ref().ok_or(22u32)?;
            if mapping.address != address || mapping.bytes < length {
                return Err(22);
            }
            mapping.clone()
        };
        let range = mapping.range.upgrade().ok_or(22u32)?;
        original = id;
        put32(private, 36, allocation.handle);
        ring = Some(Ring {
            _allocation: allocation,
            range,
            mapping,
        });
    } else if !private.is_empty() && !inline_nvidia_hw_queue(private) {
        return Err(1);
    }
    let function = api().public.get(&Operation::CreateHwQueue).ok_or(1u32)?;
    api().public.get(&Operation::DestroyHwQueue).ok_or(1u32)?;
    let mut buffer = [0u64; 6];
    let data = unsafe { std::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), 48) };
    put32(data, 0, context.handle);
    put32(data, 4, flags);
    put32(data, 8, private.len() as u32);
    if !private.is_empty() {
        put64(data, 16, private.as_mut_ptr() as u64);
    }
    let mut create = || status(unsafe { function(data.as_mut_ptr().cast()) });
    let value = if let Some(ring) = &ring {
        let value = gpuva::with_ring(&ring.range, &ring.mapping, create);
        put32(private, 36, original);
        value?
    } else {
        create()?
    };
    // SDK hHwContext accepts the actual HwQueueSupported virtual context on
    // this path. Independent native SDK tests verify creation and GPU fences;
    // no guessed conversion to D3DKMTCreateHwContext or new context is needed.
    let queue = Arc::new(NativeHwQueue {
        handle: u32::from_le_bytes(data[24..28].try_into().unwrap()),
        context,
        ring,
    });
    let memory = mapped_value(
        u64::from_le_bytes(data[32..40].try_into().unwrap()) as usize,
        queue.clone(),
    )?;
    let fence = Arc::new(NativeSynchronization {
        handle: u32::from_le_bytes(data[28..32].try_into().unwrap()),
        _device: queue.context._device.clone(),
        _owner: Some(queue.clone()),
        owned: false,
        kind: 5,
        flags: 0,
        event: None,
        cpu: u64::from_le_bytes(data[32..40].try_into().unwrap()) as usize,
    });
    Ok(HwQueueInfo {
        status: value,
        queue,
        fence,
        memory,
        gpu_address: u64::from_le_bytes(data[40..48].try_into().unwrap()),
    })
}
pub(super) fn execute(call: Submission) -> Result<GpuResult> {
    let status = match call {
        Submission::Command(args) => command(args)?,
        Submission::Synchronize(args) => synchronize(args)?,
    };
    Ok(GpuResult {
        status,
        address: 0,
        fence: 0,
        range: None,
    })
}
fn hw_queue(queue: &dyn HwQueue) -> Result<&NativeHwQueue> {
    (queue as &dyn Any).downcast_ref().ok_or(22)
}
fn command(mut args: Command) -> Result<u32> {
    // Unknown vendor submission metadata can contain native object identifiers
    // or addresses. It needs its own schema; an outer-pointer rewrite is not it.
    if args.present != 0 || args.flags & !1 != 0 {
        return Err(1);
    }
    let mut buffer = [0u64; 48];
    let data = unsafe { std::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), 384) };
    let (operation, device) = match &args.target {
        CommandTarget::Contexts(contexts) => {
            if !args.private.is_empty() {
                return Err(1);
            }
            if contexts.is_empty()
                || contexts.len() > 64
                || args.primaries.len() > 16
                || args.histories.len() > 1024
            {
                return Err(22);
            }
            let mut device: Option<&Arc<NativeDevice>> = None;
            for (i, context) in contexts.iter().enumerate() {
                let context = (&**context as &dyn Any)
                    .downcast_ref::<NativeContext>()
                    .ok_or(22u32)?;
                if device.is_some_and(|d| d.handle != context._device.handle) {
                    return Err(22);
                }
                device = Some(&context._device);
                put32(data, 28 + i * 4, context.handle);
            }
            put64(data, 0, args.address);
            put32(data, 8, args.length);
            put32(data, 12, args.flags);
            put32(data, 24, contexts.len() as u32);
            put32(data, 300, args.primaries.len() as u32);
            put32(data, 368, args.histories.len() as u32);
            (Operation::SubmitCommand, device.unwrap())
        }
        CommandTarget::Queue(queue) => {
            if !args.histories.is_empty() || args.flags != 0 {
                return Err(22);
            }
            let queue = hw_queue(&**queue)?;
            put32(data, 0, queue.handle);
            put64(data, 8, args.fence);
            put64(data, 16, args.address);
            put32(data, 24, args.length);
            put32(data, 40, args.primaries.len() as u32);
            if !args.private.is_empty() {
                // WSL CUDA submits a ring kick. The sentinel is never a
                // GPU address. Validate the retained, mapped GPFIFO instead.
                let ring = queue.ring.as_ref().ok_or(1u32)?;
                if args.address != 0xdeadbeef
                    || args.length != 1
                    || !args.primaries.is_empty()
                    || !nvidia::submission(&mut args.private, args.fence)
                    || !args.ranges.iter().any(|r| Arc::ptr_eq(r, &ring.range))
                {
                    return Err(1);
                }
                put32(data, 28, args.private.len() as u32);
                put64(data, 32, args.private.as_mut_ptr() as u64);
                let function = api()
                    .public
                    .get(&Operation::SubmitCommandToHwQueue)
                    .ok_or(1u32)?;
                return gpuva::with_ring(&ring.range, &ring.mapping, || {
                    status(unsafe { function(data.as_mut_ptr().cast()) })
                });
            }
            (Operation::SubmitCommandToHwQueue, &queue.context._device)
        }
    };
    let native_allocations = |items: &[Arc<dyn Allocation>]| -> Result<Vec<u32>> {
        items
            .iter()
            .map(|a| {
                let allocation = (&**a as &dyn Any)
                    .downcast_ref::<allocations::NativeAllocation>()
                    .ok_or(22u32)?;
                if allocation.resource.device.handle != device.handle {
                    return Err(22);
                }
                Ok(allocation.handle)
            })
            .collect()
    };
    let primaries = native_allocations(&args.primaries)?;
    let histories = native_allocations(&args.histories)?;
    if operation == Operation::SubmitCommand {
        for (i, h) in primaries.iter().enumerate() {
            put32(data, 304 + i * 4, *h);
        }
        if !histories.is_empty() {
            put64(data, 376, histories.as_ptr() as u64);
        }
    } else if !primaries.is_empty() {
        put64(data, 48, primaries.as_ptr() as u64);
    }
    let function = api().public.get(&operation).ok_or(1u32)?;
    gpuva::with_range(
        &args.ranges,
        device._adapter.2,
        args.address,
        u64::from(args.length),
        || status(unsafe { function(data.as_mut_ptr().cast()) }),
    )
}
fn synchronize(args: HwQueueSync) -> Result<u32> {
    if args.queues.is_empty()
        || args.queues.len() > 64
        || args.objects.is_empty()
        || args.objects.len() > 32
        || args.values.len() != args.objects.len()
        || (args.wait && (args.queues.len() != 1 || args.flags != 0))
    {
        return Err(22);
    }
    if args.flags & !5 != 0 {
        return Err(1);
    }
    let queues: Vec<_> = args
        .queues
        .iter()
        .map(|q| hw_queue(&**q))
        .collect::<Result<_>>()?;
    let device = &queues[0].context._device;
    if queues
        .iter()
        .any(|q| q.context._device.handle != device.handle)
    {
        return Err(22);
    }
    let queue_handles: Vec<_> = queues.iter().map(|q| q.handle).collect();
    let objects: Vec<_> = args
        .objects
        .iter()
        .map(|o| {
            let object = (&**o as &dyn Any)
                .downcast_ref::<NativeSynchronization>()
                .ok_or(22u32)?;
            if !object.monitored() || object._device.handle != device.handle {
                return Err(22);
            }
            Ok(object.handle)
        })
        .collect::<Result<_>>()?;
    let mut buffer = [0u64; 5];
    let data = unsafe { std::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), 40) };
    let operation = if args.wait {
        put32(data, 0, queue_handles[0]);
        put32(data, 4, objects.len() as u32);
        put64(data, 8, objects.as_ptr() as u64);
        put64(data, 16, args.values.as_ptr() as u64);
        Operation::SubmitWaitForSyncObjectsToHwQueue
    } else {
        put32(data, 0, args.flags);
        put32(data, 4, queue_handles.len() as u32);
        put64(data, 8, queue_handles.as_ptr() as u64);
        put32(data, 16, objects.len() as u32);
        put64(data, 24, objects.as_ptr() as u64);
        put64(data, 32, args.values.as_ptr() as u64);
        Operation::SubmitSignalSyncObjectsToHwQueue
    };
    let function = api().public.get(&operation).ok_or(1u32)?;
    status(unsafe { function(data.as_mut_ptr().cast()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires native NVIDIA WDDM with hardware scheduling enabled"]
    fn native_hw_queue_signals_actual_gpu_fence_and_retains_its_cpu_mapping() {
        let backend = backend().unwrap();
        let adapter = backend
            .enumerate(0)
            .unwrap()
            .into_iter()
            .find(|a| {
                (&*a.adapter as &dyn Any)
                    .downcast_ref::<NativeAdapter>()
                    .unwrap()
                    .nvidia()
            })
            .unwrap();
        let (_, device) = adapter.adapter.clone().create_device(0).unwrap();
        let mut context_data = vec![0; 3200];
        for (i, word) in [0x4e564441u32, 0x10000, 3200, 0x4e562a2a, 5, 0, 3, 12, 0, 0]
            .into_iter()
            .enumerate()
        {
            put32(&mut context_data, i * 4, word);
        }
        context_data[40..46].copy_from_slice(b"trames");
        for at in [296, 808] {
            context_data[at..at + 2].copy_from_slice(&u16::from(b'a').to_le_bytes());
        }
        put32(&mut context_data, 3136, 1);
        context_data[3144..3168].fill(0xff);
        put32(&mut context_data, 3192, 1);
        let (_, context) = device
            .clone()
            .create_context(
                ContextArgs {
                    node: 0,
                    affinity: 1,
                    flags: 0x14,
                    hint: 5,
                },
                &mut context_data,
            )
            .expect("actual HwQueueSupported virtual context");
        let mut private = vec![0; 180];
        for (i, word) in [0x4e564441u32, 0x10000, 180, 0x4e562a2a]
            .into_iter()
            .enumerate()
        {
            put32(&mut private, 4 * i, word);
        }
        private[17] = 2;
        let queue = context
            .clone()
            .create_hw_queue(0, &mut private)
            .expect("original inline NVIDIA HW queue schema");
        let fence = device
            .clone()
            .create_synchronization(SyncArgs {
                kind: 5,
                flags: 0,
                initial: 0,
                maximum: 0,
                affinity: 1,
                adapter: None,
                target: 0,
                time: 0,
            })
            .unwrap();
        let wait = backend
            .synchronize(SyncCall {
                operation: Operation::WaitForSynchronizationObjectFromCpu,
                device: Some(device),
                context: None,
                contexts: Vec::new(),
                objects: vec![fence.object.clone()],
                values: vec![11],
                value: 0,
                flags: 0,
            })
            .unwrap()
            .completion
            .unwrap();
        assert!(!wait.ready().unwrap());
        for waiting in [false, true] {
            backend
                .gpu(GpuCall::Submission(Submission::Synchronize(HwQueueSync {
                    wait: waiting,
                    queues: vec![queue.queue.clone()],
                    objects: vec![fence.object.clone()],
                    values: vec![11],
                    flags: 0,
                })))
                .expect("actual GPU queue signal/wait");
        }
        let descriptor = wait.descriptor().unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(descriptor.as_raw_fd().handle().unwrap() as _, 5000) },
            WAIT_OBJECT_0
        );
        assert!(wait.ready().unwrap());
        let memory = fence.memory.as_ref().unwrap();
        assert_eq!(
            unsafe {
                memory
                    .base()
                    .add(memory.offset())
                    .cast::<u64>()
                    .read_volatile()
            },
            11
        );
        drop(wait);
        drop(fence);
        drop(context);
        let memory = queue.memory.clone();
        let weak = Arc::downgrade(&queue.queue);
        drop(queue);
        assert!(
            weak.upgrade().is_some(),
            "live CPU import retains the original native queue"
        );
        drop(memory);
        assert!(
            weak.upgrade().is_none(),
            "last native page alias retires the queue"
        );
    }
}
