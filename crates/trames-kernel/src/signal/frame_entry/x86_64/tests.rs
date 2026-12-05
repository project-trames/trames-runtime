// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::signal::frame_copy_tests::Faults;
use crate::signal::x86_64::{MCONTEXT, SIGMASK};

fn action() -> Action {
    Action {
        handler: 0x5001,
        restorer: 0x6001,
        flags: 0x8400_0004,
        mask: 1 << 17,
    }
}
#[test]
fn original_task_retains_native_frame_and_copied_prefix_across_page_wait() {
    let mut signals = Signals {
        mask: 1 << 11,
        wait_mask: Some(1 << 2),
        ..Default::default()
    };
    signals.actions.set(10, action());
    let mut state = GuestState::for_exec(0x400003, 0x4100);
    state.regs.r15 = 15;
    state.regs.r10 = 4;
    state.fp.0[400..416].fill(0x5a);
    let original = state.clone();
    let mut memory = Faults::new(0x4000);
    assert!(signals
        .enter_pending(&mut state, &mut memory, 10, Info::default(), action())
        .unwrap()
        .is_some());
    assert_eq!(state, original);
    assert_eq!((signals.frames, signals.mask), (0, 1 << 11));
    assert!(signals.io.has_pending_frame());
    assert_eq!(signals.actions.get(10).handler, 0);
    let frame = 0x3cb8;
    assert_eq!(
        memory.memory.read_u64(frame + SIGMASK as u64).unwrap(),
        1 << 2
    );
    memory
        .memory
        .write_array(frame + SIGMASK as u64, 0x1234u64.to_le_bytes())
        .unwrap();
    signals.actions.set(10, action());
    memory.wait.finish();
    assert!(signals
        .resume_frame(&mut state, &mut memory)
        .unwrap()
        .is_none());
    assert!(!signals.io.has_pending_frame());
    assert_eq!((state.regs.rip, state.regs.rsp), (0x5001, frame));
    assert_eq!(
        memory.memory.read_u64(frame + SIGMASK as u64).unwrap(),
        0x1234,
        "completed prefix is not copied twice"
    );
    assert_eq!(
        memory
            .memory
            .read_u64(frame + MCONTEXT as u64 + 128)
            .unwrap(),
        original.regs.rip
    );
    assert_eq!(
        signals.actions.get(10),
        action(),
        "a later reinstall remains owned by the new disposition"
    );
    assert_eq!(signals.io.context.lock().unwrap().frames, 1);
}
#[test]
fn native_sigreturn_publishes_mask_and_retains_scalar_effects_through_fp_wait_and_error() {
    let mut signals = Signals {
        wait_mask: Some(1 << 12),
        ..Default::default()
    };
    let mut state = GuestState::for_exec(0x400003, 0x2300);
    state.regs.rax = 42;
    state.regs.r10 = 4;
    state.fs_base = 0x3000;
    let mut memory = Faults::new(0x2000);
    assert!(signals
        .enter_pending(
            &mut state,
            &mut memory.memory,
            10,
            Info::default(),
            action()
        )
        .unwrap()
        .is_none());
    let frame = state.regs.rsp;
    state.regs.rsp += 8;
    state.orig_rax = 15;
    state.fp.0[400..416].fill(77);
    assert!(signals
        .return_pending(&mut state, &mut memory)
        .unwrap()
        .is_some());
    assert_eq!(
        (state.regs.rax, state.regs.rip, state.orig_rax),
        (42, 0x400003, u64::MAX)
    );
    assert_eq!(signals.mask, 1 << 12);
    assert_eq!(signals.io.mask(), 1 << 12);
    assert_eq!(signals.io.context.lock().unwrap().mask, 1 << 12);
    memory
        .memory
        .write_array(frame + MCONTEXT as u64 + 104, 999u64.to_le_bytes())
        .unwrap();
    let fp = memory
        .memory
        .read_u64(frame + MCONTEXT as u64 + 184)
        .unwrap();
    memory
        .memory
        .write_array(fp + 24, u32::MAX.to_le_bytes())
        .unwrap();
    memory.wait.finish();
    assert_eq!(
        signals.resume_frame(&mut state, &mut memory),
        Err(Errno(14))
    );
    assert_eq!(
        (state.regs.rax, state.fs_base, state.orig_rax),
        (0, 0x3000, u64::MAX)
    );
    assert_eq!(state.fp, Default::default());
    assert_eq!(signals.io.inbox.peek(11).unwrap().code, 128);
    assert!(!signals.io.has_pending_frame());
}
#[test]
fn native_rseq_signal_abort_rewrites_saved_rip_after_original_descriptor_wait() {
    let mut signals = Signals::default();
    let mut memory = Faults::new(0x2000);
    let descriptor = 0x1ff0u64;
    let signature = 0x5305_3053u32;
    for (address, value) in [
        (0x1008, descriptor),
        (descriptor + 8, 0x4000),
        (descriptor + 16, 0x40),
        (descriptor + 24, 0x4080),
    ] {
        memory
            .memory
            .write_array(address, value.to_le_bytes())
            .unwrap();
    }
    memory
        .memory
        .write_array(0x407c, signature.to_le_bytes())
        .unwrap();
    signals
        .io
        .rseq
        .call(
            &mut memory.memory,
            [0x1000, 32, 0, u64::from(signature), 0, 0],
        )
        .unwrap();
    let mut state = GuestState::for_exec(0x4010, 0x10000);
    assert!(signals
        .enter_pending(&mut state, &mut memory, 10, Info::default(), action())
        .unwrap()
        .is_some());
    memory
        .memory
        .write_array(descriptor + 8, u64::MAX.to_le_bytes())
        .unwrap();
    memory.wait.finish();
    assert!(signals
        .resume_frame(&mut state, &mut memory)
        .unwrap()
        .is_none());
    assert_eq!(
        memory
            .memory
            .read_u64(state.regs.rsp + MCONTEXT as u64 + 128)
            .unwrap(),
        0x4080
    );
    assert_eq!(memory.memory.read_u64(0x1008).unwrap(), 0);
}
#[test]
fn exec_discards_native_continuation_without_committing_handler_or_aliasing_tags() {
    let mut signals = Signals::default();
    let mut memory = Faults::new(0x4000);
    let mut state = GuestState::for_exec(0x400003, 0x4100);
    let original = state.clone();
    assert!(signals
        .enter_pending(&mut state, &mut memory, 10, Info::default(), action())
        .unwrap()
        .is_some());
    signals.exec();
    memory.wait.finish();
    assert!(!signals.io.has_pending_frame());
    assert!(signals.io.resume_frame(&mut memory).is_none());
    assert_eq!(state, original);
    state.regs.rsp = 0xab00_0000_0000_4100;
    assert_eq!(
        signals.return_pending(&mut state, &mut memory),
        Err(Errno(14))
    );
    assert_eq!(signals.io.inbox.peek(11).unwrap().fault, Some(0));
}
