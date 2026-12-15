// SPDX-License-Identifier: GPL-3.0-or-later
//! Register access for the selected execution backend.
use crate::profile::Cpu;

#[derive(Default)]
pub(crate) struct Trace(trames_kernel::syscall_trace::Trace);

impl core::ops::Deref for Trace {
    type Target = trames_kernel::syscall_trace::Trace;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl core::ops::DerefMut for Trace {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
impl Trace {
    pub fn begin_cpu<C: Cpu>(&mut self, pid: u32, cpu: &C) {
        self.0.begin_with(pid, || {
            (cpu.syscall_number() as u32, cpu.syscall_arguments())
        });
    }
    pub fn finish<C: Cpu>(&mut self, cpu: &mut C, value: u64) {
        cpu.set_syscall_result(value);
        self.0.record(value);
    }
    #[cfg(feature = "guest-amd64")]
    pub fn resolve_pause_restart<C: Cpu>(&mut self, cpu: &mut C, caught: bool) {
        if self.take_pause_restart() && cpu.syscall_result() == 0u64.wrapping_sub(514) {
            if caught {
                cpu.set_syscall_result(0u64.wrapping_sub(4));
            } else {
                crate::profile::restart(cpu);
            }
        }
    }
}
