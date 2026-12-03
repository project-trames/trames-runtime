// SPDX-License-Identifier: GPL-3.0-or-later
//! LP64 task-context syscalls. The hardware backend applies these saved values
//! to the original vCPU; no host FS/GS register is read or changed here.
use trames_execution::{GuestAbi, SyscallEntry, X86_64Abi, X86_64UserState};
use trames_memory::{CopiedOutput, CpuMemory, MemoryError, PageFault};
use trames_vfs::Errno;

/// One accepted arch_prctl. GET retains its original value across page waits;
/// SET changes only the original task state, without requiring a mapped base.
/// ```compile_fail
/// use trames_execution::{Aarch64Abi, SyscallEntry};
/// let entry = SyscallEntry::<Aarch64Abi>::new(158, [0; 6], 0, 4);
/// let call = trames_kernel::x86_64::ArchPrctl::new(entry);
/// ```
pub struct ArchPrctl {
    command: u32,
    operand: u64,
    accepted: bool,
    output: CopiedOutput,
    fault: Option<PageFault>,
    result: Option<Result<u64, Errno>>,
}
impl ArchPrctl {
    pub fn new(entry: SyscallEntry<X86_64Abi>) -> Option<Self> {
        (entry.dispatch_number() == 158).then(|| Self {
            command: entry.args[0] as u32,
            operand: entry.args[1],
            accepted: false,
            output: Default::default(),
            fault: None,
            result: None,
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
        if let Some(result) = self.result {
            return Some(result);
        }
        self.fault = None;
        if !self.accepted {
            let result = match self.command {
                0x1001 | 0x1002 if self.operand >= X86_64Abi::ADDRESS_LIMIT => Err(Errno(1)),
                0x1001 => {
                    state.gs_base = self.operand;
                    state.gs_selector = 0;
                    Ok(())
                }
                0x1002 => {
                    state.fs_base = self.operand;
                    state.fs_selector = 0;
                    Ok(())
                }
                0x1003 | 0x1004 => {
                    if self
                        .operand
                        .checked_add(8)
                        .is_none_or(|end| end > X86_64Abi::ADDRESS_LIMIT)
                    {
                        Err(Errno(14))
                    } else {
                        let value = if self.command == 0x1003 {
                            state.fs_base
                        } else {
                            state.gs_base
                        };
                        self.output.push_scalar(self.operand, &value.to_le_bytes());
                        Ok(())
                    }
                }
                _ => Err(Errno(22)),
            };
            self.accepted = true;
            if let Err(error) = result {
                self.result = Some(Err(error));
                return self.result;
            }
        }
        match self.output.progress(memory) {
            Err(MemoryError::Pending(fault)) => {
                self.fault = Some(fault);
                None
            }
            result => {
                self.result = Some(result.map(|()| 0).map_err(|_| Errno(14)));
                self.result
            }
        }
    }
}
#[cfg(test)]
mod tests;
