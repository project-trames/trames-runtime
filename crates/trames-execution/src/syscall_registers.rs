// SPDX-License-Identifier: GPL-3.0-or-later
//! Original stopped-task syscall roles, selected at compile time. These are
//! not general ARM registers or an instruction interpreter.
use crate::{
    Aarch64Abi, Registers, SyscallAbi, SyscallEntry, X86_64Abi, X86_64Registers, X86_64UserState,
};

pub trait SyscallRegisters<A: SyscallAbi> {
    fn program_counter(&self) -> u64;
    /// Original raw identity remains available after writing the result.
    fn syscall_number(&self) -> u64;
    fn set_syscall_number(&mut self, number: u64);
    fn syscall_argument(&self, index: usize) -> u64;
    fn set_syscall_argument(&mut self, index: usize, value: u64);
    fn syscall_result(&self) -> u64;
    fn set_syscall_result(&mut self, value: u64);
    #[inline(always)]
    fn syscall_arguments(&self) -> [u64; 6] {
        core::array::from_fn(|i| self.syscall_argument(i))
    }
    #[inline(always)]
    fn captured_syscall(&self, instruction_pc: u64) -> SyscallEntry<A> {
        SyscallEntry::new(
            self.syscall_number(),
            self.syscall_arguments(),
            instruction_pc,
            self.program_counter(),
        )
    }
}

impl<R: Registers> SyscallRegisters<Aarch64Abi> for R {
    #[inline(always)]
    fn program_counter(&self) -> u64 {
        self.pc()
    }
    #[inline(always)]
    fn syscall_number(&self) -> u64 {
        self.x(8)
    }
    #[inline(always)]
    fn set_syscall_number(&mut self, number: u64) {
        self.set_x(8, number);
    }
    #[inline(always)]
    fn syscall_argument(&self, index: usize) -> u64 {
        assert!(index < 6);
        self.x(index)
    }
    #[inline(always)]
    fn set_syscall_argument(&mut self, index: usize, value: u64) {
        assert!(index < 6);
        self.set_x(index, value);
    }
    #[inline(always)]
    fn syscall_result(&self) -> u64 {
        self.x(0)
    }
    #[inline(always)]
    fn set_syscall_result(&mut self, value: u64) {
        self.set_x(0, value);
    }
}

/// A backend lends only its GP bank and retained syscall identity. No full
/// FP/TLS checkpoint, allocation or artificial x0/x8 mapping is needed.
pub trait X86_64RegisterFile {
    fn general_registers(&self) -> &X86_64Registers;
    fn general_registers_mut(&mut self) -> &mut X86_64Registers;
    fn original_syscall(&self) -> u64;
    fn set_original_syscall(&mut self, number: u64);
}
impl X86_64RegisterFile for X86_64UserState {
    #[inline(always)]
    fn general_registers(&self) -> &X86_64Registers {
        &self.regs
    }
    #[inline(always)]
    fn general_registers_mut(&mut self) -> &mut X86_64Registers {
        &mut self.regs
    }
    #[inline(always)]
    fn original_syscall(&self) -> u64 {
        self.orig_rax
    }
    #[inline(always)]
    fn set_original_syscall(&mut self, number: u64) {
        self.orig_rax = number;
    }
}
impl<R: X86_64RegisterFile> SyscallRegisters<X86_64Abi> for R {
    #[inline(always)]
    fn program_counter(&self) -> u64 {
        self.general_registers().rip
    }
    #[inline(always)]
    fn syscall_number(&self) -> u64 {
        self.original_syscall()
    }
    #[inline(always)]
    fn set_syscall_number(&mut self, number: u64) {
        self.set_original_syscall(number);
        self.general_registers_mut().rax = number;
    }
    #[inline(always)]
    fn syscall_argument(&self, index: usize) -> u64 {
        let r = self.general_registers();
        match index {
            0 => r.rdi,
            1 => r.rsi,
            2 => r.rdx,
            3 => r.r10,
            4 => r.r8,
            5 => r.r9,
            _ => panic!("syscall argument index"),
        }
    }
    #[inline(always)]
    fn set_syscall_argument(&mut self, index: usize, value: u64) {
        let r = self.general_registers_mut();
        *match index {
            0 => &mut r.rdi,
            1 => &mut r.rsi,
            2 => &mut r.rdx,
            3 => &mut r.r10,
            4 => &mut r.r8,
            5 => &mut r.r9,
            _ => panic!("syscall argument index"),
        } = value;
    }
    #[inline(always)]
    fn syscall_result(&self) -> u64 {
        self.general_registers().rax
    }
    #[inline(always)]
    fn set_syscall_result(&mut self, value: u64) {
        self.general_registers_mut().rax = value;
    }
}

#[cfg(test)]
mod tests;
