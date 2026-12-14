// SPDX-License-Identifier: GPL-3.0-or-later
//! The dynamic profile has one online CPU on node zero. Every valid
//! effective mask therefore names that CPU, even after fork and exec.
use super::*;
use trames_kernel::{
    credentials::capabilities::SYS_NICE,
    scheduling::{affinity, priority_bound, Authority, FairAttr, Import, Input},
};

impl State {
    // Dynamic EL0 tasks can switch between separate page tables. Use
    // a 2 ms base slice under contention to amortize task and address-space switches.
    // A newly runnable peer still triggers the short first preemption.
    pub(crate) const USER_SLICE_NS: u64 = 2_000_000;
    // The ready queue rotates in FIFO order. Vary the budget of the
    // selected task under contention, keeping both ends bounded. IDLE
    // receives less time than even the lowest-priority normal task.
    pub(crate) fn slice_ns(&self) -> u64 {
        if self.scheduling.policy() == 5 {
            return Self::USER_SLICE_NS / 8;
        }
        let nice = self.scheduling.nice();
        if nice >= 0 {
            Self::USER_SLICE_NS * 4 / (4 + nice as u64)
        } else {
            Self::USER_SLICE_NS * (4 + nice.unsigned_abs() as u64) / 4
        }
    }
}

fn authority(state: &mut State) -> Authority {
    let ids = state.ids.get_or_insert_with(Default::default);
    Authority {
        uid: ids.uid,
        euid: ids.euid,
        permitted: ids.caps.permitted,
        privileged: ids.has_cap(SYS_NICE),
    }
}

pub fn placement(number: u32, a: [u64; 6]) -> Result<u64, u32> {
    if number == 168 {
        for at in &a[..2] {
            if *at != 0 {
                memory::store(*at, &0u32.to_le_bytes())?;
            }
        }
        return Ok(0);
    }
    if matches!(number, 125 | 126) {
        return priority_bound(number, a[0] as u32);
    }
    if matches!(number, 30 | 31 | 140 | 141) {
        return priority(number, a);
    }
    let input = result(Import::default().progress(number, a, &mut User))?;
    if matches!(input, Input::SizeError) {
        let _ = memory::store(a[1], &FairAttr::SIZE.to_le_bytes());
        return Err(7);
    }
    let tid = a[0] as u32;
    match input {
        Input::Affinity(mask) => {
            let caller = schedule::with_state(authority);
            caller.check_owner(schedule::target(tid, authority)?)?;
            affinity(mask, 1, 1)?;
            Ok(0)
        }
        Input::Priority(priority) => apply(tid, FairAttr::parameter(number, a[1] as u32, priority)),
        Input::Attribute(attr) => apply(tid, attr),
        Input::None => {
            match number {
                120 => return schedule::target(tid, |s| s.scheduling.cpu().0 as u64),
                121 => {
                    schedule::live(tid)?;
                    memory::store(a[1], &0u32.to_le_bytes())?;
                }
                123 => {
                    schedule::live(tid)?;
                    memory::store(a[2], &1u64.to_le_bytes())?;
                    return Ok(8);
                }
                127 => {
                    let ns = schedule::target(tid, |s| s.slice_ns())?;
                    let mut interval = [0; 16];
                    interval[8..].copy_from_slice(&ns.to_le_bytes());
                    memory::store(a[1], &interval)?;
                }
                275 => {
                    let bytes = schedule::target(tid, |s| FairAttr::encode(&s.scheduling))?;
                    memory::store(a[1], &bytes)?;
                }
                _ => unreachable!(),
            }
            Ok(0)
        }
        Input::SizeError => unreachable!(),
    }
}

fn apply(tid: u32, attr: FairAttr) -> Result<u64, u32> {
    let caller = schedule::with_state(authority);
    schedule::target(tid, |s| {
        let limit = s.policy().get(13).0;
        attr.apply_to(caller, authority(s), &s.scheduling, limit)
    })?
}

fn priority(number: u32, a: [u64; 6]) -> Result<u64, u32> {
    let io = number == 30 || number == 31;
    let which = (a[0] as u32).wrapping_sub(u32::from(io));
    let caller = schedule::with_state(authority);
    let value = u32::from(a[2] as u16);
    if number == 30 {
        match value >> 13 {
            0 if value & 7 != 0 => return Err(22),
            1 if !caller.privileged && !sys_admin() => return Err(1),
            0..=3 => (),
            _ => return Err(22),
        }
    }
    if which > 2 {
        return Err(22);
    }
    let who = match (which, a[1] as u32) {
        (0, 0) => schedule::current().tid,
        (1, 0) => schedule::family::ids().0,
        (2, 0) => caller.uid,
        (_, id) => id,
    };
    let nice = (a[2] as i32).clamp(-20, 19);
    let mut result = None;
    let mut error = None;
    schedule::visit(|tid, group, s| {
        let owner = authority(s);
        if [tid, group, owner.uid][which as usize] != who {
            return;
        }
        let v = match number {
            30 => {
                if !caller.privileged && owner.uid != caller.uid && owner.uid != caller.euid {
                    error = Some(1);
                } else if error.is_none() {
                    s.scheduling.set_io_priority(value);
                }
                0
            }
            31 => u64::from(s.scheduling.io_priority(which != 0)),
            140 => {
                if !caller.privileged && caller.euid != owner.uid && caller.euid != owner.euid {
                    error = Some(1);
                } else if !caller.privileged
                    && nice < s.scheduling.nice()
                    && (20 - nice) as u64 > s.policy().get(13).0
                {
                    error = Some(13);
                } else {
                    s.scheduling.set_nice(nice);
                }
                0
            }
            _ => (20 - s.scheduling.nice()) as u64,
        };
        result = Some(match result {
            Some(old) if number == 31 => v.min(old),
            Some(old) => v.max(old),
            None => v,
        });
    });
    if let Some(errno) = error {
        return Err(errno);
    }
    result.ok_or(3)
}
