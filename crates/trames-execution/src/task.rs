// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold task boundaries, selected by the guest ABI rather than the host ISA.
use crate::{Aarch64Abi, Aarch64State, GuestAbi, X86_64Abi, X86_64UserState};

/// Mutate the already inherited child context on its original executor.
/// Implementations preserve every register not explicitly named here. This
/// interface neither copies a full checkpoint nor allocates a backend CPU.
pub trait CloneRegisters {
    type Abi: GuestAbi;
    fn child_return_zero(&mut self);
    fn set_child_stack(&mut self, stack: u64);
    fn set_child_tls(&mut self, tls: u64);
}
impl CloneRegisters for Aarch64State {
    type Abi = Aarch64Abi;
    #[inline]
    fn child_return_zero(&mut self) {
        self.registers[0] = 0;
    }
    #[inline]
    fn set_child_stack(&mut self, stack: u64) {
        self.sp = stack;
    }
    #[inline]
    fn set_child_tls(&mut self, tls: u64) {
        self.tpidr_el0 = tls;
    }
}
impl CloneRegisters for X86_64UserState {
    type Abi = X86_64Abi;
    #[inline]
    fn child_return_zero(&mut self) {
        self.regs.rax = 0;
    }
    #[inline]
    fn set_child_stack(&mut self, stack: u64) {
        self.regs.rsp = stack;
    }
    #[inline]
    fn set_child_tls(&mut self, tls: u64) {
        self.fs_base = tls;
        self.fs_selector = 0;
    }
}
