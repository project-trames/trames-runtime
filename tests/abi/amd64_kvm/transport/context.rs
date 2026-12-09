// SPDX-License-Identifier: GPL-3.0-or-later
//! Stopped-vCPU user checkpoints for the bounded experiment, not arbitrary exits.
use super::*;
const START: u64 = monitor::VIRTUAL_BASE;
const RESUME: u64 = START + monitor::RESUME_OFFSET;
const EXCEPTION: u64 = START + monitor::EXCEPTION_OFFSET;
use trames_execution::{X86_64FpState, X86_64UserState};
use trames_x86_64::checkpoint::{self, Location};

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
    pub fn fixture_kernel_fault(&self) -> Result<()> {
        if self.pending_io.get() || self.regs()?.rip != RESUME {
            return Err("kernel-fault fixture requires the accepted syscall point".into());
        }
        let mut regs = self.regs()?;
        regs.rip = START + monitor::KERNEL_FAULT_OFFSET;
        regs.rflags = 2;
        call(&self.cpu, SET_REGS, pointer(&mut regs))?;
        Ok(())
    }

    pub fn debug_status(&self) -> u64 {
        self.ram.u64(0x80c0)
    }
    pub fn xsave_buffer_bytes(&self) -> usize {
        self.xsave_bytes
    }
    /// Only completed syscall/user-exception mailboxes are full checkpoints.
    /// An interrupted shim or a kernel fault must never be captured as a task.
    pub fn checkpoint_user(&self) -> Result<X86_64UserState> {
        let rip = self.regs()?.rip;
        if self.pending_io.get() || !matches!(rip, RESUME | EXCEPTION) {
            return Err("user checkpoint requires a completed syscall/exception OUT".into());
        }
        let mut special = Sregs::default();
        call(&self.cpu, GET_SREGS, pointer(&mut special))?;
        if special.cs.selector != 8 {
            return Err("checkpoint is outside the trusted syscall continuation".into());
        }
        self.events_settled()?;
        self.capture_user(
            self.user_state(),
            &special,
            if rip == EXCEPTION {
                self.ram.u64(0x8090) as u16
            } else {
                0x33
            },
            if rip == EXCEPTION {
                self.ram.u64(0x8098) as u16
            } else {
                0x2b
            },
        )
    }
    pub(super) fn capture_user(
        &self,
        regs: X86_64Registers,
        special: &Sregs,
        cs: u16,
        ss: u16,
    ) -> Result<X86_64UserState> {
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
            regs,
            orig_rax: self.ram.u64(0x80c8),
            fp: fp.guest()?,
            avx: None,
            fs_base: special.fs.base,
            gs_base: special.gs.base,
            fs_selector: special.fs.selector,
            gs_selector: special.gs.selector,
            cs,
            ss,
            trap: self.ram.u64(0x80b8),
            error_code: self.ram.u64(0x80a0),
            fault_address: special.cr2,
        })
    }
    /// Replace user state while retaining this worker's trusted kernel context.
    /// Callers must finish the old task's pending I/O before installing another.
    pub fn restore_user(&self, state: &X86_64UserState) -> Result<()> {
        if self.pending_io.get() {
            return Err("complete the old task's OUT before restoring user state".into());
        }
        if !checkpoint::restorable(state) || state.avx.is_some() {
            return Err("user context is outside the bounded LP64 profile".into());
        }
        let mut special = Sregs::default();
        call(&self.cpu, GET_SREGS, pointer(&mut special))?;
        let mut regs = self.regs()?;
        if !matches!(
            checkpoint::location(regs.rip, special.cs.selector),
            Some(Location::User | Location::Restoring | Location::Exception)
        ) {
            return Err("restore requires a complete stopped user checkpoint".into());
        }
        self.events_settled()?;
        special.cs = segment(8, true);
        special.ss = segment(16, false);
        special.cr2 = state.fault_address;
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
        for (at, value) in [
            (0x8090, u64::from(state.cs)),
            (0x8098, u64::from(state.ss)),
            (0x80a0, state.error_code),
            (0x80a8, state.regs.rip),
            (0x80b0, state.fault_address),
            (0x80b8, state.trap),
            (0x80c8, state.orig_rax),
        ] {
            self.ram.put(at, &value.to_le_bytes());
        }
        regs.rip = RESUME;
        regs.rsp = monitor::STACK_TOP;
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
