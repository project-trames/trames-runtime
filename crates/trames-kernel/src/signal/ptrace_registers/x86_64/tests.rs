// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_memory::{Memory, Permissions};

fn memory(len: u64) -> Memory {
    let mut memory = Memory::default();
    memory.map(0x1000, 0x3000, Permissions::RW).unwrap();
    memory.write_array(0x1000, 0x1100u64.to_le_bytes()).unwrap();
    memory.write_array(0x1008, len.to_le_bytes()).unwrap();
    memory
}
fn wire(memory: &mut Memory, state: &crate::GuestState) {
    for (i, word) in words(state).into_iter().enumerate() {
        memory
            .write_array(0x1100 + i as u64 * 8, word.to_le_bytes())
            .unwrap();
    }
}
#[test]
fn native_regsets_keep_wire_order_original_number_tls_and_all_xmm() {
    let mut state = crate::GuestState::for_exec(0x400003, 0x8000);
    state.regs.r15 = 15;
    state.regs.r10 = 4;
    state.regs.rax = 42;
    state.orig_rax = 0x1234_0000_0039;
    state.fs_base = 0x5000;
    state.gs_base = 0x6000;
    state.fp.0[400..416].fill(0x5a);
    let mut memory = memory(0x1000);
    assert_eq!(read_regset(&state, 1, 0x1000, &mut memory), Ok(0));
    assert_eq!(memory.read_u64(0x1008).unwrap(), 216);
    for (index, value) in [
        (0, 15),
        (7, 4),
        (10, 42),
        (15, 0x1234_0000_0039),
        (16, 0x400003),
        (17, 0x33),
        (19, 0x8000),
        (21, 0x5000),
        (22, 0x6000),
    ] {
        assert_eq!(memory.read_u64(0x1100 + index * 8).unwrap(), value);
    }
    memory.write_array(0x1008, 8u64.to_le_bytes()).unwrap();
    memory.write_array(0x1100, 99u64.to_le_bytes()).unwrap();
    write_regset(&mut state, 1, 0x1000, &mut memory).unwrap();
    assert_eq!(
        (
            state.regs.r15,
            state.regs.rax,
            state.orig_rax,
            state.fs_base
        ),
        (99, 42, 0x1234_0000_0039, 0x5000)
    );
    memory.write_array(0x1008, 512u64.to_le_bytes()).unwrap();
    read_regset(&state, 2, 0x1000, &mut memory).unwrap();
    assert_eq!(memory.read_array::<16>(0x1100 + 400).unwrap(), [0x5a; 16]);
}
#[test]
fn later_bad_gp_word_and_output_fault_preserve_earlier_native_effects() {
    let mut state = crate::GuestState::default();
    let mut memory = memory(216);
    wire(&mut memory, &state);
    memory.write_array(0x1100, 99u64.to_le_bytes()).unwrap();
    memory
        .write_array(0x1100 + 15 * 8, 77u64.to_le_bytes())
        .unwrap();
    memory
        .write_array(0x1100 + 21 * 8, u64::MAX.to_le_bytes())
        .unwrap();
    assert_eq!(
        write_regset(&mut state, 1, 0x1000, &mut memory),
        Err(Errno(5))
    );
    assert_eq!((state.regs.r15, state.orig_rax, state.fs_base), (99, 77, 0));
    // iov_len copyout can fail after every GPR has already been installed.
    wire(&mut memory, &state);
    memory.write_array(0x1100, 100u64.to_le_bytes()).unwrap();
    memory.protect(0x1000, 0x1000, Permissions::R).unwrap();
    assert_eq!(
        write_regset(&mut state, 1, 0x1000, &mut memory),
        Err(Errno(14))
    );
    assert_eq!(state.regs.r15, 100);
}
#[test]
fn floating_regset_requires_complete_valid_image_and_keeps_state_on_failure() {
    let mut state = crate::GuestState::default();
    state.fp.0[400..416].fill(0x5a);
    let original = state.clone();
    let mut memory = memory(8);
    assert_eq!(
        write_regset(&mut state, 2, 0x1000, &mut memory),
        Err(Errno(22))
    );
    assert_eq!(state, original);
    memory.write_array(0x1008, 512u64.to_le_bytes()).unwrap();
    memory.write(0x1100, &state.fp.0).unwrap();
    memory
        .write_array(0x1100 + 24, u32::MAX.to_le_bytes())
        .unwrap();
    assert_eq!(
        write_regset(&mut state, 2, 0x1000, &mut memory),
        Err(Errno(22))
    );
    assert_eq!(state, original);
    memory
        .write_array(0x1100 + 24, 0x3f80u32.to_le_bytes())
        .unwrap();
    memory.write(0x1100 + 400, &[0xa5; 16]).unwrap();
    write_regset(&mut state, 2, 0x1000, &mut memory).unwrap();
    assert_eq!(&state.fp.0[400..416], &[0xa5; 16]);
    assert_eq!(
        (state.regs, state.orig_rax),
        (original.regs, original.orig_rax)
    );
}
#[test]
fn original_tracer_retains_amd64_override_even_when_setregset_later_fails() {
    use alloc::sync::Arc;
    let routes = IoRoutes {
        directory: Arc::default(),
        namespace: Default::default(),
        uid: 1000,
        euid: 1000,
    };
    let tracer = Arc::new(IoTask::default());
    let task = Arc::new(IoTask::default());
    routes.directory.publish(&tracer, 42, 42, 1, 1000, 1000);
    routes.directory.publish(&task, 43, 43, 42, 1000, 1000);
    let parentage = Arc::new(crate::task_parent::Parentage::default());
    parentage.set_parent_thread(42);
    task.bind_parentage(&parentage);
    let child = Arc::new(crate::children::Child::default());
    let children = Arc::new(crate::children::Children::default());
    tracer.lifecycle().bind_wait_children(&children);
    task.lifecycle()
        .bind(&child, Some(tracer.lifecycle()), 43, 1000);
    child.attach(Some(&children), 43, 42, 1000);
    assert_eq!(routes.trace_me(&task), Ok(0));
    let original = crate::GuestState::for_exec(0x400003, 0x8000);
    assert!(task.trace_point(5, None, || original.clone()));
    let mut memory = memory(216);
    wire(&mut memory, &original);
    memory.write_array(0x1100, 99u64.to_le_bytes()).unwrap();
    memory
        .write_array(0x1100 + 21 * 8, u64::MAX.to_le_bytes())
        .unwrap();
    assert_eq!(
        routes.ptrace(
            &tracer,
            [PTRACE_SETREGSET, 43, 1, 0x1000, 0, 0],
            &mut memory
        ),
        Err(Errno(5))
    );
    assert_eq!(
        routes.ptrace(
            &tracer,
            [PTRACE_GETREGSET, 43, 1, 0xab00_0000_0000_1000, 0, 0],
            &mut memory
        ),
        Err(Errno(14)),
        "amd64 must not strip ARM tags"
    );
    assert_eq!(
        routes.ptrace(&tracer, [PTRACE_CONT, 43, 0, 0, 0, 0], &mut memory),
        Ok(0)
    );
    let resumed = task.take_trace_update().unwrap();
    assert_eq!(
        (resumed.regs.r15, resumed.regs.rip, resumed.orig_rax),
        (99, 0x400003, u64::MAX)
    );
    assert!(!task.trace_stopped());
}

#[test]
fn legacy_user_words_and_regsets_share_validation_and_original_number() {
    let mut state = crate::GuestState::for_exec(0x400003, 0x8000);
    state.orig_rax = 61;
    let mut memory = memory(216);
    assert_eq!(legacy_read(&state, 3, 15 * 8, 0x1200, &mut memory), Ok(0));
    assert_eq!(memory.read_u64(0x1200).unwrap(), 61);
    assert_eq!(
        legacy_read(&state, 3, 1, 0x1200, &mut memory),
        Err(Errno(5))
    );
    assert_eq!(legacy_write(&mut state, 6, 10 * 8, 123, &memory), Ok(()));
    assert_eq!(state.regs.rax, 123);
    assert_eq!(legacy_read(&state, 12, 0, 0x1200, &mut memory), Ok(0));
    memory
        .write_array(0x1200 + 15 * 8, 39u64.to_le_bytes())
        .unwrap();
    assert_eq!(legacy_write(&mut state, 13, 0, 0x1200, &memory), Ok(()));
    assert_eq!(state.orig_rax, 39);
    assert_eq!(state.regs.rax, 123);
}

#[test]
fn sysemu_entry_preserves_injected_result_and_skips_once_after_detach() {
    use alloc::sync::Arc;
    let routes = IoRoutes {
        directory: Arc::default(),
        namespace: Default::default(),
        uid: 1000,
        euid: 1000,
    };
    let tracer = Arc::new(IoTask::default());
    let target_signals = Signals::default();
    target_signals.actions.set_handler(10, 1);
    target_signals.publish_policy(&routes.namespace, false);
    let task = target_signals.io.clone();
    routes.directory.publish(&tracer, 42, 42, 1, 1000, 1000);
    routes.directory.publish(&task, 43, 43, 42, 1000, 1000);
    let parentage = Arc::new(crate::task_parent::Parentage::default());
    parentage.set_parent_thread(42);
    task.bind_parentage(&parentage);
    let child = Arc::new(crate::children::Child::default());
    let children = Arc::new(crate::children::Children::default());
    tracer.lifecycle().bind_wait_children(&children);
    task.lifecycle()
        .bind(&child, Some(tracer.lifecycle()), 43, 1000);
    child.attach(Some(&children), 43, 42, 1000);
    assert_eq!(routes.trace_me(&task), Ok(0));
    assert_eq!(routes.send(&tracer, 129, [43, 10, 0, 0, 0, 0]), Some(Ok(0)));
    assert_ne!(
        task.pending_bits() & (1 << 9),
        0,
        "ptracer must observe an otherwise ignored guest signal"
    );
    task.take(10, true);
    task.host_signal(10);
    assert_ne!(task.pending_bits() & (1 << 9), 0);
    task.take(10, false);
    task.lifecycle_signal(10, Info::default());
    assert_ne!(task.pending_bits() & (1 << 9), 0);
    task.take(10, true);
    let mut state = crate::GuestState::for_exec(0x400003, 0x8000);
    state.orig_rax = 231;
    assert!(task.trace_point(19, None, || state.clone()));
    let mut memory = memory(216);
    assert_eq!(
        routes.ptrace(&tracer, [24, 43, 0, 0, 0, 0], &mut memory),
        Ok(0)
    );
    assert!(task.trace_syscall_stop(true, || state.clone()));
    assert_eq!(
        routes.ptrace(&tracer, [12, 43, 0, 0x1200, 0, 0], &mut memory),
        Ok(0)
    );
    assert_eq!(
        memory.read_u64(0x1200 + 10 * 8).unwrap(),
        0u64.wrapping_sub(38)
    );
    assert_eq!(
        routes.ptrace(&tracer, [31, 43, 0, 0, 0, 0], &mut memory),
        Ok(0)
    );
    assert!(!task.take_trace_syscall_skip());
    assert!(task.trace_syscall_stop(true, || state.clone()));
    assert_eq!(
        routes.ptrace(&tracer, [12, 43, 0, 0x1200, 0, 0], &mut memory),
        Ok(0)
    );
    assert_eq!(
        memory.read_u64(0x1200 + 10 * 8).unwrap(),
        0u64.wrapping_sub(38)
    );
    assert_eq!(
        routes.ptrace(&tracer, [6, 43, 10 * 8, 42, 0, 0], &mut memory),
        Ok(0)
    );
    assert_eq!(
        routes.ptrace(&tracer, [17, 43, 0, 0, 0, 0], &mut memory),
        Ok(0)
    );
    assert_eq!(task.take_trace_update().unwrap().regs.rax, 42);
    assert!(task.take_trace_syscall_skip());
    assert!(!task.take_trace_syscall_skip());
}

#[test]
fn xstate_regset_reports_xcr0_preserves_legacy_upper_lanes_and_validates_before_installing() {
    let mut state = crate::GuestState::default();
    let mut memory = memory(832);
    assert_eq!(
        read_regset(&state, 0x202, 0x1000, &mut memory),
        Err(Errno(19))
    );
    state.avx = Some(X86_64AvxState(core::array::from_fn(|i| (i * 7) as u8)));
    state.fp.0[400..416].fill(0x55);
    let original = state.clone();
    read_regset(&state, 0x202, 0x1000, &mut memory).unwrap();
    assert_eq!(memory.read_u64(0x1008).unwrap(), 832);
    assert_eq!(memory.read_u64(0x1100 + 464).unwrap(), 7);
    assert_eq!(memory.read_u64(0x1100 + 512).unwrap(), 7);
    assert_eq!(
        memory.read_array::<256>(0x1100 + 576).unwrap(),
        original.avx.as_ref().unwrap().0
    );
    memory.write_array(0x1008, 576u64.to_le_bytes()).unwrap();
    assert_eq!(
        write_regset(&mut state, 0x202, 0x1000, &mut memory),
        Err(Errno(14))
    );
    assert_eq!(state, original);
    memory.write_array(0x1008, 832u64.to_le_bytes()).unwrap();
    memory.write_array(0x1100 + 540, [1u8]).unwrap();
    assert_eq!(
        write_regset(&mut state, 0x202, 0x1000, &mut memory),
        Err(Errno(22))
    );
    assert_eq!(state, original);
    memory.write_array(0x1100 + 540, [0u8]).unwrap();
    memory.write(0x1100 + 576, &[0xa5; 256]).unwrap();
    write_regset(&mut state, 0x202, 0x1000, &mut memory).unwrap();
    assert_eq!(state.avx, Some(X86_64AvxState([0xa5; 256])));
    memory.write_array(0x1008, 512u64.to_le_bytes()).unwrap();
    read_regset(&state, 2, 0x1000, &mut memory).unwrap();
    memory.write(0x1100 + 400, &[0x66; 16]).unwrap();
    write_regset(&mut state, 2, 0x1000, &mut memory).unwrap();
    assert_eq!(&state.fp.0[400..416], &[0x66; 16]);
    assert_eq!(state.avx, Some(X86_64AvxState([0xa5; 256])));
}
