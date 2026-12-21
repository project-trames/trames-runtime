// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use core::sync::atomic::AtomicUsize;
use std::sync::Mutex;
use trames_shared::{IoSignal, IoWake};

struct Deferred {
    wait: Arc<PageWait>,
    result: Mutex<Option<Result<Arc<SharedPage>, MemoryError>>>,
    identity: u64,
    generation: core::sync::atomic::AtomicU64,
    loads: AtomicUsize,
    truncated: core::sync::atomic::AtomicBool,
}
impl Deferred {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            wait: Arc::default(),
            result: Mutex::default(),
            identity: new_backing_identity(),
            generation: Default::default(),
            loads: Default::default(),
            truncated: Default::default(),
        })
    }
    fn complete(&self, result: Result<Arc<SharedPage>, MemoryError>) {
        *self.result.lock().unwrap() = Some(result);
        self.wait.finish();
    }
}
impl PageSource for Deferred {
    fn generation(&self) -> u64 {
        self.generation.load(core::sync::atomic::Ordering::Relaxed)
    }
    fn load(&self) -> Result<Arc<SharedPage>, MemoryError> {
        self.loads
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        self.result
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| Err(self.wait.fault(0)))
    }
}
struct Backing(Arc<Deferred>);
impl PageBacking for Backing {
    fn check(&self, address: u64) -> Result<(), MemoryError> {
        if self.0.truncated.load(core::sync::atomic::Ordering::Relaxed) {
            Err(MemoryError::Bus(address))
        } else {
            Ok(())
        }
    }
    fn invalidation_generation(&self) -> u64 {
        self.0.generation()
    }
    fn cpu_borrow_safe(&self) -> bool {
        true
    }
    fn native_resident(&self) -> bool {
        self.0
            .result
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|result| result.is_ok())
    }
    fn page_source(&self) -> Option<Arc<dyn PageSource>> {
        Some(self.0.clone())
    }
    fn parallel_key(&self) -> Option<(u64, u64)> {
        Some((self.0.identity, 0))
    }
    fn read(&self, offset: usize, bytes: &mut [u8]) -> Result<(), MemoryError> {
        self.0.load()?.copy_read(offset, bytes);
        Ok(())
    }
    fn write(&self, offset: usize, bytes: &[u8]) -> Result<(), MemoryError> {
        self.0.load()?.copy_write(offset, bytes);
        Ok(())
    }
    fn sync(&self) -> Result<(), MemoryError> {
        Ok(())
    }
    fn publish_write(&self, _: usize, _: usize) -> Result<(), MemoryError> {
        Ok(())
    }
    fn sync_required(&self) -> bool {
        false
    }
    fn version(&self) -> u64 {
        0
    }
    fn writable(&self) -> bool {
        true
    }
    fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
        Err(MemoryError::InvalidRange)
    }
}
fn mapping(page: &Arc<Deferred>) -> Memory {
    let mut memory = Memory::default();
    memory
        .map_backed(
            0x10000,
            vec![Arc::new(Backing(page.clone()))],
            true,
            Permissions::RW,
            false,
        )
        .unwrap();
    memory
}
fn pending(error: MemoryError, page: &Arc<Deferred>, address: u64) {
    let MemoryError::Pending(fault) = error else {
        panic!("expected accepted page wait: {error:?}")
    };
    assert_eq!(fault.address, address);
    assert!(Arc::ptr_eq(&fault.wait, &page.wait));
}
#[test]
fn deferred_pages_retry_the_same_resource_through_root_and_retained_worker_views() {
    let page = Deferred::new();
    let mut memory = mapping(&page);
    let mut view = memory.parallel_view(&mut Default::default()).unwrap();
    pending(view.read_array::<1>(0x10017).unwrap_err(), &page, 0x10017);
    pending(view.write(0x10025, &[3]).unwrap_err(), &page, 0x10025);
    assert_eq!(
        memory.resident_bytes(),
        0,
        "waiting does not allocate a shadow page"
    );
    page.complete(Ok(Arc::new(SharedPage::new([7; PAGE_SIZE as usize]))));
    assert_eq!(view.read_array::<1>(0x10017).unwrap(), [7]);
    view.write(0x10025, &[3]).unwrap();
    drop(view);
    memory.publish_joined().unwrap();
    assert_eq!(memory.read_array::<1>(0x10025).unwrap(), [3]);
}
#[test]
fn root_and_native_preflight_preserve_precise_pending_addresses_and_terminal_errors() {
    let page = Deferred::new();
    let mut memory = mapping(&page);
    pending(memory.read_array::<1>(0x10017).unwrap_err(), &page, 0x10017);
    pending(
        memory.with_read_chunk(0x10035, 1, |_| ()).unwrap_err(),
        &page,
        0x10035,
    );
    pending(memory.write(0x10055, &[1]).unwrap_err(), &page, 0x10055);
    page.complete(Err(MemoryError::Bus(0)));
    assert_eq!(
        memory.read_array::<1>(0x10017),
        Err(MemoryError::Bus(0x10017))
    );
    assert_eq!(memory.resident_bytes(), 0);
}
#[test]
fn a_pending_hardware_export_never_allocates_or_imports_a_shadow_page() {
    let page = Deferred::new();
    let mut memory = mapping(&page);
    let task = memory.task_memory().unwrap();
    // SAFETY: the root read covers admission. A deferred provider
    // must not reach either storage callback.
    let result = unsafe {
        task.mm().hosted_root().resolve_hosted(
            &task.fault(),
            0x10000,
            Access::Read,
            |_| panic!("pending page cannot allocate a hardware shadow"),
            |_| panic!("pending page has no physical mapping to import"),
        )
    };
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("page is not ready"),
    };
    pending(error, &page, 0x10000);
    assert_eq!(memory.resident_bytes(), 0);
}
#[test]
fn sparse_demand_lives_with_parked_subscriptions_and_retires_on_last_cancel() {
    struct Wake;
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let target: Arc<dyn IoWake> = Arc::new(Wake);
    let first = IoSignal::new(1, Arc::downgrade(&target));
    let peer = IoSignal::new(2, Arc::downgrade(&target));
    let mut mm = Memory::default();
    let base = 1 << 34;
    let len = 1 << 36;
    mm.map_shared_anonymous(base, len, Permissions::RW, false)
        .unwrap();
    let report = mm.memory_report();
    let view = mm.parallel_view(&mut Default::default()).unwrap();
    let subscribe = |at, signal: &Arc<IoSignal>| {
        let Err(MemoryError::Pending(fault)) = view.read_array::<1>(at) else {
            panic!("expected a cold provider")
        };
        // Like a suspended syscall, retain only the readiness registration.
        (Arc::downgrade(&fault.wait), fault.wait.subscribe(signal))
    };
    let (original, a) = subscribe(base, &first);
    let (same, b) = subscribe(base + 1, &peer);
    let (abandoned, c) = subscribe(base + len - PAGE_SIZE, &first);
    assert!(original.ptr_eq(&same));
    drop((a, c));
    assert!(abandoned.upgrade().is_none());
    assert!(original.upgrade().is_some());
    drop(view);
    mm.publish_joined().unwrap();
    assert!(mm.activate_proc_reads());
    assert!(!report.has_requested_reads());
    assert!(!first.ready() && peer.ready());
    assert!(original.upgrade().unwrap().ready());
    assert_eq!(mm.owner.pages.len(), 1);
    drop(b);
    assert!(original.upgrade().is_none());
}

#[test]
fn independent_waiters_and_cancellation_cannot_steal_another_actors_notification() {
    struct Wake(AtomicUsize);
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    let target = Arc::new(Wake(AtomicUsize::new(0)));
    let erased: Arc<dyn IoWake> = target.clone();
    let a = IoSignal::new(1, Arc::downgrade(&erased));
    let b = IoSignal::new(2, Arc::downgrade(&erased));
    let wait = Arc::new(PageWait::default());
    let subscription = wait.subscribe(&a);
    let _other = wait.subscribe(&b);
    drop(subscription);
    wait.finish();
    assert!(!a.ready());
    assert!(b.ready() && wait.ready());
    wait.finish();
    assert_eq!(target.0.load(Ordering::Relaxed), 1);
}

#[test]
fn resource_faults_keep_all_ancestor_notifications_and_a_live_deadline() {
    use trames_shared::{Readiness, ResourcePending, ResourceWait};
    struct Resource {
        changed: [Arc<Readiness>; 2],
        deadline: Mutex<trames_shared::time::Instant>,
        ready: core::sync::atomic::AtomicBool,
    }
    impl ResourceWait for Resource {
        fn ready(&self) -> bool {
            self.ready.load(Ordering::Relaxed)
        }
        fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<trames_shared::IoSubscription> {
            self.changed
                .iter()
                .map(|changed| changed.subscribe(signal))
                .collect()
        }
        fn deadline(&self) -> Option<trames_shared::time::Instant> {
            Some(*self.deadline.lock().unwrap())
        }
    }
    struct Wake;
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let target: Arc<dyn IoWake> = Arc::new(Wake);
    let first = IoSignal::new(1, Arc::downgrade(&target));
    let second = IoSignal::new(2, Arc::downgrade(&target));
    let now = trames_shared::time::Instant::now();
    let resource = Arc::new(Resource {
        changed: core::array::from_fn(|_| Arc::default()),
        deadline: Mutex::new(now + core::time::Duration::from_secs(600)),
        ready: Default::default(),
    });
    let wait = PageWait::resource(resource.clone());
    let cancelled = wait.subscribe(&first);
    let active = wait.subscribe(&second);
    drop(cancelled);
    assert_eq!(
        active
            .iter()
            .filter_map(trames_shared::IoSubscription::deadline)
            .min(),
        wait.deadline()
    );
    let earlier = now + core::time::Duration::from_secs(60);
    *resource.deadline.lock().unwrap() = earlier;
    resource.changed[1].notify_atomic();
    assert!(second.ready() && !first.ready() && !wait.ready());
    assert_eq!(
        active
            .iter()
            .filter_map(trames_shared::IoSubscription::deadline)
            .min(),
        Some(earlier)
    );
    assert!(active.iter().all(|subscription| !subscription.external()));
    for subscription in &active {
        subscription.rearm_host().unwrap();
    }
    second.reset();
    resource.ready.store(true, Ordering::Relaxed);
    resource.changed[0].notify_atomic();
    assert!(second.ready() && wait.ready());
    let original: Arc<dyn ResourceWait> = wait.clone();
    let error = ResourcePending::io_error(original.clone());
    assert!(Arc::ptr_eq(
        &ResourcePending::from_io(&error).unwrap(),
        &original
    ));
    assert!(ResourcePending::from_io(&trames_shared::io::Error::from_raw_os_error(11)).is_none());
}

#[test]
fn target_transfer_does_not_report_a_short_copy_for_a_deferred_page() {
    struct Wake;
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let wake: Arc<dyn IoWake> = Arc::new(Wake);
    for write in [false, true] {
        let page = Deferred::new();
        let mut mm = mapping(&page);
        mm.map(0xf000, PAGE_SIZE, Permissions::RW).unwrap();
        mm.write(0xfffc, b"abcd").unwrap();
        let report = mm.memory_report();
        report.bind_read_waker(Arc::new(|_| {}));
        let signal = IoSignal::new(1, Arc::downgrade(&wake));
        let request = mm
            .transfer_target()
            .submit(0xfffc, write, b"EFGHIJKL".to_vec(), signal.clone())
            .unwrap();
        assert!(mm.activate_proc_reads());
        assert!(signal.ready());
        assert!(
            !request.ready(),
            "deferred remote page completed a four-byte prefix"
        );
        assert!(!report.has_requested_reads());
        assert!(request.take().is_none());
        signal.reset();
        let TransferProgress::Page(wait) = request.progress() else {
            panic!("missing target dependency")
        };
        let _subscriptions = wait.subscribe(&signal);
        assert!(!wait.ready());
        assert!(matches!(request.progress(), TransferProgress::Page(_)));
        assert!(!report.has_requested_reads());
        mm.write(0xfffc, b"1234").unwrap();
        page.complete(Ok(Arc::new(SharedPage::new([7; PAGE_SIZE as usize]))));
        assert!(signal.ready() && wait.ready());
        signal.reset();
        assert!(matches!(request.progress(), TransferProgress::Pending));
        assert!(report.has_requested_reads());
        assert!(matches!(request.progress(), TransferProgress::Pending));
        assert!(mm.activate_proc_reads());
        assert!(signal.ready() && request.ready());
        let TransferProgress::Complete(Ok(bytes)) = request.progress() else {
            panic!("missing transfer result")
        };
        if write {
            assert_eq!(mm.read_array::<8>(0xfffc).unwrap(), *b"1234IJKL");
            assert_eq!(bytes, b"EFGHIJKL");
        } else {
            assert_eq!(bytes, [97, 98, 99, 100, 7, 7, 7, 7]);
        }
        assert!(!report.has_requested_reads());
        assert!(request.take().is_none());
    }
}

#[test]
fn target_transfer_retires_or_cancels_without_requiring_page_completion() {
    struct Wake;
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let wake: Arc<dyn IoWake> = Arc::new(Wake);
    for (offset, cancel, early) in [
        (0, false, false),
        (4, false, false),
        (4, false, true),
        (4, true, false),
    ] {
        let page = Deferred::new();
        let mut mm = mapping(&page);
        mm.map(0xf000, PAGE_SIZE, Permissions::RW).unwrap();
        let report = mm.memory_report();
        report.bind_read_waker(Arc::new(|_| {}));
        let signal = IoSignal::new(1, Arc::downgrade(&wake));
        let request = mm
            .transfer_target()
            .submit(0x10000 - offset, true, b"ABCDEFGH".to_vec(), signal.clone())
            .unwrap();
        assert!(mm.activate_proc_reads());
        signal.reset();
        if early {
            mm.retire_memory_report();
        }
        if !early {
            let TransferProgress::Page(wait) = request.progress() else {
                panic!("expected target page wait")
            };
            let subscriptions = wait.subscribe(&signal);
            assert!(!wait.ready());
            if cancel {
                drop(subscriptions);
                drop(request);
                page.complete(Ok(Arc::new(SharedPage::new([7; PAGE_SIZE as usize]))));
                assert!(!signal.ready());
                assert!(!report.has_requested_reads());
                assert_eq!(mm.read_array::<4>(0x10000).unwrap(), [7; 4]);
                continue;
            }
            mm.retire_memory_report();
            assert!(signal.ready() && wait.ready());
        }
        assert!(!page.wait.ready());
        let TransferProgress::Complete(result) = request.progress() else {
            panic!("retirement did not release transfer")
        };
        if offset == 0 {
            assert_eq!(result, Err(TransferError::Retired));
        } else {
            assert_eq!(result, Ok(b"ABCD".to_vec()));
        }
        assert!(!report.has_requested_reads());
    }
}

fn resolve_file(
    mm: &Mm,
    address: u64,
    access: Option<Access>,
) -> Result<Option<crate::anonymous::Physical>, MemoryError> {
    let read = mm.read_root().ok().unwrap();
    let Some(crate::anonymous::FaultPage::Explicit(slot, index)) =
        read.fault_page(address, access)?
    else {
        panic!("expected original explicit mapping")
    };
    index.fault_slot(mm, slot, address, access)
}

#[test]
fn original_file_fault_retains_one_allocation_through_load_write_and_join() {
    use core::sync::atomic::Ordering::Relaxed;
    for shared in [false, true] {
        let file = Deferred::new();
        let mut memory = Memory::default();
        let base = 0x10000;
        memory
            .map_backed(
                base,
                vec![Arc::new(Backing(file.clone()))],
                shared,
                Permissions::RW,
                false,
            )
            .unwrap();
        memory.prepare_hardware().unwrap();
        assert!(memory.owner.software_cache.is_none());
        let mm = memory.owner.mm.clone();
        assert!(resolve_file(&mm, base, None).unwrap().is_none());
        assert_eq!(file.loads.load(Relaxed), 0);
        for offset in [3, 9] {
            let error = resolve_file(&mm, base + offset, Some(Access::Read))
                .err()
                .unwrap();
            pending(error, &file, base + offset);
            assert_eq!(memory.resident_bytes(), 0);
        }
        let original = Arc::new(SharedPage::new([3; PAGE_SIZE as usize]));
        file.complete(Ok(original.clone()));
        // A completed read may still share the file, including on a
        // writable private mapping. The first write goes through the
        // same admission and COW protocol as a real kernel copy.
        let first = resolve_file(&mm, base + 7, Some(Access::Read))
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&first.bytes, &original));
        assert_eq!(first.borrowed_file(), !shared);
        let task = memory.attach_hardware().unwrap();
        let page = task.writable(&mm.hosted_root(), base + 7).unwrap();
        drop(task);
        assert_eq!(Arc::ptr_eq(&page.bytes, &original), shared);
        let peer = resolve_file(&mm, base, None).unwrap().unwrap();
        assert!(Arc::ptr_eq(&page.bytes, &peer.bytes));
        assert_eq!(file.loads.load(Relaxed), 3);
        page.charge().admit_access(Access::Write).unwrap();
        page.token(&mm).unwrap().mark(&mm, None).unwrap();
        page.bytes.copy_write(7, &[8]);
        memory.publish_writes(false).unwrap();
        assert!(memory.owner.software_cache.is_none());
        assert_eq!(memory.read_array::<1>(base + 7).unwrap(), [8]);
        assert_eq!(original.snapshot()[7], if shared { 8 } else { 3 });
        let again = resolve_file(&mm, base, Some(Access::Read))
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&page.bytes, &again.bytes));
    }
}

#[test]
fn replacing_a_deferred_generation_retires_its_bytes_without_mutating_old_loans() {
    let file = Deferred::new();
    let mut memory = mapping(&file);
    memory.prepare_hardware().unwrap();
    let mm = memory.owner.mm.clone();
    let base = 0x10000;
    file.complete(Ok(Arc::new(SharedPage::new([4; PAGE_SIZE as usize]))));
    let old = resolve_file(&mm, base, Some(Access::Read))
        .unwrap()
        .unwrap();
    *file.result.lock().unwrap() = Some(Err(MemoryError::Bus(0)));
    file.generation
        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        resolve_file(&mm, base + 11, Some(Access::Read)).err(),
        Some(MemoryError::Bus(base + 11))
    );
    *file.result.lock().unwrap() = Some(Ok(Arc::new(SharedPage::new([9; PAGE_SIZE as usize]))));
    let new = resolve_file(&mm, base, Some(Access::Read))
        .unwrap()
        .unwrap();
    assert!(!Arc::ptr_eq(&new.bytes, &old.bytes));
    assert_eq!(old.bytes.snapshot()[1], 4);
    assert_eq!(new.bytes.snapshot()[1], 9);
}

#[test]
fn aliases_observe_deferred_code_before_or_after_first_load_and_release_it() {
    use crate::CpuMemory;
    for loaded in [true, false] {
        let file = Deferred::new();
        let mut memory = mapping(&file);
        let bytes = Arc::new(SharedPage::new([5; PAGE_SIZE as usize]));
        file.complete(Ok(bytes.clone()));
        if loaded {
            memory.prepare_hardware().unwrap();
            let page = resolve_file(&memory.owner.mm, 0x10000, Some(Access::Read))
                .unwrap()
                .unwrap();
            assert!(Arc::ptr_eq(&bytes, &page.bytes));
        }
        memory
            .map_backed(
                0x20000,
                vec![Arc::new(Backing(file.clone()))],
                true,
                Permissions::RX,
                false,
            )
            .unwrap();
        let mut registry = crate::parallel::Registry::default();
        let view = memory.parallel_view(&mut registry).unwrap();
        let page = resolve_file(&memory.owner.mm, 0x10000, Some(Access::Write))
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&bytes, &page.bytes));
        assert!(bytes.observed_code());
        assert_eq!(view.read_array::<1>(0x20000).unwrap(), [5]);
        assert_eq!(file.loads.load(core::sync::atomic::Ordering::Relaxed), 1);
        drop((view, memory, registry));
        assert!(!bytes.observed_code());
    }
}

#[test]
fn racing_first_private_file_reads_and_stores_resolve_one_winner_per_mapping() {
    let file = Deferred::new();
    let original = Arc::new(SharedPage::new([6; PAGE_SIZE as usize]));
    file.complete(Ok(original.clone()));
    let mut memory = Memory::default();
    for base in [0x10000, 0x20000, 0x30000, 0x40000] {
        memory
            .map_backed(
                base,
                vec![Arc::new(Backing(file.clone()))],
                false,
                Permissions::RW,
                false,
            )
            .unwrap();
    }
    memory.prepare_hardware().unwrap();
    let mm = &memory.owner.mm;
    let mut task = memory.attach_hardware().unwrap();
    let next = resolve_file(mm, 0x40000, Some(Access::Write))
        .unwrap()
        .unwrap();
    // Force each possible first fault in addition to the unordered race.
    for (base, initial) in [
        (0x10000, None),
        (0x20000, Some(Access::Read)),
        (0x30000, Some(Access::Write)),
    ] {
        if let Some(access) = initial {
            let p = resolve_file(mm, base, Some(access)).unwrap().unwrap();
            assert_eq!(p.borrowed_file(), access == Access::Read);
        }
        let gate = std::sync::Barrier::new(8);
        let winner = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|i| {
                    let gate = &gate;
                    scope.spawn(move || {
                        gate.wait();
                        let access = if i % 2 == 0 {
                            Access::Read
                        } else {
                            Access::Write
                        };
                        resolve_file(mm, base + i, Some(access))
                            .unwrap()
                            .unwrap()
                            .bytes
                    })
                })
                .collect();
            let mut pages = workers.into_iter().map(|worker| worker.join().unwrap());
            let winner = pages.next().unwrap();
            assert!(pages.all(|p| Arc::ptr_eq(&winner, &p)));
            winner
        });
        // A fault lookup returns the winning source. A borrowed source
        // cannot grant a store, even when requested by a racing writer.
        let source = resolve_file(mm, base, Some(Access::Write))
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&source.bytes, &winner));
        if source.borrowed_file() {
            assert!(Arc::ptr_eq(&original, &winner));
            assert!(!source.writable());
            assert!(matches!(source.token(mm), Err(MemoryError::InvalidRange)));
        }
        task.write(base, &[99]).unwrap();
        let written = resolve_file(mm, base, None).unwrap().unwrap();
        assert_eq!(
            Arc::ptr_eq(&winner, &written.bytes),
            !source.borrowed_file()
        );
        assert!(!Arc::ptr_eq(&written.bytes, &original));
        assert!(!Arc::ptr_eq(&written.bytes, &next.bytes));
        assert_eq!(written.bytes.snapshot()[0], 99);
        assert_eq!(original.snapshot()[0], 6);
        assert_eq!(next.bytes.snapshot()[0], 6);
    }
}

#[test]
fn a_detached_file_pte_obeys_protection_truncation_and_regrowth() {
    use core::sync::atomic::Ordering::Relaxed;
    let file = Deferred::new();
    let mut memory = Memory::default();
    let base = 0x10000;
    memory
        .map_backed(
            base,
            vec![Arc::new(Backing(file.clone()))],
            false,
            Permissions::RW,
            false,
        )
        .unwrap();
    file.complete(Ok(Arc::new(SharedPage::new([5; PAGE_SIZE as usize]))));
    memory.prepare_hardware().unwrap();
    let mm = memory.owner.mm.clone();
    let page = resolve_file(&mm, base, Some(Access::Write))
        .unwrap()
        .unwrap();
    page.charge().admit_access(Access::Write).unwrap();
    let writer = page.token(&mm).unwrap();
    writer.mark(&mm, None).unwrap();
    page.bytes.copy_write(11, &[99]);
    memory.publish_writes(false).unwrap();
    memory.protect(base, PAGE_SIZE, Permissions::R).unwrap();
    memory.prepare_hardware().unwrap();
    assert_eq!(writer.validate(&mm), Err(MemoryError::InvalidRange));
    assert_eq!(
        resolve_file(&mm, base + 11, Some(Access::Read))
            .unwrap()
            .unwrap()
            .bytes
            .snapshot()[11],
        99
    );
    file.truncated.store(true, Relaxed);
    assert_eq!(
        resolve_file(&mm, base + 11, Some(Access::Write)).err(),
        Some(MemoryError::Permission {
            address: base + 11,
            access: Access::Write
        })
    );
    assert_eq!(
        resolve_file(&mm, base + 11, Some(Access::Read)).err(),
        Some(MemoryError::Bus(base + 11))
    );
    *file.result.lock().unwrap() = Some(Ok(Arc::new(SharedPage::new([37; PAGE_SIZE as usize]))));
    file.generation.fetch_add(1, Relaxed);
    file.truncated.store(false, Relaxed);
    crate::backing_invalidated();
    memory.prepare_hardware().unwrap();
    let replacement = resolve_file(&mm, base + 11, Some(Access::Read))
        .unwrap()
        .unwrap();
    assert_eq!(replacement.bytes.snapshot()[11], 37);
    assert_eq!(page.bytes.snapshot()[11], 99);
    assert!(memory.owner.software_cache.is_none());
}
