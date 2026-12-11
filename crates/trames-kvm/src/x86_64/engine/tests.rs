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
    memory.prepare_hardware().unwrap();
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
    let owner = e.pages[&DATA].owner.upgrade().unwrap();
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
fn cached_roots_isolate_same_addresses_without_repeated_shadow_faults() {
    let mut a = memory(LOAD);
    a.write_array(DATA, 11u64.to_le_bytes()).unwrap();
    let mut b = a.clone();
    b.write_array(DATA, 22u64.to_le_bytes()).unwrap();
    b.prepare_hardware().unwrap();
    let mut registry = Registry::default();
    registry.use_hardware();
    let mut e = Executor::new().unwrap();
    load(&mut e, &mut a, &mut registry, 11);
    let first = e.machine.root_address();
    load(&mut e, &mut b, &mut registry, 22);
    let second = e.machine.root_address();
    assert_ne!(first, second);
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
    assert_eq!(e.spaces.len(), 1);
    assert_eq!(e.mapped_bytes(), 4 * PAGE);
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
    child.prepare_hardware().unwrap();
    let (outcome, _) = execute(&mut e, &mut a, &mut registry, CODE + 16);
    assert!(matches!(outcome, Outcome::Syscall { .. }), "{outcome:?}");
    load(&mut e, &mut child, &mut registry, 33);
    load(&mut e, &mut a, &mut registry, 73);
    load(&mut e, &mut b, &mut registry, 22);
}
#[test]
#[ignore = "requires real Linux/amd64 KVM and 4KiB host pages"]
fn cached_roots_are_bounded_and_retire_only_after_observed_flush() {
    let mut e = Executor::new().unwrap();
    let mut registry = Registry::default();
    registry.use_hardware();
    for index in 0..CACHED_SPACES + 4 {
        let mut m = memory(LOAD);
        m.write_array(DATA, (index as u64).to_le_bytes()).unwrap();
        let mut view = m.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let mut state = X86_64UserState::for_exec(CODE, 0x7fff_ffff_e000);
        state.regs.rdi = DATA;
        e.machine.restore(&state).unwrap();
        e.synchronize(&view).unwrap();
        assert!(e.spaces.len() < CACHED_SPACES);
        assert_eq!(
            e.machine.retired_space_count(),
            usize::from(index >= CACHED_SPACES),
            "root switches alone do not prove completion of the monitor's flush"
        );
        let outcome = e.run(&mut state, &mut view, Duration::from_secs(1));
        assert!(matches!(outcome, Outcome::Syscall { .. }), "{outcome:?}");
        assert_eq!(state.regs.rbx, index as u64);
        assert_eq!(e.machine.retired_space_count(), 0);
        let owner = e.pages[&DATA].owner.clone();
        drop(view);
        m.commit_parallel().unwrap();
        drop(m);
        assert!(
            owner.upgrade().is_none(),
            "cached translations cannot pin retired guest RAM"
        );
    }
    assert_eq!(e.spaces.len(), CACHED_SPACES - 1);
}
