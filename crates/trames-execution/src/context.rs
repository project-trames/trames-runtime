// SPDX-License-Identifier: GPL-3.0-or-later
//! Compile-time task/executor state. No host handles or architecture tag.
use crate::{
    Aarch64Abi, Aarch64State, Features, GuestAbi, SyscallEntry, X86_64Abi, X86_64UserState,
};

/// A guest profile owns its user state and feature type. An executor cannot
/// accidentally checkpoint x86 into ARM registers or advertise ARM HWCAP.
pub trait ExecutionArchitecture: GuestAbi {
    type State: ArchitecturalState<Abi = Self>;
    type Features: Copy + Default;
    type Exception: crate::ArchitecturalException;
    fn initial_state(entry: u64, stack: u64) -> Self::State;
}
impl ExecutionArchitecture for Aarch64Abi {
    type State = Aarch64State;
    type Features = Features;
    // The existing ARM faults already carry their opcode/ESR classification.
    // An uninhabited payload preserves the original CpuFault/SliceOutcome size.
    type Exception = core::convert::Infallible;
    #[inline]
    fn initial_state(entry: u64, stack: u64) -> Self::State {
        Aarch64State {
            pc: entry,
            sp: stack,
            ..Default::default()
        }
    }
}
/// LP64 process feature marker. The backend supplies its optional CPUID/state
/// profile; this type never reinterprets ARM HWCAP bits as x86 features.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct X86_64Features;
impl ExecutionArchitecture for X86_64Abi {
    type State = X86_64UserState;
    type Features = X86_64Features;
    type Exception = crate::X86_64Exception;
    #[inline]
    fn initial_state(entry: u64, stack: u64) -> Self::State {
        X86_64UserState::for_exec(entry, stack)
    }
}

/// User context operations at existing cold task boundaries. Instruction
/// execution never uses this trait for ordinary loads or register accesses.
pub trait ArchitecturalState: Clone + Default + Send + 'static {
    type Abi: ExecutionArchitecture<State = Self>;
    fn program_counter(&self) -> u64;
    fn stack_pointer(&self) -> u64;
    fn set_program_counter(&mut self, pc: u64);
    fn set_stack_pointer(&mut self, sp: u64);
    fn set_thread_pointer(&mut self, tls: u64);
    /// The executor supplies the accepted instruction site; do not infer an
    /// x86 instruction's width from the fixed-width ARM entry convention.
    fn syscall_entry(&self, instruction_pc: u64) -> SyscallEntry<Self::Abi>;
    fn set_syscall_result(&mut self, result: u64);
    /// Replay the original raw identity and arguments at its accepted site.
    /// Unrelated registers, FP and TLS state remain intact.
    /// ```compile_fail
    /// use trames_execution::{Aarch64Abi, ArchitecturalState, SyscallEntry, X86_64UserState};
    /// let entry = SyscallEntry::<Aarch64Abi>::new(220, [0; 6], 0x1000, 0x1004);
    /// X86_64UserState::default().restart_syscall(entry);
    /// ```
    fn restart_syscall(&mut self, entry: SyscallEntry<Self::Abi>);
}

#[cfg(test)]
mod tests;
impl ArchitecturalState for Aarch64State {
    type Abi = Aarch64Abi;
    #[inline]
    fn program_counter(&self) -> u64 {
        self.pc
    }
    #[inline]
    fn stack_pointer(&self) -> u64 {
        self.sp
    }
    #[inline]
    fn set_program_counter(&mut self, pc: u64) {
        self.pc = pc;
    }
    #[inline]
    fn set_stack_pointer(&mut self, sp: u64) {
        self.sp = sp;
    }
    #[inline]
    fn set_thread_pointer(&mut self, tls: u64) {
        self.tpidr_el0 = tls;
    }
    #[inline]
    fn syscall_entry(&self, instruction_pc: u64) -> SyscallEntry<Aarch64Abi> {
        SyscallEntry::new(
            self.registers[8],
            core::array::from_fn(|i| self.registers[i]),
            instruction_pc,
            self.pc,
        )
    }
    #[inline]
    fn set_syscall_result(&mut self, result: u64) {
        self.registers[0] = result;
    }
    #[inline]
    fn restart_syscall(&mut self, entry: SyscallEntry<Aarch64Abi>) {
        self.registers[8] = entry.number;
        self.registers[..6].copy_from_slice(&entry.args);
        self.pc = entry.instruction_pc;
    }
}
impl ArchitecturalState for X86_64UserState {
    type Abi = X86_64Abi;
    #[inline]
    fn program_counter(&self) -> u64 {
        self.regs.rip
    }
    #[inline]
    fn stack_pointer(&self) -> u64 {
        self.regs.rsp
    }
    #[inline]
    fn set_program_counter(&mut self, pc: u64) {
        self.regs.rip = pc;
    }
    #[inline]
    fn set_stack_pointer(&mut self, sp: u64) {
        self.regs.rsp = sp;
    }
    #[inline]
    fn set_thread_pointer(&mut self, tls: u64) {
        self.fs_base = tls;
        self.fs_selector = 0;
    }
    #[inline]
    fn syscall_entry(&self, instruction_pc: u64) -> SyscallEntry<X86_64Abi> {
        self.regs.syscall_entry(instruction_pc)
    }
    #[inline]
    fn set_syscall_result(&mut self, result: u64) {
        self.regs.rax = result;
    }
    #[inline]
    fn restart_syscall(&mut self, entry: SyscallEntry<X86_64Abi>) {
        self.orig_rax = entry.number;
        self.regs.rax = entry.number;
        [
            self.regs.rdi,
            self.regs.rsi,
            self.regs.rdx,
            self.regs.r10,
            self.regs.r8,
            self.regs.r9,
        ] = entry.args;
        self.regs.rip = entry.instruction_pc;
    }
}
