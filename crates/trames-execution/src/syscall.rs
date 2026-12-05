// SPDX-License-Identifier: GPL-3.0-or-later
//! Original guest syscall identity, independent of host OS and dispatch IDs.
use crate::Registers;
use core::marker::PhantomData;

mod sealed {
    pub trait Sealed {}
}
/// A compile-time guest ABI. No architecture tag is stored in a task or call.
pub trait SyscallAbi: sealed::Sealed + Copy + core::fmt::Debug + Eq {
    const AUDIT_ARCH: u32;
    const NAME: &'static str;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Aarch64Abi;
/// Linux x86-64 LP64. Neither i386 nor x32.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct X86_64Abi;
impl sealed::Sealed for Aarch64Abi {}
impl sealed::Sealed for X86_64Abi {}
impl SyscallAbi for Aarch64Abi {
    const AUDIT_ARCH: u32 = 0xc000_00b7;
    const NAME: &'static str = "aarch64";
}
impl SyscallAbi for X86_64Abi {
    const AUDIT_ARCH: u32 = 0xc000_003e;
    const NAME: &'static str = "x86_64";
}

/// ELF/process layout selected at compile time, independently of the host ISA.
/// x86 currently uses the conventional 47-bit userspace range (no LA57).
pub trait GuestAbi: SyscallAbi {
    const ELF_MACHINE: u16;
    const ELF_IMPLICIT_READ: bool;
    const SIGNAL_STACK_MIN: u64;
    const ADDRESS_LIMIT: u64;
    const INSTRUCTION_ALIGNMENT: u64;
    const FAULT_ADDRESS_MASK: u64;
}
impl GuestAbi for Aarch64Abi {
    const ELF_MACHINE: u16 = 183;
    const ELF_IMPLICIT_READ: bool = false;
    const SIGNAL_STACK_MIN: u64 = 5120;
    const ADDRESS_LIMIT: u64 = 1 << 48;
    const INSTRUCTION_ALIGNMENT: u64 = 4;
    const FAULT_ADDRESS_MASK: u64 = 0x00ff_ffff_ffff_ffff;
}
impl GuestAbi for X86_64Abi {
    const ELF_MACHINE: u16 = 62;
    const ELF_IMPLICIT_READ: bool = true;
    const SIGNAL_STACK_MIN: u64 = 2048;
    const ADDRESS_LIMIT: u64 = (1 << 47) - 4096;
    const INSTRUCTION_ALIGNMENT: u64 = 1;
    const FAULT_ADDRESS_MASK: u64 = u64::MAX;
}

/// Capture before writing a result or translating arguments. Policy, tracing
/// and restart must retain this entry, never an internal handler number.
/// Architecture mismatch is a compile error, not a runtime tag check:
/// ```compile_fail
/// use trames_execution::{Aarch64Abi, SyscallEntry, X86_64Abi};
/// let amd64 = SyscallEntry::<X86_64Abi>::new(1, [0; 6], 0, 2);
/// let arm: SyscallEntry<Aarch64Abi> = amd64;
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyscallEntry<A: SyscallAbi> {
    pub number: u64,
    pub args: [u64; 6],
    pub instruction_pc: u64,
    pub resume_pc: u64,
    abi: PhantomData<A>,
}
impl SyscallEntry<Aarch64Abi> {
    #[inline]
    pub fn aarch64(cpu: &impl Registers) -> Self {
        Self::new(
            cpu.x(8),
            core::array::from_fn(|i| cpu.x(i)),
            cpu.pc().saturating_sub(4),
            cpu.pc(),
        )
    }
}
impl<A: SyscallAbi> SyscallEntry<A> {
    pub const fn new(number: u64, args: [u64; 6], instruction_pc: u64, resume_pc: u64) -> Self {
        Self {
            number,
            args,
            instruction_pc,
            resume_pc,
            abi: PhantomData,
        }
    }
    /// Both entry ABIs dispatch on the low 32 bits. Keep the original 64-bit
    /// register separately, including for ptrace/restart and diagnostics.
    pub const fn dispatch_number(self) -> u32 {
        self.number as u32
    }
}

/// General registers only. TLS/segment and baseline FP state live in
/// `X86_64UserState`; VM control registers belong to the execution backend.
/// This does not implement the AArch64 `Registers::x()` interface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct X86_64Registers {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub rsp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
}
impl X86_64Registers {
    /// The backend supplies the actual entry PC; do not assume every x86
    /// instruction has ARM's width or infer a prefixed SYSCALL's start from RIP.
    /// RIP is the saved userspace resume PC, not the ring-0 handler PC.
    #[inline]
    pub fn syscall_entry(&self, instruction_pc: u64) -> SyscallEntry<X86_64Abi> {
        SyscallEntry::new(
            self.rax,
            [self.rdi, self.rsi, self.rdx, self.r10, self.r8, self.r9],
            instruction_pc,
            self.rip,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn x86_entry_uses_r10_and_retains_raw_identity_and_both_pcs() {
        let cpu = X86_64Registers {
            rax: 0x1234_0000_0001,
            rdi: 10,
            rsi: 20,
            rdx: 30,
            r10: 40,
            r8: 50,
            r9: 60,
            rcx: 0x1003,
            r11: 0x246,
            rip: 0x1003,
            ..Default::default()
        };
        let entry = cpu.syscall_entry(0x1000);
        assert_eq!(entry.args, [10, 20, 30, 40, 50, 60]);
        assert_eq!(entry.number, 0x1234_0000_0001);
        assert_eq!(entry.dispatch_number(), 1);
        assert_eq!((entry.instruction_pc, entry.resume_pc), (0x1000, 0x1003));
        assert_eq!(X86_64Abi::AUDIT_ARCH, 0xc000_003e);
    }
    #[test]
    fn arm_entry_keeps_its_original_register_and_pc_contract() {
        let mut cpu = crate::Aarch64State {
            pc: 0x1004,
            ..Default::default()
        };
        cpu.set_x(8, 64);
        for i in 0..6 {
            cpu.set_x(i, i as u64 + 1);
        }
        let entry = SyscallEntry::aarch64(&cpu);
        assert_eq!(entry.number, 64);
        assert_eq!(entry.args, [1, 2, 3, 4, 5, 6]);
        assert_eq!((entry.instruction_pc, entry.resume_pc), (0x1000, 0x1004));
        assert_eq!(Aarch64Abi::AUDIT_ARCH, 0xc000_00b7);
    }
    #[test]
    fn architecture_markers_add_no_call_storage() {
        assert_eq!(core::mem::size_of::<Aarch64Abi>(), 0);
        assert_eq!(core::mem::size_of::<X86_64Abi>(), 0);
        assert_eq!(core::mem::size_of::<SyscallEntry<Aarch64Abi>>(), 9 * 8);
        assert_eq!(core::mem::size_of::<SyscallEntry<X86_64Abi>>(), 9 * 8);
    }
}
