// SPDX-License-Identifier: GPL-3.0-or-later
//! Storage identity and mixed coordinator/CPU/native concurrency regressions.
use super::*;
use std::sync::Barrier;

#[test]
fn futex_keys_match_owner_aliases_and_forks_and_follow_incremental_mapping_changes() {
    let mut memory = Memory::default();
    memory
        .map_shared_anonymous(0x10000, 2 * PAGE_SIZE, Permissions::RW, false)
        .unwrap();
    let objects: Vec<_> = [0x10000, 0x10000 + PAGE_SIZE]
        .into_iter()
        .map(|at| {
            memory.owner.frames[memory.owner.pages[&at]]
                .as_ref()
                .unwrap()
                .backing
                .as_ref()
                .unwrap()
                .object
                .clone()
        })
        .collect();
    memory
        .map_backed(0x20000, objects.clone(), true, Permissions::RW, false)
        .unwrap();
    memory
        .map_backed(0x30000, objects, false, Permissions::RW, false)
        .unwrap();
    memory.map(0x40000, PAGE_SIZE, Permissions::RW).unwrap();
    let expected = memory.shared_futex_key(0x10004).unwrap();
    assert!(expected.is_some());
    let mut fork = memory.clone();
    let mut registry = Registry::default();
    let before = memory.resident_bytes();
    let view = memory.parallel_view(&mut registry).unwrap();
    let peer = fork.parallel_view(&mut registry).unwrap();
    assert_eq!(view.snapshot.backings.futex.len(), 4);
    for view in [&view, &peer] {
        assert_eq!(view.shared_futex_key(0x10004).unwrap(), expected);
        assert_eq!(
            view.shared_futex_key(0xab00_0000_0002_0004).unwrap(),
            expected
        );
        assert_ne!(view.shared_futex_key(0x10008).unwrap(), expected);
        assert_ne!(
            view.shared_futex_key(0x10000 + PAGE_SIZE + 4).unwrap(),
            expected
        );
        assert_eq!(view.shared_futex_key(0x30004).unwrap(), None);
        assert_eq!(view.shared_futex_key(0x40004).unwrap(), None);
    }
    assert_eq!(memory.resident_bytes(), before);
    drop((view, peer));
    memory.unmap(0x20000, PAGE_SIZE).unwrap();
    memory
        .map_shared_anonymous(0x20000, PAGE_SIZE, Permissions::RW, false)
        .unwrap();
    let view = memory.parallel_view(&mut registry).unwrap();
    assert_ne!(view.shared_futex_key(0x20004).unwrap(), expected);
    assert_eq!(view.shared_futex_key(0x10004).unwrap(), expected);
    assert_eq!(view.snapshot.backings.futex.len(), 4);
    drop(view);
    memory.unmap(0x20000, PAGE_SIZE).unwrap();
    memory.map(0x20000, PAGE_SIZE, Permissions::RW).unwrap();
    memory
        .protect(0x10000, PAGE_SIZE, Permissions::NONE)
        .unwrap();
    let view = memory.parallel_view(&mut registry).unwrap();
    assert_eq!(view.shared_futex_key(0x20004).unwrap(), None);
    assert!(matches!(
        view.shared_futex_key(0x10004),
        Err(MemoryError::Permission { .. })
    ));
    assert!(registry.metrics.incremental_updates >= 2);
}

#[test]
fn coordinator_and_four_workers_share_one_allocation_and_atomic_domain() {
    let mut memory = Memory::default();
    memory.map(0x40000, 4 * PAGE_SIZE, Permissions::RW).unwrap();
    memory.write_array(0x40000, 0u64.to_le_bytes()).unwrap();
    let physical = memory.owner.frames[memory.owner.pages[&0x40000]]
        .as_ref()
        .unwrap()
        .bytes
        .physical()
        .map(|(owner, at)| (owner.kernel.as_ptr() as usize, at));
    let mut registry = Registry::default();
    let view = memory.parallel_view(&mut registry).unwrap();
    let source = memory.owner.frames[memory.owner.pages[&0x40000]]
        .as_ref()
        .unwrap()
        .bytes
        .shared()
        .unwrap()
        .clone();
    let frame = view.frame(0x40000, Access::Write).unwrap();
    assert!(frame.direct);
    assert!(Arc::ptr_eq(&source, frame.bytes.mutable().unwrap()));
    assert_eq!(
        physical,
        source
            .physical()
            .map(|(owner, at)| (owner.kernel.as_ptr() as usize, at))
    );
    assert_eq!(registry.metrics.source_page_reads, 0);
    assert_eq!(registry.metrics.copied_publish_bytes, 0);
    assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
    let start = Arc::new(Barrier::new(5));
    let mut workers = Vec::new();
    for _ in 0..4 {
        let mut view = view.clone();
        let start = start.clone();
        workers.push(std::thread::spawn(move || {
            start.wait();
            for _ in 0..2000 {
                view.atomic_update(0x40000, 8, |bytes| {
                    let value = u64::from_le_bytes(bytes.try_into().unwrap());
                    bytes.copy_from_slice(&(value + 1).to_le_bytes());
                    ((), true)
                })
                .unwrap();
            }
        }));
    }
    start.wait();
    for _ in 0..2000 {
        memory
            .atomic_update(0x40000, 8, |bytes| {
                let value = u64::from_le_bytes(bytes.try_into().unwrap());
                bytes.copy_from_slice(&(value + 1).to_le_bytes());
                ((), true)
            })
            .unwrap();
    }
    for worker in workers {
        worker.join().unwrap();
    }
    // No commit/refresh is needed for byte visibility in either direction.
    assert_eq!(memory.read_u64(0x40000).unwrap(), 10000);
    assert_eq!(view.read_u64(0x40000).unwrap(), 10000);
    drop(view);
    memory.publish_joined().unwrap();
    assert!(Arc::ptr_eq(
        &source,
        memory.owner.frames[memory.owner.pages[&0x40000]]
            .as_ref()
            .unwrap()
            .bytes
            .shared()
            .unwrap()
    ));
    for _ in 0..32 {
        memory
            .with_write_chunk(0x40040, 16, |bytes| bytes.fill(42))
            .unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<16>(0x40040).unwrap(), [42; 16]);
        drop(view);
        memory.publish_joined().unwrap();
    }
    assert_eq!(registry.metrics.copied_publish_bytes, 0);
    assert_eq!(registry.metrics.cow_detach_bytes, 0);
}

#[test]
fn native_and_coordinator_exclusives_share_monitors_and_alias_pair_guards() {
    let mut memory = Memory::default();
    memory.map(0x40000, PAGE_SIZE, Permissions::RW).unwrap();
    let mut registry = Registry::default();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    let mut bytes = [0; 8];
    let worker_token = view.exclusive_read(0x40000, &mut bytes).unwrap();
    memory
        .with_write_chunk(0x40000, 8, |bytes| bytes.fill(1))
        .unwrap();
    assert!(!view
        .exclusive_write(0x40000, &[2; 8], Some(worker_token))
        .unwrap());
    let local_token = memory.exclusive_read(0x40000, &mut bytes).unwrap();
    view.write_array(0x40000, [0; 8]).unwrap();
    assert!(!memory
        .exclusive_write(0x40000, &[2; 8], Some(local_token))
        .unwrap());
    let token = memory.exclusive_read(0x40000, &mut bytes).unwrap();
    view.write_array(0x40040, [42; 8]).unwrap();
    assert!(memory
        .exclusive_write(0x40000, &[3; 8], Some(token))
        .unwrap());
    let pair = NativeMemory::with_read_pair(&memory, 0x40000, 0x40040, 8, |a, b| {
        (a.to_vec(), b.to_vec())
    })
    .unwrap();
    assert_eq!(pair, ((vec![3; 8], vec![42; 8]), true, true));
    assert_eq!(view.read_array::<8>(0x40000).unwrap(), [3; 8]);
}

#[test]
fn cached_views_after_fork_detach_private_bytes_but_shared_vm_never_does() {
    let mut parent = Memory::default();
    parent.map(0x40000, 4 * PAGE_SIZE, Permissions::RW).unwrap();
    parent.write_array(0x40000, [7; 8]).unwrap();
    let mut registry = Registry::default();
    drop(parent.parallel_view(&mut registry).unwrap());
    parent.publish_joined().unwrap();
    let mut child = parent.clone();
    let mut parent_view = parent.parallel_view(&mut registry).unwrap();
    parent_view.write_array(0x40000, [8; 8]).unwrap();
    assert_eq!(child.read_array::<8>(0x40000).unwrap(), [7; 8]);
    drop(parent_view);
    parent.publish_joined().unwrap();
    let mut child_view = child.parallel_view(&mut registry).unwrap();
    child_view.write_array(0x41000, [9; 8]).unwrap();
    assert_eq!(parent.read_array::<8>(0x41000).unwrap(), [0; 8]);
    assert_eq!(child.resident_bytes(), 2 * PAGE_SIZE as usize);
    drop(child_view);
    child.publish_joined().unwrap();
    let before = registry.metrics.cow_detach_bytes;
    let mut sibling = parent.share();
    let mut a = sibling.parallel_view(&mut registry).unwrap();
    let b = parent.parallel_view(&mut registry).unwrap();
    a.write_array(0x40000, [10; 8]).unwrap();
    assert_eq!(b.read_array::<8>(0x40000).unwrap(), [10; 8]);
    assert_eq!(sibling.read_array::<8>(0x40000).unwrap(), [10; 8]);
    assert_eq!(registry.metrics.cow_detach_bytes, before);
}

#[test]
fn fork_with_a_retained_writer_cannot_mutate_the_child_snapshot() {
    let mut parent = Memory::default();
    parent.map(0x40000, PAGE_SIZE, Permissions::RW).unwrap();
    let mut registry = Registry::default();
    let mut writer = parent.parallel_view(&mut registry).unwrap();
    writer.write_array(0x40000, [11; 8]).unwrap();
    let child = parent.clone();
    writer.write_array(0x40000, [12; 8]).unwrap();
    assert_eq!(parent.read_array::<8>(0x40000).unwrap(), [12; 8]);
    assert_eq!(child.read_array::<8>(0x40000).unwrap(), [11; 8]);
}

#[test]
fn a_private_file_copy_rejoins_shared_storage_after_its_first_cow_write() {
    let mut memory = Memory::default();
    memory
        .map_shared_anonymous(0x1000, PAGE_SIZE, Permissions::RW, false)
        .unwrap();
    let backing = memory.owner.frames[memory.owner.pages[&0x1000]]
        .as_ref()
        .unwrap()
        .backing
        .as_ref()
        .unwrap()
        .object
        .clone();
    memory
        .map_backed(0x5000, vec![backing], false, Permissions::RW, false)
        .unwrap();
    let mut registry = Registry::default();
    let mut first = memory.parallel_view(&mut registry).unwrap();
    assert!(!first.frame(0x5000, Access::Write).unwrap().direct);
    first.write_array(0x5000, [42; 8]).unwrap();
    drop(first);
    memory.publish_joined().unwrap();
    let published = registry.metrics.copied_publish_bytes;
    let mut next = memory.parallel_view(&mut registry).unwrap();
    assert!(next.frame(0x5000, Access::Write).unwrap().direct);
    next.write_array(0x5000, [43; 8]).unwrap();
    assert_eq!(memory.read_array::<8>(0x5000).unwrap(), [43; 8]);
    assert_eq!(memory.read_array::<8>(0x1000).unwrap(), [0; 8]);
    drop(next);
    memory.publish_joined().unwrap();
    assert_eq!(registry.metrics.copied_publish_bytes, published);
}

#[test]
fn retired_views_keep_reused_slots_with_live_neighbors_and_snapshot_generations() {
    for refresh in [false, true] {
        let mut memory = Memory::default();
        memory.map(0x40000, 4 * PAGE_SIZE, Permissions::RW).unwrap();
        memory.write_array(0x40000, [11; 8]).unwrap();
        memory.write_array(0x41000, [22; 8]).unwrap();
        let mut registry = Registry::default();
        let old = memory.parallel_view(&mut registry).unwrap();
        if refresh {
            backing::backing_changed();
            // Old View now belongs to a different Snapshot from the cache.
            drop(memory.parallel_view(&mut registry).unwrap());
        }
        memory.unmap(0x40000, PAGE_SIZE).unwrap();
        memory.map(0x40000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write_array(0x40000, [33; 8]).unwrap();
        assert_eq!(old.read_array::<8>(0x40000).unwrap(), [11; 8]);
        assert_eq!(old.read_array::<8>(0x41000).unwrap(), [22; 8]);
        assert_eq!(memory.read_array::<8>(0x40000).unwrap(), [33; 8]);
        let next = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(next.read_array::<8>(0x40000).unwrap(), [33; 8]);
        drop(old);
        drop(next);
        assert!(!memory.has_accessors());
    }
}

#[test]
fn hardware_fork_last_owner_release_between_count_and_unwrap_preserves_storage() {
    for release in [false, true] {
        let storage = Arc::new(SharedPage::new([7; PAGE_SIZE as usize]));
        let bytes = Arc::new(PageBytes::Concurrent(storage.clone()));
        let mut sibling = Some(bytes.clone());
        assert!(Arc::strong_count(&bytes) > 1);
        // Force both interleavings of the last sibling's exit against
        // prepare_frame and serial exclusive-read promotion.
        if release {
            drop(sibling.take());
        }
        let owned = Arc::try_unwrap(bytes).unwrap_or_else(|held| (*held).clone());
        let promoted = SharedPage::from_owned(owned);
        assert_eq!(Arc::ptr_eq(&promoted, &storage), release);
        assert_eq!(promoted.snapshot()[0], 7);
        promoted.with_write(0, 1, |out| out[0] = 9);
        assert_eq!(storage.snapshot()[0], if release { 9 } else { 7 });
        if let Some(sibling) = sibling {
            assert_eq!(sibling.snapshot()[0], 7);
        }
    }
}

#[test]
fn hardware_fork_first_writers_share_the_surviving_page_only_in_a_complete_epoch() {
    let base = 0x40000;
    let mut parent = Memory::default();
    parent.map(base, PAGE_SIZE, Permissions::RW).unwrap();
    let registry = Registry::default();
    let mut initial = parent.task_memory().unwrap();
    initial.write_array(base, [7, 7]).unwrap();
    drop(initial);
    parent.publish_joined().unwrap();
    let sibling = parent.try_fork().unwrap();
    let report = parent.memory_report();
    report.bind_read_waker(Arc::new(|_| {}));
    let a = parent.task_memory().unwrap();
    let b = a.clone();
    drop(sibling);
    // A retained real mapping reader excludes split custody, independent
    // of the number of task references. No actor census can manufacture it.
    let retained = a.mm().hosted_root();
    let read = b.mm().hosted_root();
    assert!(read.try_exclusive(|| ()).is_none());
    drop(retained);
    assert!(read.try_exclusive(|| ()).is_some());
    drop(read);
    // A surviving unique page may be upgraded by an actual Guest fault.
    let read = a.mm().hosted_root();
    let crate::anonymous::PhysicalSource::Ready(page) =
        read.reached(&a.guest_fault(), base, Access::Write).unwrap()
    else {
        panic!("not resident")
    };
    page.check_write(a.mm(), base, Access::Write, a.guest_fault().actors)
        .unwrap();
    drop((read, page));
    assert_eq!(a.read_array::<2>(base).unwrap(), [7, 7]);
    assert_eq!(b.read_array::<2>(base).unwrap(), [7, 7]);
    let start = Barrier::new(2);
    std::thread::scope(|scope| {
        let write = |mut view: crate::TaskMemory, offset: u64| {
            start.wait();
            view.write_array(base + offset, [9 + offset as u8]).unwrap();
            view
        };
        let other = scope.spawn(move || write(b, 1));
        let first = write(a, 0);
        let second = other.join().unwrap();
        for view in [first, second] {
            assert_eq!(view.read_array::<2>(base).unwrap(), [9, 10]);
        }
    });
    assert!(!report.has_requested_reads());
    parent.publish_joined().unwrap();
    assert_eq!(parent.read_array::<2>(base).unwrap(), [9, 10]);
    assert_eq!(registry.metrics.cow_detach_bytes, 0);
}

#[test]
fn hardware_fork_first_store_joins_its_original_mm_once_and_preserves_sibling_bytes() {
    let base = 0x40000;
    let mut parent = Memory::default();
    parent.map(base, 16 * PAGE_SIZE, Permissions::RW).unwrap();

    let mut initial = parent.task_memory().unwrap();
    for n in 0..16 {
        initial
            .write_array(base + n * PAGE_SIZE, [1 + n as u8])
            .unwrap();
    }
    drop(initial);
    parent.publish_joined().unwrap();
    let mut child = parent.try_fork().unwrap();
    parent.memory_report().bind_read_waker(Arc::new(|_| {}));
    let report = child.memory_report();
    report.bind_read_waker(Arc::new(|_| {}));
    let peer = parent.task_memory().unwrap();
    let mut first = child.task_memory().unwrap();
    let mut second = child.task_memory().unwrap();
    for n in 0..16 {
        let at = base + n * PAGE_SIZE;
        let original = peer.mm().hosted_root().page_info(at).unwrap();
        let copy = first.mm().hosted_root().page_info(at).unwrap();
        assert!(original.permissions.write && !original.writable && !copy.writable);
        assert_eq!(original.storage_id, copy.storage_id);
        assert_eq!(first.read_array::<1>(at).unwrap(), [1 + n as u8]);
    }
    assert!(!child.has_software_translations() && !parent.has_software_translations());
    let before = first.mm().hardware_generation();
    let observer = second.clone();
    let reader = observer.mm().hosted_root();
    let Err(MemoryError::Pending(a)) = first.write_array(base + 3, [42]) else {
        panic!("expected a joined COW")
    };
    assert_eq!(a.address, base + 3);
    assert!(!second.mm().hosted_root().page_info(base).unwrap().writable);
    let Err(MemoryError::Pending(b)) = second.write_array(base + 4, [42]) else {
        panic!("expected coalesced COW")
    };
    assert!(Arc::ptr_eq(&a.wait, &b.wait));
    assert!(report.has_requested_reads());
    assert!(!child.activate_proc_reads());
    drop(reader);
    drop((observer, first, second));
    child.publish_joined().unwrap();
    assert!(child.activate_proc_reads());
    assert!(a.wait.ready());
    let mut next = child.task_memory().unwrap();
    assert_ne!(before, next.mm().hardware_generation());
    // The physical identity, not a software cache statistic, proves
    // that exactly the requested page split.
    let changed = (0..16)
        .filter(|n| {
            let at = base + n * PAGE_SIZE;
            peer.mm().hosted_root().page_info(at).unwrap().storage_id
                != next.mm().hosted_root().page_info(at).unwrap().storage_id
        })
        .count();
    assert_eq!(changed, 1);
    assert!(!child.has_software_translations());
    next.write_array(base, [23]).unwrap();
    assert_eq!(peer.read_array::<1>(base).unwrap(), [1]);
    assert_ne!(
        peer.mm().hosted_root().page_info(base).unwrap().storage_id,
        next.mm().hosted_root().page_info(base).unwrap().storage_id
    );
    assert_eq!(
        peer.mm()
            .hosted_root()
            .page_info(base + PAGE_SIZE)
            .unwrap()
            .storage_id,
        next.mm()
            .hosted_root()
            .page_info(base + PAGE_SIZE)
            .unwrap()
            .storage_id
    );
    drop((peer, next));
    parent.publish_joined().unwrap();
    child.publish_joined().unwrap();
    assert_eq!(child.read_array::<1>(base).unwrap(), [23]);
    assert_eq!(parent.read_array::<1>(base).unwrap(), [1]);
}

#[test]
fn hardware_fork_rechecks_protection_and_mapping_after_first_store_wait() {
    let base = 0x40000;
    let mut parent = Memory::default();
    parent.map(base, 2 * PAGE_SIZE, Permissions::RW).unwrap();
    parent.write_array(base, [3]).unwrap();
    parent.write_array(base + PAGE_SIZE, [6]).unwrap();
    let mut child = parent.try_fork().unwrap();

    child.memory_report().bind_read_waker(Arc::new(|_| {}));
    let mut view = child.task_memory().unwrap();
    assert_eq!(view.read_array::<1>(base).unwrap(), [3]);
    let reads = [base, base + PAGE_SIZE].map(|address| {
        let read = crate::hardware_shared::tests::explicit_resident(
            view.mm(),
            address,
            crate::Access::Read,
        )
        .unwrap();
        assert!(!read.info.writable);
        read
    });
    let Err(MemoryError::Pending(a)) = view.write_array(base, [99]) else {
        panic!("expected COW")
    };
    let Err(MemoryError::Pending(b)) = view.write_array(base + PAGE_SIZE, [99]) else {
        panic!("expected COW")
    };
    drop(view);
    child.publish_joined().unwrap();
    child.map_fixed(base, PAGE_SIZE, Permissions::RW).unwrap();
    child
        .protect(base + PAGE_SIZE, PAGE_SIZE, Permissions::R)
        .unwrap();
    assert!(child.activate_proc_reads() && a.wait.ready() && b.wait.ready());
    // SAFETY: neither stopped CPU export can be written after replacement.
    assert_eq!(reads.map(|p| unsafe { *p.owner.pointer() }), [3, 6]);
    let mut view = child.task_memory().unwrap();
    assert_eq!(view.read_array::<1>(base).unwrap(), [0]);
    assert!(matches!(
        view.write_array(base + PAGE_SIZE, [10]),
        Err(MemoryError::Permission { .. })
    ));
    assert_eq!(view.read_array::<1>(base + PAGE_SIZE).unwrap(), [6]);
    assert_eq!(parent.read_array::<1>(base).unwrap(), [3]);
}

#[test]
fn joined_exit_store_services_its_own_cow_after_the_last_borrow() {
    use trames_shared::{IoSignal, IoWake};
    struct Wake;
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let target: Arc<dyn IoWake> = Arc::new(Wake);
    let base = 0x40000;
    let mut parent = Memory::default();
    parent.map(base, PAGE_SIZE, Permissions::RW).unwrap();

    let mut initial = parent.task_memory().unwrap();
    initial.write_array(base, 117u32.to_ne_bytes()).unwrap();
    drop(initial);
    parent.publish_joined().unwrap();
    let mut child = parent.try_fork().unwrap();
    child.memory_report().bind_read_waker(Arc::new(|_| {}));
    let held = child.task_memory().unwrap();
    let mut exit = child.task_memory().unwrap();
    let installing = held.mm().hosted_root();
    let Err(MemoryError::Pending(fault)) = exit.write_array(base, [0; 4]) else {
        panic!("expected first store to request COW")
    };
    drop(installing);
    drop(exit);
    let idle = IoSignal::new(1, Arc::downgrade(&target));
    let parked = child.subscribe_joined_fault(&fault.wait, &idle).unwrap();
    assert!(!idle.ready() && !fault.wait.ready());
    drop(held);
    assert!(idle.ready());
    drop(parked);
    let ready = IoSignal::new(2, Arc::downgrade(&target));
    let _sub = child.subscribe_joined_fault(&fault.wait, &ready).unwrap();
    assert!(ready.ready() && fault.wait.ready());
    let mut retry = child.task_memory().unwrap();
    retry.write_array(base, [0; 4]).unwrap();
    drop(retry);
    child.publish_joined().unwrap();
    assert_eq!(child.read_array::<4>(base).unwrap(), [0; 4]);
    assert_eq!(parent.read_array::<4>(base).unwrap(), 117u32.to_ne_bytes());
    let external = PageWait::default();
    let other = IoSignal::new(3, Arc::downgrade(&target));
    let _sub = child.subscribe_joined_fault(&external, &other).unwrap();
    assert!(!other.ready());
    external.finish();
    assert!(other.ready());
}
