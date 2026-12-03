// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold architectural exception metadata, selected with the task's ISA.
use core::{convert::Infallible, fmt};

pub trait ArchitecturalException: fmt::Debug + fmt::Display + Send + 'static {
    /// Linux signal number, si_code and precise fault address (or fault PC).
    fn signal_info(&self) -> (u32, i32, u64);
    fn is_single_step(&self) -> bool {
        let (signal, code, _) = self.signal_info();
        signal == 5 && code == 2
    }
}
impl ArchitecturalException for Infallible {
    fn signal_info(&self) -> (u32, i32, u64) {
        match *self {}
    }
}

/// A variable-length x86 instruction is never represented as an ARM opcode.
/// Transport/shim failures are separate host errors, never guest signals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct X86_64Exception {
    pub pc: u64,
    pub vector: u32,
    pub error_code: u64,
    pub address: Option<u64>,
    pub signal: u32,
    pub code: i32,
}
impl ArchitecturalException for X86_64Exception {
    fn signal_info(&self) -> (u32, i32, u64) {
        (self.signal, self.code, self.address.unwrap_or(self.pc))
    }
}
impl fmt::Display for X86_64Exception {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CPU exception {} at PC {:#x}, error {:#x} (signal {})",
            self.vector, self.pc, self.error_code, self.signal
        )
    }
}
