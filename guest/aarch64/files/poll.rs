// SPDX-License-Identifier: GPL-3.0-or-later
//! A ppoll keeps the original descriptor numbers and absolute deadline.
//! A watch holds the pipe data only. It cannot postpone EOF or EPIPE.
use super::{pipe::Pipe, *};
use crate::{irq, schedule, time};
use alloc::vec::Vec;

struct Item {
    fd: i32,
    events: u16,
    ready: u16,
    watch: Option<Rc<RefCell<Pipe>>>,
}
impl Item {
    fn refresh(&mut self, files: &Files, bit: u16, eof: bool) -> u16 {
        if let Some(pipe) = self.watch.take() {
            pipe.borrow_mut().unsubscribe(bit)
        }
        if self.fd < 0 {
            return 0;
        }
        let Ok(slot) = files.slot(self.fd as u32) else {
            return 0x20;
        };
        if slot.open.flags.path_only() {
            return 0x20;
        }
        match &slot.open.object {
            Object::Stream(0) if eof => 0x10,
            Object::Stream(0) => self.events & 0x41,
            Object::Stream(_) => self.events & 0x104,
            Object::Node(_) if files.is_tty(&slot.open) => {
                files.tty.as_ref().unwrap().events(self.events)
            }
            Object::Node(_) => self.events & 0x145,
            Object::Pipe(end) => {
                self.watch = Some(end.pipe.clone());
                end.events(self.events)
            }
        }
    }
}

pub(super) struct Poll {
    base: u64,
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
        let mask = if a[3] == 0 {
            None
        } else {
            if a[4] != 8 {
                return Err(22);
            }
            let mut bytes = [0; 8];
            memory::read(a[3], &mut bytes)?;
            Some(u64::from_le_bytes(bytes) & !trames_kernel::signal::UNBLOCKABLE)
        };
        let count = a[1] as u32 as usize;
        if count > 1024 {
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
                watch: None,
            });
        }
        Ok(Self {
            base: a[0],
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
        if let Some(tty) = &files.tty {
            tty.unsubscribe(bit);
        }
        let eof = memory::eof();
        let mut ready = 0;
        for item in &mut self.items {
            item.ready = item.refresh(files, bit, eof);
            ready += u64::from(item.ready != 0)
        }
        let interrupted = ready == 0 && process::interruptible();
        if ready == 0 && !interrupted && self.deadline.is_none_or(|at| irq::ticks() < at) {
            let mut watched = false;
            for item in &self.items {
                if item.fd >= 0
                    && files
                        .slot(item.fd as u32)
                        .is_ok_and(|slot| files.is_tty(&slot.open))
                {
                    files.tty.as_ref().unwrap().subscribe(bit);
                    watched = true;
                }
                if let Some(pipe) = &item.watch {
                    pipe.borrow_mut().subscribe(bit);
                    watched = true;
                }
            }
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
