// SPDX-License-Identifier: GPL-3.0-or-later
//! Residual process controls after seccomp and credential dispatch.
use super::{has_cap, memory, parent_signal, schedule, task_name};
use trames_kernel::credentials::capabilities::SYS_RESOURCE;

#[derive(Clone, Copy, Default)]
pub(super) struct Thread {
    mce_process: bool,
    mce_early: bool,
    flusher: bool,
}

pub fn prctl(a: [u64; 6]) -> Result<u64, u32> {
    let [op, value, flags, fourth, fifth, _] = a;
    let tail = fourth | fifth;
    match op {
        1 | 2 => parent_signal(a),
        13 => Ok(0), // statistical timing
        14 if value == 0 => Ok(0),
        15 | 16 => task_name(a),
        29 => {
            schedule::with_state(|s| s.scheduling.set_timer_slack(value));
            Ok(0)
        }
        30 => Ok(schedule::with_state(|s| s.scheduling.timer_slack())),
        // There are no task perf events to toggle on this profile.
        31 | 32 => Ok(0),
        33 if tail == 0 => schedule::with_state(|s| {
            let ctrl = &mut s.controls;
            match value {
                0 if flags == 0 => ctrl.mce_process = false,
                1 => {
                    // Linux sets PF_MCE_PROCESS before validating the mode.
                    ctrl.mce_process = true;
                    match flags {
                        0 | 1 => ctrl.mce_early = flags == 1,
                        2 => {
                            ctrl.mce_process = false;
                            ctrl.mce_early = false;
                        }
                        _ => return Err(22),
                    }
                }
                _ => return Err(22),
            }
            Ok(0)
        }),
        34 if value | flags | tail == 0 => Ok(schedule::with_state(|s| {
            if s.controls.mce_process {
                u64::from(s.controls.mce_early)
            } else {
                2
            }
        })),
        36 => {
            schedule::family::subreaper(Some(value != 0));
            Ok(0)
        }
        37 => {
            let active = schedule::family::subreaper(None);
            memory::store(value, &u32::from(active).to_le_bytes())?;
            Ok(0)
        }
        40 => {
            memory::store(value, &schedule::clear_tid().to_le_bytes())?;
            Ok(0)
        }
        41 | 42 if tail == 0 => memory::thp(op, value, flags),
        // The virtual CPU exposes no per-task SSBS control. Report
        // speculation enabled and never claim a requested mitigation.
        52 if flags | tail != 0 => Err(22),
        52 if value == 0 => Ok(2),
        52 => Err(19),
        53 if tail != 0 => Err(22),
        53 if value != 0 => Err(19),
        53 => match flags {
            2 => Ok(0),
            4 | 8 | 16 => Err(1),
            _ => Err(34),
        },
        57 | 58 if !has_cap(SYS_RESOURCE) => Err(1),
        57 if value <= 1 && flags | tail == 0 => {
            schedule::with_state(|s| s.controls.flusher = value != 0);
            Ok(0)
        }
        58 if value | flags | tail == 0 => {
            Ok(schedule::with_state(|s| u64::from(s.controls.flusher)))
        }
        65 | 66 => memory::mdwe(a),
        0x4155_5856 if tail == 0 => memory::get_auxv(value, flags),
        0x5356_4d41 if value == 0 => memory::name_area(flags, fourth, fifth),
        // Unsupported architectural features and unknown options.
        _ => Err(22),
    }
}
