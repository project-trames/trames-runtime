// SPDX-License-Identifier: GPL-3.0-or-later
//! A ppoll keeps the original descriptor numbers and absolute deadline.
//! A watch retains readiness sources without postponing EOF or EPIPE.
use super::{event::Sources, *};
use crate::{irq, schedule, time};
use alloc::vec::Vec;

struct Item {
    fd: i32,
    events: u16,
    ready: u16,
}
impl Item {
    fn refresh(&self, files: &Files, sources: &mut Sources, eof: bool) -> u16 {
        if self.fd < 0 {
            return 0;
        }
        let Ok(slot) = files.slot(self.fd as u32) else {
            return 0x20;
        };
        if slot.open.flags.path_only() {
            return 0x20;
        }
        sources.events(files, &slot.open, self.events, eof).0
    }
}

pub(super) fn mask(at: u64, len: u64) -> Result<Option<u64>, u32> {
    if at == 0 {
        return Ok(None);
    }
    if len != 8 {
        return Err(22);
    }
    let mut bytes = [0; 8];
    memory::read(at, &mut bytes)?;
    Ok(Some(
        u64::from_le_bytes(bytes) & !trames_kernel::signal::UNBLOCKABLE,
    ))
}

pub(super) struct Poll {
    base: u64,
    sources: Sources,
    items: Vec<Item>,
    deadline: Option<u64>,
    timeout: u64,
    mask: Option<u64>,
    saved: Option<u64>,
}
impl Poll {
    pub fn new(a: [u64; 6]) -> Result<Self, u32> {
        let deadline = if a[2] == 0 {
            None
        } else {
            let mut bytes = [0; 16];
            memory::read(a[2], &mut bytes)?;
            let delay = trames_kernel::clock::timespec_duration(bytes)?;
            Some(if delay.is_zero() {
                0
            } else {
                time::deadline(trames_kernel::futex::Timeout::Relative(delay))?
            })
        };
        let mask = mask(a[3], a[4])?;
        let count = a[1] as u32 as usize;
        if count > process::nofile() as usize {
            return Err(22);
        }
        let mut items = Vec::new();
        items.try_reserve_exact(count).map_err(|_| 12u32)?;
        for i in 0..count {
            let mut bytes = [0; 8];
            memory::read(a[0].checked_add(i as u64 * 8).ok_or(14u32)?, &mut bytes)?;
            items.push(Item {
                fd: i32::from_le_bytes(bytes[..4].try_into().unwrap()),
                events: u16::from_le_bytes(bytes[4..6].try_into().unwrap()),
                ready: 0,
            });
        }
        Ok(Self {
            base: a[0],
            sources: Default::default(),
            items,
            deadline,
            timeout: a[2],
            mask,
            saved: None,
        })
    }
    pub fn progress(&mut self, files: &Files, bit: u16) -> Option<ResultCode> {
        if let Some(mask) = self.mask.take() {
            self.saved = Some(process::poll_mask(mask))
        }
        self.sources.clear(files, bit);
        let eof = memory::eof();
        let mut ready = 0;
        for item in &mut self.items {
            item.ready = item.refresh(files, &mut self.sources, eof);
            ready += u64::from(item.ready != 0)
        }
        let interrupted = ready == 0 && process::interruptible();
        if ready == 0 && !interrupted && self.deadline.is_none_or(|at| irq::ticks() < at) {
            let watched = self.sources.subscribe(files, bit);
            if let Some(at) = self.deadline {
                schedule::alarm(at, None)
            } else if !watched && !schedule::family::has_children() {
                if let Some(mask) = self.saved {
                    process::poll_mask(mask);
                }
                return Some(Err(38));
            }
            return None;
        }
        if let Some(mask) = self.saved {
            if interrupted {
                process::restore_on_return(mask)
            } else {
                process::poll_mask(mask);
            }
        }
        if let Some(at) = self.deadline {
            // The raw Linux ppoll syscall writes the remaining time,
            // including on EINTR. A read-only timeout is permitted.
            let ticks = at.saturating_sub(irq::ticks());
            let hz = irq::hz();
            let mut bytes = [0; 16];
            bytes[..8].copy_from_slice(&(ticks / hz).to_le_bytes());
            bytes[8..].copy_from_slice(&((ticks % hz) * 1_000_000_000 / hz).to_le_bytes());
            let _ = memory::store(self.timeout, &bytes);
        }
        if interrupted {
            return Some(Err(4));
        }
        for (i, item) in self.items.iter().enumerate() {
            if let Err(e) = memory::store(self.base + i as u64 * 8 + 6, &item.ready.to_le_bytes()) {
                return Some(Err(e));
            }
        }
        Some(Ok(ready))
    }
}
