// SPDX-License-Identifier: GPL-3.0-or-later
//! Stopped-vCPU user checkpoints for the bounded experiment, not arbitrary exits.
use super::*;
use trames_execution::{GuestAbi, X86_64Abi, X86_64FpState, X86_64UserState};

// The transport buffer follows KVM's host XSAVE UAPI. Only the selected
// 512-byte legacy user state crosses the Runtime boundary. Legacy GET/SET_FPU
// omit MXCSR on Linux 6.14 and cannot checkpoint the advertised SSE2 profile.
struct Xsave {
    words: Vec<u32>,
}
impl Xsave {
    fn new(bytes: usize) -> Self {
        Self {
            words: vec![0; bytes / 4],
        }
    }
    fn pointer(&mut self) -> usize {
        self.words.as_mut_ptr() as usize
    }
    fn guest(&self) -> Result<X86_64FpState> {
        let components = u64::from(self.words[128]) | u64::from(self.words[129]) << 32;
        if components & !3 != 0 || self.words[130..144].iter().any(|word| *word != 0) {
            return Err("checkpoint contains state outside the baseline x87/SSE2 profile".into());
        }
        let mut fp = X86_64FpState::default();
        // SAFETY: initialized plain-u32 storage, at least 4096 bytes. No ioctl
        // runs concurrently and the borrowed bytes do not escape this method.
        let bytes = unsafe { std::slice::from_raw_parts(self.words.as_ptr().cast(), 512) };
        fp.0.copy_from_slice(bytes);
        fp.sanitize();
        Ok(fp)
    }
    fn install(&mut self, fp: &X86_64FpState) {
        let mut fp = fp.clone();
        fp.sanitize();
        // SAFETY: exclusive initialized plain-u32 storage; no live alias.
        let bytes = unsafe { std::slice::from_raw_parts_mut(self.words.as_mut_ptr().cast(), 512) };
        bytes.copy_from_slice(&fp.0);
        self.words[128] = 3; // XSTATE_BV: x87 + SSE, standard layout, no extensions.
    }
}

pub(super) fn verify_profile() -> Result<()> {
    let mut host = X86_64FpState::default();
    // SAFETY: FXSAVE64 writes exactly 512 bytes to the aligned, initialized
    // buffer. It does not alter the host's FP state or retain the pointer.
    unsafe {
        core::arch::asm!("fxsave64 [{}]", in(reg) host.0.as_mut_ptr(),
            options(nostack, preserves_flags));
    }
    let mask = u32::from_le_bytes(host.0[28..32].try_into().unwrap());
    if mask & X86_64FpState::MXCSR_MASK != X86_64FpState::MXCSR_MASK {
        return Err("host MXCSR mask cannot support the selected x87/SSE2/DAZ profile".into());
    }
    Ok(())
}
impl Vm {
    pub fn xsave_buffer_bytes(&self) -> usize {
        self.xsave_bytes
    }
    /// Only the accepted syscall mailbox is a complete user checkpoint.
    /// An interrupted shim or fault handler must never be captured as a task.
    pub fn checkpoint_user(&self) -> Result<X86_64UserState> {
        if self.pending_io.get() || self.regs()?.rip != 0x10202 {
            return Err("user checkpoint requires a completed syscall OUT".into());
        }
        let mut special = Sregs::default();
        call(&self.cpu, GET_SREGS, pointer(&mut special))?;
        if special.cs.selector != 8 {
            return Err("checkpoint is outside the trusted syscall continuation".into());
        }
        let mut fp = Xsave::new(self.xsave_bytes);
        call(
            &self.cpu,
            if self.xsave2 {
                0x9000_aecf
            } else {
                0x9000_aea4
            },
            fp.pointer(),
        )?;
        Ok(X86_64UserState {
            regs: self.user_state(),
            fp: fp.guest()?,
            fs_base: special.fs.base,
            gs_base: special.gs.base,
            fs_selector: special.fs.selector,
            gs_selector: special.gs.selector,
            // This shim accepts only the fixed 64-bit user CS/SS profile.
            ..Default::default()
        })
    }
    /// Replace user state while retaining this worker's trusted kernel context.
    /// Callers must finish the old task's pending I/O before installing another.
    pub fn restore_user(&self, state: &X86_64UserState) -> Result<()> {
        if self.pending_io.get() {
            return Err("complete the old task's OUT before restoring user state".into());
        }
        if !state.fp.valid()
            || state.cs != 0x33
            || state.ss != 0x2b
            || state.fs_selector != 0
            || state.gs_selector != 0
            || [state.regs.rip, state.regs.rsp, state.fs_base, state.gs_base]
                .iter()
                .any(|address| *address >= X86_64Abi::ADDRESS_LIMIT)
            || state.regs.rflags & (0x3000 | 0x4000 | 0x20000) != 0
            || state.regs.rflags & 2 == 0
        {
            return Err("user context is outside the bounded LP64 profile".into());
        }
        let mut special = Sregs::default();
        call(&self.cpu, GET_SREGS, pointer(&mut special))?;
        let mut regs = self.regs()?;
        if special.cs.selector != 8 || !matches!(regs.rip, 0x10000 | 0x10202) {
            return Err("restore requires a trusted initial/syscall safe point".into());
        }
        special.fs = segment(0, false);
        special.fs.dpl = 3;
        special.fs.base = state.fs_base;
        special.gs = special.fs;
        special.gs.base = state.gs_base;
        let mut fp = Xsave::new(self.xsave_bytes);
        fp.install(&state.fp);
        call(&self.cpu, SET_SREGS, pointer(&mut special))?;
        call(&self.cpu, 0x5000_aea5, fp.pointer())?;
        // SAFETY: stopped vCPU; state is plain initialized u64 registers and
        // the mailbox is supervisor-only. No reference survives guest entry.
        let bytes =
            unsafe { std::slice::from_raw_parts(std::ptr::from_ref(&state.regs).cast(), 144) };
        self.ram.put(0x8000, bytes);
        regs.rip = 0x10202;
        regs.rsp = 0xa000;
        regs.rflags = 2;
        call(&self.cpu, SET_REGS, pointer(&mut regs))?;
        Ok(())
    }
    /// Private test TLS bytes; never an alternate canonical Memory interface.
    pub fn fixture_data(&self, address: usize, bytes: &[u8]) {
        assert!(!self.pending_io.get());
        assert!((0x12000..=0x13000).contains(&address));
        assert!(bytes.len() <= 0x13000 - address);
        self.ram.put(address, bytes);
    }
    pub fn fixture_u32(&self, address: usize) -> u32 {
        assert!(!self.pending_io.get());
        assert!((0x12000..=0x12ffc).contains(&address));
        self.ram.u32(address)
    }
}
