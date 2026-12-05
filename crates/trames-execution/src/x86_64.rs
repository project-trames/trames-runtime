// SPDX-License-Identifier: GPL-3.0-or-later
//! Baseline LP64 user context, not a VM/control-register checkpoint.
use crate::X86_64Registers;

/// Architectural FXSAVE64 wire image. No XSAVE/AVX/AMX/CET state is advertised.
#[repr(C, align(16))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X86_64FpState(pub [u8; 512]);
impl X86_64FpState {
    /// This initial profile includes DAZ. A hardware backend must verify that
    /// its FXSAVE MXCSR mask supports all these bits before exposing this ABI.
    pub const MXCSR_MASK: u32 = 0xffff;
    pub fn valid(&self) -> bool {
        let mxcsr = u32::from_le_bytes(self.0[24..28].try_into().unwrap());
        mxcsr & !Self::MXCSR_MASK == 0
    }
    /// Reserved/software bytes must never carry host checkpoint contents.
    pub fn sanitize(&mut self) {
        self.0[5] = 0;
        for r in 0..8 {
            self.0[32 + r * 16 + 10..32 + (r + 1) * 16].fill(0);
        }
        self.0[28..32].copy_from_slice(&Self::MXCSR_MASK.to_le_bytes());
        self.0[416..].fill(0);
    }
}
impl Default for X86_64FpState {
    fn default() -> Self {
        let mut state = Self([0; 512]);
        state.0[..2].copy_from_slice(&0x37fu16.to_le_bytes());
        state.0[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
        state.sanitize();
        state
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X86_64UserState {
    pub regs: X86_64Registers,
    /// Linux task-entry identity, separate from RAX's eventual return value.
    /// A non-syscall exception/user interrupt and exec use -1.
    pub orig_rax: u64,
    pub fp: X86_64FpState,
    /// Signal delivery and sigreturn preserve TLS bases, as Linux does.
    pub fs_base: u64,
    pub gs_base: u64,
    pub fs_selector: u16,
    pub gs_selector: u16,
    pub cs: u16,
    pub ss: u16,
    /// Last architectural exception, supplied by the future execution backend.
    pub trap: u64,
    pub error_code: u64,
    pub fault_address: u64,
}
impl Default for X86_64UserState {
    fn default() -> Self {
        Self {
            regs: X86_64Registers {
                rflags: 0x202,
                ..Default::default()
            },
            orig_rax: u64::MAX,
            fp: Default::default(),
            fs_base: 0,
            gs_base: 0,
            fs_selector: 0,
            gs_selector: 0,
            cs: 0x33,
            ss: 0x2b,
            trap: 0,
            error_code: 0,
            fault_address: 0,
        }
    }
}

impl X86_64UserState {
    /// Fresh exec context: TLS and all optional user state return to baseline.
    /// The caller supplies the selected ELF entry (interpreter entry when used).
    pub fn for_exec(entry: u64, stack: u64) -> Self {
        Self {
            regs: X86_64Registers {
                rip: entry,
                rsp: stack,
                rflags: 0x202,
                ..Default::default()
            },
            ..Default::default()
        }
    }
}
