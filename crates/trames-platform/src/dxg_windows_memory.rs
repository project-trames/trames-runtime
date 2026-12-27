// SPDX-License-Identifier: GPL-3.0-or-later
//! Owned allocation/resource graph and public residency controls. Only retained
//! typed objects and captured arrays reach KMT; no guest CPU address does.
use super::*;

pub(super) struct NativeResource {
    pub(super) handle: u32,
    pub(super) device: Arc<NativeDevice>,
    pub(super) shared: Option<SharedBacking>,
    pub(super) origin: Option<Arc<dyn SharedObject>>,
    pub(super) buffer: Option<Buffer>,
}
pub(super) struct Buffer {
    pin: Option<Arc<dyn Sysmem>>,
    pub(super) ring: Option<Mutex<Option<Arc<RingMap>>>>,
}
pub(super) struct RingMap {
    pub(super) range: Weak<dyn GpuRange>,
    pub(super) address: u64,
    pub(super) bytes: u64,
}
pub(super) struct SharedBacking {
    pub(super) sizes: Vec<u64>,
    pub(super) pins: Vec<Arc<dyn Sysmem>>,
}
impl Resource for NativeResource {
    // Shared standard heaps are immutable allocation sets in this admission.
    fn allows_append(&self) -> bool {
        self.shared.is_none() && self.buffer.is_none()
    }
    fn synchronous_destroy(&self) -> bool {
        self.buffer.is_some()
    }
}
pub(super) struct NativeAllocation {
    pub(super) handle: u32,
    pub(super) resource: Arc<NativeResource>,
    pub(super) size: u64,
    pub(super) pin: Option<Arc<dyn Sysmem>>,
}
impl Allocation for NativeAllocation {
    fn individually_destroyable(&self) -> bool {
        self.resource.allows_append()
    }
}
#[repr(C)]
#[derive(Default)]
struct Destroy {
    device: u32,
    resource: u32,
    allocations: usize,
    count: u32,
    flags: u32,
}
fn destroy(device: u32, resource: u32, handles: &[u32], flags: u32) -> Result<u32> {
    let call = api()
        .public
        .get(&Operation::DestroyAllocation2)
        .ok_or(1u32)?;
    let mut args = Destroy {
        device,
        resource,
        allocations: if handles.is_empty() {
            0
        } else {
            handles.as_ptr() as usize
        },
        count: handles.len() as u32,
        flags,
    };
    status(unsafe { call(std::ptr::from_mut(&mut args).cast()) })
}
impl Drop for NativeAllocation {
    fn drop(&mut self) {
        if !self.individually_destroyable() {
            return;
        }
        if destroy(self.resource.device.handle, 0, &[self.handle], 0).is_err() {
            // Failed native retirement must never release memory still visible
            // to a device. Retain the original pin/device group in that case.
            std::mem::forget((self.resource.clone(), self.pin.clone()));
        }
    }
}
impl Drop for NativeResource {
    fn drop(&mut self) {
        // Preserve original RAM pins through the synchronous KMT resource
        // destruction. Never assume that a retained buffer is already idle.
        let flags = if self.buffer.is_some() { 2 } else { 0 };
        if self.handle != 0 && destroy(self.device.handle, self.handle, &[], flags).is_err() {
            if let Some(buffer) = self.buffer.take() {
                std::mem::forget(buffer.pin);
            }
            if let Some(state) = &mut self.shared {
                std::mem::forget(std::mem::take(&mut state.pins));
            }
            if let Some(origin) = self.origin.take() {
                std::mem::forget(origin);
            }
            std::mem::forget(self.device.clone());
        }
    }
}
#[repr(C)]
#[derive(Default)]
struct Info {
    handle: u32,
    pad: u32,
    sysmem: usize,
    private: usize,
    private_size: u32,
    source: u32,
    flags: u32,
    pad1: u32,
    gpu: u64,
    priority: u64,
    reserved: [u64; 5],
}
#[repr(C)]
#[derive(Default)]
struct Create {
    device: u32,
    resource: u32,
    shared: u32,
    pad: u32,
    runtime: usize,
    runtime_size: u32,
    pad1: u32,
    private: usize,
    private_size: u32,
    count: u32,
    infos: usize,
    flags: u32,
    pad2: u32,
    tracing: u64,
}
const _: () = assert!(std::mem::size_of::<Create>() == 72);
const _: () = assert!(std::mem::size_of::<Info>() == 96);
pub(super) fn create(
    device: Arc<NativeDevice>,
    mut input: AllocationCreate,
) -> Result<AllocationCreated> {
    let call = api()
        .public
        .get(&Operation::CreateAllocation2)
        .ok_or(1u32)?;
    api()
        .public
        .get(&Operation::DestroyAllocation2)
        .ok_or(1u32)?;
    if input.inputs.is_empty()
        || input.inputs.len() > 1024
        || input.flags & ((1 << 3) | (1 << 17)) != 0
    {
        return Err(22);
    }
    if input.flags & (1 << 1) != 0 && input.flags & 0x41 != 0x41 {
        return Err(22);
    }
    if input.flags & (1 << 7) != 0 {
        return Err(1); // Keyed-mutex sharing is separate.
    }
    // Public outer translation is complete. Vendor-private nested authority
    // requires an admitted vendor schema, just as for context/query payloads.
    if !input.private.is_empty() {
        return Err(1);
    }
    let mut standard = [0u64; 3];
    let mut size = 0;
    let mut buffer = None;
    if input.inputs.iter().any(|i| !i.private.is_empty()) {
        if input.inputs.len() != 1
            || input.resource.is_some()
            || input.standard.is_some()
            || !nvidia::allocation_flags(input.flags)
            || !input.runtime.is_empty()
            || input.tracing != 0
            || !device._adapter.nvidia()
        {
            return Err(1);
        }
        let original = &input.inputs[0];
        if original.source != 0 || original.flags != 0 || original.priority != 0 {
            return Err(1);
        }
        size = nvidia::allocation_size(&original.private, original.sysmem.is_some()).ok_or(1u32)?;
        let ring = u32::from_le_bytes(original.private[20..24].try_into().unwrap()) == 0x40100;
        buffer = Some(Buffer {
            pin: original.sysmem.clone(),
            ring: ring.then(Default::default),
        });
    }
    if let Some(spec) = &input.standard {
        // Linux's CROSSADAPTER=2 and Win32's INTERNALBACKINGSTORE=2 have
        // different contracts. Never forward their numeric equality as proof.
        if spec.kind != 1 {
            return Err(1);
        }
        if input.inputs.len() != 1
            || spec.size == 0
            || !spec.size.is_multiple_of(4096)
            || spec.flags != 0
            || input.inputs[0].sysmem.is_none()
        {
            return Err(22);
        }
        size = spec.size;
        standard[0] = 1;
        standard[1] = spec.size;
    } else if buffer.is_none() && input.inputs.iter().any(|i| i.sysmem.is_some()) {
        // The private KMD contract supplies this extent; UAPI does not.
        return Err(1);
    }
    let previous = input
        .resource
        .as_ref()
        .map(|r| {
            (r.clone() as Arc<dyn Any + Send + Sync>)
                .downcast::<NativeResource>()
                .map_err(|_| 22u32)
        })
        .transpose()?;
    if previous
        .as_ref()
        .is_some_and(|r| r.device.handle != device.handle)
    {
        return Err(22);
    }
    if previous.as_ref().is_some_and(|r| !r.allows_append()) {
        return Err(1);
    }
    let mut infos: Vec<_> = input
        .inputs
        .iter_mut()
        .map(|i| {
            if i.sysmem
                .as_ref()
                .is_some_and(|m| m.length() < size as usize)
            {
                return Err(14);
            }
            Ok(Info {
                sysmem: i.sysmem.as_ref().map_or(0, |m| m.pointer() as usize),
                private: if i.private.is_empty() {
                    0
                } else {
                    i.private.as_mut_ptr() as usize
                },
                private_size: i.private.len() as u32,
                source: i.source,
                flags: i.flags,
                priority: u64::from(i.priority),
                ..Default::default()
            })
        })
        .collect::<Result<_>>()?;
    let mut args = Create {
        device: device.handle,
        resource: previous.as_ref().map_or(0, |r| r.handle),
        runtime: if input.runtime.is_empty() {
            0
        } else {
            input.runtime.as_mut_ptr() as usize
        },
        runtime_size: input.runtime.len() as u32,
        private: if input.standard.is_some() {
            standard.as_mut_ptr() as usize
        } else {
            0
        },
        private_size: 0,
        count: infos.len() as u32,
        infos: infos.as_mut_ptr() as usize,
        // Standard existing heaps require ExistingSysMem on this native entry.
        // The SDK's old "kernel only" comment is not a reason to remove it:
        // independent SDK calls accept it for private, section and file views.
        // NVIDIA private buffers carry their own layout even when pSystemMem
        // is supplied. Adding ExistingSysMem there changes the native contract
        // and fails with STATUS_INVALID_PARAMETER for both RAM and section views.
        // Zeroed alone is output state, not input authority.
        flags: input.flags & !(1 << 14),
        tracing: input.tracing,
        ..Default::default()
    };
    let value = status(unsafe { call(std::ptr::from_mut(&mut args).cast()) })?;
    let group = previous.unwrap_or_else(|| {
        Arc::new(NativeResource {
            handle: args.resource,
            device,
            shared: (input.flags & (1 << 1) != 0).then(|| SharedBacking {
                sizes: vec![size; infos.len()],
                pins: input
                    .inputs
                    .iter()
                    .filter_map(|i| i.sysmem.clone())
                    .collect(),
            }),
            origin: None,
            buffer,
        })
    });
    let mut outputs = Vec::with_capacity(infos.len());
    for (info, original) in infos.into_iter().zip(input.inputs) {
        let pin = if group.shared.is_some() {
            None
        } else {
            original.sysmem
        };
        let allocation = Arc::new(NativeAllocation {
            handle: info.handle,
            resource: group.clone(),
            size,
            pin,
        });
        outputs.push(AllocationOutput {
            object: allocation,
            private: original.private,
        });
    }
    Ok(AllocationCreated {
        status: value,
        resource: (group.handle != 0).then_some(group),
        allocations: outputs,
        private: input.private,
    })
}

pub(super) fn memory(call: MemoryCall) -> Result<MemoryResult> {
    let function = api().public.get(&call.operation).ok_or(1u32)?;
    let device = call
        .device
        .as_ref()
        .map(|d| {
            (&**d as &dyn Any)
                .downcast_ref::<NativeDevice>()
                .ok_or(22u32)
        })
        .transpose()?;
    let queue = call
        .queue
        .as_ref()
        .map(|q| {
            (&**q as &dyn Any)
                .downcast_ref::<NativePagingQueue>()
                .ok_or(22u32)
        })
        .transpose()?;
    let parent = device.or_else(|| queue.map(|q| &*q._device)).ok_or(22u32)?;
    let resource = call
        .resource
        .as_ref()
        .map(|r| {
            (&**r as &dyn Any)
                .downcast_ref::<NativeResource>()
                .ok_or(22u32)
        })
        .transpose()?;
    let resources = call
        .resources
        .iter()
        .map(|r| {
            (&**r as &dyn Any)
                .downcast_ref::<NativeResource>()
                .ok_or(22u32)
        })
        .collect::<Result<Vec<_>>>()?;
    let allocations = call
        .allocations
        .iter()
        .map(|a| {
            (&**a as &dyn Any)
                .downcast_ref::<NativeAllocation>()
                .ok_or(22u32)
        })
        .collect::<Result<Vec<_>>>()?;
    if resource
        .into_iter()
        .chain(resources.iter().copied())
        .any(|r| r.device.handle != parent.handle)
        || allocations
            .iter()
            .any(|a| a.resource.device.handle != parent.handle)
    {
        return Err(22);
    }
    let resources: Vec<_> = resources.iter().map(|r| r.handle).collect();
    let allocations: Vec<_> = allocations.iter().map(|a| a.handle).collect();
    let count = allocations.len().max(resources.len());
    let mut values = vec![0u32; count.max(1)];
    let mut aligned = [0u64; 6];
    let data = unsafe { std::slice::from_raw_parts_mut(aligned.as_mut_ptr().cast::<u8>(), 48) };
    let resource_handle = resource.map_or(0, |r| r.handle);
    let allocation_ptr = if allocations.is_empty() {
        0
    } else {
        allocations.as_ptr() as u64
    };
    let resource_ptr = if resources.is_empty() {
        0
    } else {
        resources.as_ptr() as u64
    };
    match call.operation {
        Operation::MakeResident => {
            put32(data, 0, queue.ok_or(22u32)?.handle);
            put32(data, 4, count as u32);
            put64(data, 8, allocation_ptr);
            if !call.priorities.is_empty() {
                if call.priorities.len() != count {
                    return Err(22);
                }
                put64(data, 16, call.priorities.as_ptr() as u64);
            }
            put32(data, 24, call.flags);
        }
        Operation::Evict => {
            put32(data, 0, parent.handle);
            put32(data, 4, count as u32);
            put64(data, 8, allocation_ptr);
            put32(data, 16, call.flags);
        }
        Operation::SetAllocationPriority
        | Operation::GetAllocationPriority
        | Operation::QueryAllocationResidency => {
            put32(data, 0, parent.handle);
            put32(data, 4, resource_handle);
            put64(data, 8, allocation_ptr);
            put32(data, 16, count as u32);
            if call.operation == Operation::SetAllocationPriority {
                if call.priorities.len() != count.max(1) {
                    return Err(22);
                }
                put64(data, 24, call.priorities.as_ptr() as u64);
            } else {
                put64(data, 24, values.as_mut_ptr() as u64);
            }
        }
        Operation::OfferAllocations | Operation::ReclaimAllocations2 => {
            put32(
                data,
                0,
                if call.operation == Operation::OfferAllocations {
                    parent.handle
                } else {
                    queue.ok_or(22u32)?.handle
                },
            );
            put64(data, 8, resource_ptr);
            put64(data, 16, allocation_ptr);
            if call.operation == Operation::OfferAllocations {
                put32(data, 24, count as u32);
                put32(data, 28, call.priority);
                put32(data, 32, call.flags);
            } else {
                put32(data, 4, count as u32);
                put64(data, 24, values.as_mut_ptr() as u64);
            }
        }
        Operation::InvalidateCache | Operation::Unlock2 => {
            if allocations.len() != 1 {
                return Err(22);
            }
            put32(data, 0, parent.handle);
            put32(data, 4, allocations[0]);
            put64(data, 8, call.offset);
            put64(data, 16, call.length);
        }
        Operation::UpdateAllocationProperty => {
            if allocations.len() != 1 {
                return Err(22);
            }
            let property = call.properties.ok_or(22u32)?;
            put32(data, 0, queue.ok_or(22u32)?.handle);
            put32(data, 4, allocations[0]);
            put32(data, 8, property.supported_segments);
            put32(data, 12, property.preferred_segments);
            put32(data, 16, call.flags);
            put32(data, 32, property.mask);
        }
        _ => return Err(1),
    }
    let result = status(unsafe { function(data.as_mut_ptr().cast()) })?;
    let read64 = |at| u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
    Ok(MemoryResult {
        status: result,
        fence: match call.operation {
            Operation::MakeResident | Operation::ReclaimAllocations2 => read64(32),
            Operation::UpdateAllocationProperty => read64(24),
            _ => 0,
        },
        bytes: match call.operation {
            Operation::MakeResident => read64(40),
            Operation::Evict => read64(24),
            _ => 0,
        },
        values,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Buffer {
        mapping: crate::Mapping,
        _file: std::fs::File,
    }
    // SAFETY: retained complete initialized shared-file CPU pages. This test
    // submits no GPU shader and creates no competing Rust byte references.
    unsafe impl Sysmem for Buffer {
        fn pointer(&self) -> *mut u8 {
            self.mapping.pointer().as_ptr()
        }
        fn length(&self) -> usize {
            65536
        }
    }
    #[test]
    #[ignore = "requires native Windows with an NVIDIA WDDM driver"]
    fn native_public_allocation_residency_and_gpu_va_batch() {
        let backend = backend().unwrap();
        let info = backend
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
        let (_, device) = info.adapter.clone().create_device(0).unwrap();
        let paging = device.clone().create_paging_queue(0, 0).unwrap();
        let path =
            std::env::temp_dir().join(format!("trames-kmt-sysmem-{}.tmp", std::process::id()));
        let file = crate::private_temporary_file(&path).unwrap();
        file.set_len(65536).unwrap();
        let mut mapping = crate::Mapping::reserve(65536).unwrap();
        mapping.map_file(&file, 0, 0, 65536).unwrap();
        let cpu = Arc::new(Buffer {
            mapping,
            _file: file,
        });
        let weak = Arc::downgrade(&cpu);
        unsafe {
            cpu.pointer().cast::<u64>().write_volatile(0x1234);
        }
        let created = device
            .clone()
            .create_allocation(AllocationCreate {
                resource: None,
                runtime: Vec::new(),
                private: Vec::new(),
                standard: Some(StandardAllocation {
                    kind: 1,
                    size: 65536,
                    flags: 0,
                }),
                inputs: vec![AllocationInput {
                    sysmem: Some(cpu.clone()),
                    private: Vec::new(),
                    source: 0,
                    flags: 0,
                    priority: 0,
                }],
                flags: 0x10021,
                tracing: 0,
            })
            .expect("public standard existing-heap creation");
        assert_eq!(created.allocations.len(), 1);
        let allocation = created.allocations[0].object.clone();
        let make = |operation| MemoryCall {
            operation,
            device: Some(device.clone()),
            queue: Some(paging.queue.clone()),
            resource: None,
            resources: Vec::new(),
            allocations: vec![allocation.clone()],
            priorities: Vec::new(),
            flags: 0,
            priority: 2,
            offset: 0,
            length: 65536,
            properties: None,
        };
        let wait = |value| {
            if value != 0 {
                let done = backend
                    .synchronize(SyncCall {
                        operation: Operation::WaitForSynchronizationObjectFromCpu,
                        device: Some(device.clone()),
                        context: None,
                        contexts: Vec::new(),
                        objects: vec![paging.fence.clone()],
                        values: vec![value],
                        value: 0,
                        flags: 0,
                    })
                    .unwrap()
                    .completion
                    .unwrap();
                let fd = done.descriptor().unwrap();
                assert_eq!(
                    unsafe { WaitForSingleObject(fd.as_raw_fd().handle().unwrap() as _, 5000) },
                    WAIT_OBJECT_0
                );
            }
        };
        let resident = backend
            .memory(make(Operation::MakeResident))
            .expect("make resident");
        wait(resident.fence);
        let states = backend
            .memory(make(Operation::QueryAllocationResidency))
            .expect("residency");
        assert!((1..=3).contains(&states.values[0]));
        let priorities = backend
            .memory(make(Operation::GetAllocationPriority))
            .expect("allocation priority");
        let mut set = make(Operation::SetAllocationPriority);
        set.priorities = priorities.values;
        backend
            .memory(set)
            .expect("set original allocation priority");
        let reserved = backend
            .gpu(GpuCall::Reserve(GpuReserve {
                owner: GpuOwner::Adapter(info.adapter.clone()),
                base: 0,
                minimum: 0,
                maximum: 0,
                size: 3 * 65536,
                kind: 0,
                protection: 0,
            }))
            .expect("reserve GPU VA");
        let range = reserved.range.unwrap();
        let base = reserved.address;
        let mapped = backend
            .gpu(GpuCall::Map(GpuMap {
                queue: paging.queue.clone(),
                allocation: Some(allocation.clone()),
                ranges: vec![range.clone()],
                base,
                minimum: 0,
                maximum: 0,
                offset_pages: 0,
                size_pages: 16,
                protection: 1,
                driver_protection: 0,
            }))
            .expect("map owned GPU VA");
        assert_eq!(mapped.address, base);
        wait(mapped.fence);
        drop(mapped);
        assert!(matches!(
            backend.gpu(GpuCall::Free {
                ranges: vec![range.clone()],
                adapter: info.adapter.clone(),
                base: base + 65536,
                size: 65536,
            }),
            Err(1)
        ));
        assert!(range.contains(base, 3 * 65536));
        backend
            .gpu(GpuCall::Free {
                ranges: vec![range.clone()],
                adapter: info.adapter.clone(),
                base,
                size: 3 * 65536,
            })
            .expect("free complete owned GPU reservation");
        assert!(range.empty());
        let automatic = backend
            .gpu(GpuCall::Map(GpuMap {
                queue: paging.queue.clone(),
                allocation: Some(allocation.clone()),
                ranges: Vec::new(),
                base: 0,
                minimum: 0,
                maximum: 0,
                offset_pages: 0,
                size_pages: 16,
                protection: 1,
                driver_protection: 0,
            }))
            .expect("allocation-owned automatic GPU VA");
        wait(automatic.fence);
        let automatic_base = automatic.address;
        let automatic_range = automatic.range.unwrap();
        // These public operations have allocation/driver-specific admission.
        // Preserve and record actual native results rather than invent support.
        for op in [
            Operation::OfferAllocations,
            Operation::ReclaimAllocations2,
            Operation::InvalidateCache,
            Operation::Evict,
        ] {
            let result = backend.memory(make(op));
            eprintln!(
                "{op:?}: {:?}",
                result
                    .as_ref()
                    .map(|r| (r.status, r.fence, r.bytes, &r.values))
            );
            if let Ok(result) = result {
                wait(result.fence);
            }
        }
        drop(cpu);
        drop(allocation);
        drop(created);
        assert!(
            weak.upgrade().is_some(),
            "the native VA lease retains its allocation"
        );
        backend
            .gpu(GpuCall::Free {
                ranges: vec![automatic_range.clone()],
                adapter: info.adapter.clone(),
                base: automatic_base,
                size: 65536,
            })
            .expect("free automatic GPU VA before its native allocation retires");
        drop(automatic_range);
        assert!(
            weak.upgrade().is_none(),
            "native destruction must retire original sysmem ownership"
        );
    }
}
