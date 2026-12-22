// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
#[test]
fn an_unregistered_or_closed_probe_does_not_lock_ordinary_memory_accesses() {
    let mut memory = memory();
    let file = memory.userfaultfd(true);
    file.initialize().unwrap();
    assert!(!memory.async_faults_possible());
    assert!(memory.owner.mm.userfaults.is_none());
    assert!(file.faults.get().is_none());
    assert!(UserAccessScope::for_memory(&memory).is_none());
    assert_eq!(file.read(32), Err(11));
    assert_eq!(file.poll(1, true).0, 0);
    file.wake(0x10000, PAGE_SIZE).unwrap();
    assert_eq!(memory.read_array::<1>(0x10000).unwrap(), [0]);
    finish(&mut memory, file.register(0x10000, PAGE_SIZE).unwrap());
    let faults = file.faults.get().unwrap().clone();
    assert!(memory.userfaults_active());
    let mm = &memory.owner.mm;
    assert!(!mm.userfault_range(0, 0x10000));
    assert!(!mm.userfault_range(0x11000, u64::MAX));
    assert!(!mm.userfault_range(0x10001, 0x10001));
    assert!(mm.userfault_range(0xfffe, 0x10001));
    assert!(mm.userfault_range(0x10fff, 0x11002));
    assert!(mm.userfault_range(0x10800, 0x10801));
    assert!(mm.userfault_range(0x8000, 0x18000));
    assert!(memory.async_faults_possible());
    drop(file);
    faults.0.edit(|_| {
        assert!(!memory.userfaults_active());
        assert_eq!(memory.read_array::<1>(0x10000).unwrap(), [0]);
    });
}
fn memory() -> Memory {
    let mut memory = Memory::default();
    memory
        .map(0x10000, PAGE_SIZE * 32, Permissions::RW)
        .unwrap();
    memory.memory_report().bind_read_waker(Arc::new(|_| {}));
    memory
}
fn finish(memory: &mut Memory, request: Arc<MmControl>) -> Vec<u8> {
    assert!(memory.activate_proc_reads());
    request.result().expect("checkpoint completion").unwrap()
}
fn pending(error: MemoryError) -> PageFault {
    let MemoryError::Pending(fault) = error else {
        panic!("expected missing fault, got {error:?}")
    };
    fault
}
#[test]
fn original_hardware_read_and_userfault_wait_observe_fill_unregister_and_close() {
    let base = 0x10000;
    let mut memory = memory();
    memory
        .protect(base, 4 * PAGE_SIZE, Permissions::RX)
        .unwrap();
    let file = memory.userfaultfd(false);
    file.initialize().unwrap();
    finish(&mut memory, file.register(base, 4 * PAGE_SIZE).unwrap());
    memory.prepare_hardware().unwrap();
    let request = |memory: &Memory, address| {
        let mm = &memory.owner.mm;
        let task = crate::HardwareFault::new(mm, None);
        let root = mm.read_root().ok().unwrap();
        // SAFETY: a userfault must be returned before any installation.
        pending(
            unsafe {
                root.resolve_fault(
                    &task,
                    address,
                    Access::Read,
                    |_| unreachable!(),
                    |_| unreachable!(),
                    |_| unreachable!(),
                )
            }
            .err()
            .unwrap(),
        )
    };
    let first = request(&memory, base + 5);
    let second = request(&memory, base + PAGE_SIZE + 7);
    let last = request(&memory, base + 2 * PAGE_SIZE + 11);
    let fetch = |memory: &Memory| {
        let mm = &memory.owner.mm;
        let task = crate::HardwareFault::new(mm, None);
        mm.read_root()
            .ok()
            .unwrap()
            .fetch_instruction(&task, base + 8)
    };
    let fetch_wait = pending(fetch(&memory).unwrap_err());
    assert_eq!(first.address, base + 5);
    assert_eq!(fetch_wait.address, base + 8);
    assert_eq!(memory.resident_bytes(), 0);
    assert_eq!(file.read(128).unwrap().len(), 128);
    finish(
        &mut memory,
        file.fill(base, Some(vec![23; PAGE_SIZE as usize]), false)
            .unwrap(),
    );
    memory.prepare_hardware().unwrap();
    assert_eq!(fetch(&memory).unwrap(), u32::from_le_bytes([23; 4]));
    assert!(!first.wait.ready() && !fetch_wait.wait.ready());
    file.wake(base, PAGE_SIZE).unwrap();
    assert!(first.wait.ready() && fetch_wait.wait.ready());
    finish(
        &mut memory,
        file.unregister(base + PAGE_SIZE, PAGE_SIZE).unwrap(),
    );
    assert!(second.wait.ready() && !last.wait.ready());
    drop(file);
    assert!(last.wait.ready());
    assert!(memory.owner.software_cache.is_none());
}

#[test]
fn original_views_copy_dontwake_and_zero_page_share_real_storage() {
    let mut memory = memory();
    let file = memory.userfaultfd(false);
    assert_eq!(file.poll(1, true).0, 8);
    assert_eq!(file.read(32), Err(22));
    file.initialize().unwrap();
    finish(&mut memory, file.register(0x10000, PAGE_SIZE * 32).unwrap());
    let mut registry = parallel::Registry::default();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    let fault = pending(view.write(0x11007, b"first").unwrap_err());
    let second = pending(view.read_array::<1>(0x11008).unwrap_err());
    assert!(!Arc::ptr_eq(&fault.wait, &second.wait));
    assert_eq!(file.poll(1, true).0, 1);
    let msg = file.read(32).unwrap();
    assert_eq!(msg[0], 0x12);
    assert_eq!(u64::from_le_bytes(msg[8..16].try_into().unwrap()), 1);
    assert_eq!(u64::from_le_bytes(msg[16..24].try_into().unwrap()), 0x11000);
    let read_msg = file.read(32).unwrap();
    assert_eq!(u64::from_le_bytes(read_msg[8..16].try_into().unwrap()), 0);
    drop(view);
    finish(
        &mut memory,
        file.fill(0x11000, Some(vec![42; PAGE_SIZE as usize]), false)
            .unwrap(),
    );
    assert!(!fault.wait.ready());
    assert!(!second.wait.ready());
    assert_eq!(memory.read_array::<1>(0x11007).unwrap(), [42]);
    file.wake(0x11000, PAGE_SIZE).unwrap();
    assert!(fault.wait.ready());
    assert!(second.wait.ready());
    let zero = pending(memory.read_array::<1>(0x12000).unwrap_err());
    let resident = memory.resident_bytes();
    finish(&mut memory, file.fill(0x12000, None, true).unwrap());
    assert!(zero.wait.ready());
    assert_eq!(memory.read_array::<1>(0x12000).unwrap(), [0]);
    assert_eq!(
        memory.resident_bytes(),
        resident,
        "zero PTE does not charge a physical page"
    );
    assert_eq!(memory.resident(0x12000, PAGE_SIZE).unwrap(), [1]);
    memory.write(0x12000, b"z").unwrap();
    assert_eq!(memory.resident_bytes(), resident + PAGE_SIZE as usize);
}
#[test]
fn cancellation_last_close_unmap_and_original_mm_retirement_never_leave_a_fault_parked() {
    for action in 0..4 {
        let mut memory = memory();
        let file = memory.userfaultfd(false);
        file.initialize().unwrap();
        finish(&mut memory, file.register(0x10000, PAGE_SIZE * 32).unwrap());
        let fault = pending(memory.read_array::<1>(0x13000).unwrap_err());
        if action == 0 {
            drop(fault);
            assert_eq!(file.poll(1, true).0, 0);
            assert_eq!(file.read(32), Err(11));
        } else {
            match action {
                1 => drop(file),
                2 => memory.unmap(0x13000, PAGE_SIZE).unwrap(),
                _ => memory.retire_memory_report(),
            }
            assert!(fault.wait.ready());
        }
    }
}
#[test]
fn fork_unregistered_remap_and_discard_keep_linux_missing_boundaries() {
    let mut memory = memory();
    memory.write(0x10000, b"present").unwrap();
    assert_eq!(memory.read_array::<1>(0x15000).unwrap(), [0]);
    let file = memory.userfaultfd(false);
    file.initialize().unwrap();
    finish(&mut memory, file.register(0x10000, PAGE_SIZE * 32).unwrap());
    assert_eq!(memory.read_array::<7>(0x10000).unwrap(), *b"present");
    assert_eq!(memory.read_array::<1>(0x15000).unwrap(), [0]);
    let mut child = memory.clone();
    child.write(0x11000, b"child").unwrap();
    assert_eq!(file.poll(1, true).0, 0);
    assert_eq!(memory.read_array::<7>(0x10000).unwrap(), *b"present");
    let fault = pending(memory.read_array::<1>(0x11000).unwrap_err());
    memory
        .remap(0x10000, PAGE_SIZE * 32, 0x10000, PAGE_SIZE * 33, false)
        .unwrap();
    assert!(fault.wait.ready());
    let extension = pending(memory.read_array::<1>(0x30000).unwrap_err());
    memory.unmap(0x30000, PAGE_SIZE).unwrap();
    assert!(extension.wait.ready());
    memory.discard(0x10000, PAGE_SIZE).unwrap();
    let missing = pending(memory.read_array::<1>(0x10000).unwrap_err());
    finish(&mut memory, file.unregister(0x10000, PAGE_SIZE).unwrap());
    assert!(missing.wait.ready());
    assert_eq!(memory.read_array::<1>(0x10000).unwrap(), [0]);
    memory
        .remap(0x10000, PAGE_SIZE * 32, 0x50000, PAGE_SIZE * 32, false)
        .unwrap();
    assert_eq!(memory.read_array::<1>(0x51000).unwrap(), [0]);
}
#[test]
fn user_only_rejects_kernel_copies_and_shared_mm_preserves_original_registration() {
    let mut memory = memory();
    let file = memory.userfaultfd(true);
    file.initialize().unwrap();
    finish(&mut memory, file.register(0x10000, PAGE_SIZE * 32).unwrap());
    assert_eq!(
        memory.read_array::<1>(0x11000),
        Err(MemoryError::Bus(0x11000))
    );
    assert_eq!(file.poll(1, true).0, 0);
    let peer = memory.share();
    let fault = {
        let _user = UserAccessScope::for_memory(&peer)
            .expect("original shared mm enables user-only faults");
        pending(peer.read_array::<1>(0x11000).unwrap_err())
    };
    finish(
        &mut memory,
        file.fill(0x11000, Some(vec![9; PAGE_SIZE as usize]), true)
            .unwrap(),
    );
    assert!(fault.wait.ready());
    assert_eq!(peer.read_array::<1>(0x11000).unwrap(), [9]);
}

#[test]
fn rejected_registration_never_attaches_and_disjoint_handlers_share_one_registry() {
    let mut memory = memory();
    let first = memory.userfaultfd(false);
    let second = memory.userfaultfd(false);
    first.initialize().unwrap();
    second.initialize().unwrap();
    let unmapped = first.register(0x30000, PAGE_SIZE).unwrap();
    assert!(memory.activate_proc_reads());
    assert_eq!(unmapped.result(), Some(Err(12)));
    assert!(first.faults.get().is_none());
    assert!(memory.owner.mm.userfaults.is_none());
    assert!(!memory.async_faults_possible());
    finish(&mut memory, first.register(0x10000, PAGE_SIZE).unwrap());
    let conflict = second.register(0x10000, PAGE_SIZE).unwrap();
    assert!(memory.activate_proc_reads());
    assert_eq!(conflict.result(), Some(Err(16)));
    assert!(second.faults.get().is_none());
    let foreign = second.fill(0x10000, None, true).unwrap();
    assert!(memory.activate_proc_reads());
    assert_eq!(foreign.result(), Some(Err(2)));
    finish(&mut memory, second.register(0x11000, PAGE_SIZE).unwrap());
    let faults = memory.owner.mm.userfaults.as_ref().unwrap();
    assert!(Arc::ptr_eq(faults, first.faults.get().unwrap()));
    assert!(Arc::ptr_eq(faults, second.faults.get().unwrap()));
    let a = pending(memory.read_array::<1>(0x10000).unwrap_err());
    let b = pending(memory.read_array::<1>(0x11000).unwrap_err());
    drop(first);
    assert!(a.wait.ready() && !b.wait.ready());
    assert_eq!(second.read(64).unwrap().len(), 32);
    drop(second);
    assert!(b.wait.ready());
    assert!(!memory.userfaults_active());
}

#[test]
fn unregister_capability_covers_other_contexts_in_the_original_mm() {
    let mut memory = memory();
    let owner = memory.userfaultfd(false);
    let other = memory.userfaultfd(false);
    owner.initialize().unwrap();
    other.initialize().unwrap();
    finish(
        &mut memory,
        owner.register(0x10000, PAGE_SIZE * 32).unwrap(),
    );
    let missing = pending(memory.read_array::<1>(0x11000).unwrap_err());
    // Linux's unregister is scoped to the fd's mm, not the context that
    // previously registered each VMA. Closing other still affects only its own.
    finish(&mut memory, other.unregister(0x11000, PAGE_SIZE).unwrap());
    assert!(missing.wait.ready());
    assert_eq!(memory.read_array::<1>(0x11000).unwrap(), [0]);
    let missing = pending(memory.read_array::<1>(0x12000).unwrap_err());
    drop(other);
    assert!(!missing.wait.ready());
    drop(owner);
    assert!(missing.wait.ready());
}

#[test]
fn eager_copy_follows_migration_while_an_accepted_fault_keeps_its_original_owner() {
    let mut memory = memory();
    let first = MemoryCgroup::new(None);
    let second = MemoryCgroup::new(None);
    let actor = Arc::new(CgroupMemoryTarget::default());
    actor.set(Some(first.clone()));
    let file = {
        let _scope = actor.scope();
        let accepted = CgroupMemoryContext::capture();
        let _accepted = accepted.enter();
        memory.userfaultfd(false)
    };
    file.initialize().unwrap();
    finish(&mut memory, file.register(0x10000, PAGE_SIZE * 32).unwrap());
    actor.set(Some(second.clone()));
    finish(
        &mut memory,
        file.fill(0x10000, Some(vec![1; PAGE_SIZE as usize]), true)
            .unwrap(),
    );
    assert_eq!(first.current(), 0);
    assert_eq!(second.current(), PAGE_SIZE as usize);
    actor.set(Some(first.clone()));
    let fault = {
        let _scope = actor.scope();
        pending(memory.read_array::<1>(0x11000).unwrap_err())
    };
    actor.set(Some(second.clone()));
    finish(
        &mut memory,
        file.fill(0x11000, Some(vec![2; PAGE_SIZE as usize]), true)
            .unwrap(),
    );
    assert!(fault.wait.ready());
    assert_eq!(first.current(), PAGE_SIZE as usize);
    assert_eq!(second.current(), PAGE_SIZE as usize);
}

#[test]
fn fill_covers_faults_arriving_after_allocation_selection_and_before_publication() {
    for wake in [true, false] {
        let mut memory = memory();
        let file = memory.userfaultfd(false);
        file.initialize().unwrap();
        let page = 0x11000;
        finish(&mut memory, file.register(page, PAGE_SIZE).unwrap());
        let early = pending(memory.read_array::<1>(page).unwrap_err());
        // Hold precisely the first fault selected by the fill preflight.
        let first = file
            .faults
            .get()
            .unwrap()
            .0
            .inspect(|state| state.pending.first(page))
            .unwrap();
        let late = pending(
            file.faults
                .get()
                .unwrap()
                .check(page, Access::Write)
                .unwrap_err(),
        );
        file.faults.get().unwrap().filled(page, file.id, wake);
        assert_eq!(file.read(64), Err(11));
        assert_eq!(file.poll(1, true).0, 0);
        assert_eq!(early.wait.ready(), wake);
        assert_eq!(late.wait.ready(), wake);
        file.wake(page, PAGE_SIZE).unwrap();
        assert!(early.wait.ready() && late.wait.ready());
        assert!(file
            .faults
            .get()
            .unwrap()
            .0
            .inspect(|state| state.pending.first(page).is_none()));
        drop(first);
    }
}

#[test]
fn thousands_of_same_page_waiters_cancel_and_read_independently() {
    let mut memory = memory();
    let file = memory.userfaultfd(false);
    file.initialize().unwrap();
    let page = 0x10000;
    finish(&mut memory, file.register(page, PAGE_SIZE * 2).unwrap());
    let mut waiters = Vec::new();
    for i in 0..8193 {
        let at = page + (i % 2) * PAGE_SIZE;
        let fault = pending(
            file.faults
                .get()
                .unwrap()
                .check(at, Access::Read)
                .unwrap_err(),
        );
        waiters.push((i, at, fault));
    }
    waiters.retain(|(i, _, _)| i % 3 != 1);
    let mut remaining = waiters.as_slice();
    while !remaining.is_empty() {
        let messages = file.read(32 * 61 + 31).unwrap();
        assert_eq!(messages.len(), 32 * remaining.len().min(61));
        for msg in messages.chunks_exact(32) {
            assert_eq!(
                u64::from_le_bytes(msg[16..24].try_into().unwrap()),
                remaining[0].1
            );
            remaining = &remaining[1..];
        }
    }
    assert_eq!(file.read(32), Err(11));
    file.wake(page, PAGE_SIZE).unwrap();
    for (_, at, fault) in &waiters {
        assert_eq!(fault.wait.ready(), *at == page);
    }
    drop(waiters);
    assert!(file
        .faults
        .get()
        .unwrap()
        .0
        .inspect(|state| state.pending.is_empty()));
}

#[test]
fn concurrent_read_cancel_wake_and_close_leave_no_live_subscriptions() {
    let mut memory = memory();
    let file = memory.userfaultfd(false);
    file.initialize().unwrap();
    let page = 0x11000;
    finish(&mut memory, file.register(page, PAGE_SIZE).unwrap());
    let waiters: Vec<_> = (0..512)
        .map(|_| {
            pending(
                file.faults
                    .get()
                    .unwrap()
                    .check(page, Access::Read)
                    .unwrap_err(),
            )
        })
        .collect();
    let (keep, cancel): (Vec<_>, Vec<_>) = waiters
        .into_iter()
        .enumerate()
        .partition(|(i, _)| i % 2 == 0);
    let start = std::sync::Barrier::new(3);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            drop(cancel);
        });
        scope.spawn(|| {
            start.wait();
            while file.read(32 * 7).is_ok() {}
        });
        start.wait();
        file.wake(page, PAGE_SIZE).unwrap();
    });
    assert!(keep.iter().all(|(_, fault)| fault.wait.ready()));
    assert!(file
        .faults
        .get()
        .unwrap()
        .0
        .inspect(|state| state.pending.is_empty()));
    let last = pending(
        file.faults
            .get()
            .unwrap()
            .check(page, Access::Read)
            .unwrap_err(),
    );
    drop(file);
    assert!(last.wait.ready());
}

#[test]
fn probe_keeps_existing_translations_and_only_registration_introduces_waits() {
    for hardware in [false, true] {
        let mut m = memory();
        let mut registry = parallel::Registry::default();
        if hardware {
            registry.use_fastmem();
        }
        let view = m.parallel_view(&mut registry).unwrap();
        let file = m.userfaultfd(false);
        file.initialize().unwrap();
        assert!(m.owner.software_cache.is_some());
        assert!(!view.userfaults_active());
        assert!(!view.async_faults_possible());
        assert_eq!(view.read_array::<1>(0x10000), Ok([0]));
        let request = file.register(0x11000, PAGE_SIZE).unwrap();
        assert!(!m.activate_proc_reads());
        assert!(request.result().is_none());
        drop(view);
        finish(&mut m, request);
        let view = m.parallel_view(&mut registry).unwrap();
        assert!(view.userfaults_active() && view.async_faults_possible());
        let wait = pending(view.read_array::<1>(0x11000).unwrap_err());
        drop(file);
        assert!(wait.wait.ready());
        assert!(!view.userfaults_active() && view.async_faults_possible());
        assert_eq!(view.read_array::<1>(0x11000), Ok([0]));
    }
}

#[test]
fn original_root_waits_without_instantiating_storage_and_never_resumes_into_an_old_mapping() {
    let mut m = Memory::unprojected(1 << 24);
    let base = 1 << 36;
    let address = base + 23;
    m.map(base, 1 << 28, Permissions::R).unwrap();
    m.memory_report().bind_read_waker(Arc::new(|_| {}));
    let file = m.userfaultfd(false);
    file.initialize().unwrap();
    finish(&mut m, file.register(base, PAGE_SIZE).unwrap());
    m.prepare_hardware().unwrap();
    let fault = |m: &Memory, access| {
        let read = m.owner.mm.read_root().ok().unwrap();
        read.fault_page(address, Some(access)).err().unwrap()
    };
    assert_eq!(
        fault(&m, Access::Write),
        MemoryError::Permission {
            address,
            access: Access::Write
        }
    );
    assert_eq!(file.read(32), Err(11));
    drop(pending(fault(&m, Access::Read)));
    assert_eq!(file.read(32), Err(11));
    let missing = pending(fault(&m, Access::Read));
    assert_eq!(file.read(32).unwrap().len(), 32);
    assert_eq!(m.resident_bytes(), 0);
    assert!(m
        .owner
        .anonymous
        .containing(base)
        .unwrap()
        .1
        .template
        .store
        .lookup(base)
        .is_none());
    assert!(m.owner.mm.admission.try_write().is_some());
    m.unmap(base, PAGE_SIZE).unwrap();
    assert!(missing.wait.ready());
    m.reserve(base, PAGE_SIZE, false).unwrap();
    m.prepare_hardware().unwrap();
    assert_eq!(
        fault(&m, Access::Read),
        MemoryError::Permission {
            address,
            access: Access::Read
        }
    );
    assert_eq!(m.resident_bytes(), 0);
    assert!(m.owner.mmu.is_none() && m.owner.software_cache.is_none());
}
#[test]
fn missing_registration_precedes_sparse_storage_and_follows_vma_permissions() {
    for hardware in [false, true] {
        let mut m = memory();
        let base = 1 << 34;
        m.map(base, 1 << 30, Permissions::R).unwrap();
        let file = m.userfaultfd(false);
        file.initialize().unwrap();
        finish(&mut m, file.register(base, PAGE_SIZE).unwrap());
        let store = m
            .owner
            .anonymous
            .containing(base)
            .unwrap()
            .1
            .template
            .store
            .clone();
        assert!(store.lookup(base).is_none());
        let mut registry = parallel::Registry::default();
        if hardware {
            registry.use_fastmem();
        }
        let mut view = m.parallel_view(&mut registry).unwrap();
        let (denied, missing) = if hardware {
            view.enable_fastmem();
            let fault = |access| {
                // SAFETY: the sole hardware actor. Both faults must resolve
                // before a physical allocation or byte alias is attempted.
                unsafe {
                    view.export_hardware_page(base, access, |_| panic!("premature allocation"))
                }
                .err()
                .unwrap()
            };
            (fault(Access::Write), fault(Access::Read))
        } else {
            (
                view.write_array(base, [9]).unwrap_err(),
                view.read_array::<1>(base).unwrap_err(),
            )
        };
        assert_eq!(
            denied,
            MemoryError::Permission {
                address: base,
                access: Access::Write
            }
        );
        let wait = pending(missing);
        assert!(store.lookup(base).is_none());
        assert_eq!(file.read(64).unwrap().len(), 32);
        drop(view);
        finish(
            &mut m,
            file.fill(base, Some(vec![47; PAGE_SIZE as usize]), true)
                .unwrap(),
        );
        assert!(wait.wait.ready());
        assert_eq!(m.read_array::<1>(base), Ok([47]));
    }
}

#[test]
fn rerun_isolates_old_handlers_waiters_and_their_cleanup() {
    let mut m = memory();
    let mut peer = m.share();
    let old = m.userfaultfd(false);
    old.initialize().unwrap();
    finish(&mut peer, old.register(0x10000, PAGE_SIZE).unwrap());
    let view = m.parallel_view(&mut Default::default()).unwrap();
    let wait = pending(view.read_array::<1>(0x10000).unwrap_err());
    peer.retire_memory_report();
    assert!(wait.wait.ready());
    assert_eq!(m.renew_memory_report(), Err(MemoryError::BackingIo(16)));
    assert!(peer.has_memory_report(&old.report));
    drop(view);
    peer.renew_memory_report().unwrap();
    let live = m.memory_report();
    live.bind_read_waker(Arc::new(|_| {}));
    assert!(live.alive());
    assert!(!m.has_memory_report(&old.report));
    assert!(!peer.async_faults_possible());
    let new = peer.userfaultfd(false);
    assert!(new.faults.get().is_none());
    new.initialize().unwrap();
    finish(&mut m, new.register(0x10000, PAGE_SIZE).unwrap());
    assert!(!Arc::ptr_eq(
        old.faults.get().unwrap(),
        new.faults.get().unwrap()
    ));
    let fault = pending(peer.read_array::<1>(0x10000).unwrap_err());
    assert!(matches!(old.register(0x10000, PAGE_SIZE), Err(3)));
    assert!(matches!(old.fill(0x10000, None, true), Err(3)));
    drop(old);
    assert!(!fault.wait.ready());
    assert_eq!(new.read(32).unwrap().len(), 32);
    finish(
        &mut peer,
        new.fill(0x10000, Some(vec![63; PAGE_SIZE as usize]), true)
            .unwrap(),
    );
    assert!(fault.wait.ready());
    assert_eq!(m.read_array::<1>(0x10000), Ok([63]));
}

#[test]
fn closing_or_unregistering_a_handler_preserves_the_accepted_copy_prefix() {
    for unregister in [false, true] {
        let mut m = memory();
        m.write(0x10ffd, b"old").unwrap();
        let file = m.userfaultfd(false);
        file.initialize().unwrap();
        finish(&mut m, file.register(0x11000, PAGE_SIZE).unwrap());
        let input = CopiedInput::default();
        let mut buffer = [0; 6];
        let fault = pending(input.read(&m, 0x10ffd, &mut buffer).unwrap_err());
        m.write(0x10ffd, b"new").unwrap();
        if unregister {
            finish(&mut m, file.unregister(0x11000, PAGE_SIZE).unwrap());
        } else {
            drop(file);
        }
        assert!(fault.wait.ready());
        m.write(0x11000, b"end").unwrap();
        input.read(&m, 0x10ffd, &mut buffer).unwrap();
        assert_eq!(&buffer, b"oldend");
        input.clear();
        input.read(&m, 0x10ffd, &mut buffer).unwrap();
        assert_eq!(&buffer, b"newend");
        assert!(!m.try_fork().unwrap().async_faults_possible());
    }
}
