// SPDX-License-Identifier: GPL-3.0-or-later
//! Public allocation inputs are captured before pinning or native effects.
//! Structural pin work resumes only with original-mm custody, never by replaying
//! allocation creation after a guest copy fault.
use super::*;
use trames_platform::dxg::{
    AllocationCreate, AllocationInput, AllocationProperties, MemoryCall, StandardAllocation, Sysmem,
};

pub enum NativeProgress {
    Complete(u64),
    Page(trames_memory::PageFault),
    Authority,
}
#[cfg(not(target_os = "none"))]
struct NativePin(trames_memory::NativeBuffer);
// SAFETY: NativeBuffer retains canonical pages, real contiguous aliases and
// their resident charges. No guest VA or temporary byte slice is exported.
#[cfg(not(target_os = "none"))]
unsafe impl Sysmem for NativePin {
    fn pointer(&self) -> *mut u8 {
        self.0.pointer()
    }
    fn length(&self) -> usize {
        self.0.len()
    }
}
#[cfg(target_os = "none")]
struct NativePin(trames_memory::PinnedBuffer, usize);
#[cfg(target_os = "none")]
// SAFETY: pin_rw holds the writable pages and their charges across unmap.
// Each access checks the requested range against that same retained pin.
unsafe impl Sysmem for NativePin {
    fn length(&self) -> usize {
        self.1
    }
    fn read_into(&self, offset: usize, dst: &mut [u8]) -> trames_platform::dxg::Result<()> {
        self.0.read_into(offset, dst).map_err(|_| 14)
    }
    fn write(&self, offset: usize, src: &[u8]) -> trames_platform::dxg::Result<()> {
        self.0.write(offset, src).map_err(|_| 14)
    }
}
pub(super) struct CreateWork {
    device: u32,
    original: Arc<dyn Device>,
    resource: Option<u32>,
    create_resource: bool,
    global_share: u32,
    request: AllocationCreate,
    sysmem: Vec<(u64, usize)>,
    address: u64,
    infos: u64,
    private_outputs: Vec<u64>,
}
impl Control {
    pub fn has_native_work(&self) -> bool {
        self.native_work.is_some()
    }
    pub fn progress_native(
        &mut self,
        memory: &mut Memory,
        output: &mut CopiedOutput,
    ) -> Result<NativeProgress> {
        if !memory.parallel_views_quiescent() {
            return Ok(NativeProgress::Authority);
        }
        let work = self.native_work.as_mut().ok_or(Errno(22))?;
        for (input, (address, length)) in work.request.inputs.iter_mut().zip(&work.sysmem) {
            if *address != 0 && input.sysmem.is_none() {
                #[cfg(not(target_os = "none"))]
                let pin = memory.pin_native_rw(*address, *length).map(NativePin);
                #[cfg(target_os = "none")]
                let pin = memory
                    .pin_rw(*address, *length)
                    .map(|pin| NativePin(pin, *length));
                match pin {
                    Ok(pin) => input.sysmem = Some(Arc::new(pin)),
                    Err(trames_memory::MemoryError::Pending(fault)) => {
                        return Ok(NativeProgress::Page(fault))
                    }
                    Err(trames_memory::MemoryError::BackingIo(error)) => return Err(Errno(error)),
                    Err(_) => return Err(Errno(14)),
                }
            }
        }
        let work = self.native_work.take().unwrap();
        let result = work
            .original
            .clone()
            .create_allocation(work.request)
            .map_err(Errno)?;
        if result.allocations.len() != work.sysmem.len() {
            return Err(Errno(22));
        }
        let count = result.allocations.len()
            + usize::from(work.resource.is_none() && result.resource.is_some());
        let first = self
            .file
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_add(count as u32)
            })
            .map_err(|_| Errno(24))?;
        let mut allocation_id = first;
        let resource_id = if result.resource.is_some() {
            if let Some(id) = work.resource {
                id
            } else {
                allocation_id += 1;
                first
            }
        } else {
            0
        };
        // Pinned dxgkrnl copies a new resource before allocation outputs. It
        // leaves AllocationInfo2.GpuVirtualAddress and CreateAllocation.Flags
        // untouched, and returns the captured (unused) global_share input.
        if work.create_resource {
            output.push_scalar(
                work.address.checked_add(4).ok_or(Errno(14))?,
                &resource_id.to_le_bytes(),
            );
        }
        let mut records = Vec::with_capacity(count);
        if work.resource.is_none() {
            if let Some(native) = result.resource {
                records.push((
                    resource_id,
                    Object::Resource {
                        device: work.device,
                        native,
                    },
                ));
            }
        }
        for (i, allocation) in result.allocations.into_iter().enumerate() {
            let id = allocation_id + i as u32;
            records.push((
                id,
                Object::Allocation {
                    device: work.device,
                    parent: if resource_id == 0 {
                        work.device
                    } else {
                        resource_id
                    },
                    native: allocation.object,
                    sysmem: (work.sysmem[i].0 != 0).then_some(work.sysmem[i].0),
                },
            ));
            let at = work.infos.checked_add(i as u64 * 96).ok_or(Errno(14))?;
            output.push_scalar(at, &id.to_le_bytes());
            if !allocation.private.is_empty() {
                output.push(work.private_outputs[i], allocation.private);
            }
        }
        self.file.objects.edit(|objects| {
            if !matches!(objects.get(&work.device), Some(Object::Device(device)) if Arc::ptr_eq(device, &work.original))
            {
                return Err(Errno(22));
            }
            if let Some(resource) = work.resource {
                if !matches!(objects.get(&resource), Some(Object::Resource { device, .. }) if *device == work.device)
                {
                    return Err(Errno(22));
                }
            }
            for (id, record) in &records {
                objects.insert(*id, record.clone());
            }
            Ok(())
        })?;
        self.unpublished
            .extend(records.into_iter().map(|(id, _)| id));
        output.push_scalar(
            work.address.checked_add(8).ok_or(Errno(14))?,
            &work.global_share.to_le_bytes(),
        );
        Ok(NativeProgress::Complete(u64::from(result.status)))
    }
}
pub(super) fn handles(op: Operation) -> bool {
    matches!(
        op,
        Operation::CreateAllocation2
            | Operation::DestroyAllocation2
            | Operation::MakeResident
            | Operation::Evict
            | Operation::OfferAllocations
            | Operation::ReclaimAllocations2
            | Operation::SetAllocationPriority
            | Operation::GetAllocationPriority
            | Operation::QueryAllocationResidency
            | Operation::InvalidateCache
            | Operation::UpdateAllocationProperty
            | Operation::Lock2
            | Operation::Unlock2
    )
}
fn bytes(memory: &impl CpuMemory, pointer: u64, size: u32) -> Result<Vec<u8>> {
    if size >= 128 * 1024 {
        return Err(Errno(22));
    }
    let mut data = vec![0; size as usize];
    if size != 0 {
        memory.read(pointer, &mut data).map_err(|_| Errno(14))?;
    }
    Ok(data)
}
fn allocation(control: &mut Control, device: u32, handle: u32) -> Result<Arc<dyn Allocation>> {
    match control.object(handle)? {
        Object::Allocation {
            device: owner,
            native,
            ..
        } if owner == device => Ok(native),
        _ => Err(Errno(22)),
    }
}
fn resource(control: &mut Control, device: u32, handle: u32) -> Result<Arc<dyn Resource>> {
    match control.object(handle)? {
        Object::Resource {
            device: owner,
            native,
        } if owner == device => Ok(native),
        _ => Err(Errno(22)),
    }
}
pub(super) fn prepare(
    file: &File,
    control: &mut Control,
    op: Operation,
    address: u64,
    memory: &impl CpuMemory,
    output: &mut CopiedOutput,
) -> Result<u64> {
    let mut args = vec![0; ((op as u32 >> 16) & 0x3fff) as usize];
    memory.read(address, &mut args).map_err(|_| Errno(14))?;
    let handle = u32_at(&args, 0);
    let queue_op = matches!(
        op,
        Operation::MakeResident
            | Operation::ReclaimAllocations2
            | Operation::UpdateAllocationProperty
    );
    let (device_id, device, queue) = match control.object(handle)? {
        Object::Device(device) if !queue_op => (handle, Some(device), None),
        Object::PagingQueue { device, native, .. } if queue_op => (device, None, Some(native)),
        _ => return Err(Errno(22)),
    };
    if op == Operation::CreateAllocation2 {
        let count = u32_at(&args, 44) as usize;
        if count == 0 || count > 1024 {
            return Err(Errno(22));
        }
        let flags = u32_at(&args, 56);
        if flags & ((1 << 3) | (1 << 17)) != 0 {
            return Err(Errno(22));
        }
        if flags & (1 << 1) != 0 && flags & 0x41 != 0x41 {
            return Err(Errno(22));
        }
        if flags & (1 << 7) != 0 {
            return Err(Errno(1));
        }
        let runtime = bytes(memory, u64_at(&args, 16), u32_at(&args, 24))?;
        let standard = if flags & (1 << 16) != 0 {
            let data = memory
                .read_array::<24>(u64_at(&args, 32))
                .map_err(|_| Errno(14))?;
            let spec = StandardAllocation {
                kind: u32_at(&data, 0),
                size: u64_at(&data, 8),
                flags: u32_at(&data, 16),
            };
            if count != 1
                || spec.size == 0
                || !spec.size.is_multiple_of(PAGE_SIZE)
                || u32_at(&args, 40) != 0
            {
                return Err(Errno(22));
            }
            Some(spec)
        } else {
            None
        };
        let private = if standard.is_none() {
            bytes(memory, u64_at(&args, 32), u32_at(&args, 40))?
        } else {
            Vec::new()
        };
        let infos_address = u64_at(&args, 48);
        let mut infos = vec![0; count * 96];
        memory
            .read(infos_address, &mut infos)
            .map_err(|_| Errno(14))?;
        let resource_id = u32_at(&args, 4);
        let parent = if resource_id == 0 {
            None
        } else {
            let parent = resource(control, device_id, resource_id)?;
            if !parent.allows_append() {
                return Err(Errno(1));
            }
            Some(parent)
        };
        let mut inputs = Vec::with_capacity(count);
        let mut sysmem = Vec::with_capacity(count);
        let mut private_outputs = Vec::with_capacity(count);
        for info in infos.chunks_exact(96) {
            let pointer = u64_at(info, 8);
            let size = if pointer == 0 {
                0
            } else {
                let Some(spec) = &standard else {
                    return Err(Errno(1));
                };
                if spec.kind != 1 {
                    return Err(Errno(22));
                }
                if !pointer.is_multiple_of(PAGE_SIZE) || flags & (1 << 5) == 0 {
                    return Err(Errno(22));
                }
                usize::try_from(spec.size).map_err(|_| Errno(22))?
            };
            let private = bytes(memory, u64_at(info, 16), u32_at(info, 24))?;
            if standard.is_some() && !private.is_empty() {
                return Err(Errno(22));
            }
            inputs.push(AllocationInput {
                sysmem: None,
                private,
                source: u32_at(info, 28),
                flags: u32_at(info, 32),
                priority: u32_at(info, 48),
            });
            sysmem.push((pointer, size));
            private_outputs.push(u64_at(info, 16));
        }
        control.native_work = Some(CreateWork {
            device: device_id,
            original: device.unwrap(),
            resource: (resource_id != 0).then_some(resource_id),
            create_resource: flags & 1 != 0,
            global_share: u32_at(&args, 8),
            request: AllocationCreate {
                resource: parent,
                runtime,
                private,
                standard,
                inputs,
                flags,
                tracing: u64_at(&args, 64),
            },
            sysmem,
            address,
            infos: infos_address,
            private_outputs,
        });
        return Ok(0); // Deferred status is replaced only after the native effect.
    }
    if op == Operation::DestroyAllocation2 {
        let resource_id = u32_at(&args, 4);
        let count = u32_at(&args, 16) as usize;
        if count > 1024 || (count == 0) == (resource_id == 0) {
            return Err(Errno(22));
        }
        if u32_at(&args, 20) != 0 {
            return Err(Errno(1));
        }
        if resource_id != 0 {
            resource(control, device_id, resource_id)?;
            file.remove_tree(control, resource_id, |o| {
                matches!(o, Object::Resource { .. })
            })?;
        } else {
            let handles = read_u32s(memory, u64_at(&args, 8), count)?;
            let mut unique = alloc::collections::BTreeSet::new();
            for handle in &handles {
                if !allocation(control, device_id, *handle)?.individually_destroyable() {
                    return Err(Errno(22));
                }
                if !unique.insert(*handle) {
                    return Err(Errno(22));
                }
            }
            let removed = file.objects.edit(|objects| {
                if handles.iter().any(|h| !matches!(objects.get(h), Some(Object::Allocation { device, .. }) if *device == device_id)) {
                    return Err(Errno(22));
                }
                Ok(handles.iter().filter_map(|h| objects.remove(h)).collect::<Vec<_>>())
            })?;
            drop(removed);
        }
        return Ok(0);
    }
    if op == Operation::Lock2 {
        return match control.object(u32_at(&args, 4))? {
            Object::Allocation {
                device,
                sysmem: Some(pointer),
                ..
            } if device == device_id => {
                output.push_scalar(
                    address.checked_add(16).ok_or(Errno(14))?,
                    &pointer.to_le_bytes(),
                );
                Ok(0)
            }
            Object::Allocation { .. } => Err(Errno(1)),
            _ => Err(Errno(22)),
        };
    }
    let mut call = MemoryCall {
        operation: op,
        device,
        queue,
        resource: None,
        resources: Vec::new(),
        allocations: Vec::new(),
        priorities: Vec::new(),
        flags: 0,
        priority: 0,
        offset: 0,
        length: 0,
        properties: None,
    };
    let mut count = 1usize;
    let mut value_output = None;
    if matches!(
        op,
        Operation::InvalidateCache | Operation::UpdateAllocationProperty | Operation::Unlock2
    ) {
        call.allocations
            .push(allocation(control, device_id, u32_at(&args, 4))?);
        if op == Operation::InvalidateCache {
            call.offset = u64_at(&args, 8);
            call.length = u64_at(&args, 16);
        }
        if op == Operation::UpdateAllocationProperty {
            call.flags = u32_at(&args, 16);
            call.properties = Some(AllocationProperties {
                supported_segments: u32_at(&args, 8),
                preferred_segments: u32_at(&args, 12),
                mask: u32_at(&args, 32),
            });
        }
    } else if matches!(
        op,
        Operation::OfferAllocations | Operation::ReclaimAllocations2
    ) {
        count = u32_at(
            &args,
            if op == Operation::OfferAllocations {
                24
            } else {
                4
            },
        ) as usize;
        if count == 0 || count > 10240 {
            return Err(Errno(22));
        }
        let resources = u64_at(&args, 8);
        let allocations = u64_at(&args, 16);
        if (resources == 0) == (allocations == 0) {
            return Err(Errno(22));
        }
        for h in read_u32s(
            memory,
            if resources != 0 {
                resources
            } else {
                allocations
            },
            count,
        )? {
            if resources != 0 {
                call.resources.push(resource(control, device_id, h)?);
            } else {
                call.allocations.push(allocation(control, device_id, h)?);
            }
        }
        if op == Operation::OfferAllocations {
            call.priority = u32_at(&args, 28);
            call.flags = u32_at(&args, 32);
        } else {
            value_output = (u64_at(&args, 24) != 0).then_some(u64_at(&args, 24));
        }
    } else {
        let priorities = matches!(
            op,
            Operation::SetAllocationPriority
                | Operation::GetAllocationPriority
                | Operation::QueryAllocationResidency
        );
        count = u32_at(&args, if priorities { 16 } else { 4 }) as usize;
        if count > 10240 {
            return Err(Errno(22));
        }
        let resource_id = if priorities { u32_at(&args, 4) } else { 0 };
        if (count == 0) == (resource_id == 0) {
            return Err(Errno(22));
        }
        if resource_id != 0 {
            call.resource = Some(resource(control, device_id, resource_id)?);
        } else {
            for h in read_u32s(memory, u64_at(&args, 8), count)? {
                call.allocations.push(allocation(control, device_id, h)?);
            }
        }
        if op == Operation::MakeResident {
            call.flags = u32_at(&args, 24);
            if u64_at(&args, 16) != 0 {
                call.priorities = read_u32s(memory, u64_at(&args, 16), count)?;
            }
        } else if op == Operation::Evict {
            call.flags = u32_at(&args, 16);
        } else if op == Operation::SetAllocationPriority {
            call.priorities = read_u32s(memory, u64_at(&args, 24), count.max(1))?;
        } else {
            value_output = Some(u64_at(&args, 24));
        }
    }
    let result = file.backend.memory(call).map_err(Errno)?;
    if let Some(pointer) = value_output {
        if result.values.len() < count.max(1) {
            return Err(Errno(22));
        }
        output.push(
            pointer,
            result.values[..count.max(1)]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect(),
        );
    }
    let fence_offset = match op {
        Operation::MakeResident | Operation::ReclaimAllocations2 => Some(32),
        Operation::UpdateAllocationProperty => Some(24),
        _ => None,
    };
    if let Some(at) = fence_offset {
        output.push_scalar(
            address.checked_add(at).ok_or(Errno(14))?,
            &result.fence.to_le_bytes(),
        );
    }
    if matches!(op, Operation::MakeResident | Operation::Evict) {
        output.push_scalar(
            address
                .checked_add(if op == Operation::MakeResident {
                    40
                } else {
                    24
                })
                .ok_or(Errno(14))?,
            &result.bytes.to_le_bytes(),
        );
    }
    Ok(u64::from(result.status))
}
