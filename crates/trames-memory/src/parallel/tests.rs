// SPDX-License-Identifier: GPL-3.0-or-later
//! Cross-model source, sharing, reservation and epoch regressions.
#[test]
fn cold_task_access_rechecks_the_original_mapping_after_the_last_borrow() {
    use super::*;
    use crate::TaskAccess;
    let mut memory = Memory::default();
    let mut registry = Registry::default();
    memory.map(PAGE_SIZE, PAGE_SIZE, Permissions::RW).unwrap();
    let mut original = View::acquire(&mut memory, &mut registry).unwrap().unwrap();
    original.write_array(PAGE_SIZE, [13]).unwrap();
    let sibling = View::acquire(&mut memory, &mut registry).unwrap().unwrap();
    assert_eq!(sibling.read_array::<1>(PAGE_SIZE).unwrap(), [13]);
    drop((original, sibling));
    memory.publish_joined().unwrap();
    memory
        .protect(PAGE_SIZE, PAGE_SIZE, Permissions::R)
        .unwrap();
    let mut cold = View::acquire(&mut memory, &mut registry).unwrap().unwrap();
    assert!(matches!(
        cold.write_array(PAGE_SIZE, [21]),
        Err(MemoryError::Permission {
            access: Access::Write,
            ..
        })
    ));
    assert_eq!(cold.read_array::<1>(PAGE_SIZE).unwrap(), [13]);
    drop(cold);
    memory.unmap(PAGE_SIZE, PAGE_SIZE).unwrap();
    memory.map(PAGE_SIZE, PAGE_SIZE, Permissions::RW).unwrap();
    let mut replacement = View::acquire(&mut memory, &mut registry).unwrap().unwrap();
    assert_eq!(replacement.read_array::<1>(PAGE_SIZE).unwrap(), [0]);
    replacement.write_array(PAGE_SIZE, [29]).unwrap();
    drop(replacement);
    memory.publish_joined().unwrap();
    assert_eq!(memory.read_array::<1>(PAGE_SIZE).unwrap(), [29]);
}

#[test]
fn active_users_pin_the_original_mm_but_retained_generation_does_not() {
    use super::*;
    struct Root(AtomicU64);
    impl ExecutionState for Root {
        fn invalidate_instructions(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    let mut original = Memory::default();
    let root = original
        .get_or_init_execution_state(|| Ok(Arc::new(Root(AtomicU64::new(0)))))
        .unwrap();
    let weak = Arc::downgrade(&root);
    let mut registry = Registry::default();
    let mut peer = original.share();
    let mut first = original.parallel_view(&mut registry).unwrap();
    let second = peer.parallel_view(&mut registry).unwrap();
    assert!(core::ptr::eq(first.mm(), second.mm()));
    let cache = first.snapshot.clone();
    let identity = first.mm().identity;
    let mut child = peer.try_fork().unwrap();
    let private = child.parallel_view(&mut registry).unwrap();
    assert_ne!(identity, private.mm().identity);
    assert!(private.mm().execution_state::<Root>().is_none());
    assert!(Arc::ptr_eq(
        &root,
        &peer
            .get_or_init_execution_state::<Root>(|| unreachable!())
            .unwrap()
    ));
    original.invalidate_instruction_cache();
    first.invalidate_instruction_cache();
    assert_eq!(root.0.load(Ordering::Relaxed), 2);
    assert_eq!(second.mm().ic_epoch.load(Ordering::Acquire), 2);
    assert_eq!(private.mm().ic_epoch.load(Ordering::Acquire), 0);
    drop((root, peer, original, first));
    assert!(weak.upgrade().is_some());
    drop(second);
    assert!(weak.upgrade().is_none());
    assert!(cache.users.sole());
}

#[test]
fn binding_failure_preserves_the_old_mm_and_its_pending_bytes() {
    use super::*;
    struct Old;
    struct Next;
    impl ExecutionState for Old {
        fn invalidate_instructions(&self) {}
    }
    impl ExecutionState for Next {
        fn invalidate_instructions(&self) {}
    }
    let mut owner = Memory::default();
    owner.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    let before = owner
        .get_or_init_execution_state(|| Ok(Arc::new(Old)))
        .unwrap();
    let mut actor = owner.parallel_view(&mut Registry::default()).unwrap();
    actor.write_array(0x4000, [9; 8]).unwrap();
    let cache = actor.snapshot.clone();
    assert!(matches!(
        owner.get_or_init_execution_state::<Next>(|| unreachable!()),
        Err(MemoryError::BackingIo(95))
    ));
    assert!(Arc::ptr_eq(
        &before,
        &actor.mm().execution_state::<Old>().unwrap()
    ));
    drop(actor);
    assert!(matches!(
        owner.get_or_init_execution_state::<Next>(|| Err(MemoryError::Limit)),
        Err(MemoryError::Limit)
    ));
    assert!(Arc::ptr_eq(
        &before,
        &owner.execution_state::<Old>().unwrap()
    ));
    let weak = Arc::downgrade(&before);
    drop(before);
    let after = owner
        .get_or_init_execution_state(|| Ok(Arc::new(Next)))
        .unwrap();
    assert!(weak.upgrade().is_none());
    assert_eq!(owner.read_array::<8>(0x4000), Ok([9; 8]));
    let next = owner.parallel_view(&mut Registry::default()).unwrap();
    assert!(Arc::ptr_eq(
        &after,
        &next.mm().execution_state::<Next>().unwrap()
    ));
    assert!(!Arc::ptr_eq(&cache, &next.snapshot));
}

#[test]
fn refreshing_unreached_deferred_pages_preserves_shared_and_private_sources() {
    use super::*;
    struct Source(Arc<SharedPage>);
    impl PageSource for Source {
        fn load(&self) -> Result<Arc<SharedPage>, MemoryError> {
            Ok(self.0.clone())
        }
    }
    for private in [false, true] {
        let source = Arc::new(SharedPage::new([7; PAGE_SIZE as usize]));
        let page = ConcurrentPage::deferred(
            1,
            crate::backing::FileFault::new(
                crate::backing::FileInput::Page(Arc::new(Source(source.clone()))),
                private,
            ),
            Arc::default(),
        );
        assert!(page.mutable().is_none());
        page.refresh(&[9; PAGE_SIZE as usize]).unwrap();
        assert_eq!(Arc::ptr_eq(page.mutable().unwrap(), &source), !private);
        assert_eq!(page.mutable().unwrap().lock(0, 1).read(0, 1), [9]);
        assert_eq!(source.lock(0, 1).read(0, 1), [if private { 7 } else { 9 }]);
    }
    struct Failed;
    impl PageSource for Failed {
        fn load(&self) -> Result<Arc<SharedPage>, MemoryError> {
            Err(MemoryError::BackingIo(5))
        }
    }
    let page = ConcurrentPage::deferred(
        2,
        crate::backing::FileFault::new(crate::backing::FileInput::Page(Arc::new(Failed)), false),
        Arc::default(),
    );
    assert_eq!(
        page.refresh(&[0; PAGE_SIZE as usize]),
        Err(MemoryError::BackingIo(5))
    );
    assert!(page.mutable().is_none());
}
use super::*;
use std::sync::Barrier;

#[test]
fn cached_hardware_metadata_keeps_live_residency_and_fresh_epoch_permissions() {
    let mut m = Memory::new(ADDRESS_LIMIT as usize);
    m.map(0x1000000, 512 * PAGE_SIZE, Permissions::RW).unwrap();
    m.prepare_hardware().unwrap();
    let mut registry = Registry::default();
    registry.use_fastmem();
    let mut a = m.parallel_view(&mut registry).unwrap();
    a.enable_fastmem();
    let mut b = a.clone();
    let before = a.hardware_page_info(0x1000000).unwrap();
    assert!(!before.writable);
    b.write(0x1000000, b"native peer").unwrap();
    let after = a.hardware_page_info(0x1000000).unwrap();
    assert!(after.writable);
    assert_eq!(before.storage_id, after.storage_id);
    assert_eq!(a.read_array::<11>(0x1000000).unwrap(), *b"native peer");
    drop(a);
    drop(b);
    m.publish_joined().unwrap();
    m.protect(0x1000000, PAGE_SIZE, Permissions::R).unwrap();
    let mut a = m.parallel_view(&mut registry).unwrap();
    a.enable_fastmem();
    let info = a.hardware_page_info(0x1000000).unwrap();
    assert_eq!(info.permissions, Permissions::R);
    assert!(!info.writable);
    assert!(matches!(
        a.write(0x1000000, b"x"),
        Err(MemoryError::Permission { .. })
    ));
}
#[test]
fn hardware_metadata_sees_live_additions_without_populating_the_page() {
    let mut m = Memory::new(ADDRESS_LIMIT as usize);
    m.map(0x1000000, 512 * PAGE_SIZE, Permissions::RW).unwrap();
    m.prepare_hardware().unwrap();
    let mut registry = Registry::default();
    registry.use_fastmem();
    let mut view = m.parallel_view(&mut registry).unwrap();
    view.enable_fastmem();
    let next = 0x1200000;
    assert!(!view
        .mm()
        .read_root()
        .ok()
        .unwrap()
        .has_mapping_in(next, next + PAGE_SIZE));
    m.map_anonymous_live(next, 512 * PAGE_SIZE).unwrap();
    assert!(view
        .mm()
        .read_root()
        .ok()
        .unwrap()
        .has_mapping_in(next, next + PAGE_SIZE));
    let reached = view.hardware_page_info(next).unwrap();
    for _ in 0..100 {
        assert_eq!(
            view.hardware_page_info(next).unwrap().storage_id,
            reached.storage_id
        );
        assert!(view.retained_hardware_page(next).is_none());
    }
    assert_eq!(m.resident_bytes(), 0);
}

#[test]
#[ignore = "fixed-work metadata contention diagnostic, not a timing gate"]
fn hardware_metadata_contention_probe() {
    let cpus: usize = std::env::var("TRAMES_PROBE_CPUS")
        .unwrap_or("12".into())
        .parse()
        .unwrap();
    let rounds: u64 = std::env::var("TRAMES_PROBE_ROUNDS")
        .unwrap_or("200000".into())
        .parse()
        .unwrap();
    let mut memory = Memory::new(ADDRESS_LIMIT as usize);
    memory
        .map(0x1000000, 512 * PAGE_SIZE, Permissions::RW)
        .unwrap();
    memory.prepare_hardware().unwrap();
    let mut registry = Registry::default();
    registry.use_fastmem();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    view.enable_fastmem();
    let barrier = Arc::new(Barrier::new(cpus + 1));
    let mut workers = Vec::new();
    for id in 0..cpus {
        let view = view.clone();
        let barrier = barrier.clone();
        workers.push(std::thread::spawn(move || {
            barrier.wait();
            let mut sum = 0;
            for i in 0..rounds {
                let address =
                    core::hint::black_box(0x1000000 + ((i + id as u64 * 17) % 512) * PAGE_SIZE);
                let info = view.hardware_page_info(address).unwrap();
                assert!(view.retained_hardware_page(address).is_none());
                let again = view.hardware_page_info(address).unwrap();
                assert_eq!(info.storage_id, again.storage_id);
                assert_eq!(info.permissions, Permissions::RW);
                assert!(!info.writable);
                assert!(view
                    .mm()
                    .read_root()
                    .ok()
                    .unwrap()
                    .has_mapping_in(address, address + PAGE_SIZE));
                sum += u64::from(info.permissions.read) + u64::from(again.permissions.write);
            }
            sum
        }));
    }
    barrier.wait();
    let began = trames_shared::time::Instant::now();
    let sum: u64 = workers.into_iter().map(|w| w.join().unwrap()).sum();
    assert_eq!(sum, cpus as u64 * rounds * 2);
    assert_eq!(memory.resident_bytes(), 0);
    std::println!(
        "metadata_probe cpus={cpus} rounds={rounds} elapsed_us={} checksum={sum}",
        began.elapsed().as_micros()
    );
}

#[test]
fn hardware_admission_accepts_canonical_pins_and_retained_unmapped_bytes() {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE * 2, Permissions::RW).unwrap();
    memory.prepare_hardware().unwrap();

    let pin = memory.pin_rw(0x1000, 16).unwrap();
    memory.prepare_hardware().unwrap();
    pin.write(0, b"live").unwrap();
    assert_eq!(memory.read_array::<4>(0x1000).unwrap(), *b"live");
    drop(pin);
    // The weak registration remains, but no byte actor owns the old pin.
    memory.prepare_hardware().unwrap();

    let pin = memory.pin_rw(0x2000, 16).unwrap();
    memory.unmap(0x2000, PAGE_SIZE).unwrap();
    // An exported buffer can outlive its mapping without excluding an
    // unrelated hardware address space from execution.
    memory.prepare_hardware().unwrap();
    pin.write(0, b"retained").unwrap();
    assert_eq!(pin.read(0, 8).unwrap(), b"retained");
}

#[test]
fn sparse_publication_survives_frame_reuse_and_repeated_worker_epochs() {
    let mut memory = Memory::default();
    memory
        .map(0x1000, PAGE_SIZE * 257, Permissions::RW)
        .unwrap();
    // Reuse a low root-frame index for a high virtual address; publication
    // must not confuse virtual table order with stable frame indices.
    memory.unmap(0x2000, PAGE_SIZE).unwrap();
    memory.map(0x400000, PAGE_SIZE, Permissions::RW).unwrap();
    let mut registry = Registry::default();
    let addresses = [0x1000, 0x41000, 0x81000, 0x101000, 0x400000];
    for epoch in 1..=3u64 {
        let view = memory.parallel_view(&mut registry).unwrap();
        let mut threads = Vec::new();
        for address in addresses {
            let mut view = view.clone();
            threads.push(std::thread::spawn(move || {
                view.write_array(address, epoch.to_le_bytes()).unwrap();
            }));
        }
        for thread in threads {
            thread.join().unwrap();
        }
        drop(view);
        memory.publish_joined().unwrap();
        memory.publish_joined().unwrap();
        for address in addresses {
            assert_eq!(memory.read_u64(address).unwrap(), epoch);
        }
        assert_eq!(memory.read_u64(0x5000).unwrap(), 0);
    }
}

#[test]
fn retained_views_publish_after_an_unrelated_backing_epoch_refresh() {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE * 2, Permissions::RW).unwrap();
    let mut registry = Registry::default();
    let mut earlier = memory.parallel_view(&mut registry).unwrap();
    backing_changed();
    let mut later = memory.parallel_view(&mut registry).unwrap();
    earlier.write_array(0x1000, 7u64.to_le_bytes()).unwrap();
    later.write_array(0x2000, 9u64.to_le_bytes()).unwrap();
    drop((earlier, later));
    memory.publish_joined().unwrap();
    assert_eq!(memory.read_u64(0x1000).unwrap(), 7);
    assert_eq!(memory.read_u64(0x2000).unwrap(), 9);
}

#[test]
fn commit_coalesces_dirty_runs_and_preserves_clean_backing_alias_holes() {
    struct Backing {
        bytes: std::sync::Mutex<[u8; 4096]>,
        writes: std::sync::Mutex<Vec<(usize, usize)>>,
        version: AtomicU64,
        identity: u64,
        fail_once: core::sync::atomic::AtomicBool,
    }
    impl PageBacking for Backing {
        fn parallel_key(&self) -> Option<(u64, u64)> {
            Some((self.identity, 0))
        }
        fn check(&self, _: u64) -> Result<(), MemoryError> {
            Ok(())
        }
        fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
            out.copy_from_slice(&self.bytes.lock().unwrap()[offset..offset + out.len()]);
            Ok(())
        }
        fn write(&self, offset: usize, input: &[u8]) -> Result<(), MemoryError> {
            if self.fail_once.swap(false, Ordering::Relaxed) {
                return Err(MemoryError::BackingIo(5));
            }
            self.bytes.lock().unwrap()[offset..offset + input.len()].copy_from_slice(input);
            self.writes.lock().unwrap().push((offset, input.len()));
            self.version.fetch_add(1, Ordering::Relaxed);
            backing_changed();
            Ok(())
        }
        fn native_resident(&self) -> bool {
            true
        }
        fn sync(&self) -> Result<(), MemoryError> {
            Ok(())
        }
        fn version(&self) -> u64 {
            self.version.load(Ordering::Relaxed)
        }
        fn writable(&self) -> bool {
            true
        }
        fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
            Err(MemoryError::InvalidRange)
        }
    }
    let object = Arc::new(Backing {
        bytes: std::sync::Mutex::new([0; 4096]),
        writes: std::sync::Mutex::new(Vec::new()),
        version: AtomicU64::new(0),
        identity: new_backing_identity(),
        fail_once: core::sync::atomic::AtomicBool::new(false),
    });
    let mut memory = Memory::default();
    memory
        .map_backed(0x1000, vec![object.clone()], true, Permissions::RW, false)
        .unwrap();
    memory
        .map_backed(0x3000, vec![object.clone()], true, Permissions::RW, false)
        .unwrap();
    let mut registry = Registry::default();
    let mut hardware = memory.parallel_view(&mut registry).unwrap();
    hardware.enable_fastmem();
    // SAFETY: this isolated legacy backing has no native aliases or actors.
    // It cannot export canonical shared bytes; no shadow may be published.
    assert!(matches!(
        unsafe {
            hardware.export_hardware_page(0x1000, Access::Write, |_| {
                panic!("legacy shared shadow must not allocate")
            })
        },
        Err(MemoryError::BackingIo(95))
    ));
    drop(hardware);
    let mut view = memory.parallel_view(&mut registry).unwrap();
    view.fill_with(0x1000, 4096, |b| b.fill(1)).unwrap();
    drop(view);
    memory.publish_joined().unwrap();
    assert_eq!(*object.writes.lock().unwrap(), [(0, 4096)]);
    object.writes.lock().unwrap().clear();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    view.fill_with(0x3000, 64, |b| b.fill(7)).unwrap();
    view.fill_with(0x3080, 64, |b| b.fill(8)).unwrap();
    drop(view);
    // An independent backing alias can change a clean hole. Commit must
    // retain it instead of publishing the old snapshot's whole page.
    object.write(64, &[9; 64]).unwrap();
    object.writes.lock().unwrap().clear();
    memory.publish_joined().unwrap();
    assert_eq!(*object.writes.lock().unwrap(), [(0, 64), (128, 64)]);
    assert_eq!(memory.read_array::<64>(0x1000).unwrap(), [7; 64]);
    assert_eq!(memory.read_array::<64>(0x1040).unwrap(), [9; 64]);
    assert_eq!(memory.read_array::<64>(0x1080).unwrap(), [8; 64]);
    object.writes.lock().unwrap().clear();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    view.fill_with(0x1000, 128, |b| b.fill(2)).unwrap();
    drop(view);
    memory.publish_joined().unwrap();
    assert_eq!(*object.writes.lock().unwrap(), [(0, 128)]);
    // A transient persistence failure must keep uncommitted fragments.
    let mut view = memory.parallel_view(&mut registry).unwrap();
    view.write_array(0x3020, 42u64.to_le_bytes()).unwrap();
    drop(view);
    object.fail_once.store(true, Ordering::Relaxed);
    assert_eq!(memory.publish_joined(), Err(MemoryError::BackingIo(5)));
    assert!(memory.current_parallel_view().is_none());
    assert!(memory.parallel_view(&mut registry).is_none());
    drop(memory.owner.software_cache.take().unwrap());
    assert!(memory.owner.software_cache.is_none());
    // A replacement projection must not copy the old bytes over a
    // failed temporary writer. Only an explicit retry can report I/O.
    assert!(memory.parallel_view(&mut Registry::default()).is_none());
    assert!(memory.owner.software_cache.is_none());
    object.fail_once.store(true, Ordering::Relaxed);
    assert_eq!(memory.publish_joined(), Err(MemoryError::BackingIo(5)));
    memory.publish_joined().unwrap();
    assert_eq!(memory.read_u64(0x1020).unwrap(), 42);
    // The dispatched wrapper can retire while a blocked, undispatched
    // CLONE_VM task still owns this exact graph. Weak cohort custody must
    // publish its legacy backing without adding an owner or retaining RAM.
    let peer = memory.share();
    let root = memory.shared_root().unwrap();
    assert_eq!(memory.coordinator_ownership().1, 2);
    let mut view = memory.parallel_view(&mut registry).unwrap();
    view.write_array(0x3020, 99u64.to_le_bytes()).unwrap();
    drop(view);
    drop(memory);
    assert_eq!(peer.coordinator_ownership().1, 1);
    root.publish_joined().unwrap();
    assert_eq!(peer.read_u64(0x1020).unwrap(), 99);
    assert_eq!(
        u64::from_le_bytes(object.bytes.lock().unwrap()[32..40].try_into().unwrap()),
        99
    );
    drop(peer);
    assert!(root.0.upgrade().is_none());
}
#[test]
fn immutable_code_ignores_unrelated_live_code_epochs() {
    let mut immutable = Memory::default();
    immutable.map(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    let mut mutable = Memory::default();
    mutable
        .map(
            0x1000,
            PAGE_SIZE,
            Permissions {
                execute: true,
                ..Permissions::RW
            },
        )
        .unwrap();
    let mut registry = Registry::default();
    let mut a = immutable.parallel_view(&mut registry).unwrap();
    let mut b = mutable.parallel_view(&mut registry).unwrap();
    assert!(!a.snapshot.dynamic_code);
    assert!(b.snapshot.dynamic_code);
    let before = a.instruction_identity();
    let mutable_before = b.instruction_identity();
    b.write_array(0x1000, 0xd503201fu32.to_le_bytes()).unwrap();
    assert_eq!(a.instruction_identity(), before);
    assert_ne!(b.instruction_identity(), mutable_before);
    let mutable_after = b.instruction_identity();
    a.invalidate_instruction_cache();
    assert_ne!(a.instruction_identity(), before);
    assert_eq!(
        b.instruction_identity(),
        mutable_after,
        "IC publication belongs to its address space"
    );
}
#[test]
fn racing_rmw_and_shared_vm_publish_every_increment() {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    let mut sibling = memory.share();
    let mut registry = Registry::default();
    let start = Arc::new(Barrier::new(4));
    let mut workers = Vec::new();
    for _ in 0..4 {
        let mut view = sibling.parallel_view(&mut registry).unwrap();
        let start = start.clone();
        workers.push(std::thread::spawn(move || {
            start.wait();
            for _ in 0..10000 {
                view.atomic_update(0x1000, 8, |data| {
                    let n = u64::from_le_bytes(data.try_into().unwrap());
                    data.copy_from_slice(&(n + 1).to_le_bytes());
                    ((), true)
                })
                .unwrap();
            }
        }));
    }
    for worker in workers {
        worker.join().unwrap();
    }
    memory.publish_joined().unwrap();
    assert_eq!(memory.read_u64(0x1000).unwrap(), 40000);
    assert_eq!(sibling.read_u64(0x1000).unwrap(), 40000);
}
#[test]
fn exclusives_detect_aba_but_allow_an_unrelated_granule() {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    let mut registry = Registry::default();
    let mut a = memory.parallel_view(&mut registry).unwrap();
    let mut b = memory.parallel_view(&mut registry).unwrap();
    let mut old = [0; 8];
    let token = a.exclusive_read(0x1000, &mut old).unwrap();
    b.write_array(0x1000, 1u64.to_le_bytes()).unwrap();
    b.write_array(0x1000, 0u64.to_le_bytes()).unwrap();
    assert!(!a
        .exclusive_write(0x1000, &2u64.to_le_bytes(), Some(token))
        .unwrap());
    let token = a.exclusive_read(0x1000, &mut old).unwrap();
    b.write_array(0x1020, 3u64.to_le_bytes()).unwrap();
    assert!(a
        .exclusive_write(0x1000, &2u64.to_le_bytes(), Some(token))
        .unwrap());
    memory.publish_joined().unwrap();
    assert_eq!(memory.read_u64(0x1000).unwrap(), 2);
    assert_eq!(memory.read_u64(0x1020).unwrap(), 3);
}
#[test]
fn coordinator_aba_and_native_stores_invalidate_a_worker_reservation() {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    let mut registry = Registry::default();
    let mut a = memory.parallel_view(&mut registry).unwrap();
    let mut old = [0; 8];
    let token = a.exclusive_read(0x1000, &mut old).unwrap();
    drop(a);
    memory.write_array(0x1000, 1u64.to_le_bytes()).unwrap();
    memory.write_array(0x1000, 0u64.to_le_bytes()).unwrap();
    let mut a = memory.parallel_view(&mut registry).unwrap();
    assert!(!a
        .exclusive_write(0x1000, &2u64.to_le_bytes(), Some(token))
        .unwrap());
    let token = a.exclusive_read(0x1000, &mut old).unwrap();
    drop(a);
    memory.fill_with(0x1000, 8, |bytes| bytes.fill(0)).unwrap();
    let mut a = memory.parallel_view(&mut registry).unwrap();
    assert!(!a
        .exclusive_write(0x1000, &2u64.to_le_bytes(), Some(token))
        .unwrap());
}
#[test]
fn remapping_changes_reservation_identity_and_cross_page_faults_have_no_effect() {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    memory.map(0x2000, PAGE_SIZE, Permissions::R).unwrap();
    let mut registry = Registry::default();
    let mut a = memory.parallel_view(&mut registry).unwrap();
    let mut bytes = [0; 8];
    let token = a.exclusive_read(0x1000, &mut bytes).unwrap();
    assert!(matches!(
        a.write(0x1fff, &[1, 2]),
        Err(MemoryError::Permission { .. })
    ));
    assert_eq!(a.read_array::<1>(0x1fff).unwrap(), [0]);
    drop(a);
    memory.unmap(0x1000, PAGE_SIZE).unwrap();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    let mut a = memory.parallel_view(&mut registry).unwrap();
    assert!(!a
        .exclusive_write(0x1000, &1u64.to_le_bytes(), Some(token))
        .unwrap());
}
#[test]
fn shared_backing_aliases_are_one_transaction_domain_and_fork_cow_stays_private() {
    let mut parent = Memory::default();
    parent
        .map_shared_anonymous(0x1000, PAGE_SIZE, Permissions::RW, false)
        .unwrap();
    parent.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
    let mut child = parent.clone();
    let mut registry = Registry::default();
    let p = parent.parallel_view(&mut registry).unwrap();
    let c = child.parallel_view(&mut registry).unwrap();
    // Only the concurrent views cross host-thread boundaries. The parent
    // and child retain coordinator-local COW pages until joined commit.
    std::thread::scope(|scope| {
        for (mut view, private_value) in [(p, 3u64), (c, 4u64)] {
            scope.spawn(move || {
                view.atomic_update(0x1000, 8, |b| {
                    let v = u64::from_le_bytes(b.try_into().unwrap());
                    b.copy_from_slice(&(v + 1).to_le_bytes());
                    ((), true)
                })
                .unwrap();
                view.write_array(0x2000, private_value.to_le_bytes())
                    .unwrap();
            });
        }
    });
    parent.publish_joined().unwrap();
    child.publish_joined().unwrap();
    assert_eq!(parent.read_u64(0x1000).unwrap(), 2);
    assert_eq!(child.read_u64(0x1000).unwrap(), 2);
    assert_eq!(parent.read_u64(0x2000).unwrap(), 3);
    assert_eq!(child.read_u64(0x2000).unwrap(), 4);
}
#[test]
fn instruction_slot_is_only_a_hint_across_remap_and_protection_changes() {
    let mut memory = Memory::default();
    for base in [0x1000, 0x2000] {
        memory.map(base, PAGE_SIZE, Permissions::RW).unwrap();
        memory
            .write_array(base, (base as u32).to_le_bytes())
            .unwrap();
        memory.protect(base, PAGE_SIZE, Permissions::RX).unwrap();
    }
    let mut registry = Registry::default();
    let mut slot = Some(usize::MAX);
    let view = memory.parallel_view(&mut registry).unwrap();
    let original = view.instruction_proof(0x1000, &mut slot).unwrap();
    assert!(slot.is_some());
    assert_eq!(original.0, view.instruction_page_identity(0x1000).unwrap());
    assert_eq!(
        original.1,
        view.instruction_sharing_identity(0x1000).unwrap()
    );
    let first_slot = slot;
    let other = view.instruction_proof(0x2000, &mut slot).unwrap();
    assert_ne!(original, other);
    assert_ne!(first_slot, slot);
    assert!(view.instruction_proof(0x2001, &mut slot).is_none());
    drop(view);
    memory.protect(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
    memory.unmap(0x1000, PAGE_SIZE).unwrap();
    let view = memory.parallel_view(&mut registry).unwrap();
    assert!(view.instruction_proof(0x2000, &mut slot).is_none());
    slot = first_slot;
    assert!(view.instruction_proof(0x1000, &mut slot).is_none());
    drop(view);
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    memory
        .write_array(0x1000, 0xd503201fu32.to_le_bytes())
        .unwrap();
    memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    let view = memory.parallel_view(&mut registry).unwrap();
    assert_ne!(view.instruction_proof(0x1000, &mut slot).unwrap(), original);
}

#[test]
fn acquire_release_publication_and_page_code_tokens_reach_peers() {
    let mut memory = Memory::default();
    memory
        .map(
            0x1000,
            PAGE_SIZE,
            Permissions {
                execute: true,
                ..Permissions::RW
            },
        )
        .unwrap();
    memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
    let mut registry = Registry::default();
    let mut writer = memory.parallel_view(&mut registry).unwrap();
    let reader = memory.parallel_view(&mut registry).unwrap();
    let before = reader.instruction_identity();
    let page_before = reader.instruction_page_identity(0x1000).unwrap();
    let started = Arc::new(Barrier::new(2));
    let gate = started.clone();
    let thread = std::thread::spawn(move || {
        gate.wait();
        writer
            .write_array(0x1000, 0xd503201fu32.to_le_bytes())
            .unwrap();
        writer.fence(Ordering::Release);
        writer.write_array(0x2000, 1u64.to_le_bytes()).unwrap();
        #[cfg(feature = "native-code")]
        assert_eq!(writer.fastmem_code_stores(), 1);
    });
    started.wait();
    let deadline = trames_shared::time::Instant::now() + core::time::Duration::from_secs(10);
    while reader.read_u64(0x2000).unwrap() == 0 {
        assert!(trames_shared::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    reader.fence(Ordering::Acquire);
    #[cfg(feature = "native-code")]
    assert_eq!(reader.fastmem_code_stores(), 0);
    assert_eq!(reader.fetch_u32(0x1000).unwrap(), 0xd503201f);
    assert_ne!(reader.instruction_identity(), before);
    assert_ne!(
        reader.instruction_page_identity(0x1000).unwrap(),
        page_before
    );
    thread.join().unwrap();
    memory.publish_joined().unwrap();
    assert_eq!(memory.fetch_u32(0x1000).unwrap(), 0xd503201f);
}

#[test]
fn direct_interpreter_reader_keeps_guard_and_observes_zero_materialization() {
    let base = 0x1000000;
    let mut memory = Memory::default();
    memory.map(base, PAGE_SIZE, Permissions::RW).unwrap();
    let mut view = memory.parallel_view(&mut Default::default()).unwrap();
    let mut writer = view.clone();
    assert_eq!(view.read_array::<8>(base).unwrap(), [0; 8]);
    let reader = unsafe { view.interpreter_read(base) }.unwrap();
    let page = view
        .frame(base, Access::Read)
        .unwrap()
        .bytes
        .mutable()
        .unwrap()
        .clone();
    for value in [0, 0x0123456789abcdefu64] {
        if value != 0 {
            writer
                .write_array(base + 4088, value.to_le_bytes())
                .unwrap();
        }
        let guard_free = value == 0 || cfg!(target_arch = "aarch64");
        let locks = page.acquisitions();
        let result = unsafe {
            reader.with_read(4088, 8, |pointer| {
                assert_eq!(
                    page.data_token().is_some(),
                    guard_free,
                    "immutable zeros and AArch64 ordinary reads avoid region ownership"
                );
                u64::from_le_bytes(crate::raw::read_array::<8>(pointer))
            })
        };
        assert_eq!(result, Some(value));
        assert!(
            page.acquisitions() <= locks + 1,
            "only cold registration may acquire"
        );
        let warm = page.acquisitions();
        assert_eq!(
            unsafe {
                reader.with_read(4088, 8, |p| {
                    u64::from_le_bytes(crate::raw::read_array::<8>(p))
                })
            },
            Some(value)
        );
        assert_eq!(page.acquisitions(), warm + u64::from(!guard_free));
        assert!(
            page.data_token().is_some(),
            "callback return must release the guard"
        );
    }
    let unwind = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| unsafe {
        reader.with_read::<()>(4088, 8, |_| panic!("operand load unwind"))
    }));
    assert!(unwind.is_err());
    assert!(page.data_token().is_some(), "unwind must release the guard");
}

#[test]
#[cfg(target_arch = "aarch64")]
fn pinned_ordinary_reads_do_not_acquire_regions_or_change_exclusive_tokens() {
    let base = 0x10000;
    let mut memory = Memory::default();
    memory.map(base, PAGE_SIZE, Permissions::RW).unwrap();
    memory.write_array(base, 7u64.to_le_bytes()).unwrap();
    let mut a = memory.parallel_view(&mut Default::default()).unwrap();
    let mut b = a.clone();
    assert!(unsafe { View::try_private_epoch(&mut [&mut a, &mut b]) });
    let reader = unsafe { a.interpreter_read(base) }.unwrap();
    let page = a
        .frame(base, Access::Read)
        .unwrap()
        .bytes
        .mutable()
        .unwrap()
        .clone();
    let token = b.exclusive_read(base, &mut [0; 8]).unwrap();
    assert!(unsafe { reader.with_read(0, 8, |p| crate::raw::read_array::<8>(p)) }.is_some());
    let acquisitions = page.acquisitions();
    for _ in 0..1000 {
        assert_eq!(
            unsafe { reader.with_read(0, 8, |p| crate::raw::read_array::<8>(p)) },
            Some(7u64.to_le_bytes())
        );
    }
    assert_eq!(page.acquisitions(), acquisitions);
    assert!(b
        .exclusive_write(base, &11u64.to_le_bytes(), Some(token))
        .unwrap());
    assert_eq!(
        unsafe { reader.with_read(0, 8, |p| crate::raw::read_array::<8>(p)) },
        Some(11u64.to_le_bytes())
    );
    let token = b.exclusive_read(base, &mut [0; 8]).unwrap();
    a.write_array(base, 13u64.to_le_bytes()).unwrap();
    assert!(!b
        .exclusive_write(base, &17u64.to_le_bytes(), Some(token))
        .unwrap());
    assert_eq!(
        unsafe { reader.with_read(0, 8, |p| crate::raw::read_array::<8>(p)) },
        Some(13u64.to_le_bytes())
    );
    assert!(!a.operands().loans.read_leases.borrow().is_empty());
    assert!(unsafe { View::try_private_epoch(&mut [&mut a, &mut b]) });
    assert!(
        !a.operands().loans.read_leases.borrow().is_empty(),
        "read-only leases survive unchanged View admissions"
    );
}

#[test]
#[cfg(target_arch = "aarch64")]
fn pinned_reads_racing_canonical_writes_remain_in_the_guest_allocation() {
    let base = 0x10000;
    let mut memory = Memory::default();
    memory.map(base, PAGE_SIZE, Permissions::RW).unwrap();
    memory.write_array(base + 8, 0u64.to_le_bytes()).unwrap();
    let mut a = memory.parallel_view(&mut Default::default()).unwrap();
    let mut b = a.clone();
    let barrier = Barrier::new(2);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let reader = unsafe { a.interpreter_read(base) }.unwrap();
            barrier.wait();
            for _ in 0..10000 {
                let value = unsafe {
                    reader.with_read(8, 8, |p| u64::from_le_bytes(crate::raw::read_array::<8>(p)))
                }
                .unwrap();
                assert!(value <= 10000);
            }
        });
        scope.spawn(|| {
            barrier.wait();
            for value in 1u64..=10000 {
                b.write_array(base + 8, value.to_le_bytes()).unwrap();
            }
        });
    });
    assert_eq!(a.read_array::<8>(base + 8).unwrap(), 10000u64.to_le_bytes());
    assert_eq!(a.read_array::<8>(base).unwrap(), [0; 8]);
    assert_eq!(a.read_array::<8>(base + 16).unwrap(), [0; 8]);
}

#[test]
#[cfg(target_arch = "aarch64")]
fn raw_epoch_promotes_logical_zeros_without_charging_or_retaining_zero_byte_loans() {
    let base = 0x1000000;
    let mut memory = Memory::default();
    memory.map(base, 256 * PAGE_SIZE, Permissions::RW).unwrap();
    // Exercise an actual unmaterialized zero even when the default-feature
    // build would otherwise select an eagerly initialized software MMU slot.
    memory
        .owner
        .anonymous
        .containing(base)
        .unwrap()
        .1
        .template
        .store
        .get(base);
    let mut a = memory.parallel_view(&mut Default::default()).unwrap();
    let mut b = a.clone();
    a.read_array::<8>(base).unwrap();
    assert!(unsafe { View::try_private_epoch(&mut [&mut a, &mut b]) });
    let page = a
        .frame(base, Access::Read)
        .unwrap()
        .bytes
        .mutable()
        .unwrap()
        .clone();
    assert!(!page.raw_compatible());
    assert!(page.unmaterialized_zero());
    assert!(unsafe { View::try_shared_raw_epoch(&mut [&mut a, &mut b]) });
    assert!(page.raw_compatible());
    assert!(
        !page.supports_raw(),
        "zero storage cannot supply a stable byte loan"
    );
    assert!(page.supports_raw_read());
    assert_eq!(memory.resident_bytes(), 0);
    let reader = unsafe { a.interpreter_read(base) }.unwrap();
    let locks = page.acquisitions();
    assert_eq!(
        unsafe { reader.with_read(0, 8, |p| crate::raw::read_array::<8>(p)) },
        Some([0; 8])
    );
    assert_eq!(page.acquisitions(), locks);
    b.write_array(base, 91u64.to_le_bytes()).unwrap();
    assert!(
        a.raw_concurrent(base),
        "first materialization needs no full readmission scan"
    );
    assert_eq!(
        unsafe { reader.with_read(0, 8, |p| crate::raw::read_array::<8>(p)) },
        Some(91u64.to_le_bytes())
    );
}

#[test]
fn additive_protection_reaches_live_views_then_revocation_requires_joined_custody() {
    const BASE: u64 = 0x200000;
    const LEN: u64 = 0x200000;
    for permissions in [Permissions::R, Permissions::RW] {
        let mut memory = Memory::new(ADDRESS_LIMIT as usize);
        memory.reserve(BASE, LEN, false).unwrap();
        memory.prepare_hardware().unwrap();
        let mut registry = Registry::default();
        registry.use_fastmem();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_fastmem();
        assert!(matches!(
            view.read_array::<1>(BASE),
            Err(MemoryError::Permission { .. })
        ));
        let entered = Barrier::new(2);
        let published = Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                entered.wait();
                published.wait();
                assert_eq!(view.read_array::<1>(BASE).unwrap(), [0]);
                assert_eq!(
                    view.hardware_page_info(BASE).unwrap().permissions,
                    permissions
                );
                if permissions.write {
                    view.write(BASE, b"peer").unwrap();
                    view.write(BASE + LEN - 4, b"tail").unwrap();
                } else {
                    assert!(matches!(
                        view.write(BASE, b"x"),
                        Err(MemoryError::Permission { .. })
                    ));
                }
            });
            entered.wait();
            assert!(memory.protect_additive(BASE, LEN, permissions).unwrap());
            assert_eq!(memory.virtual_bytes(), LEN);
            published.wait();
        });
        if permissions.write {
            let mut owner = memory.parallel_view(&mut registry).unwrap();
            assert_eq!(owner.read_array::<4>(BASE).unwrap(), *b"peer");
            assert_eq!(owner.read_array::<4>(BASE + LEN - 4).unwrap(), *b"tail");
            owner.write(BASE, b"next").unwrap();
            assert_eq!(view.read_array::<4>(BASE).unwrap(), *b"next");
            drop(owner);
        }
        assert!(!memory
            .protect_additive(BASE, LEN, Permissions::NONE)
            .unwrap());
        drop(view);
        memory.publish_joined().unwrap();
        memory.protect(BASE, LEN, Permissions::NONE).unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert!(matches!(
            view.read_array::<1>(BASE),
            Err(MemoryError::Permission { .. })
        ));
        drop(view);
        memory.publish_joined().unwrap();
        memory.unmap(BASE, LEN).unwrap();
        memory.reserve(BASE, LEN, false).unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert!(memory.protect_additive(BASE, LEN, Permissions::RW).unwrap());
        assert_eq!(
            view.read_array::<4>(BASE).unwrap(),
            [0; 4],
            "fresh publication after joined retirement"
        );
        drop(view);
        memory.publish_joined().unwrap();
        memory.unmap(BASE, LEN).unwrap();
        assert_eq!(memory.virtual_bytes(), 0);
        assert_eq!(memory.resident_bytes(), 0);
    }
}

#[test]
fn additive_protection_preflights_holes_permissions_locks_and_reservation_split_limits() {
    const BASE: u64 = 0x200000;
    let mut memory = Memory::new(ADDRESS_LIMIT as usize);
    memory.reserve(BASE, 3 * PAGE_SIZE, false).unwrap();
    for permissions in [
        Permissions::NONE,
        Permissions::RX,
        Permissions {
            read: false,
            write: true,
            execute: false,
        },
    ] {
        assert!(!memory
            .protect_additive(BASE, PAGE_SIZE, permissions)
            .unwrap());
    }
    assert!(!memory
        .protect_additive(BASE + 1, PAGE_SIZE, Permissions::RW)
        .unwrap());
    assert!(!memory
        .protect_additive(BASE, 4 * PAGE_SIZE, Permissions::RW)
        .unwrap());
    memory.set_range_lock(BASE, PAGE_SIZE, Some(true)).unwrap();
    assert!(!memory
        .protect_additive(BASE, PAGE_SIZE, Permissions::RW)
        .unwrap());
    memory.set_range_lock(BASE, PAGE_SIZE, None).unwrap();
    let policy = MapCount::default();
    policy.set(5);
    memory.bind_map_count(policy);
    for index in 1..4 {
        memory
            .reserve(BASE + (index as u64 * 4) * PAGE_SIZE, PAGE_SIZE, false)
            .unwrap();
    }
    let bytes = memory.virtual_bytes();
    let revision = memory.owner.revision;
    assert_eq!(
        memory.protect_additive(BASE + PAGE_SIZE, PAGE_SIZE, Permissions::RW),
        Err(MemoryError::Limit)
    );
    assert_eq!(memory.virtual_bytes(), bytes);
    assert_eq!(memory.owner.revision, revision);
    assert!(memory.is_reserved(BASE, 3 * PAGE_SIZE));
    assert!(
        memory
            .protect_additive(BASE, PAGE_SIZE, Permissions::RW)
            .unwrap(),
        "an edge conversion needs only one new VMA"
    );
}

#[test]
fn additive_protection_preserves_compatible_fork_and_numa_policies() {
    let mut memory = Memory::default();
    let base = 0x200000;
    memory.reserve(base, 3 * PAGE_SIZE, false).unwrap();
    memory.advise_fork(base, PAGE_SIZE, 10).unwrap();
    memory.bind_numa_policy(base, 3 * PAGE_SIZE, 2).unwrap();
    assert!(memory
        .protect_additive(base, 3 * PAGE_SIZE, Permissions::RW)
        .unwrap());
    assert_eq!(memory.numa_mode_at(base), 2);
    let child = memory.try_fork().unwrap();
    assert!(child.is_free(base, PAGE_SIZE));
    assert!(!child.is_free(base + PAGE_SIZE, PAGE_SIZE));
}

#[test]
fn next_mapped_range_skips_reservations_and_holes_but_sees_live_commits() {
    const BASE: u64 = 0x200000;
    const LEN: u64 = 0x200000;
    let mut memory = Memory::default();
    memory.reserve(BASE, LEN, false).unwrap();
    memory.map(BASE + LEN, LEN, Permissions::RW).unwrap();
    let view = memory.parallel_view(&mut Default::default()).unwrap();
    assert_eq!(
        view.mm()
            .read_root()
            .ok()
            .unwrap()
            .next_mapped_range(BASE, BASE + LEN),
        None
    );
    assert_eq!(
        view.mm()
            .read_root()
            .ok()
            .unwrap()
            .next_mapped_range(BASE, BASE + 3 * LEN),
        Some(BASE + LEN..BASE + 2 * LEN)
    );
    let commit = BASE + 128 * PAGE_SIZE;
    assert!(memory
        .protect_additive(commit, 4 * PAGE_SIZE, Permissions::RW)
        .unwrap());
    memory
        .map_anonymous_live(BASE + 3 * LEN, 2 * PAGE_SIZE)
        .unwrap();
    assert_eq!(
        view.mm()
            .read_root()
            .ok()
            .unwrap()
            .next_mapped_range(BASE, BASE + LEN),
        Some(commit..commit + 4 * PAGE_SIZE)
    );
    assert_eq!(
        view.mm()
            .read_root()
            .ok()
            .unwrap()
            .next_mapped_range(commit + 4 * PAGE_SIZE, BASE + LEN),
        None
    );
    assert_eq!(
        view.mm()
            .read_root()
            .ok()
            .unwrap()
            .next_mapped_range(BASE + 2 * LEN, BASE + 4 * LEN),
        Some(BASE + 3 * LEN..BASE + 3 * LEN + 2 * PAGE_SIZE)
    );
    assert_eq!(
        view.mm()
            .read_root()
            .ok()
            .unwrap()
            .next_mapped_range(commit + 7, commit + 19),
        Some(commit + 7..commit + 19)
    );
    assert_eq!(
        view.mm()
            .read_root()
            .ok()
            .unwrap()
            .next_mapped_range(BASE, BASE),
        None
    );
    assert_eq!(
        memory.resident_bytes(),
        0,
        "queries never instantiate bytes"
    );
}

#[test]
fn hardware_fault_admission_preserves_fault_byte_before_storage() {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::R).unwrap();
    memory.reserve(0x3000, PAGE_SIZE, false).unwrap();
    memory.map(0x4000, PAGE_SIZE * 512, Permissions::R).unwrap();
    memory.prepare_hardware().unwrap();
    let mut registry = Registry::default();
    registry.use_fastmem();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    view.enable_fastmem();
    for (addr, access) in [
        (0x3fee, Access::Read),
        (0x4fff, Access::Execute),
        (0x5011, Access::Write),
        (0x1fff, Access::Write),
        (0x1fea, Access::Execute),
        (0x2801, Access::Read),
        (ADDRESS_LIMIT, Access::Read),
    ] {
        let expected = view.check(addr, 1, access).unwrap_err();
        // SAFETY: the only active view is in hardware mode. No storage may be allocated.
        let result = view.with_mapping_read(|v| unsafe {
            v.admit_hardware_page(
                addr,
                access,
                |_| panic!("allocated"),
                |_| panic!("imported"),
            )
        });
        assert_eq!(result.err(), Some(expected));
    }
}
