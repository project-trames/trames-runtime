// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux x86-64 LP64 signal wire ABI. Return disables the original syscall after
//! importing sigcontext. The selected IoTask continuation retains page waits and
//! forces SIGSEGV on permanent failure; queue/disposition ownership stays shared.
use super::*;
use crate::user_copy::Copies;
use trames_execution::{
    GuestAbi, SyscallEntry, X86_64Abi, X86_64AvxState, X86_64FpState, X86_64UserState,
};
use trames_memory::{MemoryError, PAGE_SIZE};

pub const FRAME_SIZE: usize = 440;
pub const UCONTEXT: usize = 8;
pub const MCONTEXT: usize = 48;
pub const SIGMASK: usize = 304;
pub const SIGINFO: usize = 312;
const RESTORER: u64 = 0x0400_0000;
const FIX_EFLAGS: u64 = 0x50dd5;
const FP_XSTATE_MAGIC1: u32 = 0x4650_5853;
const FP_XSTATE_MAGIC2: u32 = 0x4650_5845;

/// A hardware #PF first returns to the original Memory admission path. The
/// hardware P bit cannot distinguish an unmapped VMA from PROT_NONE, a missing
/// hardware alias or a pending page. Only a permanent Memory error is a signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exception {
    PageFault {
        address: u64,
        access: trames_memory::Access,
    },
    Signal(Fault),
}
/// Baseline long-mode user exceptions. None denotes an unsupported or internal
/// condition, never permission to invent a guest SIGSEGV for a transport fault.
pub fn classify_exception(state: &X86_64UserState, debug_status: u64) -> Option<Exception> {
    let pc = state.regs.rip;
    let (signal, code, address) = match state.trap {
        0 => (8, 1, pc),                                    // #DE: FPE_INTDIV
        1 if debug_status & 0x400f == 0x4000 => (5, 2, pc), // #DB: DR6.BS, TRAP_TRACE
        3 => (5, 128, 0),                                   // INT3: Linux force_sig, SI_KERNEL
        6 => (4, 2, pc),                                    // #UD: ILL_ILLOPN
        12 => (7, 2, 0),    // #SS: SIGBUS/BUS_ADRERR on an invalid user stack
        13 => (11, 128, 0), // #GP: Linux force_sig, SI_KERNEL
        14 if state.error_code & !0x17 == 0 && state.error_code & 4 != 0 => {
            use trames_memory::Access;
            return Some(Exception::PageFault {
                address: state.fault_address,
                access: if state.error_code & 16 != 0 {
                    Access::Execute
                } else if state.error_code & 2 != 0 {
                    Access::Write
                } else {
                    Access::Read
                },
            });
        }
        16 | 19 => {
            let fp = &state.fp.0;
            let pending = if state.trap == 16 {
                u16::from_le_bytes(fp[2..4].try_into().unwrap())
                    & !u16::from_le_bytes(fp[..2].try_into().unwrap())
            } else {
                let mxcsr = u32::from_le_bytes(fp[24..28].try_into().unwrap());
                (mxcsr & !(mxcsr >> 7)) as u16
            };
            let code = if pending & 1 != 0 {
                7
            }
            // FPE_FLTINV
            else if pending & 4 != 0 {
                3
            }
            // FPE_FLTDIV
            else if pending & 8 != 0 {
                4
            }
            // FPE_FLTOVF
            else if pending & 0x12 != 0 {
                5
            }
            // FPE_FLTUND
            else if pending & 0x20 != 0 {
                6
            }
            // FPE_FLTRES
            else {
                return None;
            };
            (8, code, pc)
        }
        _ => return None,
    };
    Some(Exception::Signal(Fault {
        signal,
        code,
        address,
    }))
}

/// These LP64 control layouts are shared; syscall numbers and minimum stack
/// size are selected before entering the common retained-copy implementation.
pub fn control_call(
    entry: SyscallEntry<X86_64Abi>,
    sp: u64,
    actions: Actions,
    directory: std::sync::Arc<IoDirectory>,
) -> Option<ControlCallFor<X86_64Abi>> {
    let number = match entry.dispatch_number() {
        13 => 134,
        14 => 135,
        127 => 136,
        131 => 132,
        _ => return None,
    };
    Some(ControlCallFor::new(
        number, entry.args, sp, actions, directory,
    ))
}
fn range(address: u64, size: usize) -> Result<(), MemoryError> {
    if address
        .checked_add(size as u64)
        .is_none_or(|end| end > X86_64Abi::ADDRESS_LIMIT)
    {
        return Err(MemoryError::InvalidRange);
    }
    Ok(())
}
fn put(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}
fn get(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}
fn gprs(s: &X86_64UserState) -> [u64; 18] {
    let r = &s.regs;
    [
        r.r8, r.r9, r.r10, r.r11, r.r12, r.r13, r.r14, r.r15, r.rdi, r.rsi, r.rbp, r.rbx, r.rdx,
        r.rax, r.rcx, r.rsp, r.rip, r.rflags,
    ]
}

pub struct PreparedFrame {
    frame: FrameState,
    state: X86_64UserState,
    address: u64,
    bytes: Vec<u8>,
    copied: usize,
}
impl PreparedFrame {
    #[cfg(feature = "guest-amd64")]
    pub(super) fn interrupted_pc(&mut self, pc: u64) {
        debug_assert_eq!(self.copied, 0);
        self.bytes[MCONTEXT + 128..MCONTEXT + 136].copy_from_slice(&pc.to_le_bytes());
    }
    #[cfg(feature = "guest-amd64")]
    pub(super) fn finish(self) -> super::FrameCommit {
        assert_eq!(
            self.copied,
            self.bytes.len(),
            "complete original signal frame"
        );
        super::FrameCommit {
            frame: self.frame,
            state: self.state,
            returned: false,
        }
    }
    pub fn progress(&mut self, memory: &mut impl CpuMemory) -> Result<(), MemoryError> {
        while self.copied < self.bytes.len() {
            let at = self.address + self.copied as u64;
            let count = (self.bytes.len() - self.copied).min((PAGE_SIZE - at % PAGE_SIZE) as usize);
            memory.write(at, &self.bytes[self.copied..self.copied + count])?;
            self.copied += count;
        }
        Ok(())
    }
    pub fn commit(self, frame: &mut FrameState, state: &mut X86_64UserState) {
        assert_eq!(
            self.copied,
            self.bytes.len(),
            "complete original signal frame"
        );
        *frame = self.frame;
        *state = self.state;
    }
}
impl Signals {
    /// Accept once, retain the returned operation across page waits, then commit
    /// its FrameState through commit_pending_frame. Do not re-select a signal.
    pub fn prepare_x86_64(
        &self,
        state: &X86_64UserState,
        sig: u32,
        info: Info,
        action: Action,
    ) -> Result<PreparedFrame, Errno> {
        self.actions.accept_handler(sig, action);
        prepare(
            &self.pending_frame_state(),
            state,
            sig,
            info,
            action,
            self.wait_mask,
        )
    }
}
/// The caller has already accepted the action/queue entry. This function only
/// constructs its immutable frame and prospective user state.
pub fn prepare(
    frame: &FrameState,
    state: &X86_64UserState,
    sig: u32,
    info: Info,
    action: Action,
    restore_mask: Option<u64>,
) -> Result<PreparedFrame, Errno> {
    if !(1..=64).contains(&sig) || action.flags & RESTORER == 0 {
        return Err(Errno(14));
    }
    let old = frame.alt_stack;
    let use_alt = action.flags & 0x0800_0000 != 0
        && old.flags & SS_DISABLE == 0
        && !old.on_stack(state.regs.rsp);
    let top = if use_alt {
        old.sp.checked_add(old.size)
    } else {
        state.regs.rsp.checked_sub(128)
    }
    .ok_or(Errno(14))?;
    // FPU area aligned to 64 bytes; handler entry has RSP % 16 == 8.
    let fp_size = if state.avx.is_some() {
        X86_64AvxState::XSAVE_SIZE + 4
    } else {
        512
    };
    let fp = top.checked_sub(fp_size as u64).ok_or(Errno(14))? & !63;
    let sp = (fp.checked_sub(FRAME_SIZE as u64).ok_or(Errno(14))? & !15)
        .checked_sub(8)
        .ok_or(Errno(14))?;
    if (use_alt || old.contains(state.regs.rsp)) && sp < old.sp {
        return Err(Errno(14));
    }
    let len = (fp + fp_size as u64 - sp) as usize;
    range(sp, len).map_err(|_| Errno(14))?;
    let mut bytes = vec![0; len];
    put(&mut bytes, 0, action.restorer);
    // UC_SIGCONTEXT_SS | UC_STRICT_RESTORE_SS, plus UC_FP_XSTATE if present.
    put(&mut bytes, UCONTEXT, 6 | u64::from(state.avx.is_some()));
    bytes[24..48].copy_from_slice(&old.encode(state.regs.rsp));
    for (i, value) in gprs(state).into_iter().enumerate() {
        put(&mut bytes, MCONTEXT + i * 8, value);
    }
    bytes[MCONTEXT + 144..MCONTEXT + 146].copy_from_slice(&state.cs.to_le_bytes());
    bytes[MCONTEXT + 150..MCONTEXT + 152].copy_from_slice(&state.ss.to_le_bytes());
    put(&mut bytes, MCONTEXT + 152, state.error_code);
    put(&mut bytes, MCONTEXT + 160, state.trap);
    let mask = restore_mask.unwrap_or(frame.mask);
    put(&mut bytes, MCONTEXT + 168, mask);
    put(&mut bytes, MCONTEXT + 176, state.fault_address);
    put(&mut bytes, MCONTEXT + 184, fp);
    put(&mut bytes, SIGMASK, mask);
    if action.flags & 4 != 0 {
        write_siginfo(&mut bytes[SIGINFO..FRAME_SIZE], sig, info);
    }
    let fp_at = (fp - sp) as usize;
    if let Some(avx) = &state.avx {
        bytes[fp_at..fp_at + X86_64AvxState::XSAVE_SIZE].copy_from_slice(&avx.to_xsave(&state.fp));
        // Linux signal software bytes differ from the ptrace XCR0 mask.
        bytes[fp_at + 464..fp_at + 468].copy_from_slice(&FP_XSTATE_MAGIC1.to_le_bytes());
        bytes[fp_at + 468..fp_at + 472].copy_from_slice(&(fp_size as u32).to_le_bytes());
        put(&mut bytes, fp_at + 472, X86_64AvxState::XFEATURES);
        bytes[fp_at + 480..fp_at + 484]
            .copy_from_slice(&(X86_64AvxState::XSAVE_SIZE as u32).to_le_bytes());
        bytes[fp_at + X86_64AvxState::XSAVE_SIZE..]
            .copy_from_slice(&FP_XSTATE_MAGIC2.to_le_bytes());
    } else {
        let mut saved_fp = state.fp.clone();
        saved_fp.sanitize();
        bytes[fp_at..].copy_from_slice(&saved_fp.0);
    }
    let mut next = FrameState {
        actions: frame.actions.shared(),
        mask: frame.mask | action.mask,
        frames: frame.frames.saturating_add(1),
        alt_stack: old,
    };
    if action.flags & 0x4000_0000 == 0 {
        next.mask |= 1u64 << (sig - 1);
    }
    next.mask &= !UNBLOCKABLE;
    if old.flags & SS_AUTODISARM != 0 {
        next.alt_stack = AltStack::default();
    }
    let mut state = state.clone();
    state.regs.rax = 0;
    state.regs.rdi = sig as u64;
    state.regs.rsi = sp + SIGINFO as u64;
    state.regs.rdx = sp + UCONTEXT as u64;
    state.regs.rip = action.handler;
    state.regs.rsp = sp;
    state.regs.rflags &= !(0x400 | 0x100 | 0x10000); // DF, TF, RF
    state.cs = 0x33;
    state.ss = 0x2b;
    state.fp = Default::default();
    if let Some(avx) = &mut state.avx {
        avx.0.fill(0);
    }
    Ok(PreparedFrame {
        frame: next,
        state,
        address: sp,
        bytes,
        copied: 0,
    })
}

/// Staged sigreturn. Completed mask/altstack/GPR effects survive a later fault,
/// and copied input survives page waits. Callers publish the partial FrameState
/// even on failure. Extended user state is decoded completely before replacing
/// the FP bank; the original copy continuation retains late backing-page waits.
pub struct Return {
    address: u64,
    flags: u64,
    fp: u64,
    stage: u8,
    copies: Copies,
    result: Option<u64>,
}
impl Return {
    /// RSP at the restorer syscall is frame + 8, after the handler's RET.
    pub fn new(restorer_sp: u64) -> Result<Self, MemoryError> {
        let address = restorer_sp
            .checked_sub(8)
            .ok_or(MemoryError::InvalidRange)?;
        range(address, FRAME_SIZE)?;
        Ok(Self {
            address,
            flags: 0,
            fp: 0,
            stage: 0,
            copies: Default::default(),
            result: None,
        })
    }
    pub fn progress(
        &mut self,
        frame: &mut FrameState,
        state: &mut X86_64UserState,
        memory: &impl CpuMemory,
    ) -> Result<u64, MemoryError> {
        self.progress_with_mask(frame, state, memory, |_| {})
    }
    pub(super) fn progress_with_mask(
        &mut self,
        frame: &mut FrameState,
        state: &mut X86_64UserState,
        memory: &impl CpuMemory,
        publish_mask: impl FnOnce(u64),
    ) -> Result<u64, MemoryError> {
        if let Some(result) = self.result {
            return Ok(result);
        }
        if self.stage == 0 {
            let mask = self
                .copies
                .read_array::<8>(memory, self.address + SIGMASK as u64)?;
            self.flags = u64::from_le_bytes(
                self.copies
                    .read_array(memory, self.address + UCONTEXT as u64)?,
            );
            frame.mask = u64::from_le_bytes(mask) & !UNBLOCKABLE;
            publish_mask(frame.mask);
            self.stage = 1;
        }
        if self.stage == 1 {
            let bytes = self.copies.read_array::<24>(memory, self.address + 24)?;
            let next = AltStack {
                sp: get(&bytes, 0),
                flags: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
                size: get(&bytes, 16),
            };
            // Linux ignores invalid altstack settings here; only copy faults fail.
            let _ = frame
                .alt_stack
                .exchange_for::<X86_64Abi>(state.regs.rsp, Some(next));
            self.stage = 2;
        }
        if self.stage == 2 {
            let bytes = self
                .copies
                .read_array::<192>(memory, self.address + MCONTEXT as u64)?;
            let r = &mut state.regs;
            let fields = [
                &mut r.r8, &mut r.r9, &mut r.r10, &mut r.r11, &mut r.r12, &mut r.r13, &mut r.r14,
                &mut r.r15, &mut r.rdi, &mut r.rsi, &mut r.rbp, &mut r.rbx, &mut r.rdx, &mut r.rax,
                &mut r.rcx, &mut r.rsp, &mut r.rip,
            ];
            for (i, field) in fields.into_iter().enumerate() {
                *field = get(&bytes, i * 8);
            }
            r.rflags = (r.rflags & !FIX_EFLAGS) | (get(&bytes, 136) & FIX_EFLAGS);
            state.cs = u16::from_le_bytes(bytes[144..146].try_into().unwrap()) | 3;
            state.ss = u16::from_le_bytes(bytes[150..152].try_into().unwrap()) | 3;
            if self.flags & 4 == 0 && state.cs == 0x33 {
                state.ss = 0x2b;
            }
            // Linux disables syscall checks after importing the sigcontext,
            // including when the following FPU restore fails or waits.
            state.orig_rax = u64::MAX;
            self.fp = get(&bytes, 184);
            self.stage = 3;
        }
        if self.stage == 3 {
            // This profile has no compat-mode/GDT emulation.
            if state.cs != 0x33 || state.ss != 0x2b {
                return Err(MemoryError::InvalidRange);
            }
            let restored = restore_fp(&self.copies, self.fp, state.avx.is_some(), memory);
            match restored {
                Ok((fp, avx)) => {
                    state.fp = fp;
                    state.avx = avx;
                }
                Err(error) => {
                    // Linux clears user FPU state after a permanent restore
                    // failure. A backing-page wait has not failed the syscall.
                    if !matches!(error, MemoryError::Pending(_)) {
                        state.fp = Default::default();
                        if let Some(avx) = &mut state.avx {
                            avx.0.fill(0);
                        }
                    }
                    return Err(error);
                }
            }
            frame.frames = frame.frames.saturating_sub(1);
            self.stage = 4;
            self.result = Some(state.regs.rax);
        }
        Ok(self.result.unwrap())
    }
}

fn restore_fp(
    copies: &Copies,
    address: u64,
    avx_profile: bool,
    memory: &impl CpuMemory,
) -> Result<(X86_64FpState, Option<X86_64AvxState>), MemoryError> {
    let initial_avx = avx_profile.then(X86_64AvxState::default);
    if address == 0 {
        return Ok((X86_64FpState::default(), initial_avx));
    }
    range(address, 512)?;
    if address & 15 != 0 {
        return Err(MemoryError::InvalidRange);
    }
    let mut fp = X86_64FpState(copies.read_array(memory, address)?);
    let magic = u32::from_le_bytes(fp.0[464..468].try_into().unwrap());
    if magic == FP_XSTATE_MAGIC1 {
        if !avx_profile {
            return Err(MemoryError::InvalidRange);
        }
        let size = u32::from_le_bytes(fp.0[480..484].try_into().unwrap()) as usize;
        let extended = u32::from_le_bytes(fp.0[468..472].try_into().unwrap()) as usize;
        // Linux accepts an old FX-only copy if the software descriptor or
        // trailing marker is invalid. Actual copy faults remain bad frames.
        if (576..=X86_64AvxState::XSAVE_SIZE).contains(&size) && extended >= size + 4 {
            range(address, size + 4)?;
            let tail = u32::from_le_bytes(copies.read_array(memory, address + size as u64)?);
            if tail == FP_XSTATE_MAGIC2 {
                let requested = get(&fp.0, 472) & X86_64AvxState::XFEATURES;
                let required = if requested & 4 != 0 {
                    X86_64AvxState::XSAVE_SIZE
                } else {
                    576
                };
                if address & 63 != 0 || size < required {
                    return Err(MemoryError::InvalidRange);
                }
                let mut bytes = [0; X86_64AvxState::XSAVE_SIZE];
                bytes[..512].copy_from_slice(&fp.0);
                bytes[512..576].copy_from_slice(&copies.read_array::<64>(memory, address + 512)?);
                if requested & 4 != 0 {
                    bytes[576..].copy_from_slice(&copies.read_array::<256>(memory, address + 576)?);
                }
                return X86_64AvxState::from_xsave(&bytes, requested)
                    .map(|(fp, avx)| (fp, Some(avx)))
                    .ok_or(MemoryError::InvalidRange);
            }
        }
    }
    if !fp.valid() {
        return Err(MemoryError::InvalidRange);
    }
    fp.sanitize();
    Ok((fp, initial_avx))
}
#[cfg(test)]
mod tests;
