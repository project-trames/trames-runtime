// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use trames_memory::{Memory, Permissions, PAGE_SIZE};
#[path = "dxg_sync_file_tests.rs"]
mod sync_interop;
#[test]
fn asynchronous_native_completions_count_once_and_keep_the_original_eventfd_after_reuse() {
    use core::sync::atomic::AtomicBool;
    struct Done(AtomicBool);
    impl Completion for Done {
        fn ready(&self) -> trames_platform::dxg::Result<bool> {
            Ok(self.0.load(Relaxed))
        }
        fn descriptor(&self) -> trames_shared::io::Result<trames_platform::fd::OwnedFd> {
            Err(trames_shared::io::ErrorKind::Unsupported.into())
        }
    }
    let (mut vfs, dxg, _, _) = setup();
    let file = file(&vfs, dxg);
    let fd = vfs.eventfd(0, O_NONBLOCK).unwrap();
    let original = vfs.dup(fd, 0, false).unwrap();
    let event = vfs.native_event(fd).unwrap();
    let first = Arc::new(Done(AtomicBool::new(false)));
    let second = Arc::new(Done(AtomicBool::new(false)));
    notifications::attach(&file, first.clone(), event.clone()).unwrap();
    notifications::attach(&file, second.clone(), event).unwrap();
    assert_eq!(vfs.read(original, 8), Err(Errno(11)));
    vfs.close(fd).unwrap();
    assert_eq!(vfs.eventfd(0, O_NONBLOCK).unwrap(), fd);
    first.0.store(true, Relaxed);
    second.0.store(true, Relaxed);
    assert_eq!(vfs.read(original, 8).unwrap(), 2u64.to_le_bytes());
    assert_eq!(vfs.read(original, 8), Err(Errno(11)));
    assert_eq!(vfs.read(fd, 8), Err(Errno(11)));
    assert!(file.notifications.inspect(|entries| entries.is_empty()));
}

#[test]
fn failed_notification_registration_releases_the_event_and_its_original_source() {
    struct Failed;
    impl Completion for Failed {
        fn ready(&self) -> trames_platform::dxg::Result<bool> {
            Err(5)
        }
        fn descriptor(&self) -> trames_shared::io::Result<trames_platform::fd::OwnedFd> {
            unreachable!("failed completion cannot be armed")
        }
    }
    let (mut vfs, dxg, _, _) = setup();
    let file = file(&vfs, dxg);
    let fd = vfs.eventfd(0, O_NONBLOCK).unwrap();
    let failed = Arc::new(Failed);
    assert_eq!(
        notifications::attach(&file, failed.clone(), vfs.native_event(fd).unwrap()),
        Err(Errno(5))
    );
    assert_eq!(Arc::strong_count(&failed), 1);
    assert!(file.notifications.inspect(|entries| entries.is_empty()));
    assert!(!vfs.has_native_event_sources());
    assert_eq!(vfs.read(fd, 8), Err(Errno(11)));
}

struct Mock(Arc<AtomicUsize>);
struct MockDevice {
    _adapter: Arc<Mock>,
    creates: Arc<AtomicUsize>,
}
struct MockResource {
    _device: Arc<MockDevice>,
    shared: bool,
    pin: Option<Arc<dyn trames_platform::dxg::Sysmem>>,
    _origin: Option<Arc<dyn trames_platform::dxg::SharedObject>>,
}
impl Resource for MockResource {
    fn allows_append(&self) -> bool {
        !self.shared
    }
}
struct MockAllocation {
    _resource: Arc<MockResource>,
    _pin: Arc<dyn trames_platform::dxg::Sysmem>,
}
impl Allocation for MockAllocation {
    fn individually_destroyable(&self) -> bool {
        !self._resource.shared
    }
}
struct MockContext {
    _device: Arc<MockDevice>,
}
struct MockHwQueue {
    _context: Arc<MockContext>,
}
impl trames_platform::dxg::HwQueue for MockHwQueue {}
struct MockHwFence {
    _queue: Arc<MockHwQueue>,
}
impl Synchronization for MockHwFence {}
struct MockQueue {
    _device: Arc<MockDevice>,
    page: Arc<FencePage>,
}
impl PagingQueue for MockQueue {}
struct MockFence {
    _queue: Arc<MockQueue>,
}
impl Synchronization for MockFence {}
enum MockShared {
    Sync(Arc<dyn Synchronization>),
    Resource(Arc<dyn Resource>),
}
impl trames_platform::dxg::SharedObject for MockShared {
    fn kind(&self) -> trames_platform::dxg::SharedKind {
        match self {
            Self::Sync(_) => trames_platform::dxg::SharedKind::Synchronization,
            Self::Resource(_) => trames_platform::dxg::SharedKind::Resource,
        }
    }
}
struct MockOpenedFence {
    _device: Arc<MockDevice>,
    _origin: Arc<MockShared>,
}
impl Synchronization for MockOpenedFence {}
struct NtBackend {
    adapters: Arc<AtomicUsize>,
    shares: Arc<AtomicUsize>,
}
impl Backend for NtBackend {
    fn open(&self, luid: u64) -> trames_platform::dxg::Result<AdapterInfo> {
        MockBackend(self.adapters.clone()).open(luid)
    }
    fn enumerate(&self, filter: u64) -> trames_platform::dxg::Result<Vec<AdapterInfo>> {
        MockBackend(self.adapters.clone()).enumerate(filter)
    }
    fn share(
        &self,
        source: trames_platform::dxg::ShareSource,
    ) -> trames_platform::dxg::Result<(u32, Arc<dyn trames_platform::dxg::SharedObject>)> {
        self.shares.fetch_add(1, Relaxed);
        let source = match source {
            trames_platform::dxg::ShareSource::Synchronization(source) => MockShared::Sync(source),
            trames_platform::dxg::ShareSource::Resource(source) => MockShared::Resource(source),
        };
        Ok((0x103, Arc::new(source)))
    }
}
#[repr(align(4096))]
struct FencePage([u64; 512]);
struct MockMapping {
    page: Arc<FencePage>,
    _queue: Arc<dyn Send + Sync>,
}
// SAFETY: this test provider owns one complete, stable initialized page until
// every imported alias is retired. It performs no foreign writes.
unsafe impl MappedMemory for MockMapping {
    fn storage_key(&self) -> usize {
        self.page.0.as_ptr() as usize
    }
    fn base(&self) -> *mut u8 {
        self.page.0.as_ptr().cast_mut().cast()
    }
    fn length(&self) -> usize {
        4096
    }
    fn offset(&self) -> usize {
        8
    }
    fn writable(&self) -> bool {
        false
    }
}
impl Context for MockContext {
    fn create_hw_queue(
        self: Arc<Self>,
        flags: u32,
        data: &mut [u8],
    ) -> trames_platform::dxg::Result<trames_platform::dxg::HwQueueInfo> {
        assert_eq!(flags, 1);
        assert_eq!(data, b"original");
        self._device.creates.fetch_add(1, Relaxed);
        data.copy_from_slice(b"returned");
        let queue = Arc::new(MockHwQueue { _context: self });
        let mut page = Box::new(FencePage([0; 512]));
        page.0[1] = 0x77;
        Ok(trames_platform::dxg::HwQueueInfo {
            status: 0x103,
            queue: queue.clone(),
            fence: Arc::new(MockHwFence {
                _queue: queue.clone(),
            }),
            memory: Arc::new(MockMapping {
                page: Arc::from(page),
                _queue: queue,
            }),
            gpu_address: 0x88776655,
        })
    }
}
impl Device for MockDevice {
    fn create_synchronization(
        self: Arc<Self>,
        args: SyncArgs,
    ) -> trames_platform::dxg::Result<SyncInfo> {
        struct TestFence;
        impl Synchronization for TestFence {}
        assert_eq!(args.kind, 5);
        Ok(SyncInfo {
            status: 0,
            object: Arc::new(TestFence),
            memory: None,
            gpu_address: 0,
            shared: false,
        })
    }
    fn open_shared_sync(
        self: Arc<Self>,
        object: Arc<dyn trames_platform::dxg::SharedObject>,
        flags: u32,
        affinity: u32,
    ) -> trames_platform::dxg::Result<trames_platform::dxg::SyncInfo> {
        assert!(matches!((flags, affinity), (0, 1) | (0x13, 0)));
        let object = (object as Arc<dyn core::any::Any + Send + Sync>)
            .downcast::<MockShared>()
            .map_err(|_| 22u32)?;
        let MockShared::Sync(source) = &*object else {
            return Err(22);
        };
        let source = (&**source as &dyn core::any::Any)
            .downcast_ref::<MockFence>()
            .ok_or(22u32)?;
        let page = source._queue.page.clone();
        let fence = Arc::new(MockOpenedFence {
            _device: self,
            _origin: object,
        });
        Ok(trames_platform::dxg::SyncInfo {
            status: 0x103,
            object: fence.clone(),
            memory: Some(Arc::new(MockMapping {
                page,
                _queue: fence,
            })),
            gpu_address: 0x12345678,
            shared: false,
        })
    }
    fn shared_resource_info(
        &self,
        object: Arc<dyn trames_platform::dxg::SharedObject>,
    ) -> trames_platform::dxg::Result<trames_platform::dxg::ResourceInfo> {
        assert_eq!(object.kind(), trames_platform::dxg::SharedKind::Resource);
        Ok(trames_platform::dxg::ResourceInfo {
            status: 0x103,
            runtime_size: 0,
            resource_size: 0,
            allocation_size: 8,
            count: 1,
        })
    }
    fn open_shared_resource(
        self: Arc<Self>,
        object: Arc<dyn trames_platform::dxg::SharedObject>,
        count: u32,
    ) -> trames_platform::dxg::Result<trames_platform::dxg::OpenedResource> {
        assert_eq!(count, 1);
        let object = (object as Arc<dyn core::any::Any + Send + Sync>)
            .downcast::<MockShared>()
            .map_err(|_| 22u32)?;
        let MockShared::Resource(source) = &*object else {
            return Err(22);
        };
        let source = (&**source as &dyn core::any::Any)
            .downcast_ref::<MockResource>()
            .ok_or(22u32)?;
        let pin = source.pin.as_ref().unwrap().clone();
        let resource = Arc::new(MockResource {
            _device: self,
            shared: true,
            pin: None,
            _origin: Some(object),
        });
        Ok(trames_platform::dxg::OpenedResource {
            status: 0x103,
            resource: resource.clone(),
            allocations: vec![trames_platform::dxg::OpenedAllocation {
                object: Arc::new(MockAllocation {
                    _resource: resource,
                    _pin: pin,
                }),
                private_offset: 0,
                private_size: 8,
            }],
            runtime: Vec::new(),
            private: Vec::new(),
            allocation_private: b"metadata".to_vec(),
        })
    }
    fn create_allocation(
        self: Arc<Self>,
        mut args: trames_platform::dxg::AllocationCreate,
    ) -> trames_platform::dxg::Result<trames_platform::dxg::AllocationCreated> {
        assert_eq!(args.standard.as_ref().unwrap().size, 4096);
        assert!(matches!(args.flags, 0x10021 | 0x10063));
        assert_eq!(args.inputs.len(), 1);
        let pin = args.inputs.pop().unwrap().sysmem.unwrap();
        assert_eq!(pin.length(), 4096);
        assert_eq!(unsafe { pin.pointer().cast::<u64>().read_volatile() }, 7);
        self.creates.fetch_add(1, Relaxed);
        let shared = args.flags & 2 != 0;
        let resource = Arc::new(MockResource {
            _device: self,
            shared,
            pin: shared.then(|| pin.clone()),
            _origin: None,
        });
        Ok(trames_platform::dxg::AllocationCreated {
            status: 0x103,
            resource: Some(resource.clone()),
            allocations: vec![trames_platform::dxg::AllocationOutput {
                object: Arc::new(MockAllocation {
                    _resource: resource,
                    _pin: pin,
                }),
                private: Vec::new(),
            }],
            private: Vec::new(),
        })
    }
    fn create_paging_queue(
        self: Arc<Self>,
        priority: i32,
        physical: u32,
    ) -> trames_platform::dxg::Result<PagingQueueInfo> {
        assert_eq!((priority, physical), (0, 0));
        let mut page = Box::new(FencePage([0; 512]));
        page.0[1] = 0x1234;
        let page: Arc<FencePage> = Arc::from(page);
        let queue = Arc::new(MockQueue {
            _device: self,
            page: page.clone(),
        });
        Ok(PagingQueueInfo {
            status: 0x103,
            queue: queue.clone(),
            fence: Arc::new(MockFence {
                _queue: queue.clone(),
            }),
            memory: Arc::new(MockMapping {
                page,
                _queue: queue,
            }),
        })
    }
    fn create_context(
        self: Arc<Self>,
        args: ContextArgs,
        data: &mut [u8],
    ) -> trames_platform::dxg::Result<(u32, Arc<dyn Context>)> {
        assert_eq!(args.node, 0);
        assert_eq!(args.affinity, 1);
        assert_eq!(args.flags, 0x14);
        assert_eq!(args.hint, 5);
        data.fill(0xa7);
        Ok((0x103, Arc::new(MockContext { _device: self })))
    }
}
#[test]
fn paging_fence_mapping_uses_guest_va_and_keeps_bytes_until_original_mm_cleanup() {
    for publish in [false, true] {
        let (vfs, fd, count, mut memory) = setup();
        let file = file(&vfs, fd);
        memory.write(0x1000, &96816u64.to_le_bytes()).unwrap();
        file.ioctl(1, OPEN, 0x1000, &mut memory).unwrap();
        let mut args = [0; 64];
        args[..4].copy_from_slice(&memory.read_array::<4>(0x1008).unwrap());
        memory.write(0x1100, &args).unwrap();
        file.ioctl(1, CREATE_DEVICE, 0x1100, &mut memory).unwrap();
        let mut args = [0; 32];
        args[..4].copy_from_slice(&memory.read_array::<4>(0x110c).unwrap());
        memory.write(0x1200, &args).unwrap();
        let mut control = Control::new(file.clone());
        let mut output = CopiedOutput::default();
        assert_eq!(
            file.prepare_ioctl(
                &mut control,
                1,
                Operation::CreatePagingQueue as u32,
                0x1200,
                &memory,
                &mut output
            ),
            Ok(0x103)
        );
        assert!(control.apply_mappings(&mut memory, &mut output).unwrap());
        // Resuming the mapping phase must neither allocate another range nor
        // repeat the native creation or its already-planned output.
        assert!(control.apply_mappings(&mut memory, &mut output).unwrap());
        output.progress(&mut memory).unwrap();
        let cpu = u64::from_le_bytes(memory.read_array::<8>(0x1210).unwrap());
        assert_eq!(cpu & 4095, 8);
        assert_eq!(
            memory.read_array::<8>(cpu).unwrap(),
            0x1234u64.to_le_bytes()
        );
        assert!(memory.write(cpu, &[1]).is_err());
        file.ioctl(1, CLOSE, 0x1008, &mut memory).unwrap();
        if publish {
            control.finish().unwrap();
        } else {
            drop(control);
        }
        // Prepare destruction without consuming its original-mm cleanup phase.
        // The real native owner must survive until those mapped bytes retire.
        let mut destroy = Control::new(file.clone());
        file.prepare_ioctl(
            &mut destroy,
            1,
            DESTROY_DEVICE,
            0x110c,
            &memory,
            &mut CopiedOutput::default(),
        )
        .unwrap();
        assert_eq!(count.load(Relaxed), 1);
        assert_eq!(
            memory.read_array::<8>(cpu).unwrap(),
            0x1234u64.to_le_bytes()
        );
        assert!(memory.reap_mapping_cleanup().unwrap());
        assert!(memory.read_array::<8>(cpu).is_err());
        assert_eq!(count.load(Relaxed), 0);
    }
}
impl trames_platform::dxg::Adapter for Mock {
    fn adapter_escape(&self, bytes: &mut [u8]) -> trames_platform::dxg::Result<u32> {
        if bytes.len() != 68 + 96_024 {
            return Err(1);
        }
        assert_eq!(&bytes[56..60], &0x2080a637u32.to_le_bytes());
        for (i, value) in bytes[68..].iter_mut().enumerate() {
            *value = (i ^ (i >> 8)) as u8;
        }
        Ok(0x103)
    }
    fn create_device(
        self: Arc<Self>,
        flags: u32,
    ) -> trames_platform::dxg::Result<(u32, Arc<dyn Device>)> {
        assert_eq!(flags, 0);
        Ok((
            0x103,
            Arc::new(MockDevice {
                _adapter: self,
                creates: Arc::new(AtomicUsize::new(0)),
            }),
        ))
    }
    fn query(&self, _: u32, bytes: &mut [u8]) -> trames_platform::dxg::Result<u32> {
        bytes.copy_from_slice(&795u32.to_le_bytes());
        Ok(0)
    }
    fn feature_enabled(&self, feature: u32) -> trames_platform::dxg::Result<(u32, u32)> {
        assert_eq!(feature, 36);
        Ok((0x103, 0x000f0001))
    }
}
#[test]
fn context_copyout_rollback_and_parent_destruction_release_native_objects() {
    for publish in [false, true] {
        let (vfs, fd, count, mut memory) = setup();
        let file = file(&vfs, fd);
        memory.write(0x1000, &96816u64.to_le_bytes()).unwrap();
        file.ioctl(1, OPEN, 0x1000, &mut memory).unwrap();
        let mut device_args = [0; 64];
        device_args[..4].copy_from_slice(&memory.read_array::<4>(0x1008).unwrap());
        memory.write(0x1100, &device_args).unwrap();
        assert_eq!(file.ioctl(1, CREATE_DEVICE, 0x1100, &mut memory), Ok(0x103));
        file.ioctl(1, CLOSE, 0x1008, &mut memory).unwrap();
        let mut context_args = [0; 40];
        context_args[..4].copy_from_slice(&memory.read_array::<4>(0x110c).unwrap());
        context_args[8..12].copy_from_slice(&1u32.to_le_bytes());
        context_args[12..16].copy_from_slice(&0x14u32.to_le_bytes());
        context_args[16..24].copy_from_slice(&0x1400u64.to_le_bytes());
        context_args[24..28].copy_from_slice(&16u32.to_le_bytes());
        context_args[28..32].copy_from_slice(&5u32.to_le_bytes());
        memory.write(0x1200, &context_args).unwrap();
        let mut output = CopiedOutput::default();
        let mut control = Control::new(file.clone());
        assert_eq!(
            file.prepare_ioctl(
                &mut control,
                1,
                CREATE_CONTEXT,
                0x1200,
                &memory,
                &mut output
            ),
            Ok(0x103)
        );
        assert_eq!(memory.read_array::<16>(0x1400).unwrap(), [0; 16]);
        if publish {
            output.progress(&mut memory).unwrap();
            control.finish().unwrap();
            assert_eq!(memory.read_array::<16>(0x1400).unwrap(), [0xa7; 16]);
            assert_eq!(
                file.ioctl(1, DESTROY_DEVICE, 0x1220, &mut memory),
                Err(Errno(22))
            );
            file.ioctl(1, DESTROY_DEVICE, 0x110c, &mut memory).unwrap();
            assert_eq!(
                file.ioctl(1, DESTROY_CONTEXT, 0x1220, &mut memory),
                Err(Errno(22))
            );
        } else {
            drop(control);
            file.ioctl(1, DESTROY_DEVICE, 0x110c, &mut memory).unwrap();
        }
        assert_eq!(count.load(Relaxed), 0);
    }
}
#[test]
fn native_device_retains_adapter_and_cancelled_creation_releases_both() {
    for publish in [false, true] {
        let (vfs, fd, count, mut memory) = setup();
        let file = file(&vfs, fd);
        memory.write(0x1000, &96816u64.to_le_bytes()).unwrap();
        file.ioctl(1, OPEN, 0x1000, &mut memory).unwrap();
        let adapter = memory.read_array::<4>(0x1008).unwrap();
        let mut args = [0; 64];
        args[..4].copy_from_slice(&adapter);
        // These Linux fields are reserved/output, never native input pointers.
        args[4..8].fill(0xcc);
        args[12..].fill(0xcc);
        memory.write(0x1100, &args).unwrap();
        let mut output = CopiedOutput::default();
        let mut control = Control::new(file.clone());
        assert_eq!(
            file.prepare_ioctl(&mut control, 1, CREATE_DEVICE, 0x1100, &memory, &mut output),
            Ok(0x103)
        );
        // Device and adapter handle types are not interchangeable.
        assert_eq!(
            file.ioctl(1, DESTROY_DEVICE, 0x1008, &mut memory),
            Err(Errno(22))
        );
        file.ioctl(1, CLOSE, 0x1008, &mut memory).unwrap();
        assert_eq!(count.load(Relaxed), 1);
        if publish {
            output.progress(&mut memory).unwrap();
            control.finish().unwrap();
            assert_eq!(memory.read_array::<8>(0x1110).unwrap(), [0xcc; 8]);
            assert_eq!(file.ioctl(1, CLOSE, 0x110c, &mut memory), Err(Errno(22)));
            file.ioctl(1, DESTROY_DEVICE, 0x110c, &mut memory).unwrap();
            assert_eq!(
                file.ioctl(1, DESTROY_DEVICE, 0x110c, &mut memory),
                Err(Errno(22))
            );
        } else {
            drop(control);
        }
        assert_eq!(count.load(Relaxed), 0);
    }
}
#[test]
fn feature_query_uses_original_adapter_and_only_copies_native_result() {
    let (vfs, fd, count, mut memory) = setup();
    let file = file(&vfs, fd);
    let mut args = [0; 12];
    args[..8].copy_from_slice(&96816u64.to_le_bytes());
    memory.write(0x1000, &args).unwrap();
    file.ioctl(1, OPEN, 0x1000, &mut memory).unwrap();
    args[..4].copy_from_slice(&memory.read_array::<4>(0x1008).unwrap());
    args[4..8].copy_from_slice(&36u32.to_le_bytes());
    args[8..].fill(0xcc);
    memory.write(0x1100, &args).unwrap();
    let mut output = CopiedOutput::default();
    let mut control = Control::new(file.clone());
    assert_eq!(
        file.prepare_ioctl(&mut control, 1, FEATURE, 0x1100, &memory, &mut output),
        Ok(0x103)
    );
    // Closing the guest handle after acceptance cannot redirect the result.
    file.ioctl(1, CLOSE, 0x1100, &mut memory).unwrap();
    assert_eq!(count.load(Relaxed), 0);
    memory.write(0x1100, &[0xa5; 8]).unwrap();
    output.progress(&mut memory).unwrap();
    assert_eq!(memory.read_array::<8>(0x1100).unwrap(), [0xa5; 8]);
    assert_eq!(
        memory.read_array::<4>(0x1108).unwrap(),
        0x000f0001u32.to_le_bytes()
    );
    assert_eq!(file.ioctl(1, FEATURE, 0x1100, &mut memory), Err(Errno(22)));
    assert_eq!(
        file.ioctl(1, FEATURE ^ (1 << 16), 0x1100, &mut memory),
        Err(Errno(25))
    );
}
impl Drop for Mock {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}
struct MockBackend(Arc<AtomicUsize>);
impl Backend for MockBackend {
    fn synchronize(
        &self,
        call: SyncCall,
    ) -> trames_platform::dxg::Result<trames_platform::dxg::SyncResult> {
        struct Ready;
        impl Completion for Ready {
            fn ready(&self) -> trames_platform::dxg::Result<bool> {
                Ok(true)
            }
            fn descriptor(&self) -> trames_shared::io::Result<trames_platform::fd::OwnedFd> {
                Err(trames_shared::io::ErrorKind::Unsupported.into())
            }
        }
        if call.operation == Operation::SignalSynchronizationObject2 {
            assert_eq!(call.flags, 2);
            assert!(call.context.is_some());
        } else {
            use Operation::*;
            assert_eq!(call.objects.len(), 2);
            assert_eq!(call.values, [u64::MAX, 0x1_0000_0001]);
            let cpu = matches!(
                call.operation,
                WaitForSynchronizationObjectFromCpu | SignalSynchronizationObjectFromCpu
            );
            assert_eq!(call.device.is_some(), cpu);
            assert_eq!(call.context.is_some(), !cpu);
            if call.operation != WaitForSynchronizationObjectFromCpu {
                assert!(matches!(
                    call.operation,
                    SignalSynchronizationObjectFromCpu
                        | WaitForSynchronizationObjectFromGpu
                        | SignalSynchronizationObjectFromGpu
                ));
                return Ok(trames_platform::dxg::SyncResult {
                    status: 0x103,
                    completion: None,
                    notifications: Vec::new(),
                });
            }
        }
        Ok(trames_platform::dxg::SyncResult {
            status: 0,
            completion: Some(Arc::new(Ready)),
            notifications: Vec::new(),
        })
    }
    fn enumerate(&self, _: u64) -> trames_platform::dxg::Result<Vec<AdapterInfo>> {
        Ok(vec![self.open(96816)?])
    }
    fn open(&self, luid: u64) -> trames_platform::dxg::Result<AdapterInfo> {
        self.0.fetch_add(1, Relaxed);
        Ok(AdapterInfo {
            adapter: Arc::new(Mock(self.0.clone())),
            luid,
            sources: 1,
            present_move_regions: false,
        })
    }
}
#[test]
fn legacy_cpu_event_signal_accepts_eventfd_zero_as_the_pinned_kernel_does() {
    let (mut vfs, fd, _, mut memory) = setup();
    let file = file(&vfs, fd);
    memory.write(0x1000, &96816u64.to_le_bytes()).unwrap();
    file.ioctl(1, OPEN, 0x1000, &mut memory).unwrap();
    let mut device = [0; 64];
    device[..4].copy_from_slice(&memory.read_array::<4>(0x1008).unwrap());
    memory.write(0x1100, &device).unwrap();
    file.ioctl(1, CREATE_DEVICE, 0x1100, &mut memory).unwrap();
    let mut context = [0; 40];
    context[..4].copy_from_slice(&memory.read_array::<4>(0x110c).unwrap());
    context[8..12].copy_from_slice(&1u32.to_le_bytes());
    context[12..16].copy_from_slice(&0x14u32.to_le_bytes());
    context[16..24].copy_from_slice(&0x1400u64.to_le_bytes());
    context[24..28].copy_from_slice(&16u32.to_le_bytes());
    context[28..32].copy_from_slice(&5u32.to_le_bytes());
    memory.write(0x1200, &context).unwrap();
    file.ioctl(1, CREATE_CONTEXT, 0x1200, &mut memory).unwrap();
    vfs.close(fd).unwrap();
    let event = vfs.eventfd(0, O_NONBLOCK).unwrap();
    vfs.dup3(event, 0, 0).unwrap();
    vfs.close(event).unwrap();
    let event = 0;
    let mut signal = [0; 464];
    signal[..4].copy_from_slice(&memory.read_array::<4>(0x1220).unwrap());
    signal[136..140].copy_from_slice(&2u32.to_le_bytes());
    memory.write(0x1500, &signal).unwrap();
    let mut control = Control::with_factory(file.clone(), vfs.descriptor_factory());
    assert_eq!(
        file.prepare_ioctl(
            &mut control,
            1,
            Operation::SignalSynchronizationObject2 as u32,
            0x1500,
            &memory,
            &mut CopiedOutput::default()
        ),
        Ok(0)
    );
    assert!(control.completion().is_none());
    assert_eq!(vfs.read(event, 8).unwrap(), 1u64.to_le_bytes());
    assert_eq!(vfs.read(event, 8), Err(Errno(11)));
}
fn setup() -> (Vfs, u32, Arc<AtomicUsize>, Memory) {
    let mut vfs = Vfs::default();
    vfs.set_runtime_info(1, RuntimeInfo::default());
    assert!(matches!(
        vfs.open_at(-100, b"/dev/dxg", 0, 0),
        Err(Errno(2))
    ));
    let count = Arc::new(AtomicUsize::new(0));
    vfs.enable_dxg(Arc::new(MockBackend(count.clone())))
        .unwrap();
    // The real worker path uses a private query view, before any joined open.
    vfs.path_queries()
        .stat_at_with_mount(-100, b"/dev/dxg", false)
        .unwrap()
        .unwrap();
    let fd = vfs.open_at(-100, b"/dev/dxg", 0, 0).unwrap();
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    (vfs, fd, count, memory)
}
fn file(vfs: &Vfs, fd: u32) -> Arc<File> {
    vfs.fd_flags_snapshot()
        .descriptor_control(fd)
        .unwrap()
        .shared_file()
        .dxg_file()
        .unwrap()
}
#[test]
fn device_handles_are_process_scoped_shared_on_reopen_and_released_on_last_close() {
    let (mut vfs, fd, count, mut memory) = setup();
    let mut open = [0; 12];
    open[..8].copy_from_slice(&96816u64.to_le_bytes());
    memory.write(0x1000, &open).unwrap();
    let first = file(&vfs, fd);
    first.ioctl(1, OPEN, 0x1000, &mut memory).unwrap();
    assert_eq!(count.load(Relaxed), 1);
    assert_eq!(memory.read_array::<4>(0x1008).unwrap(), 1u32.to_le_bytes());
    let fd2 = vfs.open_at(-100, b"/dev/dxg", 0, 0).unwrap();
    let second = file(&vfs, fd2);
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(second.ioctl(2, CLOSE, 0x1008, &mut memory), Err(Errno(25)));
    assert_eq!(count.load(Relaxed), 1);
    vfs.close(fd).unwrap();
    vfs.close(fd2).unwrap();
    drop(first);
    assert_eq!(count.load(Relaxed), 1);
    drop(second);
    assert_eq!(count.load(Relaxed), 0);
}
#[test]
fn cancelled_or_faulting_copyout_releases_unpublished_native_adapters() {
    let (vfs, fd, count, mut memory) = setup();
    let file = file(&vfs, fd);
    for fault in [false, true] {
        let mut args = [0; 24];
        args[8..12].copy_from_slice(&1u32.to_le_bytes());
        args[16..24].copy_from_slice(&(if fault { 0x3000u64 } else { 0x1100 }).to_le_bytes());
        memory.write(0x1000, &args).unwrap();
        let mut control = Control::new(file.clone());
        let mut output = CopiedOutput::default();
        file.prepare_ioctl(&mut control, 1, ENUM3, 0x1000, &memory, &mut output)
            .unwrap();
        assert_eq!(count.load(Relaxed), 1);
        if fault {
            assert!(output.progress(&mut memory).is_err());
        }
        drop(control);
        assert_eq!(count.load(Relaxed), 0);
    }
    assert_eq!(
        file.ioctl(1, ENUM3 ^ (1 << 16), 0x1000, &mut memory),
        Err(Errno(25))
    );
    assert_eq!(count.load(Relaxed), 0);
}

#[test]
fn allocation_pins_original_input_once_and_cancels_unpublished_resource_graph() {
    for publish in [false, true] {
        let (vfs, fd, count, mut memory) = setup();
        let file = file(&vfs, fd);
        memory.map(0x2000, PAGE_SIZE * 2, Permissions::RW).unwrap();
        memory.write(0x2000, &7u64.to_le_bytes()).unwrap();
        let original = memory.pin_rw(0x2000, 8).unwrap();
        memory.write(0x1000, &96816u64.to_le_bytes()).unwrap();
        file.ioctl(1, OPEN, 0x1000, &mut memory).unwrap();
        let mut args = [0; 64];
        args[..4].copy_from_slice(&memory.read_array::<4>(0x1008).unwrap());
        memory.write(0x1100, &args).unwrap();
        file.ioctl(1, CREATE_DEVICE, 0x1100, &mut memory).unwrap();
        let device = memory.read_array::<4>(0x110c).unwrap();
        let device_id = u32::from_le_bytes(device);
        let creates = match file.lookup(device_id).as_ref().unwrap() {
            Object::Device(native) => (&**native as &dyn core::any::Any)
                .downcast_ref::<MockDevice>()
                .unwrap()
                .creates
                .clone(),
            _ => unreachable!(),
        };
        let mut standard = [0; 24];
        standard[..4].copy_from_slice(&1u32.to_le_bytes());
        standard[8..16].copy_from_slice(&4096u64.to_le_bytes());
        memory.write(0x1300, &standard).unwrap();
        let mut info = [0; 96];
        info[8..16].copy_from_slice(&0x2000u64.to_le_bytes());
        info[40..48].copy_from_slice(&0x1122334455667788u64.to_le_bytes());
        memory.write(0x1400, &info).unwrap();
        let mut create = [0; 72];
        create[..4].copy_from_slice(&device);
        create[8..12].copy_from_slice(&0xaabbccddu32.to_le_bytes());
        create[32..40].copy_from_slice(&0x1300u64.to_le_bytes());
        create[44..48].copy_from_slice(&1u32.to_le_bytes());
        create[48..56].copy_from_slice(&0x1400u64.to_le_bytes());
        create[56..60].copy_from_slice(&0x10021u32.to_le_bytes());
        memory.write(0x1500, &create).unwrap();
        let mut output = CopiedOutput::default();
        let mut control = Control::new(file.clone());
        file.prepare_ioctl(
            &mut control,
            1,
            Operation::CreateAllocation2 as u32,
            0x1500,
            &memory,
            &mut output,
        )
        .unwrap();
        assert_eq!(creates.load(Relaxed), 0);
        memory.write(0x1408, &0x3000u64.to_le_bytes()).unwrap();
        memory.write(0x1500, &[0xff; 4]).unwrap();
        memory.write(0x1508, &0xfeedfaceu32.to_le_bytes()).unwrap();
        assert!(matches!(
            control.progress_native(&mut memory, &mut output).unwrap(),
            NativeProgress::Complete(0x103)
        ));
        assert!(!control.has_native_work());
        assert_eq!(creates.load(Relaxed), 1);
        assert_eq!(original.read_array::<8>(0).unwrap(), 7u64.to_le_bytes());
        if publish {
            output.progress(&mut memory).unwrap();
            control.finish().unwrap();
            assert_eq!(memory.read_array::<4>(0x1500).unwrap(), [0xff; 4]);
            assert_eq!(
                memory.read_array::<4>(0x1508).unwrap(),
                0xaabbccddu32.to_le_bytes()
            );
            assert_eq!(
                memory.read_array::<8>(0x1428).unwrap(),
                0x1122334455667788u64.to_le_bytes()
            );
            assert_eq!(
                memory.read_array::<8>(0x1408).unwrap(),
                0x3000u64.to_le_bytes()
            );
            let allocation = memory.read_array::<4>(0x1400).unwrap();
            let mut lock = [0; 24];
            lock[..4].copy_from_slice(&device);
            lock[4..8].copy_from_slice(&allocation);
            memory.write(0x1600, &lock).unwrap();
            assert_eq!(
                file.ioctl(1, Operation::Lock2 as u32, 0x1600, &mut memory),
                Ok(0)
            );
            assert_eq!(
                memory.read_array::<8>(0x1610).unwrap(),
                0x2000u64.to_le_bytes()
            );
        } else {
            drop(control);
        }
        assert_eq!(creates.load(Relaxed), 1);
        file.ioctl(1, CLOSE, 0x1008, &mut memory).unwrap();
        file.ioctl(1, DESTROY_DEVICE, 0x110c, &mut memory).unwrap();
        assert_eq!(count.load(Relaxed), 0);
        assert!(!file.objects.inspect(|objects| objects
            .values()
            .any(|o| matches!(o, Object::Allocation { .. } | Object::Resource { .. }))));
    }
}

fn prepare_test_context(file: &Arc<File>, memory: &mut Memory) -> (u32, u32) {
    memory.write(0x1000, &96816u64.to_le_bytes()).unwrap();
    file.ioctl(1, OPEN, 0x1000, memory).unwrap();
    let mut device = [0; 64];
    device[..4].copy_from_slice(&memory.read_array::<4>(0x1008).unwrap());
    memory.write(0x1100, &device).unwrap();
    file.ioctl(1, CREATE_DEVICE, 0x1100, memory).unwrap();
    let device = memory.read_array::<4>(0x110c).unwrap();
    let mut context = [0; 40];
    context[..4].copy_from_slice(&device);
    context[8..12].copy_from_slice(&1u32.to_le_bytes());
    context[12..16].copy_from_slice(&0x14u32.to_le_bytes());
    context[16..24].copy_from_slice(&0x1300u64.to_le_bytes());
    context[24..28].copy_from_slice(&4u32.to_le_bytes());
    context[28..32].copy_from_slice(&5u32.to_le_bytes());
    memory.write(0x1200, &context).unwrap();
    file.ioctl(1, CREATE_CONTEXT, 0x1200, memory).unwrap();
    (
        u32::from_le_bytes(device),
        u32::from_le_bytes(memory.read_array::<4>(0x1220).unwrap()),
    )
}

fn nt_setup() -> (
    Vfs,
    Arc<File>,
    u32,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    Memory,
    u32,
) {
    let adapters = Arc::new(AtomicUsize::new(0));
    let shares = Arc::new(AtomicUsize::new(0));
    let mut vfs = Vfs::default();
    vfs.set_runtime_info(1, RuntimeInfo::default());
    vfs.enable_dxg(Arc::new(NtBackend {
        adapters: adapters.clone(),
        shares: shares.clone(),
    }))
    .unwrap();
    let fd = vfs.open_at(-100, b"/dev/dxg", 0, 0).unwrap();
    let file = file(&vfs, fd);
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    let (device, _) = prepare_test_context(&file, &mut memory);
    (vfs, file, fd, adapters, shares, memory, device)
}
fn nt_control(
    file: &Arc<File>,
    factory: &DescriptorFactory,
    operation: Operation,
    address: u64,
    memory: &mut Memory,
) -> Result<u64> {
    let mut control = Control::with_factory(file.clone(), factory.clone());
    let mut output = CopiedOutput::default();
    let status = file.prepare_ioctl(
        &mut control,
        1,
        operation as u32,
        address,
        memory,
        &mut output,
    )?;
    if control.has_mapping_work() {
        assert!(control.apply_mappings(memory, &mut output)?);
    }
    output.progress(memory).map_err(|_| Errno(14))?;
    control.finish()?;
    Ok(status)
}
fn nt_peer(file: &Arc<File>, memory: &mut Memory) -> u32 {
    let mut args = [0; 64];
    args[..4].copy_from_slice(&memory.read_array::<4>(0x1008).unwrap());
    memory.write(0x1800, &args).unwrap();
    file.ioctl(1, CREATE_DEVICE, 0x1800, memory).unwrap();
    u32::from_le_bytes(memory.read_array::<4>(0x180c).unwrap())
}
fn nt_share_args(memory: &mut Memory, handle: u32, output: u64) {
    memory.write(0x1680, &handle.to_le_bytes()).unwrap();
    let mut args = [0; 40];
    args[..4].copy_from_slice(&1u32.to_le_bytes());
    args[8..16].copy_from_slice(&0x1680u64.to_le_bytes());
    args[16..24].copy_from_slice(&0xfeedfaceu64.to_le_bytes()); // Linux ignores attributes.
    args[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
    args[32..40].copy_from_slice(&output.to_le_bytes());
    memory.write(0x1600, &args).unwrap();
}

#[test]
fn nt_share_reserves_before_effect_and_keeps_original_ofd_across_fault_cancel_dup_and_reuse() {
    for publish in [false, true] {
        let (mut vfs, file, fd, adapters, shares, mut memory, device) = nt_setup();
        let peer = nt_peer(&file, &mut memory);
        let mut paging = [0; 32];
        paging[..4].copy_from_slice(&device.to_le_bytes());
        memory.write(0x1400, &paging).unwrap();
        file.ioctl(1, Operation::CreatePagingQueue as u32, 0x1400, &mut memory)
            .unwrap();
        let fence = u32::from_le_bytes(memory.read_array::<4>(0x140c).unwrap());
        nt_share_args(&mut memory, fence, 0x3000);
        vfs.set_descriptor_limit(fd + 1);
        let mut denied = Control::with_factory(file.clone(), vfs.descriptor_factory());
        assert_eq!(
            file.prepare_ioctl(
                &mut denied,
                1,
                Operation::ShareObjectsInternal as u32,
                0x1600,
                &memory,
                &mut CopiedOutput::default()
            ),
            Err(Errno(24))
        );
        assert_eq!(shares.load(Relaxed), 0);
        drop(denied);
        vfs.set_descriptor_limit(4096);
        let mut control = Control::with_factory(file.clone(), vfs.descriptor_factory());
        let mut output = CopiedOutput::default();
        assert_eq!(
            file.prepare_ioctl(
                &mut control,
                1,
                Operation::ShareObjectsInternal as u32,
                0x1600,
                &memory,
                &mut output
            ),
            Ok(0x103)
        );
        let reserved = control.prepared_fd.as_ref().unwrap().reservation.number();
        assert!(vfs.descriptor_control(reserved).is_err());
        assert!(output.progress(&mut memory).is_err());
        let competing = vfs.eventfd(0, 0).unwrap();
        assert_ne!(competing, reserved);
        vfs.close(competing).unwrap();
        if publish {
            memory.write(0x1620, &0x3100u64.to_le_bytes()).unwrap();
            memory.map(0x3000, PAGE_SIZE, Permissions::RW).unwrap();
            output.progress(&mut memory).unwrap();
            assert_eq!(
                memory.read_array::<8>(0x3000).unwrap(),
                u64::from(reserved).to_le_bytes()
            );
            assert_eq!(memory.read_array::<8>(0x3100).unwrap(), [0; 8]);
            control.finish().unwrap();
            assert!(vfs.fd_flags_snapshot().get(reserved).unwrap() & O_CLOEXEC != 0);
            let duplicate = vfs.dup(reserved, 0, false).unwrap();
            let mut open = [0; 88];
            open[..8].copy_from_slice(&u64::from(duplicate).to_le_bytes());
            open[8..12].copy_from_slice(&peer.to_le_bytes());
            open[40..44].copy_from_slice(&1u32.to_le_bytes());
            open[80..88].copy_from_slice(&0x1122334455667788u64.to_le_bytes());
            memory.write(0x1500, &open).unwrap();
            let mut imported = Control::with_factory(file.clone(), vfs.descriptor_factory());
            let mut result = CopiedOutput::default();
            assert_eq!(
                file.prepare_ioctl(
                    &mut imported,
                    1,
                    Operation::OpenSyncObjectFromNtHandle2 as u32,
                    0x1500,
                    &memory,
                    &mut result
                ),
                Ok(0x103)
            );
            vfs.close(reserved).unwrap();
            vfs.close(duplicate).unwrap();
            assert_eq!(vfs.eventfd(99, 0).unwrap(), reserved);
            memory.write(0x1500, &[0xff; 88]).unwrap();
            assert!(imported.apply_mappings(&mut memory, &mut result).unwrap());
            result.progress(&mut memory).unwrap();
            imported.finish().unwrap();
            assert_eq!(
                memory.read_array::<8>(0x1500).unwrap(),
                u64::from(duplicate).to_le_bytes()
            );
            assert_eq!(
                memory.read_array::<8>(0x1550).unwrap(),
                0x1122334455667788u64.to_le_bytes()
            );
            let cpu = u64::from_le_bytes(memory.read_array::<8>(0x1518).unwrap());
            assert_eq!(
                memory.read_array::<8>(cpu).unwrap(),
                0x1234u64.to_le_bytes()
            );
            memory.write(0x1690, &device.to_le_bytes()).unwrap();
            file.ioctl(1, DESTROY_DEVICE, 0x1690, &mut memory).unwrap();
            assert_eq!(
                memory.read_array::<8>(cpu).unwrap(),
                0x1234u64.to_le_bytes()
            );
            assert_eq!(vfs.read(reserved, 8).unwrap(), 99u64.to_le_bytes());
        } else {
            drop(control);
            assert_eq!(vfs.eventfd(7, 0).unwrap(), reserved);
            memory.write(0x1690, &device.to_le_bytes()).unwrap();
            file.ioctl(1, DESTROY_DEVICE, 0x1690, &mut memory).unwrap();
        }
        assert_eq!(shares.load(Relaxed), 1);
        file.ioctl(1, DESTROY_DEVICE, 0x180c, &mut memory).unwrap();
        file.ioctl(1, CLOSE, 0x1008, &mut memory).unwrap();
        memory.reap_mapping_cleanup().unwrap();
        assert_eq!(adapters.load(Relaxed), 0);
    }
}

#[test]
fn nt_resource_import_preserves_original_pin_and_ordered_copyout_after_source_close_and_unmap() {
    for publish in [false, true] {
        let (mut vfs, file, _, adapters, shares, mut memory, device) = nt_setup();
        let peer = nt_peer(&file, &mut memory);
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x2000, &7u64.to_le_bytes()).unwrap();
        let mut standard = [0; 24];
        standard[..4].copy_from_slice(&1u32.to_le_bytes());
        standard[8..16].copy_from_slice(&4096u64.to_le_bytes());
        memory.write(0x1300, &standard).unwrap();
        let mut allocation = [0; 96];
        allocation[8..16].copy_from_slice(&0x2000u64.to_le_bytes());
        memory.write(0x1400, &allocation).unwrap();
        let mut create = [0; 72];
        create[..4].copy_from_slice(&device.to_le_bytes());
        create[32..40].copy_from_slice(&0x1300u64.to_le_bytes());
        create[44..48].copy_from_slice(&1u32.to_le_bytes());
        create[48..56].copy_from_slice(&0x1400u64.to_le_bytes());
        create[56..60].copy_from_slice(&0x10063u32.to_le_bytes());
        memory.write(0x1500, &create).unwrap();
        file.ioctl(1, Operation::CreateAllocation2 as u32, 0x1500, &mut memory)
            .unwrap();
        let resource = u32::from_le_bytes(memory.read_array::<4>(0x1504).unwrap());
        let weak = match file.lookup(resource).as_ref().unwrap() {
            Object::Resource { native, .. } => Arc::downgrade(
                (&**native as &dyn core::any::Any)
                    .downcast_ref::<MockResource>()
                    .unwrap()
                    .pin
                    .as_ref()
                    .unwrap(),
            ),
            _ => unreachable!(),
        };
        nt_share_args(&mut memory, resource, 0x1700);
        let factory = vfs.descriptor_factory();
        assert_eq!(
            nt_control(
                &file,
                &factory,
                Operation::ShareObjectsInternal,
                0x1600,
                &mut memory
            ),
            Ok(0x103)
        );
        let shared = u64::from_le_bytes(memory.read_array::<8>(0x1700).unwrap()) as u32;
        let mut query = [0; 40];
        query[..4].copy_from_slice(&peer.to_le_bytes());
        query[8..16].copy_from_slice(&u64::from(shared).to_le_bytes());
        query[16..24].copy_from_slice(&0xdead0000u64.to_le_bytes());
        memory.write(0x1900, &query).unwrap();
        assert_eq!(
            nt_control(
                &file,
                &factory,
                Operation::QueryResourceInfoFromNtHandle,
                0x1900,
                &mut memory
            ),
            Ok(0x103)
        );
        assert_eq!(
            memory.read_array::<8>(0x1910).unwrap(),
            0xdead0000u64.to_le_bytes()
        );
        assert_eq!(memory.read_array::<4>(0x191c).unwrap(), 8u32.to_le_bytes());
        let mut open = [0; 104];
        open[..4].copy_from_slice(&peer.to_le_bytes());
        open[8..16].copy_from_slice(&u64::from(shared).to_le_bytes());
        open[16..20].copy_from_slice(&1u32.to_le_bytes());
        open[24..32].copy_from_slice(&0x3000u64.to_le_bytes());
        open[64..68].copy_from_slice(&16u32.to_le_bytes());
        open[72..80].copy_from_slice(&0x4000u64.to_le_bytes());
        open[84..88].copy_from_slice(&0xaabbccddu32.to_le_bytes());
        memory.write(0x1a00, &open).unwrap();
        memory.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut control = Control::with_factory(file.clone(), factory);
        let mut output = CopiedOutput::default();
        assert_eq!(
            file.prepare_ioctl(
                &mut control,
                1,
                Operation::OpenResourceFromNtHandle as u32,
                0x1a00,
                &memory,
                &mut output
            ),
            Ok(0x103)
        );
        assert!(output.progress(&mut memory).is_err());
        assert_eq!(memory.read_array::<8>(0x4000).unwrap(), *b"metadata");
        memory.write(0x4000, b"changed!").unwrap();
        vfs.close(shared).unwrap();
        assert_eq!(vfs.eventfd(99, 0).unwrap(), shared);
        memory.write(0x1690, &device.to_le_bytes()).unwrap();
        file.ioctl(1, DESTROY_DEVICE, 0x1690, &mut memory).unwrap();
        memory.unmap(0x2000, PAGE_SIZE).unwrap();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x2000, &99u64.to_le_bytes()).unwrap();
        assert_eq!(
            unsafe {
                weak.upgrade()
                    .unwrap()
                    .pointer()
                    .cast::<u64>()
                    .read_volatile()
            },
            7
        );
        if publish {
            memory.map(0x3000, PAGE_SIZE, Permissions::RW).unwrap();
            output.progress(&mut memory).unwrap();
            control.finish().unwrap();
            assert_eq!(memory.read_array::<8>(0x4000).unwrap(), *b"changed!");
            assert_eq!(
                memory.read_array::<8>(0x3008).unwrap(),
                0x4000u64.to_le_bytes()
            );
            assert_eq!(memory.read_array::<4>(0x3010).unwrap(), 8u32.to_le_bytes());
            assert_eq!(memory.read_array::<8>(0x3018).unwrap(), [0; 8]);
            assert_eq!(memory.read_array::<4>(0x1a40).unwrap(), 8u32.to_le_bytes());
            assert_eq!(
                memory.read_array::<4>(0x1a54).unwrap(),
                0xaabbccddu32.to_le_bytes()
            );
            let mut destroy = [0; 24];
            destroy[..4].copy_from_slice(&peer.to_le_bytes());
            destroy[8..16].copy_from_slice(&0x3000u64.to_le_bytes());
            destroy[16..20].copy_from_slice(&1u32.to_le_bytes());
            memory.write(0x1b00, &destroy).unwrap();
            assert_eq!(
                file.ioctl(1, Operation::DestroyAllocation2 as u32, 0x1b00, &mut memory),
                Err(Errno(22))
            );
            destroy[4..8].copy_from_slice(&memory.read_array::<4>(0x1a50).unwrap());
            destroy[16..20].fill(0);
            memory.write(0x1b00, &destroy).unwrap();
            file.ioctl(1, Operation::DestroyAllocation2 as u32, 0x1b00, &mut memory)
                .unwrap();
        } else {
            drop(control);
        }
        assert!(weak.upgrade().is_none());
        assert_eq!(memory.read_array::<8>(0x2000).unwrap(), 99u64.to_le_bytes());
        assert_eq!(shares.load(Relaxed), 1);
        file.ioctl(1, DESTROY_DEVICE, 0x180c, &mut memory).unwrap();
        file.ioctl(1, CLOSE, 0x1008, &mut memory).unwrap();
        assert_eq!(adapters.load(Relaxed), 0);
    }
}

#[test]
fn hw_queue_copyout_fault_keeps_original_fence_and_retires_with_its_context() {
    for publish in [false, true] {
        let (vfs, fd, count, mut memory) = setup();
        let file = file(&vfs, fd);
        let (_, context) = prepare_test_context(&file, &mut memory);
        let creates = match file.lookup(context).as_ref().unwrap() {
            Object::Context { native, .. } => (&**native as &dyn core::any::Any)
                .downcast_ref::<MockContext>()
                .unwrap()
                ._device
                .creates
                .clone(),
            _ => unreachable!(),
        };
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x2000, b"original").unwrap();
        let mut input = [0; 48];
        input[..4].copy_from_slice(&context.to_le_bytes());
        input[4..8].copy_from_slice(&1u32.to_le_bytes());
        input[8..12].copy_from_slice(&8u32.to_le_bytes());
        input[16..24].copy_from_slice(&0x2000u64.to_le_bytes());
        memory.write(0x1400, &input).unwrap();
        let mut control = Control::new(file.clone());
        let mut output = CopiedOutput::default();
        assert_eq!(
            file.prepare_ioctl(
                &mut control,
                1,
                Operation::CreateHwQueue as u32,
                0x1400,
                &memory,
                &mut output
            ),
            Ok(0x103)
        );
        assert_eq!(creates.load(Relaxed), 1);
        memory.write(0x1410, &0x3000u64.to_le_bytes()).unwrap();
        memory.unmap(0x2000, PAGE_SIZE).unwrap();
        assert!(control.apply_mappings(&mut memory, &mut output).unwrap());
        assert!(output.progress(&mut memory).is_err());
        let cpu = u64::from_le_bytes(memory.read_array::<8>(0x1420).unwrap());
        assert_eq!(memory.read_array::<8>(cpu).unwrap(), 0x77u64.to_le_bytes());
        assert_eq!(
            memory.read_array::<8>(0x1428).unwrap(),
            0x88776655u64.to_le_bytes()
        );
        let handle = u32::from_le_bytes(memory.read_array::<4>(0x1418).unwrap());
        let weak = match file.lookup(handle).as_ref().unwrap() {
            Object::HwQueue { native, .. } => Arc::downgrade(native),
            _ => unreachable!(),
        };
        if publish {
            memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
            output.progress(&mut memory).unwrap();
            assert_eq!(memory.read_array::<8>(0x2000).unwrap(), *b"returned");
            control.finish().unwrap();
        } else {
            drop(control);
        }
        assert_eq!(creates.load(Relaxed), 1);
        file.ioctl(1, DESTROY_CONTEXT, 0x1220, &mut memory).unwrap();
        memory.reap_mapping_cleanup().unwrap();
        assert!(memory.read_array::<8>(cpu).is_err());
        assert!(weak.upgrade().is_none());
        assert!(!file
            .objects
            .inspect(|objects| objects.contains_key(&handle)));
        file.ioctl(1, CLOSE, 0x1008, &mut memory).unwrap();
        file.ioctl(1, DESTROY_DEVICE, 0x110c, &mut memory).unwrap();
        assert_eq!(count.load(Relaxed), 0);
    }
}

#[test]
fn submission_batch_captures_arrays_and_keeps_original_objects_after_close_and_fd_reuse() {
    use trames_platform::dxg::{CommandTarget, GpuCall, GpuResult, Submission};
    type Job = (
        Arc<dyn trames_memory::SyncResource>,
        Box<dyn trames_memory::SyncCompletion>,
    );
    #[derive(Default)]
    struct Executor(Mutex<Vec<Job>>);
    impl trames_memory::SyncExecutor for Executor {
        fn submit(
            &self,
            job: Arc<dyn trames_memory::SyncResource>,
            done: Box<dyn trames_memory::SyncCompletion>,
        ) {
            self.0.lock().unwrap().push((job, done));
        }
    }
    struct Buffer {
        _device: Arc<dyn Device>,
    }
    impl Allocation for Buffer {}
    struct Driver {
        adapters: Arc<AtomicUsize>,
        calls: Arc<AtomicUsize>,
    }
    impl Backend for Driver {
        fn open(&self, luid: u64) -> trames_platform::dxg::Result<AdapterInfo> {
            MockBackend(self.adapters.clone()).open(luid)
        }
        fn enumerate(&self, _: u64) -> trames_platform::dxg::Result<Vec<AdapterInfo>> {
            Ok(Vec::new())
        }
        fn gpu(&self, call: GpuCall) -> trames_platform::dxg::Result<GpuResult> {
            let GpuCall::Submission(call) = call else {
                panic!("captured submission");
            };
            let index = self.calls.fetch_add(1, Relaxed);
            match call {
                Submission::Command(command) => {
                    assert_eq!((command.address, command.length), (0x20000000, 64));
                    assert_eq!(command.primaries.len(), 1);
                    assert!((&*command.primaries[0] as &dyn core::any::Any).is::<Buffer>());
                    if index == 0 {
                        let CommandTarget::Contexts(contexts) = command.target else {
                            panic!("original contexts");
                        };
                        assert_eq!(contexts.len(), 1);
                        assert_eq!(command.flags, 1);
                        assert_eq!(command.histories.len(), 1);
                        assert_eq!(command.private, b"private");
                        return Err(1); // Preserve the actual provider rejection.
                    }
                    let CommandTarget::Queue(queue) = command.target else {
                        panic!("original HW queue");
                    };
                    assert!((&*queue as &dyn core::any::Any).is::<MockHwQueue>());
                    assert_eq!(command.fence, 9);
                    assert!(command.private.is_empty());
                }
                Submission::Synchronize(sync) => {
                    assert_eq!(sync.wait, index == 3);
                    assert_eq!(sync.flags, if sync.wait { 0 } else { 1 });
                    assert_eq!(sync.queues.len(), 1);
                    assert_eq!(sync.objects.len(), 1);
                    assert_eq!(sync.values, [11]);
                }
            }
            Ok(GpuResult {
                status: 0x103,
                address: 0,
                fence: 0,
                range: None,
            })
        }
    }
    let adapters = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let mut vfs = Vfs::default();
    vfs.set_runtime_info(1, RuntimeInfo::default());
    vfs.enable_dxg(Arc::new(Driver {
        adapters: adapters.clone(),
        calls: calls.clone(),
    }))
    .unwrap();
    let fd = vfs.open_at(-100, b"/dev/dxg", 0, 0).unwrap();
    let file = file(&vfs, fd);
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    let (device, context) = prepare_test_context(&file, &mut memory);
    memory.write(0x1600, b"original").unwrap();
    let mut create = [0; 48];
    create[..4].copy_from_slice(&context.to_le_bytes());
    create[4..8].copy_from_slice(&1u32.to_le_bytes());
    create[8..12].copy_from_slice(&8u32.to_le_bytes());
    create[16..24].copy_from_slice(&0x1600u64.to_le_bytes());
    memory.write(0x1400, &create).unwrap();
    file.ioctl(1, Operation::CreateHwQueue as u32, 0x1400, &mut memory)
        .unwrap();
    let queue = memory.read_array::<4>(0x1418).unwrap();
    let fence = memory.read_array::<4>(0x141c).unwrap();
    let native_device = match file.lookup(device).as_ref().unwrap() {
        Object::Device(native) => native.clone(),
        _ => unreachable!(),
    };
    let mut registration = Control::new(file.clone());
    let allocation = registration
        .insert_object(Object::Allocation {
            device,
            parent: device,
            native: Arc::new(Buffer {
                _device: native_device,
            }),
            sysmem: None,
        })
        .unwrap();
    registration.finish().unwrap();
    memory.write(0x1800, b"private").unwrap();
    memory.write(0x1810, &allocation.to_le_bytes()).unwrap();
    memory.write(0x1814, &allocation.to_le_bytes()).unwrap();
    memory.write(0x1820, &queue).unwrap();
    memory.write(0x1824, &fence).unwrap();
    memory.write(0x1828, &11u64.to_le_bytes()).unwrap();
    let executor = Arc::new(Executor::default());
    let operations = [
        Operation::SubmitCommand,
        Operation::SubmitCommandToHwQueue,
        Operation::SubmitSignalSyncObjectsToHwQueue,
        Operation::SubmitWaitForSyncObjectsToHwQueue,
    ];
    let mut controls = Vec::new();
    for operation in operations {
        let mut input = vec![0; ((operation as u32 >> 16) & 0x3fff) as usize];
        match operation {
            Operation::SubmitCommand => {
                input[..8].copy_from_slice(&0x20000000u64.to_le_bytes());
                input[8..12].copy_from_slice(&64u32.to_le_bytes());
                input[12..16].copy_from_slice(&1u32.to_le_bytes());
                input[24..28].copy_from_slice(&1u32.to_le_bytes());
                input[28..32].copy_from_slice(&context.to_le_bytes());
                input[288..296].copy_from_slice(&0x1800u64.to_le_bytes());
                input[296..300].copy_from_slice(&7u32.to_le_bytes());
                input[300..304].copy_from_slice(&1u32.to_le_bytes());
                input[304..308].copy_from_slice(&allocation.to_le_bytes());
                input[368..372].copy_from_slice(&1u32.to_le_bytes());
                input[376..384].copy_from_slice(&0x1810u64.to_le_bytes());
            }
            Operation::SubmitCommandToHwQueue => {
                input[..4].copy_from_slice(&queue);
                input[8..16].copy_from_slice(&9u64.to_le_bytes());
                input[16..24].copy_from_slice(&0x20000000u64.to_le_bytes());
                input[24..28].copy_from_slice(&64u32.to_le_bytes());
                input[40..44].copy_from_slice(&1u32.to_le_bytes());
                input[48..56].copy_from_slice(&0x1814u64.to_le_bytes());
            }
            Operation::SubmitSignalSyncObjectsToHwQueue => {
                input[..4].copy_from_slice(&1u32.to_le_bytes());
                input[4..8].copy_from_slice(&1u32.to_le_bytes());
                input[8..16].copy_from_slice(&0x1820u64.to_le_bytes());
                input[16..20].copy_from_slice(&1u32.to_le_bytes());
                input[24..32].copy_from_slice(&0x1824u64.to_le_bytes());
                input[32..40].copy_from_slice(&0x1828u64.to_le_bytes());
            }
            _ => {
                input[..4].copy_from_slice(&queue);
                input[4..8].copy_from_slice(&1u32.to_le_bytes());
                input[8..16].copy_from_slice(&0x1824u64.to_le_bytes());
                input[16..24].copy_from_slice(&0x1828u64.to_le_bytes());
            }
        }
        memory.write(0x1400, &input).unwrap();
        let mut control = Control::with_factory(file.clone(), vfs.descriptor_factory())
            .with_executor(Some(executor.clone()));
        let mut output = CopiedOutput::default();
        assert_eq!(
            file.prepare_ioctl(
                &mut control,
                1,
                operation as u32,
                0x1400,
                &memory,
                &mut output
            ),
            Ok(0)
        );
        assert!(!control.completion_ready().unwrap());
        controls.push((control, output));
    }
    assert_eq!(calls.load(Relaxed), 0);
    memory.write(0x1800, &[0xff; 64]).unwrap();
    file.ioctl(1, DESTROY_CONTEXT, 0x1220, &mut memory).unwrap();
    file.ioctl(1, DESTROY_DEVICE, 0x110c, &mut memory).unwrap();
    file.ioctl(1, CLOSE, 0x1008, &mut memory).unwrap();
    vfs.close(fd).unwrap();
    assert_eq!(vfs.eventfd(99, 0).unwrap(), fd);
    for (index, (mut control, mut output)) in controls.into_iter().enumerate() {
        let (job, receipt) = executor.0.lock().unwrap().remove(0);
        let result = job.sync();
        receipt.complete(result);
        drop(job);
        assert!(control.completion_ready().unwrap());
        assert_eq!(
            control.progress_device(&mut output),
            if index == 0 {
                Err(Errno(1))
            } else {
                Ok(Some(0x103))
            }
        );
        assert_eq!(control.progress_device(&mut output), Ok(None));
        control.finish().unwrap();
    }
    assert_eq!(calls.load(Relaxed), 4);
    memory.reap_mapping_cleanup().unwrap();
    assert_eq!(adapters.load(Relaxed), 0);
    assert_eq!(vfs.read(fd, 8).unwrap(), 99u64.to_le_bytes());
}

#[test]
fn queued_gpu_transaction_keeps_original_adapter_and_fd_and_cleans_cancelled_result_once() {
    use trames_platform::dxg::{GpuCall, GpuOwner, GpuRange, GpuResult};
    type Job = (
        Arc<dyn trames_memory::SyncResource>,
        Box<dyn trames_memory::SyncCompletion>,
    );
    #[derive(Default)]
    struct Queue(Mutex<Vec<Job>>);
    impl trames_memory::SyncExecutor for Queue {
        fn submit(
            &self,
            job: Arc<dyn trames_memory::SyncResource>,
            completion: Box<dyn trames_memory::SyncCompletion>,
        ) {
            self.0.lock().unwrap().push((job, completion));
        }
    }
    impl Queue {
        fn run(&self) {
            let (resource, completion) = self.0.lock().unwrap().pop().unwrap();
            let result = resource.sync();
            completion.complete(result);
        }
    }
    struct Range {
        _adapter: Arc<dyn Adapter>,
        released: Arc<AtomicUsize>,
    }
    impl Drop for Range {
        fn drop(&mut self) {
            self.released.fetch_add(1, Relaxed);
        }
    }
    impl GpuRange for Range {
        fn adapter_luid(&self) -> u64 {
            96816
        }
        fn contains(&self, base: u64, size: u64) -> bool {
            base >= 0x1234_0000 && base.checked_add(size).is_some_and(|n| n <= 0x1235_0000)
        }
        fn empty(&self) -> bool {
            false
        }
    }
    struct Gpu {
        adapters: Arc<AtomicUsize>,
        calls: Arc<AtomicUsize>,
        released: Arc<AtomicUsize>,
    }
    impl Backend for Gpu {
        fn open(&self, luid: u64) -> trames_platform::dxg::Result<AdapterInfo> {
            MockBackend(self.adapters.clone()).open(luid)
        }
        fn enumerate(&self, _: u64) -> trames_platform::dxg::Result<Vec<AdapterInfo>> {
            Ok(Vec::new())
        }
        fn gpu(&self, call: GpuCall) -> trames_platform::dxg::Result<GpuResult> {
            let GpuCall::Reserve(request) = call else {
                panic!("captured reserve");
            };
            assert_eq!(request.size, 65536);
            self.calls.fetch_add(1, Relaxed);
            let GpuOwner::Adapter(adapter) = request.owner else {
                panic!("original adapter");
            };
            Ok(GpuResult {
                status: 0x103,
                address: 0x1234_0000,
                fence: 0,
                range: Some(Arc::new(Range {
                    _adapter: adapter,
                    released: self.released.clone(),
                })),
            })
        }
    }
    for publish in [false, true] {
        let adapters = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let released = Arc::new(AtomicUsize::new(0));
        let mut vfs = Vfs::default();
        vfs.set_runtime_info(1, RuntimeInfo::default());
        vfs.enable_dxg(Arc::new(Gpu {
            adapters: adapters.clone(),
            calls: calls.clone(),
            released: released.clone(),
        }))
        .unwrap();
        let fd = vfs.open_at(-100, b"/dev/dxg", 0, 0).unwrap();
        let file = file(&vfs, fd);
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x1000, &96816u64.to_le_bytes()).unwrap();
        file.ioctl(1, OPEN, 0x1000, &mut memory).unwrap();
        let mut reserve = [0; 72];
        reserve[..4].copy_from_slice(&memory.read_array::<4>(0x1008).unwrap());
        reserve[32..40].copy_from_slice(&65536u64.to_le_bytes());
        memory.write(0x1300, &reserve).unwrap();
        let queue = Arc::new(Queue::default());
        let mut control = Control::with_factory(file.clone(), vfs.descriptor_factory())
            .with_executor(Some(queue.clone()));
        let mut output = CopiedOutput::default();
        file.prepare_ioctl(
            &mut control,
            1,
            Operation::ReserveGpuVirtualAddress as u32,
            0x1300,
            &memory,
            &mut output,
        )
        .unwrap();
        assert_eq!(calls.load(Relaxed), 0);
        assert!(!control.completion_ready().unwrap());
        file.ioctl(1, CLOSE, 0x1008, &mut memory).unwrap();
        vfs.close(fd).unwrap();
        assert_eq!(vfs.eventfd(99, 0).unwrap(), fd);
        memory.write(0x1320, &4096u64.to_le_bytes()).unwrap();
        assert_eq!(adapters.load(Relaxed), 1);
        if publish {
            queue.run();
            assert!(control.completion_ready().unwrap());
            assert_eq!(control.progress_device(&mut output).unwrap(), Some(0x103));
            assert_eq!(control.progress_device(&mut output).unwrap(), None);
            output.progress(&mut memory).unwrap();
            control.finish().unwrap();
            assert_eq!(
                memory.read_array::<8>(0x1338).unwrap(),
                0x1234_0000u64.to_le_bytes()
            );
            assert_eq!(
                memory.read_array::<8>(0x1320).unwrap(),
                4096u64.to_le_bytes()
            );
            assert_eq!(adapters.load(Relaxed), 1);
            assert_eq!(released.load(Relaxed), 0);
        } else {
            drop(control);
            queue.run();
        }
        assert_eq!(calls.load(Relaxed), 1);
        assert_eq!(vfs.read(fd, 8).unwrap(), 99u64.to_le_bytes());
        drop(file);
        assert_eq!(adapters.load(Relaxed), 0);
        assert_eq!(released.load(Relaxed), 1);
    }
}

#[test]
fn resident_device_lane_preserves_status_and_scopes_retained_handles() {
    use trames_platform::dxg::{Result as KmtResult, Sysmem};
    struct Board {
        server: wire::Server,
        releases: AtomicUsize,
        next: AtomicUsize,
        routes: [Arc<Route>; 2],
    }
    #[derive(Default)]
    struct Route {
        ready: core::sync::atomic::AtomicBool,
    }
    impl Completion for Route {
        fn ready(&self) -> KmtResult<bool> {
            Ok(self.ready.load(Relaxed))
        }
        fn descriptor(&self) -> trames_shared::io::Result<trames_platform::fd::OwnedFd> {
            Err(trames_shared::io::ErrorKind::Unsupported.into())
        }
    }
    struct Aperture([Arc<Route>; 2]);
    impl wire::Aperture for Aperture {
        fn watch(
            &self,
            token: u64,
            completion: Arc<dyn Completion>,
        ) -> KmtResult<Arc<dyn Send + Sync>> {
            assert!(completion.ready()?);
            let route = &self.0[(token - 47) as usize];
            // Deliver the first interrupt before the syscall subscribes.
            // Cancel the second registration before delivering its wake.
            if token == 47 {
                route.ready.store(true, Relaxed);
            }
            Ok(Arc::new((route.clone(), completion)))
        }
        fn pin(&self, _: u64, _: u64, _: usize) -> KmtResult<Arc<dyn Sysmem>> {
            Err(1)
        }
        fn bind(
            &self,
            token: u64,
            offset: u64,
            mapping: &dyn MappedMemory,
        ) -> KmtResult<Box<dyn Send + Sync>> {
            assert_eq!(
                (token, offset, mapping.offset(), mapping.writable()),
                (17, 4096, 8, false)
            );
            Err(12)
        }
    }
    // SAFETY: this loopback test offers only fresh, retained whole pages.
    // Its test aperture always rejects binding before native publication.
    unsafe impl wire::Link for Board {
        fn call(
            &self,
            op: u64,
            id: u64,
            a: &mut [u64; 16],
            data: &[u8],
            _: usize,
        ) -> KmtResult<(u32, Vec<u8>)> {
            let mut out = Vec::new();
            let status = self.server.request(op, id, a, data, &mut out) as i64;
            if status < 0 {
                Err((-status) as u32)
            } else {
                Ok((status as u32, out))
            }
        }
        fn completion_route(&self) -> KmtResult<(u64, Arc<dyn Completion>)> {
            let i = self.next.fetch_add(1, Relaxed);
            Ok((47 + i as u64, self.routes.get(i).ok_or(75u32)?.clone()))
        }
        fn offer(&self, len: usize) -> Option<(u64, u64, SharedMapping)> {
            let mut page = Box::new(FencePage([0; 512]));
            assert_eq!(len, 4096);
            // SAFETY: the owned aligned page stays live through the mapping.
            let mapping =
                unsafe { SharedMapping::from_allocation(page.0.as_mut_ptr().cast(), len, page) };
            Some((17, 4096, mapping))
        }
        fn retire(&self, token: u64) {
            assert_eq!(token, 17);
            self.releases.fetch_add(1, Relaxed);
        }
    }
    let count = Arc::new(AtomicUsize::new(0));
    let routes = [Arc::new(Route::default()), Arc::new(Route::default())];
    let board = Arc::new(Board {
        server: wire::Server::new(
            Arc::new(MockBackend(count.clone())),
            Arc::new(Aperture(routes.clone())),
        ),
        releases: AtomicUsize::new(0),
        next: AtomicUsize::new(0),
        routes: routes.clone(),
    });
    let remote = wire::connect(board.clone()).unwrap();
    let info = remote.enumerate(0).unwrap().pop().unwrap();
    assert_eq!((info.luid, info.sources), (96816, 1));
    let mut query = [0u8; 4];
    assert_eq!(info.adapter.query(13, &mut query), Ok(0));
    assert_eq!(u32::from_le_bytes(query), 795);
    assert_eq!(info.adapter.feature_enabled(36), Ok((0x103, 0xf0001)));
    // The adapter consumes a single inline telemetry request. Every
    // output byte, including the tail beyond 64 KiB, returns unchanged.
    let mut packet = vec![0; 68 + 96_024];
    packet[56..60].copy_from_slice(&0x2080a637u32.to_le_bytes());
    assert_eq!(info.adapter.adapter_escape(&mut packet), Ok(0x103));
    assert_eq!(&packet[56..60], &0x2080a637u32.to_le_bytes());
    assert!(packet[68..]
        .iter()
        .enumerate()
        .all(|(i, &value)| value == (i ^ (i >> 8)) as u8));
    let (status, device) = info.adapter.create_device(0).unwrap();
    assert_eq!(status, 0x103);
    let mut data = [0; 16];
    let (status, context) = device
        .clone()
        .create_context(
            ContextArgs {
                node: 0,
                affinity: 1,
                flags: 0x14,
                hint: 5,
            },
            &mut data,
        )
        .unwrap();
    assert_eq!(status, 0x103);
    assert_eq!(data, [0xa7; 16]);
    assert!(matches!(device.clone().create_paging_queue(0, 0), Err(12)));
    let mut original = *b"original";
    assert!(matches!(
        context.clone().create_hw_queue(1, &mut original),
        Err(12)
    ));
    assert_eq!(board.releases.load(Relaxed), 2);
    let create = || {
        device
            .clone()
            .create_synchronization(SyncArgs {
                kind: 5,
                flags: 0,
                initial: 0,
                maximum: 0,
                affinity: 0,
                adapter: None,
                target: 0,
                time: 0,
            })
            .unwrap()
            .object
    };
    let first = create();
    let second = create();
    let sync = |operation| {
        use Operation::*;
        let cpu = matches!(
            operation,
            WaitForSynchronizationObjectFromCpu | SignalSynchronizationObjectFromCpu
        );
        SyncCall {
            operation,
            device: cpu.then(|| device.clone()),
            context: (!cpu).then(|| context.clone()),
            contexts: Vec::new(),
            objects: vec![first.clone(), second.clone()],
            values: vec![u64::MAX, 0x1_0000_0001],
            value: 0,
            flags: 0,
        }
    };
    for op in [
        Operation::SignalSynchronizationObjectFromCpu,
        Operation::WaitForSynchronizationObjectFromGpu,
        Operation::SignalSynchronizationObjectFromGpu,
    ] {
        let result = remote.synchronize(sync(op)).unwrap();
        assert_eq!(result.status, 0x103);
        assert!(result.completion.is_none());
    }
    for (route, ready) in routes.iter().zip([true, false]) {
        let before = Arc::strong_count(route);
        let result = remote
            .synchronize(sync(Operation::WaitForSynchronizationObjectFromCpu))
            .unwrap();
        let completion = result.completion.unwrap();
        assert_eq!(completion.ready(), Ok(ready));
        assert_eq!(Arc::strong_count(route), before + 2);
        drop(completion);
        assert_eq!(Arc::strong_count(route), before);
    }
    let mut bad = sync(Operation::SignalSynchronizationObjectFromCpu);
    struct ForeignFence;
    impl Synchronization for ForeignFence {}
    bad.objects[0] = Arc::new(ForeignFence);
    assert!(matches!(remote.synchronize(bad), Err(22)));
    let mut bad = sync(Operation::WaitForSynchronizationObjectFromCpu);
    bad.values.pop();
    assert!(matches!(remote.synchronize(bad), Err(22)));
    drop(device);
    assert_eq!(count.load(Relaxed), 1);
    drop(context);
    assert_eq!(count.load(Relaxed), 0);
    let reopened = remote.open(0xaa55).unwrap();
    assert_eq!(reopened.luid, 0xaa55);
    drop(reopened);
    assert_eq!(count.load(Relaxed), 0);
}
