// SPDX-License-Identifier: GPL-3.0-or-later
//! Residual task controls use the same original resources on source and solo.
use super::*;
use trames_memory::CpuMemory;

pub(crate) fn entry(a: [u64; 6]) -> bool {
    !trames_linux::credential_entry(167, a)
        && !matches!(a[0] as u32 as u64, 21 | 22 | trames_linux::PR_SET_VMA)
}
pub(crate) fn call<C: Cpu>(
    cpu: &mut C,
    name: &trames_vfs::TaskName,
    parent: Option<&trames_kernel::task_parent::Parentage>,
    family: Option<&trames_kernel::family::Family>,
    trace: (&trames_kernel::signal::IoTask, &trames_vfs::PidNamespace),
    a: [u64; 6],
    memory: &mut impl CpuMemory,
) -> Option<Result<u64, Errno>> {
    let mut a = a;
    a[0] = a[0] as u32 as u64;
    Some(match a[0] {
        0x5961_6d61 => trace.0.set_ptracer(trace.1, a[1]), // PR_SET_PTRACER
        1 if a[1] > 64 => Err(Errno(22)),
        1 => {
            parent?.set_death_signal(a[1] as u32);
            Ok(0)
        }
        2 => memory
            .write(a[1], &parent?.death_signal().to_le_bytes())
            .map(|()| 0)
            .map_err(|_| Errno(14)),
        13 => Ok(0), // PR_TIMING_STATISTICAL
        14 if a[1] == 0 => Ok(0),
        29 => {
            trace.0.scheduling.set_timer_slack(a[1]);
            Ok(0)
        }
        30 => Ok(trace.0.scheduling.timer_slack()),
        31 | 32 => {
            trace.0.proc_view.task_perf_events(a[0] == 32);
            Ok(0)
        }
        40 => memory
            .write_array(a[1], trace.0.thread_addresses()?.clear_tid().to_le_bytes())
            .map(|()| 0)
            .map_err(|_| Errno(14)),
        15 | 16 => trames_linux::task_name_call(name, a, memory),
        36 => {
            family?.set_subreaper(a[1] != 0);
            Ok(0)
        }
        37 => memory
            .write(a[1], &u32::from(family?.subreaper()).to_le_bytes())
            .map(|()| 0)
            .map_err(|_| Errno(14)),
        63 | 64 => (|| {
            let mut config = cpu.sme_config().ok_or(Errno(22))?;
            if a[0] == 64 {
                return Ok(config.get());
            }
            let value = config.set(a[1], C::sme_lengths()).ok_or(Errno(22))?;
            cpu.set_sme_config(config);
            Ok(value)
        })(),
        _ => Err(Errno(22)),
    })
}
