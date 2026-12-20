// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_memory::{parallel::Registry, Memory, Permissions};
const CODE: u64 = 0x400000;
const DATA: u64 = 0x1_0000_0000;
fn memory(code: &[u8]) -> Memory {
    let mut memory = Memory::default();
    memory.map(CODE, 4096, Permissions::RW).unwrap();
    memory.write(CODE, code).unwrap();
    memory.protect(CODE, 4096, Permissions::RX).unwrap();
    memory.map(DATA, 4096, Permissions::RW).unwrap();
    SharedSpace::prepare(&mut memory, &mut Registry::default()).unwrap();
    memory
}
#[test]
#[ignore = "requires real Linux/amd64 KVM and 4KiB host pages"]
fn pending_hard_exceptions_finish_before_task_transfer() {
    let mut memory = memory(&[0x49, 0xff, 0xc4, 0xeb, 0xfb]);
    let mut registry = Registry::default();
    registry.use_hardware();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    view.enable_hardware();
    let mut e = Executor::new().unwrap();
    let mut state = X86_64UserState::for_exec(CODE, 0x7fff_ffff_e000);
    state.fs_base = DATA + 0x100;
    state.gs_base = DATA + 0x200;
    for vector in [6, 14, 1] {
        assert!(matches!(
            e.run(&mut state, &mut view, Duration::from_millis(5)),
            Outcome::Yield { .. }
        ));
        let before = state.clone();
        let mut events = e.machine.events().unwrap();
        events.exception.injected = 1;
        events.exception.pending = 0;
        events.exception.nr = vector;
        events.exception.has_error_code = u8::from(vector == 14);
        events.exception.error_code = if vector == 14 { 4 } else { 0 };
        if vector == 14 {
            let mut s = e.machine.cpu.get_sregs().unwrap();
            s.cr2 = DATA + 4096;
            e.machine.cpu.set_sregs(&s).unwrap();
        }
        if vector == 1 {
            let mut d = e.machine.cpu.get_debug_regs().unwrap();
            d.dr6 = 0xffff4ff0;
            e.machine.cpu.set_debug_regs(&d).unwrap();
        }
        e.machine.cpu.set_vcpu_events(&events).unwrap();
        assert!(
            e.machine.restore(&before).is_err(),
            "queued hardware event cannot move to another task"
        );
        assert_eq!(e.checkpoint(&mut state).unwrap(), Some(2));
        assert_eq!(
            state.regs.r12, before.regs.r12,
            "delivery executes no more user instructions"
        );
        assert_eq!(state.regs.rip, before.regs.rip);
        assert_eq!(state.fp, before.fp);
        assert_eq!(
            (state.fs_base, state.gs_base),
            (before.fs_base, before.gs_base)
        );
        assert_eq!(state.trap, u64::from(vector));
        assert!(e.machine.events().unwrap().exception.injected == 0);
        if vector == 14 {
            assert_eq!(state.fault_address, DATA + 4096);
            assert_eq!(state.error_code, 4);
        }
        if vector == 1 {
            assert_eq!(e.machine.debug_status() & 0x400f, 0x4000);
        }
        e.machine.restore(&state).unwrap();
    }
}
#[test]
#[ignore = "requires real Linux/amd64 KVM and 4KiB host pages"]
fn host_byte_lease_returns_wait_and_recovers_after_original_wakeup() {
    let mut memory = memory(&[0x48, 0x8b, 0x1f, 0x48, 0xc7, 0xc0, 39, 0, 0, 0, 0x0f, 0x05]);
    memory.write_array(DATA, 7u64.to_le_bytes()).unwrap();
    let mut registry = Registry::default();
    registry.use_hardware();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    view.enable_hardware();
    let mut state = X86_64UserState::for_exec(CODE, 0x7fff_ffff_e000);
    state.regs.rdi = DATA;
    let mut e = Executor::new().unwrap();
    assert!(matches!(
        e.run(&mut state, &mut view, Duration::from_secs(1)),
        Outcome::Syscall { .. }
    ));
    assert_eq!(state.regs.rbx, 7);
    let owner = e.space().tables.binding(DATA).unwrap().owner;
    owner.begin_host_access();
    state.regs.rip = CODE;
    let outcome = e.run(&mut state, &mut view, Duration::from_secs(1));
    assert!(matches!(outcome, Outcome::Yield { .. }), "{outcome:?}");
    let wait = e.take_wait().expect("original storage lease has a waiter");
    assert!(!wait.ready());
    assert_eq!(state.regs.rip, CODE, "revoked load has not retired");
    unsafe {
        owner.pointer().cast::<u64>().write(99);
    }
    owner.end_host_access();
    assert!(
        wait.ready(),
        "original storage completion wakes without a polling bus"
    );
    assert!(matches!(
        e.run(&mut state, &mut view, Duration::from_secs(1)),
        Outcome::Syscall { .. }
    ));
    assert_eq!(state.regs.rbx, 99);
}
#[test]
#[ignore = "requires real Linux/amd64 KVM and 4KiB host pages"]
fn assignment_keeps_short_syscall_budget_and_rearms_shorter_deadline() {
    let mut memory = memory(&[0x0f, 0x05, 0xeb, 0xfc]);
    let mut registry = Registry::default();
    registry.use_hardware();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    view.enable_hardware();
    let mut state = X86_64UserState::for_exec(CODE, 0x7fff_ffff_e000);
    let mut e = Executor::new().unwrap();
    e.begin_assignment().unwrap();
    let mut end = None;
    for _ in 0..16 {
        assert!(matches!(
            e.run(&mut state, &mut view, Duration::from_secs(2)),
            Outcome::Syscall { .. }
        ));
        let now = e.budget.as_ref().unwrap().0;
        assert_eq!(
            *end.get_or_insert(now),
            now,
            "short syscall must not renew the assignment budget"
        );
    }
    assert!(matches!(
        e.run(&mut state, &mut view, Duration::from_millis(15)),
        Outcome::Syscall { .. }
    ));
    let short = e.budget.as_ref().unwrap().0;
    assert!(short < end.unwrap());
    std::thread::sleep(Duration::from_millis(25));
    let saved = state.clone();
    assert!(matches!(
        e.run(&mut state, &mut view, Duration::from_secs(2)),
        Outcome::Yield { .. }
    ));
    assert_eq!(state, saved);
    assert!(e.budget.is_none());
    assert!(matches!(
        e.run(&mut state, &mut view, Duration::from_secs(1)),
        Outcome::Syscall { .. }
    ));
    e.finish_assignment();
    assert!(e.budget.is_none());
}

#[test]
#[ignore = "requires real Linux/amd64 KVM and 4KiB host pages"]
fn hidden_software_breakpoint_is_replayed_only_by_its_original_task() {
    let mut code = vec![0x49, 0xff, 0xc4, 0xeb, 0xfb];
    code.resize(0x40, 0x90);
    code.push(0xcc);
    code.resize(0x80, 0x90);
    code.extend_from_slice(&[0x0f, 0x05]);
    let mut memory = memory(&code);
    let mut registry = Registry::default();
    registry.use_hardware();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    view.enable_hardware();
    let mut e = Executor::new().unwrap();
    let mut original = X86_64UserState::for_exec(CODE, 0x7fff_ffff_e000);
    assert!(matches!(
        e.run(&mut original, &mut view, Duration::from_millis(5)),
        Outcome::Yield { .. }
    ));
    // Reproduce KVM's visible state for a queued software trap: no visible
    // event, and RIP still at its opcode. The migration API omits its length.
    let mut regs = e.machine.regs().unwrap();
    regs.rip = CODE + 0x40;
    e.machine.cpu.set_regs(&regs).unwrap();
    let mut events = e.machine.events().unwrap();
    events.exception.injected = 1;
    events.exception.pending = 0;
    events.exception.nr = 3;
    events.exception.has_error_code = 0;
    events.exception.error_code = 0;
    e.machine.cpu.set_vcpu_events(&events).unwrap();
    let visible = e.machine.events().unwrap();
    assert_eq!(
        (visible.exception.injected, visible.exception.pending),
        (0, 0)
    );
    assert_eq!(e.checkpoint(&mut original).unwrap(), None);
    assert_eq!(original.regs.rip, CODE + 0x40);
    let mut other = original.clone();
    other.regs.rip = CODE + 0x80;
    let outcome = e.run(&mut other, &mut view, Duration::from_secs(1));
    assert!(
        matches!(outcome, Outcome::Syscall { .. }),
        "old software trap crossed tasks: {outcome:?}"
    );
    assert_eq!(other.regs.rip, CODE + 0x82);
    let outcome = e.run(&mut original, &mut view, Duration::from_secs(1));
    assert!(
        matches!(outcome,Outcome::Fault(Fault::Exception(ref exception)) if exception.vector==3 && exception.pc==CODE+0x41),
        "original task must replay its own breakpoint: {outcome:?}"
    );
}

// Load through the hardware MMU, then leave through the original syscall path.
const LOAD: &[u8] = &[0x48, 0x8b, 0x1f, 0x0f, 0x05];
fn execute(
    e: &mut Executor,
    memory: &mut Memory,
    registry: &mut Registry,
    pc: u64,
) -> (Outcome, X86_64UserState) {
    SharedSpace::prepare(memory, registry).unwrap();
    let mut view = memory.parallel_view(registry).unwrap();
    view.enable_hardware();
    let mut state = X86_64UserState::for_exec(pc, 0x7fff_ffff_e000);
    state.regs.rdi = DATA;
    state.regs.rbx = 73;
    let outcome = e.run(&mut state, &mut view, Duration::from_secs(1));
    drop(view);
    memory.commit_parallel().unwrap();
    (outcome, state)
}
fn load(e: &mut Executor, memory: &mut Memory, registry: &mut Registry, expected: u64) {
    let (outcome, state) = execute(e, memory, registry, CODE);
    assert!(matches!(outcome, Outcome::Syscall { .. }), "{outcome:?}");
    assert_eq!(state.regs.rbx, expected);
}
#[test]
#[ignore = "requires real Linux/amd64 KVM and 4KiB host pages"]
fn private_root_is_stable_and_shared_mms_isolate_same_addresses() {
    let mut a = memory(LOAD);
    a.write_array(DATA, 11u64.to_le_bytes()).unwrap();
    let mut b = a.clone();
    b.write_array(DATA, 22u64.to_le_bytes()).unwrap();
    SharedSpace::prepare(&mut b, &mut Registry::default()).unwrap();
    let mut registry = Registry::default();
    registry.use_hardware();
    let mut e = Executor::new().unwrap();
    load(&mut e, &mut a, &mut registry, 11);
    let first = e.machine.root_address();
    load(&mut e, &mut b, &mut registry, 22);
    let second = e.machine.root_address();
    assert_eq!(
        first, second,
        "one immutable private supervisor root per CPU"
    );
    let faults = e.shadow_faults;
    for _ in 0..16 {
        load(&mut e, &mut a, &mut registry, 11);
        assert_eq!(e.machine.root_address(), first);
        load(&mut e, &mut b, &mut registry, 22);
        assert_eq!(e.machine.root_address(), second);
    }
    assert_eq!(
        e.shadow_faults, faults,
        "warm mm switches must not rebuild translations"
    );
    assert_eq!(e.mapped_bytes(), 2 * PAGE);
}
#[test]
#[ignore = "requires real Linux/amd64 KVM and 4KiB host pages"]
fn cached_root_revalidates_inactive_protection_replacement_and_cow() {
    let mut code = LOAD.to_vec();
    code.resize(16, 0x90);
    code.extend_from_slice(&[0x48, 0x89, 0x1f, 0x0f, 0x05]); // mov [rdi], rbx; syscall
    let mut a = memory(&code);
    a.write_array(DATA, 11u64.to_le_bytes()).unwrap();
    let mut b = memory(LOAD);
    b.write_array(DATA, 22u64.to_le_bytes()).unwrap();
    let mut registry = Registry::default();
    registry.use_hardware();
    let mut e = Executor::new().unwrap();
    load(&mut e, &mut a, &mut registry, 11);
    load(&mut e, &mut b, &mut registry, 22);
    a.protect(DATA, PAGE as u64, Permissions::R).unwrap();
    let (outcome, _) = execute(&mut e, &mut a, &mut registry, CODE + 16);
    assert!(
        matches!(outcome, Outcome::Fault(Fault::Memory { .. })),
        "{outcome:?}"
    );
    load(&mut e, &mut b, &mut registry, 22);
    a.unmap(DATA, PAGE as u64).unwrap();
    let (outcome, _) = execute(&mut e, &mut a, &mut registry, CODE);
    assert!(
        matches!(outcome, Outcome::Fault(Fault::Memory { .. })),
        "{outcome:?}"
    );
    load(&mut e, &mut b, &mut registry, 22);
    a.map(DATA, PAGE as u64, Permissions::RW).unwrap();
    a.write_array(DATA, 33u64.to_le_bytes()).unwrap();
    load(&mut e, &mut a, &mut registry, 33);
    load(&mut e, &mut b, &mut registry, 22);
    let mut child = a.clone();
    SharedSpace::prepare(&mut child, &mut Registry::default()).unwrap();
    let (outcome, _) = execute(&mut e, &mut a, &mut registry, CODE + 16);
    assert!(matches!(outcome, Outcome::Syscall { .. }), "{outcome:?}");
    load(&mut e, &mut child, &mut registry, 33);
    load(&mut e, &mut a, &mut registry, 73);
    load(&mut e, &mut b, &mut registry, 22);
}
#[test]
#[ignore = "requires real Linux/amd64 KVM and 4KiB host pages"]
fn mm_owners_retire_after_detachment_without_a_worker_lru() {
    let mut e = Executor::new().unwrap();
    let mut registry = Registry::default();
    registry.use_hardware();
    let root = e.machine.root_address();
    let mut previous = std::sync::Weak::<SharedSpace>::new();
    for index in 0..68 {
        let mut m = memory(LOAD);
        m.write_array(DATA, (index as u64).to_le_bytes()).unwrap();
        load(&mut e, &mut m, &mut registry, index as u64);
        assert_eq!(root, e.machine.root_address());
        assert!(
            previous.upgrade().is_none(),
            "detached mm is not kept in a worker cache"
        );
        previous = Arc::downgrade(e.space());
        drop(m);
        assert!(
            previous.upgrade().is_some(),
            "still-installed root retains its owner"
        );
    }
    drop(e);
    assert!(
        previous.upgrade().is_none(),
        "CPU drop detaches before releasing its final mm"
    );
}

const RANGE: u64 = trames_memory::HARDWARE_MAPPING_CHUNK_SIZE;
fn space_register_probe(
    view: &View,
    interrupt: &Arc<Interrupt>,
) -> trames_memory::TlbLease<Interrupt> {
    view.mm()
        .execution_state::<SharedSpace>()
        .unwrap()
        .register(4096, interrupt)
}
#[test]
#[ignore = "requires real Linux/amd64 KVM"]
fn live_anonymous_edits_without_present_ptes_do_not_cancel_native_cpus() {
    use trames_memory::AnonymousEdit;
    const LIVE: u64 = 0x2_0000_0000;
    let mut memory = memory(&[0xb8, 39, 0, 0, 0, 0x0f, 0x05]);
    memory.map(LIVE, RANGE, Permissions::RW).unwrap();
    let mut registry = Registry::default();
    SharedSpace::prepare(&mut memory, &mut registry).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    view.enable_hardware();
    let space = view.mm().execution_state::<SharedSpace>().unwrap();
    view.write_array(LIVE, 17u64.to_le_bytes()).unwrap();
    let generation = space.tables.tlb_generation();
    let probe_interrupt = crate::deadline::Interrupt::new().unwrap();
    let _probe = space_register_probe(&view, &probe_interrupt);
    let _running = probe_interrupt.requests.enter().unwrap();
    let cancels = probe_interrupt
        .tlb_kicks
        .load(std::sync::atomic::Ordering::Relaxed);
    memory
        .edit_anonymous_live(LIVE, PAGE as u64, AnonymousEdit::Discard)
        .unwrap()
        .unwrap();
    view.refresh_mappings();
    assert_eq!(view.read_array::<8>(LIVE).unwrap(), [0; 8]);
    memory
        .edit_anonymous_live(LIVE, PAGE as u64, AnonymousEdit::Unmap)
        .unwrap()
        .unwrap();
    view.refresh_mappings();
    assert_eq!(view.read_array::<8>(LIVE), Err(MemoryError::Unmapped(LIVE)));
    assert_eq!(space.tables.tlb_generation(), generation);
    assert_eq!(
        probe_interrupt
            .tlb_kicks
            .load(std::sync::atomic::Ordering::Relaxed),
        cancels
    );
    assert_eq!(registry.metrics.full_rebuilds, 1);
}

#[test]
#[ignore = "requires real Linux/amd64 KVM"]
fn live_discard_splits_large_ptes_and_inactive_cpus_flush_before_reentry() {
    use trames_memory::AnonymousEdit;
    const LIVE: u64 = 0x2_0000_0000;
    // Load into RBX and return the original getpid syscall.
    let mut memory = Memory::new(trames_memory::ADDRESS_LIMIT as usize);
    memory.map(CODE, PAGE as u64, Permissions::RW).unwrap();
    memory
        .write(CODE, &[0x48, 0x8b, 0x1f, 0xb8, 39, 0, 0, 0, 0x0f, 0x05])
        .unwrap();
    memory.protect(CODE, PAGE as u64, Permissions::RX).unwrap();
    memory.map(LIVE, RANGE, Permissions::RW).unwrap();
    memory.prepare_hardware().unwrap();
    let mut registry = Registry::default();
    SharedSpace::prepare(&mut memory, &mut registry).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    view.enable_hardware();
    let mut executor = Executor::new().unwrap();
    let mut state = X86_64UserState::for_exec(CODE, 0x7fff_ffff_e000);
    state.regs.rdi = LIVE;
    assert!(matches!(
        executor.run(&mut state, &mut view, Duration::from_secs(1)),
        Outcome::Syscall { .. }
    ));
    assert!(executor.space().tables.binding(LIVE).unwrap().large);
    let probe_interrupt = crate::deadline::Interrupt::new().unwrap();
    let _probe = space_register_probe(&view, &probe_interrupt);
    let cancels = probe_interrupt
        .tlb_kicks
        .load(std::sync::atomic::Ordering::Relaxed);
    for round in 1..=32u64 {
        view.write_array(LIVE, round.to_le_bytes()).unwrap();
        state.regs.rip = CODE;
        assert!(matches!(
            executor.run(&mut state, &mut view, Duration::from_secs(1)),
            Outcome::Syscall { .. }
        ));
        assert_eq!(state.regs.rbx, round);
        // Alternate the Firefox 4 KiB and 64 KiB anonymous discard sizes.
        let len = if round & 1 == 0 {
            64 * 1024
        } else {
            PAGE as u64
        };
        memory
            .edit_anonymous_live(LIVE, len, AnonymousEdit::Discard)
            .unwrap()
            .unwrap();
        state.regs.rip = CODE;
        assert!(matches!(
            executor.run(&mut state, &mut view, Duration::from_secs(1)),
            Outcome::Syscall { .. }
        ));
        assert_eq!(state.regs.rbx, 0);
    }
    assert_eq!(
        probe_interrupt
            .tlb_kicks
            .load(std::sync::atomic::Ordering::Relaxed),
        cancels,
        "inactive VP only latches a reentry flush"
    );
    assert_eq!(registry.metrics.full_rebuilds, 1);
    assert_eq!(executor.space().tables.retired_count(), 0);
}

#[test]
#[ignore = "requires real Linux/amd64 KVM"]
fn twenty_native_readers_fault_after_completed_unmap_and_atomic_notification() {
    use trames_memory::{AnonymousEdit, AtomicOp};
    const LIVE: u64 = 0x2_0000_0000;
    // Cache the old translation, publish readiness, wait for the host's atomic
    // flag, then load the revoked VA. The final load must never reach getpid.
    let mut memory = memory(&[
        0x48, 0x8b, 0x1f, 0xf0, 0xff, 0x46, 8, 0x83, 0x3e, 0, 0x74, 0xfb, 0x48, 0x8b, 0x1f, 0xb8,
        39, 0, 0, 0, 0x0f, 0x05,
    ]);
    memory.map(LIVE, RANGE, Permissions::RW).unwrap();
    let mut registry = Registry::default();
    SharedSpace::prepare(&mut memory, &mut registry).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    view.enable_hardware();
    let space = view.mm().execution_state::<SharedSpace>().unwrap();
    // Allocate the controller's private monitor before freeing the old data
    // slot, so subsequent pressure exercises data reuse while all readers live.
    let mut controller = Executor::new().unwrap();
    controller.synchronize(&view).unwrap();
    std::thread::scope(|scope| {
        let mut readers = Vec::new();
        for _ in 0..20 {
            let mut view = view.clone();
            readers.push(scope.spawn(move || {
                let mut executor = Executor::new().unwrap();
                let mut state = X86_64UserState::for_exec(CODE, 0x7fff_ffff_e000);
                state.regs.rdi = LIVE;
                state.regs.rsi = DATA;
                let deadline = Instant::now() + Duration::from_secs(15);
                loop {
                    assert!(Instant::now() < deadline, "native reader did not finish");
                    match executor.run(&mut state, &mut view, Duration::from_secs(1)) {
                        Outcome::Yield { .. } => {}
                        outcome => {
                            assert!(
                                matches!(
                                    outcome,
                                    Outcome::Fault(Fault::Memory {
                                        error: MemoryError::Unmapped(LIVE),
                                        ..
                                    })
                                ),
                                "{outcome:?}"
                            );
                            assert_eq!(state.regs.rip, CODE + 12);
                            break;
                        }
                    }
                }
            }));
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while view.atomic_op(DATA + 8, 4, AtomicOp::Add(0)).unwrap() != 20 {
            assert!(
                Instant::now() < deadline,
                "twenty readers did not cache the old mapping"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        controller.synchronize(&view).unwrap();
        let (old_gpa, old_owner) = {
            let binding = space.tables.binding(LIVE).unwrap();
            (
                binding.owner.physical_address(),
                Arc::downgrade(&binding.owner),
            )
        };
        memory
            .edit_anonymous_live(LIVE, RANGE, AnonymousEdit::Unmap)
            .unwrap()
            .unwrap();
        // Program order after successful munmap is the tested Linux guarantee.
        view.refresh_mappings();
        let deadline = Instant::now() + Duration::from_secs(2);
        while old_owner.upgrade().is_some() {
            assert!(
                Instant::now() < deadline,
                "old software scopes did not release the withdrawn page"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        // KVM deliberately batches up to 31 retired 4KiB pages. A whole-
        // arena allocation attempt exercises its ordinary pressure drain,
        // rather than changing production reclamation to satisfy the fixture.
        let _pressure = controller.vm.allocate(64 << 20).unwrap();
        const OTHER: u64 = LIVE + RANGE;
        const MAGIC: u64 = 0xa5a5_a5a5_5a5a_5a5a;
        memory
            .map_anonymous_live(OTHER, 1024 * PAGE as u64)
            .unwrap();
        let mut reused = None;
        for i in 0..1024u64 {
            let at = OTHER + i * PAGE as u64;
            controller
                .map_page(
                    &mut view,
                    at,
                    Access::Write,
                    &X86_64UserState::for_exec(CODE, 0x7fff_ffff_e000),
                )
                .unwrap();
            if space.tables.binding(at).unwrap().physical == old_gpa {
                view.write_array(at, MAGIC.to_le_bytes()).unwrap();
                reused = Some(at);
                break;
            }
        }
        view.atomic_op(DATA, 4, AtomicOp::Swap(1)).unwrap();
        for reader in readers {
            reader.join().unwrap();
        }
        let reused = reused.expect("pressure-drained GPA was not reused at the new VA");
        assert_eq!(view.read_array::<8>(reused).unwrap(), MAGIC.to_le_bytes());
    });
    assert!(space.tables.binding(LIVE).is_none());
    assert_eq!(space.tables.retired_count(), 0);
}

#[test]
#[ignore = "requires real Linux/amd64 KVM"]
fn stopped_vcpu_fd_is_reused_while_the_mm_keeps_its_vm_alive() {
    let mut memory = memory(LOAD);
    let mut registry = Registry::default();
    memory.write_array(DATA, 91u64.to_le_bytes()).unwrap();
    let mut first_id = None;
    for _ in 0..128 {
        let mut executor = Executor::new().unwrap();
        assert_eq!(
            *first_id.get_or_insert(executor.machine.id),
            executor.machine.id
        );
        load(&mut executor, &mut memory, &mut registry, 91);
        let mut events = executor.machine.events().unwrap();
        events.exception.injected = 1;
        events.exception.nr = 6;
        events.nmi.pending = 1;
        executor.machine.cpu.set_vcpu_events(&events).unwrap();
        drop(executor);
    }
}
#[test]
#[ignore = "requires real Linux/amd64 KVM"]
fn twenty_native_cpus_share_one_mm_and_deduplicate_atomic_counter_faults() {
    let mut memory = memory(&[0xf0, 0xff, 0x07, 0xb8, 39, 0, 0, 0, 0x0f, 0x05]);
    let mut registry = Registry::default();
    SharedSpace::prepare(&mut memory, &mut registry).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    view.enable_hardware();
    let space = view.mm().execution_state::<SharedSpace>().unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(20));
    std::thread::scope(|scope| {
        let mut threads = Vec::new();
        for _ in 0..20 {
            let mut view = view.clone();
            let barrier = barrier.clone();
            threads.push(scope.spawn(move || {
                let mut executor = Executor::new().unwrap();
                let mut state = X86_64UserState::for_exec(CODE, 0x7fff_ffff_e000);
                state.regs.rdi = DATA;
                barrier.wait();
                let result = executor.run(&mut state, &mut view, Duration::from_secs(2));
                assert!(matches!(result, Outcome::Syscall { .. }), "{result:?}");
                executor.space().clone()
            }));
        }
        for thread in threads {
            assert!(Arc::ptr_eq(&space, &thread.join().unwrap()));
        }
    });
    assert_eq!(view.read_array::<4>(DATA).unwrap(), 20u32.to_le_bytes());
    assert_eq!(
        space.tables.mapped_pages(),
        2,
        "code and data each have exactly one shared mapping"
    );
    assert_eq!(space.tables.retired_count(), 0);
}

#[test]
#[ignore = "requires real Linux/amd64 KVM"]
fn active_peer_shootdowns_preserve_gprs_and_sse_without_full_handoffs() {
    use std::sync::mpsc;
    use trames_memory::AnonymousEdit;
    const LIVE: u64 = 0x2_0000_0000;
    // No guest data access in the loop. Edits target a different large mapping;
    // every GPR and SIMD byte must survive native EINTR/CR3 maintenance in place.
    let mut memory = Memory::new(trames_memory::ADDRESS_LIMIT as usize);
    memory.map(CODE, PAGE as u64, Permissions::RW).unwrap();
    memory.write(CODE, &[0xf3, 0x90, 0xeb, 0xfc]).unwrap();
    memory.protect(CODE, PAGE as u64, Permissions::RX).unwrap();
    memory.map(LIVE, RANGE, Permissions::RW).unwrap();
    let mut registry = Registry::default();
    SharedSpace::prepare(&mut memory, &mut registry).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    view.enable_hardware();
    let space = view.mm().execution_state::<SharedSpace>().unwrap();
    let mut controller = Executor::new().unwrap();
    controller.synchronize(&view).unwrap();
    // A cold instruction #PF can consume the first quantum. Its saved RF is
    // valid until retry, so it is not a steady-state PAUSE/JMP canary. Install
    // the shared code PTE before starting the unrelated data shootdowns.
    controller
        .map_page(
            &mut view,
            CODE,
            Access::Execute,
            &X86_64UserState::for_exec(CODE, 0x7fff_ffff_e000),
        )
        .unwrap();
    assert!(space.tables.lock(CODE).satisfies(CODE, Access::Execute));
    let workers = std::thread::available_parallelism().unwrap().get().min(32);
    let (send, receive) = mpsc::channel();
    let mut timings = Vec::new();
    std::thread::scope(|scope| {
        let mut readers = Vec::new();
        for worker in 0..workers {
            let mut view = view.clone();
            let send = send.clone();
            readers.push(scope.spawn(move || {
                let mut e = Executor::new().unwrap();
                let mut state = X86_64UserState::for_exec(CODE, 0x7fff_ffff_e000);
                state.regs.rax = 0xa001 + worker as u64;
                state.regs.rbx = 0xa002;
                state.regs.rcx = 0xa003;
                state.regs.rdx = 0xa004;
                state.regs.rsi = 0xa005;
                state.regs.rdi = 0xa006;
                state.regs.rbp = 0xa007;
                state.regs.r8 = 0xa008;
                state.regs.r9 = 0xa009;
                state.regs.r10 = 0xa00a;
                state.regs.r11 = 0xa00b;
                state.regs.r12 = 0xa00c;
                state.regs.r13 = 0xa00d;
                state.regs.r14 = 0xa00e;
                state.regs.r15 = 0xa00f;
                for (i, byte) in state.fp.0[160..416].iter_mut().enumerate() {
                    *byte = (i + worker) as u8;
                }
                let mut expected = state.clone();
                assert!(matches!(
                    e.run(&mut state, &mut view, Duration::from_millis(2)),
                    Outcome::Yield { .. }
                ));
                assert_eq!(e.shadow_faults, 0);
                assert!([CODE, CODE + 2].contains(&state.regs.rip));
                expected.regs.rip = state.regs.rip;
                assert_eq!(state, expected, "initial PAUSE/JMP canaries");
                let captures = e.machine.captures;
                let (release, ready) = mpsc::channel();
                send.send((e.interrupt.clone(), release)).unwrap();
                drop(send);
                ready.recv().unwrap();
                let result = e.run(&mut state, &mut view, Duration::from_secs(10));
                assert!(matches!(result, Outcome::Yield { .. }), "{result:?}");
                assert_eq!(
                    e.machine.captures - captures,
                    1,
                    "only final scheduler handoff exports a full context"
                );
                assert_eq!(e.shadow_faults, 0);
                assert!([CODE, CODE + 2].contains(&state.regs.rip));
                expected.regs.rip = state.regs.rip;
                assert_eq!(state, expected, "GPR/flags/x87/16 XMM/TLS canaries");
                e.interrupt
                    .tlb_kicks
                    .load(std::sync::atomic::Ordering::Relaxed)
            }));
        }
        // A failed setup assertion must close the channel and release its
        // waiting siblings instead of leaving them stuck at the barrier.
        drop(send);
        let (interrupts, releases): (Vec<_>, Vec<_>) = receive.into_iter().unzip();
        assert_eq!(interrupts.len(), workers);
        for release in releases {
            release.send(()).unwrap();
        }
        for round in 0..96 {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !interrupts.iter().all(|i| i.requests.running()) {
                assert!(
                    Instant::now() < deadline,
                    "all peers must enter their native run"
                );
                std::thread::sleep(Duration::from_micros(50));
            }
            for _ in 0..3 {
                controller
                    .map_page(
                        &mut view,
                        LIVE,
                        Access::Write,
                        &X86_64UserState::for_exec(CODE, 0x7fff_ffff_e000),
                    )
                    .unwrap();
                if space.tables.lock(LIVE).satisfies(LIVE, Access::Write) {
                    break;
                }
            }
            assert!(space.tables.lock(LIVE).satisfies(LIVE, Access::Write));
            let before = space.tables.tlb_generation();
            let start = Instant::now();
            let len = if round & 1 == 0 {
                PAGE as u64
            } else {
                64 * 1024
            };
            memory
                .edit_anonymous_live(LIVE, len, AnonymousEdit::Discard)
                .unwrap()
                .unwrap();
            timings.push(start.elapsed().as_nanos() as u64);
            assert!(space.tables.tlb_generation() > before);
        }
        for interrupt in interrupts {
            trames_execution::ExecutionInterrupt::request_exit(&*interrupt);
        }
        let kicks: usize = readers.into_iter().map(|r| r.join().unwrap()).sum();
        assert!(kicks > 0);
        println!(
            "tlb_only_mean_ns={}",
            space.tlb_measurements[0].load(std::sync::atomic::Ordering::Relaxed)
                / space.tlb_measurements[1].load(std::sync::atomic::Ordering::Relaxed)
        );
        println!("active_tlb_probe workers={workers} rounds=96 whole_edit_mean_ns={} max_ns={} kicks={kicks} full_handoffs_per_worker=1 ymm=unsupported", timings.iter().sum::<u64>() / timings.len() as u64, timings.iter().max().unwrap());
    });
    assert_eq!(space.tables.retired_count(), 0);
}
