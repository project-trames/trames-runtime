// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::user_access::faults::Faults;
use crate::user_access::PAGE_SIZE;
use trames_memory::{Memory, Permissions};
#[test]
fn page_exception_returns_to_original_memory_instead_of_guessing_from_the_pte_present_bit() {
    use trames_memory::Access;
    let mut state = state();
    state.trap = 14;
    state.error_code = 4; // same hardware error for a hole and PROT_NONE
    state.fault_address = 0x1000;
    assert_eq!(
        classify_exception(&state, 0),
        Some(Exception::PageFault {
            address: 0x1000,
            access: Access::Read,
        })
    );
    let mut memory = Memory::default();
    let hole = memory.check(0x1000, 1, Access::Read).unwrap_err();
    assert_eq!(Fault::memory(state.regs.rip, &hole).code, 1);
    memory
        .map(
            0x1000,
            PAGE_SIZE,
            Permissions {
                read: false,
                write: false,
                execute: false,
            },
        )
        .unwrap();
    let denied = memory.check(0x1000, 1, Access::Read).unwrap_err();
    assert_eq!(Fault::memory(state.regs.rip, &denied).code, 2);
    state.error_code |= 8; // RSVD: our own page tables are invalid
    assert!(classify_exception(&state, 0).is_none());
    state.trap = 8; // #DF must not become an ordinary user SIGSEGV
    assert!(classify_exception(&state, 0).is_none());
}
#[test]
fn x86_fault_inbox_keeps_all_address_bits_and_step_requires_the_cpu_bs_cause() {
    let mut signals = Signals::default();
    signals.actions.set(11, action());
    assert!(signals.force_fault_for::<X86_64Abi>(Fault {
        signal: 11,
        code: 1,
        address: 0xffff_ffff_ffff_ffff
    }));
    assert_eq!(signals.io.inbox.peek(11).unwrap().fault, Some(u64::MAX));
    let mut state = state();
    state.trap = 1;
    assert!(classify_exception(&state, 0).is_none());
    assert!(classify_exception(&state, 0x4001).is_none());
    assert_eq!(
        classify_exception(&state, 0x4000),
        Some(Exception::Signal(Fault {
            signal: 5,
            code: 2,
            address: state.regs.rip,
        }))
    );
}
fn frame() -> FrameState {
    Signals::default().pending_frame_state()
}
fn state() -> X86_64UserState {
    let mut s = X86_64UserState::default();
    s.regs.rsp = 0x9000;
    s.regs.rip = 0x1235;
    s.regs.rax = 42;
    s.regs.r10 = 10;
    s.regs.rcx = 11;
    s.regs.r15 = 15;
    s.fs_base = 0x3000;
    s.gs_base = 0x4000;
    s.fp.0[24..28].copy_from_slice(&0x1fc0u32.to_le_bytes()); // DAZ survives signal delivery.
    s.fp.0[160..176].copy_from_slice(&[99; 16]);
    s
}
fn action() -> Action {
    Action {
        handler: 0x5001,
        flags: RESTORER | 4,
        restorer: 0x6001,
        mask: 1 << 17,
    }
}
fn memory() -> Memory {
    let mut m = Memory::default();
    m.map(0x1000, 16 * PAGE_SIZE, Permissions::RW).unwrap();
    m
}
#[test]
fn frame_roundtrip_restores_gprs_fp_tls_mask_and_preserves_red_zone() {
    let mut m = memory();
    let mut f = frame();
    let mut s = state();
    let original = s.clone();
    f.mask = 1 << 11;
    m.write(s.regs.rsp - 128, &[0x5a; 128]).unwrap();
    let mut p = prepare(
        &f,
        &s,
        10,
        Info {
            sender: 71,
            code: -1,
            ..Default::default()
        },
        action(),
        None,
    )
    .unwrap();
    p.progress(&mut m).unwrap();
    p.commit(&mut f, &mut s);
    let sp = s.regs.rsp;
    assert_eq!(sp % 16, 8);
    assert_eq!(s.regs.rip, 0x5001);
    assert_eq!(s.regs.rax, 0);
    assert_eq!((s.regs.rdi, s.regs.rsi, s.regs.rdx), (10, sp + 312, sp + 8));
    assert_eq!(m.read_u64(sp).unwrap(), 0x6001);
    assert_eq!(m.read_u64(sp + 8).unwrap(), 6);
    assert_eq!(m.read_u64(sp + 48 + 104).unwrap(), 42);
    assert_eq!(m.read_u64(sp + 48 + 184).unwrap() % 64, 0);
    assert_eq!(m.read_array::<4>(sp + 312).unwrap(), 10u32.to_le_bytes());
    assert_eq!(m.read_array::<4>(sp + 328).unwrap(), 71u32.to_le_bytes());
    assert_eq!(
        m.read_array::<128>(original.regs.rsp - 128).unwrap(),
        [0x5a; 128]
    );
    assert_eq!(f.mask, (1 << 11) | (1 << 17) | (1 << 9));
    assert_eq!(f.frames, 1);
    assert_eq!(s.fp, X86_64FpState::default());
    // Unrecognized software padding is ignored by a legacy frame restore.
    let fp = m.read_u64(sp + MCONTEXT as u64 + 184).unwrap();
    m.write_array(fp + 464, 0x1234_5678u32.to_le_bytes())
        .unwrap();
    s.regs.rsp += 8;
    let mut ret = Return::new(s.regs.rsp).unwrap();
    assert_eq!(ret.progress(&mut f, &mut s, &m).unwrap(), 42);
    assert_eq!(s, original);
    assert_eq!(f.mask, 1 << 11);
    assert_eq!(f.frames, 0);
    assert_eq!(ret.progress(&mut f, &mut s, &m).unwrap(), 42);
    assert_eq!(f.frames, 0);
}
#[test]
fn nested_altstack_autodisarm_and_sigsuspend_saved_mask() {
    let mut m = memory();
    let mut f = frame();
    let mut s = state();
    let old = AltStack {
        sp: 0x4000,
        size: 2048,
        flags: SS_AUTODISARM,
    };
    f.alt_stack = old;
    let a = Action {
        flags: action().flags | 0x0800_0000 | 0x4000_0000,
        ..action()
    };
    let mut p = prepare(&f, &s, 10, Info::default(), a, Some(u64::MAX)).unwrap();
    p.progress(&mut m).unwrap();
    p.commit(&mut f, &mut s);
    assert!(old.contains(s.regs.rsp));
    assert_eq!(f.alt_stack, AltStack::default());
    assert_eq!(f.mask, a.mask);
    let nested = prepare(&f, &s, 12, Info::default(), a, None).unwrap();
    assert!(nested.address < s.regs.rsp - 128);
    s.regs.rsp += 8;
    Return::new(s.regs.rsp)
        .unwrap()
        .progress(&mut f, &mut s, &m)
        .unwrap();
    assert_eq!(f.alt_stack, old);
    assert_eq!(f.mask, !UNBLOCKABLE);
}
#[test]
fn frame_wait_keeps_prefix_and_defers_all_register_changes() {
    let mut m = Faults::new(0x2000);
    let mut f = frame();
    let mut s = state();
    s.regs.rsp = 0x2300;
    let original = s.clone();
    let mut p = prepare(&f, &s, 10, Info::default(), action(), None).unwrap();
    assert!(matches!(p.progress(&mut m), Err(MemoryError::Pending(_))));
    assert_eq!(s, original);
    assert_eq!(f.frames, 0);
    let address = p.address;
    m.memory.write(address, b"KEEP").unwrap();
    m.wait.finish();
    p.progress(&mut m).unwrap();
    p.commit(&mut f, &mut s);
    assert_eq!(m.memory.read_array::<4>(address).unwrap(), *b"KEEP");
    assert_eq!(f.frames, 1);
}
#[test]
fn return_fp_wait_preserves_accepted_mask_and_gprs_and_later_fault_keeps_them() {
    let mut m = Faults::new(0x2000);
    let mut f = frame();
    let mut s = state();
    s.regs.rsp = 0x2300;
    let mut p = prepare(&f, &s, 10, Info::default(), action(), Some(1 << 12)).unwrap();
    p.progress(&mut m.memory).unwrap();
    p.commit(&mut f, &mut s);
    let sp = s.regs.rsp;
    s.regs.rsp += 8;
    s.fp.0[160..176].fill(77);
    s.orig_rax = 15;
    let handler_fp = s.fp.clone();
    let mut ret = Return::new(s.regs.rsp).unwrap();
    assert!(matches!(
        ret.progress(&mut f, &mut s, &m),
        Err(MemoryError::Pending(_))
    ));
    assert_eq!(s.fp, handler_fp);
    assert_eq!(f.mask, 1 << 12);
    assert_eq!(s.regs.rax, 42);
    assert_eq!(s.regs.rip, 0x1235);
    assert_eq!(
        s.orig_rax,
        u64::MAX,
        "sigcontext disables syscall restart before FP wait"
    );
    m.memory
        .write(sp + 48 + 104, &999u64.to_le_bytes())
        .unwrap();
    let fp = m.memory.read_u64(sp + 48 + 184).unwrap();
    m.memory.write(fp + 24, &u32::MAX.to_le_bytes()).unwrap();
    m.wait.finish();
    assert!(ret.progress(&mut f, &mut s, &m).is_err());
    assert_eq!(s.fp, X86_64FpState::default());
    assert_eq!(s.regs.rax, 42);
    assert_eq!(f.mask, 1 << 12);
    assert_eq!(f.frames, 1);
}
#[test]
fn rejects_missing_restorer_noncanonical_stack_overflow_and_extended_fp() {
    let mut f = frame();
    let mut s = state();
    let mut m = memory();
    assert!(prepare(
        &f,
        &s,
        10,
        Info::default(),
        Action {
            flags: 4,
            ..action()
        },
        None
    )
    .is_err());
    s.regs.rsp = 1 << 47;
    // A stack ending exactly at the user boundary is valid; above it is not.
    s.regs.rsp += 4096;
    assert!(prepare(&f, &s, 10, Info::default(), action(), None).is_err());
    s = state();
    f.alt_stack = AltStack {
        sp: 0x4000,
        size: 100,
        flags: 0,
    };
    assert!(prepare(
        &f,
        &s,
        10,
        Info::default(),
        Action {
            flags: action().flags | 0x0800_0000,
            ..action()
        },
        None
    )
    .is_err());
    f.alt_stack = AltStack::default();
    let mut p = prepare(&f, &s, 10, Info::default(), action(), None).unwrap();
    p.progress(&mut m).unwrap();
    p.commit(&mut f, &mut s);
    let fp = m.read_u64(s.regs.rsp + 48 + 184).unwrap();
    m.write(fp + 464, &0x46505853u32.to_le_bytes()).unwrap();
    s.regs.rsp += 8;
    assert!(Return::new(s.regs.rsp)
        .unwrap()
        .progress(&mut f, &mut s, &m)
        .is_err());
}
#[test]
fn control_uses_x86_numbers_and_2048_minimum_without_changing_arm() {
    let signals = Signals::default();
    let mut m = memory();
    m.write_array(
        0x1000,
        AltStack {
            sp: 0x4000,
            size: 2048,
            flags: 0,
        }
        .encode(0),
    )
    .unwrap();
    let entry = SyscallEntry::new(131, [0x1000, 0x1100, 0, 0, 0, 0], 0x8000, 0x8002);
    let mut call = control_call(
        entry,
        0x9000,
        signals.actions.shared(),
        signals.io_directory.clone(),
    )
    .unwrap();
    assert_eq!(call.check(&signals.io, &mut m), Some(Ok(0)));
    assert_eq!(signals.io.context.lock().unwrap().alt_stack.size, 2048);
    let mut arm = AltStack::default();
    assert_eq!(arm.call(0x9000, 0x1000, 0, &mut m), Err(Errno(12)));
    let entry = SyscallEntry::new(13, [10, 0x1200, 0, 8, 0, 0], 0x8000, 0x8002);
    m.write_array(0x1200, action().encode()).unwrap();
    let mut call = control_call(
        entry,
        0x9000,
        signals.actions.shared(),
        signals.io_directory.clone(),
    )
    .unwrap();
    assert_eq!(call.check(&signals.io, &mut m), Some(Ok(0)));
    assert_eq!(signals.actions.get(10), action());
    assert!(control_call(
        SyscallEntry::new(0x4000_000d, [0; 6], 0, 0),
        0,
        signals.actions.shared(),
        signals.io_directory.clone()
    )
    .is_none());
}

#[test]
fn return_null_fp_resets_state_and_masks_privileged_flags_preserving_tls() {
    let mut m = memory();
    let mut f = frame();
    let mut s = state();
    let mut p = prepare(&f, &s, 10, Info::default(), action(), None).unwrap();
    p.progress(&mut m).unwrap();
    p.commit(&mut f, &mut s);
    let sp = s.regs.rsp;
    m.write_array(sp + MCONTEXT as u64 + 184, 0u64.to_le_bytes())
        .unwrap();
    m.write_array(sp + MCONTEXT as u64 + 136, u64::MAX.to_le_bytes())
        .unwrap();
    // Invalid altstack settings are ignored by Linux sigreturn.
    m.write_array(sp + 32, 0x1234u32.to_le_bytes()).unwrap();
    s.fp.0[160..176].fill(88);
    s.regs.rsp += 8;
    Return::new(s.regs.rsp)
        .unwrap()
        .progress(&mut f, &mut s, &m)
        .unwrap();
    assert_eq!(s.fp, X86_64FpState::default());
    assert_eq!(s.regs.rflags, (0x202 & !FIX_EFLAGS) | FIX_EFLAGS);
    assert_eq!((s.fs_base, s.gs_base), (0x3000, 0x4000));
    assert_eq!(f.alt_stack, AltStack::default());
}

#[test]
fn signal_control_input_cannot_alias_tagged_or_mapped_high_memory() {
    let signals = Signals::default();
    let mut m = memory();
    m.map(1 << 47, PAGE_SIZE, Permissions::RW).unwrap();
    m.write_array(0x1000, action().encode()).unwrap();
    m.write_array(1 << 47, action().encode()).unwrap();
    for input in [0xab00_0000_0000_1000, 1 << 47] {
        let entry = SyscallEntry::new(13, [10, input, 0, 8, 0, 0], 0x8000, 0x8002);
        let mut call = control_call(
            entry,
            0x9000,
            signals.actions.shared(),
            signals.io_directory.clone(),
        )
        .unwrap();
        assert_eq!(call.check(&signals.io, &mut m), Some(Err(Errno(14))));
        assert_eq!(signals.actions.get(10), Action::default());
    }
}
#[test]
fn signal_action_output_fault_preserves_the_native_prior_disposition_change() {
    let signals = Signals::default();
    let mut m = memory();
    m.write_array(0x1000, action().encode()).unwrap();
    m.map(1 << 47, PAGE_SIZE, Permissions::RW).unwrap();
    m.write(1 << 47, &[0x5a; 32]).unwrap();
    let entry = SyscallEntry::new(13, [10, 0x1000, 1 << 47, 8, 0, 0], 0x8000, 0x8002);
    let mut call = control_call(
        entry,
        0x9000,
        signals.actions.shared(),
        signals.io_directory.clone(),
    )
    .unwrap();
    assert_eq!(call.check(&signals.io, &mut m), Some(Err(Errno(14))));
    assert_eq!(signals.actions.get(10), action());
    assert_eq!(m.read_array::<32>(1 << 47).unwrap(), [0x5a; 32]);
}

#[test]
fn floating_exceptions_use_unmasked_status_and_linux_priority() {
    let mut s = state();
    s.trap = 16;
    s.fp.0[..2].copy_from_slice(&0x37bu16.to_le_bytes());
    s.fp.0[2..4].copy_from_slice(&4u16.to_le_bytes());
    assert_eq!(
        classify_exception(&s, 0),
        Some(Exception::Signal(Fault {
            signal: 8,
            code: 3,
            address: s.regs.rip
        }))
    );
    s.trap = 19;
    s.fp.0[24..28].copy_from_slice(&0x1d84u32.to_le_bytes());
    assert_eq!(
        classify_exception(&s, 0),
        Some(Exception::Signal(Fault {
            signal: 8,
            code: 3,
            address: s.regs.rip
        }))
    );
    s.fp.0[24..28].copy_from_slice(&0x1f84u32.to_le_bytes());
    assert!(
        classify_exception(&s, 0).is_none(),
        "masked status alone cannot invent SIGFPE"
    );
}

#[test]
fn avx_signal_frame_has_standard_layout_and_restores_all_upper_lanes() {
    let mut m = memory();
    let mut f = frame();
    let mut s = state();
    s.avx = Some(X86_64AvxState(core::array::from_fn(|i| (i * 7) as u8)));
    let original = s.clone();
    let mut p = prepare(&f, &s, 10, Info::default(), action(), None).unwrap();
    p.progress(&mut m).unwrap();
    p.commit(&mut f, &mut s);
    let sp = s.regs.rsp;
    let fp = m.read_u64(sp + MCONTEXT as u64 + 184).unwrap();
    assert_eq!(fp & 63, 0);
    assert_eq!(m.read_u64(sp + UCONTEXT as u64).unwrap(), 7);
    assert_eq!(
        m.read_array::<4>(fp + 464).unwrap(),
        FP_XSTATE_MAGIC1.to_le_bytes()
    );
    assert_eq!(m.read_array::<4>(fp + 468).unwrap(), 836u32.to_le_bytes());
    assert_eq!(m.read_u64(fp + 472).unwrap(), 7);
    assert_eq!(m.read_array::<4>(fp + 480).unwrap(), 832u32.to_le_bytes());
    assert_eq!(m.read_u64(fp + 512).unwrap(), 7);
    assert_eq!(m.read_array::<56>(fp + 520).unwrap(), [0; 56]);
    assert_eq!(
        m.read_array::<256>(fp + 576).unwrap(),
        original.avx.as_ref().unwrap().0
    );
    assert_eq!(
        m.read_array::<4>(fp + 832).unwrap(),
        FP_XSTATE_MAGIC2.to_le_bytes()
    );
    assert_eq!(s.avx, Some(X86_64AvxState::default()));
    s.avx.as_mut().unwrap().0.fill(0xee);
    s.fp.0[400..416].fill(0x55);
    s.regs.rsp += 8;
    Return::new(s.regs.rsp)
        .unwrap()
        .progress(&mut f, &mut s, &m)
        .unwrap();
    assert_eq!(s, original);
}

#[test]
fn avx_sigreturn_legacy_descriptor_fallback_restores_fx_and_initializes_upper_lanes() {
    for (offset, value) in [(464, 0), (468, 0), (480, 512), (480, 1024), (832, 0)] {
        let mut m = memory();
        let mut f = frame();
        let mut s = state();
        s.avx = Some(X86_64AvxState([0x77; 256]));
        let original_fp = s.fp.clone();
        let mut p = prepare(&f, &s, 10, Info::default(), action(), None).unwrap();
        p.progress(&mut m).unwrap();
        p.commit(&mut f, &mut s);
        let fp = m.read_u64(s.regs.rsp + MCONTEXT as u64 + 184).unwrap();
        m.write_array(fp + offset, (value as u32).to_le_bytes())
            .unwrap();
        s.avx.as_mut().unwrap().0.fill(0xee);
        s.regs.rsp += 8;
        Return::new(s.regs.rsp)
            .unwrap()
            .progress(&mut f, &mut s, &m)
            .unwrap();
        assert_eq!(s.fp, original_fp, "fallback at {offset}");
        assert_eq!(
            s.avx,
            Some(X86_64AvxState::default()),
            "fallback at {offset}"
        );
    }
}

#[test]
fn invalid_avx_headers_clear_the_complete_fp_bank_after_completed_scalar_restores() {
    for (offset, value) in [(512, 0x80), (527, 0x80), (540, 1), (27, 0x80)] {
        let mut m = memory();
        let mut f = frame();
        let mut s = state();
        s.avx = Some(X86_64AvxState([0x77; 256]));
        let mut p = prepare(&f, &s, 10, Info::default(), action(), Some(1 << 12)).unwrap();
        p.progress(&mut m).unwrap();
        p.commit(&mut f, &mut s);
        let fp = m.read_u64(s.regs.rsp + MCONTEXT as u64 + 184).unwrap();
        m.write_array(fp + offset, [value]).unwrap();
        s.regs.r15 = 999;
        s.orig_rax = 15;
        s.fp.0[160..176].fill(0xee);
        s.avx.as_mut().unwrap().0.fill(0xee);
        s.regs.rsp += 8;
        assert!(Return::new(s.regs.rsp)
            .unwrap()
            .progress(&mut f, &mut s, &m)
            .is_err());
        assert_eq!((s.regs.r15, s.regs.rax, s.orig_rax), (15, 42, u64::MAX));
        assert_eq!(f.mask, 1 << 12);
        assert_eq!(s.fp, X86_64FpState::default());
        assert_eq!(s.avx, Some(X86_64AvxState::default()));
    }
}

#[test]
fn late_xstate_page_wait_keeps_the_accepted_prefix_and_does_not_partially_install_fp() {
    for corrupt in [false, true] {
        let mut s = state();
        s.avx = Some(X86_64AvxState([0x77; 256]));
        let original = s.clone();
        let fp = (s.regs.rsp - 128 - 836) & !63;
        let mut m = Faults::new(fp + 576);
        let mut f = frame();
        let mut p = prepare(&f, &s, 10, Info::default(), action(), Some(1 << 12)).unwrap();
        p.progress(&mut m.memory).unwrap();
        p.commit(&mut f, &mut s);
        s.fp.0[160..176].fill(0xee);
        s.avx.as_mut().unwrap().0.fill(0xee);
        s.regs.rsp += 8;
        let handler_fp = (s.fp.clone(), s.avx.clone());
        let mut ret = Return::new(s.regs.rsp).unwrap();
        assert!(matches!(
            ret.progress(&mut f, &mut s, &m),
            Err(MemoryError::Pending(_))
        ));
        assert_eq!((s.fp.clone(), s.avx.clone()), handler_fp);
        assert_eq!((s.regs.rax, s.orig_rax, f.mask), (42, u64::MAX, 1 << 12));
        // The complete FX prefix was already accepted before the trailing-page
        // wait. A subsequent writer cannot replace it during this continuation.
        m.memory
            .write_array(fp + 24, u32::MAX.to_le_bytes())
            .unwrap();
        if corrupt {
            m.memory.write_array(fp + 540, [1u8]).unwrap();
        }
        m.wait.finish();
        let result = ret.progress(&mut f, &mut s, &m);
        if corrupt {
            assert!(result.is_err());
            assert_eq!(s.fp, X86_64FpState::default());
            assert_eq!(s.avx, Some(X86_64AvxState::default()));
        } else {
            assert_eq!(result, Ok(42));
            assert_eq!((s.fp, s.avx), (original.fp, original.avx));
        }
    }
}

#[test]
fn failed_return_matches_stack_and_protection_traps_and_cancels_restart() {
    for (vector, signal, code) in [(12, 7, 2), (13, 11, 128)] {
        let mut s = state();
        s.error_code = 6;
        s.fault_address = 0x1234;
        s.orig_rax = 42;
        let fault = return_exception(&mut s, vector);
        assert_eq!(
            (fault.signal, fault.code, fault.address),
            (signal, code, Some(0))
        );
        assert_eq!(
            (s.trap, s.error_code, s.fault_address, s.orig_rax),
            (vector, 0, 0, u64::MAX)
        );
        assert_eq!((fault.pc, fault.vector), (s.regs.rip, vector as u32));
    }
}
