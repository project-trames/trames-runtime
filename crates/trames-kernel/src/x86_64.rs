// SPDX-License-Identifier: GPL-3.0-or-later
//! LP64 task-context syscalls. The hardware backend applies these saved values
//! to the original vCPU; no host FS/GS register is read or changed here.
use crate::user_access::{Failure, UserMemory};
use trames_execution::{GuestAbi, SyscallEntry, X86_64Abi, X86_64UserState};

#[derive(Clone, Copy)]
enum Phase {
    Command(u32),
    Store(u64),
    Done(Result<u64, u32>),
}

/// One accepted arch_prctl. GET retains its original value across page waits;
/// SET changes only the original task state, without requiring a mapped base.
/// ```compile_fail
/// use trames_execution::{Aarch64Abi, SyscallEntry};
/// let entry = SyscallEntry::<Aarch64Abi>::new(158, [0; 6], 0, 4);
/// let call = trames_kernel::x86_64::TlsCall::new(entry);
/// ```
pub struct TlsCall {
    operand: u64,
    phase: Phase,
}
impl TlsCall {
    pub fn new(entry: SyscallEntry<X86_64Abi>) -> Option<Self> {
        (entry.dispatch_number() == 158).then(|| Self {
            operand: entry.args[1],
            phase: Phase::Command(entry.args[0] as u32),
        })
    }
    pub fn progress<M: UserMemory>(
        &mut self,
        state: &mut X86_64UserState,
        memory: &mut M,
    ) -> Result<u64, Failure<M::Fault>> {
        if let Phase::Command(command) = self.phase {
            self.phase = match command {
                0x1001 | 0x1002 if self.operand >= X86_64Abi::ADDRESS_LIMIT => Phase::Done(Err(1)),
                0x1001 => {
                    state.gs_base = self.operand;
                    state.gs_selector = 0;
                    Phase::Done(Ok(0))
                }
                0x1002 => {
                    state.fs_base = self.operand;
                    state.fs_selector = 0;
                    Phase::Done(Ok(0))
                }
                0x1003 => Phase::Store(state.fs_base),
                0x1004 => Phase::Store(state.gs_base),
                _ => Phase::Done(Err(22)),
            };
        }
        let result = match self.phase {
            Phase::Done(result) => result,
            // Keep the original put_user scalar intact across page boundaries.
            // Only a pending store can be retried, using the first captured base.
            Phase::Store(value) => {
                let result = match memory.store(self.operand, &value.to_le_bytes()) {
                    Ok(()) => Ok(0),
                    Err(Failure::Page(fault)) => return Err(Failure::Page(fault)),
                    Err(Failure::Error(_)) => Err(14),
                };
                self.phase = Phase::Done(result);
                result
            }
            Phase::Command(_) => unreachable!(),
        };
        result.map_err(Failure::Error)
    }
}

#[cfg(feature = "hosted")]
pub use hosted::ArchPrctl;
#[cfg(feature = "hosted")]
mod hosted {
    use super::*;
    use crate::user_access::View;
    use trames_memory::{CpuMemory, PageFault, UserAbi};
    use trames_vfs::Errno;
    pub struct ArchPrctl {
        call: TlsCall,
        fault: Option<PageFault>,
    }
    impl ArchPrctl {
        pub fn new(entry: SyscallEntry<X86_64Abi>) -> Option<Self> {
            Some(Self {
                call: TlsCall::new(entry)?,
                fault: None,
            })
        }
        pub fn fault(&self) -> Option<PageFault> {
            self.fault.clone()
        }
        pub fn ready(&self) -> bool {
            self.fault.as_ref().is_none_or(|f| f.wait.ready())
        }
        pub fn check(
            &mut self,
            state: &mut X86_64UserState,
            memory: &mut impl CpuMemory,
        ) -> Option<Result<u64, Errno>> {
            self.fault = None;
            match X86_64Abi::with_user(memory, |memory| {
                self.call.progress(state, &mut View(memory))
            }) {
                Ok(value) => Some(Ok(value)),
                Err(Failure::Error(error)) => Some(Err(Errno(error))),
                Err(Failure::Page(fault)) => {
                    self.fault = Some(fault);
                    None
                }
            }
        }
    }
}
#[cfg(test)]
mod progress_tests;
#[cfg(all(feature = "hosted", test))]
mod tests;
