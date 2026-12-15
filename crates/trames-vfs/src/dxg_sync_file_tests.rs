// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_platform::dxg::SyncResult;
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
impl Executor {
    fn run(&self) {
        let (job, done) = self.0.lock().unwrap().pop().unwrap();
        let result = job.sync();
        done.complete(result);
    }
}
struct Done;
impl Completion for Done {
    fn ready(&self) -> trames_platform::dxg::Result<bool> {
        Ok(false)
    }
    fn descriptor(&self) -> trames_shared::io::Result<trames_platform::fd::OwnedFd> {
        Err(trames_shared::io::ErrorKind::Unsupported.into())
    }
}
struct Driver {
    nt: NtBackend,
    waits: AtomicUsize,
}
impl Backend for Driver {
    fn open(&self, luid: u64) -> trames_platform::dxg::Result<AdapterInfo> {
        self.nt.open(luid)
    }
    fn enumerate(&self, filter: u64) -> trames_platform::dxg::Result<Vec<AdapterInfo>> {
        self.nt.enumerate(filter)
    }
    fn share(
        &self,
        source: trames_platform::dxg::ShareSource,
    ) -> trames_platform::dxg::Result<(u32, Arc<dyn trames_platform::dxg::SharedObject>)> {
        self.nt.share(source)
    }
    fn synchronize(&self, call: SyncCall) -> trames_platform::dxg::Result<SyncResult> {
        assert_eq!(call.values, vec![(1u64 << 48) + 37]);
        assert_eq!(call.objects.len(), 1);
        if call.operation == Operation::WaitForSynchronizationObjectFromCpu {
            assert!(call.context.is_none());
            return Ok(SyncResult {
                status: 0x103,
                completion: Some(Arc::new(Done)),
                notifications: Vec::new(),
            });
        }
        assert_eq!(
            call.operation,
            Operation::WaitForSynchronizationObjectFromGpu
        );
        assert!(call.context.is_some());
        let opened = (&*call.objects[0] as &dyn core::any::Any)
            .downcast_ref::<MockOpenedFence>()
            .unwrap();
        assert!(matches!(&*opened._origin, MockShared::Sync(_)));
        self.waits.fetch_add(1, Relaxed);
        Ok(SyncResult {
            status: 0x103,
            completion: None,
            notifications: Vec::new(),
        })
    }
}

#[test]
fn sync_file_reservation_fault_cancel_import_and_gpu_wait_keep_original_capabilities() {
    for publish in [false, true] {
        let mut vfs = Vfs::default();
        vfs.set_runtime_info(1, RuntimeInfo::default());
        let adapters = Arc::new(AtomicUsize::new(0));
        let shares = Arc::new(AtomicUsize::new(0));
        let backend = Arc::new(Driver {
            nt: NtBackend {
                adapters: adapters.clone(),
                shares: shares.clone(),
            },
            waits: AtomicUsize::new(0),
        });
        vfs.enable_dxg(backend.clone()).unwrap();
        let fd = vfs.open_at(-100, b"/dev/dxg", 0, 0).unwrap();
        let file = file(&vfs, fd);
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let (device, context) = prepare_test_context(&file, &mut memory);
        let peer = nt_peer(&file, &mut memory);
        let mut paging = [0; 32];
        paging[..4].copy_from_slice(&device.to_le_bytes());
        memory.write(0x1400, &paging).unwrap();
        file.ioctl(1, Operation::CreatePagingQueue as u32, 0x1400, &mut memory)
            .unwrap();
        let fence = memory.read_array::<4>(0x140c).unwrap();
        let value = (1u64 << 48) + 37;
        let mut args = [0; 24];
        args[..4].copy_from_slice(&device.to_le_bytes());
        args[4..8].copy_from_slice(&fence);
        args[8..16].copy_from_slice(&value.to_le_bytes());
        memory.write(0x1600, &args).unwrap();
        vfs.set_descriptor_limit(fd + 1);
        let mut denied = Control::with_factory(file.clone(), vfs.descriptor_factory());
        assert_eq!(
            file.prepare_ioctl(
                &mut denied,
                1,
                Operation::CreateSyncFile as u32,
                0xffff0000,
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
                Operation::CreateSyncFile as u32,
                0x1600,
                &memory,
                &mut output
            ),
            Ok(0)
        );
        let reserved = control.prepared_fd.as_ref().unwrap().reservation.number();
        assert!(vfs.descriptor_control(reserved).is_err());
        memory.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        assert!(output.progress(&mut memory).is_err());
        memory.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x1600, &[0xff; 24]).unwrap();
        if !publish {
            drop(control);
            assert_eq!(vfs.eventfd(0, 0).unwrap(), reserved);
            continue;
        }
        output.progress(&mut memory).unwrap();
        control.finish().unwrap();
        assert_eq!(shares.load(Relaxed), 1);
        args[16..24].copy_from_slice(&u64::from(reserved).to_le_bytes());
        assert_eq!(memory.read_array::<24>(0x1600).unwrap(), args);
        assert_ne!(vfs.flags(reserved).unwrap() & O_CLOEXEC, 0);
        let duplicate = vfs.dup(reserved, 0, false).unwrap();
        let mut open = [0; 40];
        open[..8].copy_from_slice(&u64::from(duplicate).to_le_bytes());
        open[8..12].copy_from_slice(&peer.to_le_bytes());
        memory.write(0x1700, &open).unwrap();
        let mut imported = Control::with_factory(file.clone(), vfs.descriptor_factory());
        let mut imported_output = CopiedOutput::default();
        assert_eq!(
            file.prepare_ioctl(
                &mut imported,
                1,
                Operation::OpenSyncObjectFromSyncFile as u32,
                0x1700,
                &memory,
                &mut imported_output
            ),
            Ok(0)
        );
        vfs.close(duplicate).unwrap();
        assert_eq!(vfs.eventfd(0, 0).unwrap(), duplicate);
        memory.write(0x1700, &[0xff; 40]).unwrap();
        imported
            .apply_mappings(&mut memory, &mut imported_output)
            .unwrap();
        imported_output.progress(&mut memory).unwrap();
        imported.finish().unwrap();
        assert_eq!(memory.read_array::<12>(0x1700).unwrap(), open[..12]);
        assert_eq!(memory.read_array::<8>(0x1710).unwrap(), value.to_le_bytes());
        assert_eq!(
            memory.read_array::<8>(0x1720).unwrap(),
            0x12345678u64.to_le_bytes()
        );
        let executor = Arc::new(Executor::default());
        let mut wait = [0; 16];
        wait[..8].copy_from_slice(&u64::from(reserved).to_le_bytes());
        wait[8..12].copy_from_slice(&context.to_le_bytes());
        wait[12..16].fill(0xff); // Linux's reserved input does not change the call.
        memory.write(0x1800, &wait).unwrap();
        let mut waiting = Control::with_factory(file.clone(), vfs.descriptor_factory())
            .with_executor(Some(executor.clone()));
        assert_eq!(
            file.prepare_ioctl(
                &mut waiting,
                1,
                Operation::WaitSyncFile as u32,
                0x1800,
                &memory,
                &mut CopiedOutput::default()
            ),
            Ok(0)
        );
        assert_eq!(backend.waits.load(Relaxed), 0);
        vfs.close(reserved).unwrap();
        assert_eq!(vfs.eventfd(0, 0).unwrap(), reserved);
        memory.write(0x1800, &[0xff; 16]).unwrap();
        memory.write(0x1900, &device.to_le_bytes()).unwrap();
        file.ioctl(1, DESTROY_DEVICE, 0x1900, &mut memory).unwrap();
        executor.run();
        assert_eq!(
            waiting.progress_device(&mut CopiedOutput::default()),
            Ok(Some(0x103))
        );
        assert_eq!(backend.waits.load(Relaxed), 1);
        assert_eq!(
            waiting.progress_device(&mut CopiedOutput::default()),
            Ok(None)
        );
        waiting.finish().unwrap();
        // Reused FDs and software timelines are never native GPU capabilities.
        let mut invalid = Control::with_factory(file.clone(), vfs.descriptor_factory());
        assert_eq!(
            file.prepare_ioctl(
                &mut invalid,
                1,
                Operation::WaitSyncFile as u32,
                0x1800,
                &memory,
                &mut CopiedOutput::default()
            ),
            Err(Errno(22))
        );
        let software = vfs.open_at(-100, b"/dev/sw_sync", 2, 0).unwrap();
        let mut create = [0; 40];
        create[..4].copy_from_slice(&1u32.to_le_bytes());
        memory.write(0x1a00, &create).unwrap();
        vfs.sync_file(software)
            .unwrap()
            .unwrap()
            .ioctl(&vfs.descriptor_factory(), 0xc0285700, 0x1a00, &mut memory)
            .unwrap();
        let sw_fence = u32::from_le_bytes(memory.read_array::<4>(0x1a24).unwrap());
        wait[..8].copy_from_slice(&u64::from(sw_fence).to_le_bytes());
        memory.write(0x1800, &wait).unwrap();
        assert_eq!(
            file.prepare_ioctl(
                &mut invalid,
                1,
                Operation::WaitSyncFile as u32,
                0x1800,
                &memory,
                &mut CopiedOutput::default()
            ),
            Err(Errno(22))
        );
    }
}

#[cfg(windows)]
#[test]
#[ignore = "requires native Windows NVIDIA WDDM"]
fn native_sync_file_event_import_and_gpu_wait_use_the_original_fence() {
    use trames_shared::HostEvents;
    struct Target(Arc<HostEvents>);
    impl IoWake for Target {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
        fn host_events(&self) -> trames_shared::io::Result<Option<Arc<HostEvents>>> {
            Ok(Some(self.0.clone()))
        }
    }
    // GPU-mappable fences follow the adapter width; NoGPUAccess guarantees
    // 64-bit packet-based fences even without native 64-bit atomics.
    for (flags, value) in [(3u32, 37u64), (0x83, (1u64 << 48) + 37)] {
        let backend = trames_platform::dxg::backend().unwrap();
        let adapter = backend
            .enumerate(0)
            .unwrap()
            .into_iter()
            .find(|a| {
                let mut ids = [0; 28];
                a.adapter.query(31, &mut ids).is_ok() && u32_at(&ids, 4) == 0x10de
            })
            .unwrap();
        let (_, source) = adapter.adapter.clone().create_device(0).unwrap();
        let (_, peer) = adapter.adapter.clone().create_device(0).unwrap();
        let sync = source
            .clone()
            .create_synchronization(SyncArgs {
                kind: 5,
                flags,
                initial: 0,
                maximum: 0,
                affinity: 1,
                adapter: None,
                target: 0,
                time: 0,
            })
            .unwrap();
        let mut private = vec![0; 3200];
        for (i, word) in [0x4e564441u32, 0x10000, 3200, 0x4e562a2a, 5, 0, 3, 12, 0, 0]
            .into_iter()
            .enumerate()
        {
            private[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        private[40..46].copy_from_slice(b"trames");
        for at in [296, 808] {
            private[at..at + 2].copy_from_slice(&u16::from(b'a').to_le_bytes());
        }
        private[3136..3140].copy_from_slice(&1u32.to_le_bytes());
        private[3144..3168].fill(0xff);
        private[3192..3196].copy_from_slice(&1u32.to_le_bytes());
        let (_, native_context) = peer
            .clone()
            .create_context(
                ContextArgs {
                    node: 0,
                    affinity: 1,
                    flags: 0x14,
                    hint: 5,
                },
                &mut private,
            )
            .unwrap();
        let mut vfs = Vfs::default();
        vfs.set_runtime_info(1, RuntimeInfo::default());
        vfs.enable_dxg(backend.clone()).unwrap();
        let fd = vfs.open_at(-100, b"/dev/dxg", 0, 0).unwrap();
        let file = file(&vfs, fd);
        let mut objects = Control::new(file.clone());
        let source_id = objects
            .insert_object(Object::Device(source.clone()))
            .unwrap();
        let peer_id = objects.insert_object(Object::Device(peer.clone())).unwrap();
        let fence_id = objects
            .insert_object(Object::Synchronization {
                parent: source_id,
                native: sync.object.clone(),
                mapping: None,
                notification: None,
            })
            .unwrap();
        let context = objects
            .insert_object(Object::Context {
                device: peer_id,
                native: native_context,
            })
            .unwrap();
        objects.finish().unwrap();
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut args = [0; 24];
        args[..4].copy_from_slice(&source_id.to_le_bytes());
        args[4..8].copy_from_slice(&fence_id.to_le_bytes());
        args[8..16].copy_from_slice(&value.to_le_bytes());
        memory.write(0x1000, &args).unwrap();
        nt_control(
            &file,
            &vfs.descriptor_factory(),
            Operation::CreateSyncFile,
            0x1000,
            &mut memory,
        )
        .unwrap();
        let sync_fd = u64::from_le_bytes(memory.read_array::<8>(0x1010).unwrap()) as u32;
        let sync_file = vfs.sync_file(sync_fd).unwrap().unwrap();
        assert_eq!(vfs.poll(sync_fd, 1), 0);
        let events = HostEvents::new().unwrap();
        let target: Arc<dyn IoWake> = Arc::new(Target(events.clone()));
        let signal = IoSignal::new(99, Arc::downgrade(&target));
        let _subscription = sync_file.poll_handle().subscribe(&signal);
        let mut open = [0; 40];
        open[..8].copy_from_slice(&u64::from(sync_fd).to_le_bytes());
        open[8..12].copy_from_slice(&peer_id.to_le_bytes());
        memory.write(0x1100, &open).unwrap();
        nt_control(
            &file,
            &vfs.descriptor_factory(),
            Operation::OpenSyncObjectFromSyncFile,
            0x1100,
            &mut memory,
        )
        .unwrap();
        assert_eq!(memory.read_array::<8>(0x1110).unwrap(), value.to_le_bytes());
        let cpu = u64::from_le_bytes(memory.read_array::<8>(0x1118).unwrap());
        assert_eq!(memory.read_array::<8>(cpu).unwrap(), 0u64.to_le_bytes());
        let mut wait = [0; 16];
        wait[..8].copy_from_slice(&u64::from(sync_fd).to_le_bytes());
        wait[8..12].copy_from_slice(&context.to_le_bytes());
        memory.write(0x1200, &wait).unwrap();
        let executor = Arc::new(Executor::default());
        let mut waiting = Control::with_factory(file.clone(), vfs.descriptor_factory())
            .with_executor(Some(executor.clone()));
        file.prepare_ioctl(
            &mut waiting,
            1,
            Operation::WaitSyncFile as u32,
            0x1200,
            &memory,
            &mut CopiedOutput::default(),
        )
        .unwrap();
        executor.run();
        assert_eq!(
            waiting.progress_device(&mut CopiedOutput::default()),
            Ok(Some(0))
        );
        waiting.finish().unwrap();
        assert_eq!(
            vfs.poll(sync_fd, 1),
            0,
            "accepting GPU wait does not complete the source fence"
        );
        backend
            .synchronize(SyncCall {
                operation: Operation::SignalSynchronizationObjectFromCpu,
                device: Some(source),
                context: None,
                contexts: Vec::new(),
                objects: vec![sync.object],
                values: vec![value],
                value: 0,
                flags: 0,
            })
            .unwrap();
        events
            .wait(Some(
                trames_shared::time::Instant::now() + core::time::Duration::from_secs(5),
            ))
            .unwrap();
        assert!(
            signal.ready(),
            "real KMT event wakes the original native poll subscriber"
        );
        assert_eq!(memory.read_array::<8>(cpu).unwrap(), value.to_le_bytes());
        assert_eq!(vfs.poll(sync_fd, 1), 1);
        vfs.close(sync_fd).unwrap();
        memory.write(0x1300, &source_id.to_le_bytes()).unwrap();
        file.ioctl(1, DESTROY_DEVICE, 0x1300, &mut memory).unwrap();
        assert_eq!(memory.read_array::<8>(cpu).unwrap(), value.to_le_bytes());
    }
}
