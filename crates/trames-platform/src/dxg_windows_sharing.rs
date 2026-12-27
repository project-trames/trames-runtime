// SPDX-License-Identifier: GPL-3.0-or-later
//! Actual NT capabilities. A shared resource retains its original pinned heap;
//! native NT handle values never leave this module for a guest descriptor.
use super::*;
use allocations::{NativeAllocation, NativeResource, SharedBacking};
use std::os::windows::io::AsRawHandle;

pub(super) type ShareCall =
    unsafe extern "system" fn(u32, *const u32, *mut c_void, u32, *mut *mut c_void) -> i32;
pub(super) fn load(module: *mut c_void) -> Option<ShareCall> {
    let function = unsafe { GetProcAddress(module, c"D3DKMTShareObjects".as_ptr().cast()) }?;
    Some(unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, ShareCall>(function)
    })
}
#[repr(C)]
struct Attributes {
    length: u32,
    root: usize,
    name: usize,
    attributes: u32,
    security: usize,
    quality: usize,
}
const _: () = assert!(std::mem::size_of::<Attributes>() == 48);
enum Origin {
    Synchronization(Arc<NativeSynchronization>),
    Resource(Arc<NativeResource>),
}
struct NativeShared {
    handle: OwnedHandle,
    origin: Origin,
}
impl SharedObject for NativeShared {
    fn kind(&self) -> SharedKind {
        match self.origin {
            Origin::Synchronization(_) => SharedKind::Synchronization,
            Origin::Resource(_) => SharedKind::Resource,
        }
    }
}
fn shared(object: Arc<dyn SharedObject>) -> Result<Arc<NativeShared>> {
    (object as Arc<dyn Any + Send + Sync>)
        .downcast()
        .map_err(|_| 22)
}
pub(super) fn share(source: ShareSource) -> Result<(u32, Arc<dyn SharedObject>)> {
    let (handle, access, origin) = match source {
        ShareSource::Synchronization(object) => {
            let object = (object as Arc<dyn Any + Send + Sync>)
                .downcast::<NativeSynchronization>()
                .map_err(|_| 22u32)?;
            if object.kind != 5 || object.flags & 3 != 3 {
                return Err(1);
            }
            (object.handle, 0x001f0003, Origin::Synchronization(object))
        }
        ShareSource::Resource(resource) => {
            let resource = (resource as Arc<dyn Any + Send + Sync>)
                .downcast::<NativeResource>()
                .map_err(|_| 22u32)?;
            let backing = resource.shared.as_ref().ok_or(22u32)?;
            if backing.sizes.len() != 1 || backing.sizes[0] == 0 {
                return Err(1);
            }
            (resource.handle, 0x000f0001, Origin::Resource(resource))
        }
    };
    let function = api().share_objects.ok_or(1u32)?;
    // The pinned Linux ioctl ignores guest OBJECT_ATTRIBUTES and DesiredAccess;
    // its anonymous FD is a full object capability. Use actual default native
    // security and documented class-specific access, never guest CPU pointers.
    let mut attributes = Attributes {
        length: 48,
        root: 0,
        name: 0,
        attributes: 0,
        security: 0,
        quality: 0,
    };
    let mut result = std::ptr::null_mut();
    let value = status(unsafe {
        function(
            1,
            &handle,
            std::ptr::from_mut(&mut attributes).cast(),
            access,
            &mut result,
        )
    })?;
    if result.is_null() || result as isize == -1 {
        return Err(22);
    }
    Ok((
        value,
        Arc::new(NativeShared {
            handle: unsafe { OwnedHandle::from_raw_handle(result) },
            origin,
        }),
    ))
}
fn resource<'a>(
    device: &NativeDevice,
    object: &'a NativeShared,
) -> Result<&'a Arc<NativeResource>> {
    let Origin::Resource(resource) = &object.origin else {
        return Err(22);
    };
    if resource.device._adapter.2 != device._adapter.2 {
        return Err(22);
    }
    Ok(resource)
}
fn read32(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}
fn read64(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}
pub(super) fn open_sync(
    device: Arc<NativeDevice>,
    object: Arc<dyn SharedObject>,
    flags: u32,
    affinity: u32,
) -> Result<SyncInfo> {
    let object = shared(object)?;
    let Origin::Synchronization(source) = &object.origin else {
        return Err(22);
    };
    if source._device._adapter.2 != device._adapter.2 {
        return Err(22);
    }
    if flags & !0xff != 0 {
        return Err(1);
    }
    let function = api()
        .public
        .get(&Operation::OpenSyncObjectFromNtHandle2)
        .ok_or(1u32)?;
    let mut buffer = [0u64; 11];
    let data = unsafe { std::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), 88) };
    put64(data, 0, object.handle.as_raw_handle() as u64);
    put32(data, 8, device.handle);
    // Native KMT requires the imported storage mode to match the original
    // object's NoGPUAccess bit. Linux sync_file's open has no such input field;
    // its retained source determines whether a GPU VA can exist. In particular
    // a packet-only 64-bit fence must never be reopened as a GPU-mappable one.
    put32(data, 12, flags | (source.flags & 0x80));
    put32(data, 40, affinity);
    let value = status(unsafe { function(data.as_mut_ptr().cast()) })?;
    let cpu = source.cpu;
    let source_flags = source.flags;
    let sync = Arc::new(NativeSynchronization {
        handle: read32(data, 16),
        _device: device,
        _owner: Some(object),
        owned: true,
        kind: 5,
        flags: source_flags | flags,
        event: None,
        cpu,
    });
    // Retain/reuse the original real CPU view even if KMT supplies another VA
    // alias on open. Both refer to the actual shared fence; this preserves its
    // original SharedPage byte domain without snapshots or native-pointer leaks.
    let memory = mapped_value(cpu, sync.clone())?;
    Ok(SyncInfo {
        status: value,
        object: sync,
        memory: Some(memory),
        gpu_address: read64(data, 32),
        shared: false,
    })
}
pub(super) fn resource_info(
    device: &NativeDevice,
    object: Arc<dyn SharedObject>,
) -> Result<ResourceInfo> {
    let object = shared(object)?;
    resource(device, &object)?;
    query(device, &object)
}
fn query(device: &NativeDevice, object: &NativeShared) -> Result<ResourceInfo> {
    let function = api()
        .public
        .get(&Operation::QueryResourceInfoFromNtHandle)
        .ok_or(1u32)?;
    let mut buffer = [0u64; 5];
    let data = unsafe { std::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), 40) };
    put32(data, 0, device.handle);
    put64(data, 8, object.handle.as_raw_handle() as u64);
    let status = status(unsafe { function(data.as_mut_ptr().cast()) })?;
    Ok(ResourceInfo {
        status,
        runtime_size: read32(data, 24),
        allocation_size: read32(data, 28),
        resource_size: read32(data, 32),
        count: read32(data, 36),
    })
}
#[repr(C)]
#[derive(Default)]
struct OpenInfo {
    handle: u32,
    padding: u32,
    private: usize,
    size: u32,
    padding2: u32,
    gpu: u64,
    reserved: [u64; 6],
}
const _: () = assert!(std::mem::size_of::<OpenInfo>() == 80);
pub(super) fn open_resource(
    device: Arc<NativeDevice>,
    object: Arc<dyn SharedObject>,
    count: u32,
) -> Result<OpenedResource> {
    let object = shared(object)?;
    let source = resource(&device, &object)?;
    let originals = &source.shared.as_ref().ok_or(22u32)?.sizes;
    if count != 1 || originals.len() != 1 {
        return Err(22);
    }
    let info = query(&device, &object)?;
    if info.count != count {
        return Err(22);
    }
    if [info.runtime_size, info.resource_size, info.allocation_size]
        .iter()
        .any(|n| *n > 128 * 1024)
    {
        return Err(22);
    }
    let mut runtime = vec![0; info.runtime_size as usize];
    let mut private = vec![0; info.resource_size as usize];
    let mut allocation_private = vec![0; info.allocation_size as usize];
    let mut allocation = OpenInfo {
        private: if allocation_private.is_empty() {
            0
        } else {
            allocation_private.as_mut_ptr() as usize
        },
        size: info.allocation_size,
        ..Default::default()
    };
    let function = api()
        .public
        .get(&Operation::OpenResourceFromNtHandle)
        .ok_or(1u32)?;
    let mut buffer = [0u64; 13];
    let data = unsafe { std::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), 104) };
    put32(data, 0, device.handle);
    put64(data, 8, object.handle.as_raw_handle() as u64);
    put32(data, 16, 1);
    put64(data, 24, std::ptr::from_mut(&mut allocation) as u64);
    put32(data, 32, info.runtime_size);
    if !runtime.is_empty() {
        put64(data, 40, runtime.as_mut_ptr() as u64);
    }
    put32(data, 48, info.resource_size);
    if !private.is_empty() {
        put64(data, 56, private.as_mut_ptr() as u64);
    }
    put32(data, 64, info.allocation_size);
    if !allocation_private.is_empty() {
        put64(data, 72, allocation_private.as_mut_ptr() as u64);
    }
    let status = status(unsafe { function(data.as_mut_ptr().cast()) })?;
    let size = originals[0];
    let nvidia = source.device._adapter.nvidia();
    let group = Arc::new(NativeResource {
        handle: read32(data, 80),
        device,
        shared: Some(SharedBacking {
            sizes: vec![size],
            pins: Vec::new(),
        }),
        origin: Some(object),
        buffer: None,
    });
    // Only public standard heaps from this retained source are imported. Their
    // kernel-produced NVIDIA descriptor has this fixed version/extent; other
    // resource formats need their own translation instead of guessing fields.
    if !private.is_empty()
        || (!allocation_private.is_empty()
            && (!nvidia
                || allocation_private.len() != 586
                || [0x4e564441, 0x10004, 586, 0x4e564b4d]
                    .iter()
                    .enumerate()
                    .any(|(i, v)| read32(&allocation_private, i * 4) != *v)
                // Flat existing-heap descriptors encode width and height as
                // adjacent DWORDs, not one 64-bit byte length.
                || u64::from(read32(&allocation_private, 0x30)) != size
                || read32(&allocation_private, 0x34) != 1))
    {
        return Err(1);
    }
    let length = read32(data, 64) as usize;
    if length > allocation_private.len() {
        return Err(22);
    }
    allocation_private.truncate(length);
    Ok(OpenedResource {
        status,
        resource: group.clone(),
        allocations: vec![OpenedAllocation {
            object: Arc::new(NativeAllocation {
                handle: allocation.handle,
                resource: group,
                size,
                pin: None,
            }),
            private_offset: 0,
            private_size: length,
        }],
        runtime,
        private,
        allocation_private,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Buffer {
        mapping: crate::Mapping,
        _file: std::fs::File,
    }
    // SAFETY: retained complete initialized writable file pages, no Rust byte
    // references or shader producer coexist with this native lifetime test.
    unsafe impl Sysmem for Buffer {
        fn pointer(&self) -> *mut u8 {
            self.mapping.pointer().as_ptr()
        }
        fn length(&self) -> usize {
            65536
        }
    }
    fn wait(
        backend: &dyn Backend,
        device: Arc<dyn Device>,
        object: Arc<dyn Synchronization>,
        value: u64,
    ) {
        if value == 0 {
            return;
        }
        let completion = backend
            .synchronize(SyncCall {
                operation: Operation::WaitForSynchronizationObjectFromCpu,
                device: Some(device),
                context: None,
                contexts: Vec::new(),
                objects: vec![object],
                values: vec![value],
                value: 0,
                flags: 0,
            })
            .unwrap()
            .completion
            .unwrap();
        let fd = completion.descriptor().unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(fd.as_raw_fd().handle().unwrap() as _, 5000) },
            WAIT_OBJECT_0
        );
    }
    #[test]
    #[ignore = "requires native Windows NVIDIA WDDM"]
    fn native_nt_sync_aliases_and_resource_import_keep_original_pins_live() {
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
        let (_, peer) = adapter.adapter.clone().create_device(0).unwrap();
        {
            let fence = device
                .clone()
                .create_synchronization(SyncArgs {
                    kind: 5,
                    flags: 3,
                    initial: 1,
                    maximum: 0,
                    affinity: 1,
                    adapter: None,
                    target: 0,
                    time: 0,
                })
                .unwrap();
            let (_, exported) = backend
                .share(ShareSource::Synchronization(fence.object.clone()))
                .unwrap();
            let opened = peer
                .clone()
                .open_shared_sync(exported.clone(), 0, 1)
                .unwrap();
            let original = fence.memory.as_ref().unwrap();
            let alias = opened.memory.as_ref().unwrap();
            assert_eq!(
                (original.storage_key(), original.offset()),
                (alias.storage_key(), alias.offset())
            );
            let pending = backend
                .synchronize(SyncCall {
                    operation: Operation::WaitForSynchronizationObjectFromCpu,
                    device: Some(peer.clone()),
                    context: None,
                    contexts: Vec::new(),
                    objects: vec![opened.object.clone()],
                    values: vec![9],
                    value: 0,
                    flags: 0,
                })
                .unwrap()
                .completion
                .unwrap();
            assert!(!pending.ready().unwrap());
            backend
                .synchronize(SyncCall {
                    operation: Operation::SignalSynchronizationObjectFromCpu,
                    device: Some(device.clone()),
                    context: None,
                    contexts: Vec::new(),
                    objects: vec![fence.object.clone()],
                    values: vec![9],
                    value: 0,
                    flags: 0,
                })
                .unwrap();
            let fd = pending.descriptor().unwrap();
            assert_eq!(
                unsafe { WaitForSingleObject(fd.as_raw_fd().handle().unwrap() as _, 5000) },
                WAIT_OBJECT_0
            );
            assert_eq!(
                unsafe {
                    alias
                        .base()
                        .add(alias.offset())
                        .cast::<u64>()
                        .read_volatile()
                },
                9
            );
            drop(pending);
            drop(exported);
            drop(fence);
            let alias = opened.memory.as_ref().unwrap();
            assert_eq!(
                unsafe {
                    alias
                        .base()
                        .add(alias.offset())
                        .cast::<u64>()
                        .read_volatile()
                },
                9
            );
        }
        let path =
            std::env::temp_dir().join(format!("trames-nt-sysmem-{}.tmp", std::process::id()));
        let file = crate::private_temporary_file(&path).unwrap();
        file.set_len(65536).unwrap();
        let mut mapping = crate::Mapping::reserve(65536).unwrap();
        mapping.map_file(&file, 0, 0, 65536).unwrap();
        let buffer = Arc::new(Buffer {
            mapping,
            _file: file,
        });
        let weak = Arc::downgrade(&buffer);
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
                    sysmem: Some(buffer.clone()),
                    private: Vec::new(),
                    source: 0,
                    flags: 0,
                    priority: 0,
                }],
                flags: 0x10063,
                tracing: 0,
            })
            .unwrap();
        assert!(!created.allocations[0].object.individually_destroyable());
        let (_, exported) = backend
            .share(ShareSource::Resource(
                created.resource.as_ref().unwrap().clone(),
            ))
            .unwrap();
        let info = peer.shared_resource_info(exported.clone()).unwrap();
        assert_eq!(info.count, 1);
        assert_eq!(info.allocation_size, 586);
        let opened = peer
            .clone()
            .open_shared_resource(exported.clone(), 1)
            .unwrap();
        assert_eq!(opened.allocations[0].private_size, 586);
        drop(created);
        drop(exported);
        drop(buffer);
        assert!(
            weak.upgrade().is_some(),
            "imported resource owns the original sysmem pin"
        );
        let paging = peer.clone().create_paging_queue(0, 0).unwrap();
        let resident = backend
            .memory(MemoryCall {
                operation: Operation::MakeResident,
                device: None,
                queue: Some(paging.queue.clone()),
                resource: None,
                resources: Vec::new(),
                allocations: vec![opened.allocations[0].object.clone()],
                priorities: Vec::new(),
                flags: 0,
                priority: 0,
                offset: 0,
                length: 0,
                properties: None,
            })
            .unwrap();
        wait(
            &*backend,
            peer.clone(),
            paging.fence.clone(),
            resident.fence,
        );
        let mapped = backend
            .gpu(GpuCall::Map(GpuMap {
                queue: paging.queue.clone(),
                allocation: Some(opened.allocations[0].object.clone()),
                ranges: Vec::new(),
                base: 0,
                minimum: 0,
                maximum: 0,
                offset_pages: 0,
                size_pages: 16,
                protection: 1,
                driver_protection: 0,
            }))
            .unwrap();
        wait(&*backend, peer, paging.fence.clone(), mapped.fence);
        let base = mapped.address;
        let range = mapped.range.unwrap();
        drop(opened);
        assert!(
            weak.upgrade().is_some(),
            "GPU VA lease retains imported allocation and its origin"
        );
        backend
            .gpu(GpuCall::Free {
                ranges: vec![range.clone()],
                adapter: adapter.adapter,
                base,
                size: 65536,
            })
            .unwrap();
        drop(range);
        assert!(
            weak.upgrade().is_none(),
            "actual native retirement releases the final original pin"
        );
    }
}
