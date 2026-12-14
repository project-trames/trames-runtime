// SPDX-License-Identifier: GPL-3.0-or-later
//! ppoll and pselect6 keep the original descriptor numbers and absolute deadline.
//! A watch retains readiness sources without postponing EOF or EPIPE.
use super::{event::Sources, wait::Progress, *};
use crate::{irq, time};
use alloc::vec::Vec;

struct Item {
    fd: i32,
    events: u16,
    ready: u16,
}
impl Item {
    fn selected(&self, i: usize) -> bool {
        self.events & WANT[i] != 0 && self.ready & READY[i] != 0
    }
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

// The launch descriptor table fits one LP64 word. Linux counts
// readiness separately in each requested set.
enum Output {
    Array(u64),
    Sets([u64; 3]),
}
const _: () = assert!(LIMIT == 64);
const WANT: [u16; 3] = [0xc1, 0x304, 2];
const READY: [u16; 3] = [0xc1 | 8 | 16, 0x304 | 8, 2];

fn word(at: u64) -> Result<u64, u32> {
    let mut bytes = [0; 8];
    memory::read(at, &mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

fn sets(a: [u64; 6]) -> Result<(Output, Vec<Item>), u32> {
    let count = a[0] as i32;
    if count < 0 {
        return Err(22);
    }
    if count == 0 {
        return Ok((Output::Sets([0; 3]), Vec::new()));
    }
    let out = [a[1], a[2], a[3]];
    let mut inputs = [0; 3];
    for (i, &at) in out.iter().enumerate() {
        if at != 0 {
            inputs[i] = word(at)?
        }
    }
    let mut items = Vec::new();
    let mut bits = (inputs[0] | inputs[1] | inputs[2]) & (u64::MAX >> (64 - count.min(64)));
    while bits != 0 {
        let fd = bits.trailing_zeros() as i32;
        let mut events = 0;
        for (i, set) in inputs.iter().enumerate() {
            if set & (1 << fd) != 0 {
                events |= WANT[i]
            }
        }
        items.push(Item {
            fd,
            events,
            ready: 0,
        });
        bits &= bits - 1;
    }
    Ok((Output::Sets(out), items))
}

// poll and epoll temporarily replace the issuing task's mask. A page
// completion may run with another task active, so it only latches errors.
pub(super) struct WaitMask {
    requested: Option<u64>,
    saved: Option<u64>,
    error: Option<u32>,
}
impl WaitMask {
    pub fn new(requested: Option<u64>) -> Self {
        Self {
            requested,
            saved: None,
            error: None,
        }
    }
    pub fn fail(&mut self, error: u32) {
        self.error = Some(error);
    }
    pub fn begin(&mut self) -> Result<(), u32> {
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        if let Some(mask) = self.requested.take() {
            self.saved = Some(process::poll_mask(mask));
        }
        Ok(())
    }
    pub fn finish(&mut self, result: ResultCode) -> ResultCode {
        if let Some(saved) = self.saved.take() {
            if result == Err(4) {
                process::restore_on_return(saved);
            } else {
                process::poll_mask(saved);
            }
        }
        result
    }
}

pub(super) struct Poll {
    output: Output,
    sources: Sources,
    items: Vec<Item>,
    deadline: Option<u64>,
    timeout: u64,
    pub mask: WaitMask,
}
impl Poll {
    pub fn new(n: u32, a: [u64; 6]) -> Result<Self, u32> {
        let timeout = if n == 72 { a[4] } else { a[2] };
        let deadline = if timeout == 0 {
            None
        } else {
            let mut bytes = [0; 16];
            memory::read(timeout, &mut bytes)?;
            let delay = trames_kernel::clock::timespec_duration(bytes)?;
            Some(if delay.is_zero() {
                0
            } else {
                time::deadline(trames_kernel::futex::Timeout::Relative(delay))?
            })
        };
        let (mask, output, items) = if n == 72 {
            let mask = if a[5] != 0 {
                mask(word(a[5])?, word(a[5].checked_add(8).ok_or(14u32)?)?)?
            } else {
                None
            };
            let (out, items) = sets(a)?;
            (mask, out, items)
        } else {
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
            (mask, Output::Array(a[0]), items)
        };
        Ok(Self {
            output,
            sources: Default::default(),
            items,
            deadline,
            timeout,
            mask: WaitMask::new(mask),
        })
    }
    pub fn progress(&mut self, files: &Files, bit: u16) -> Progress {
        self.sources.clear(files, bit);
        if let Err(e) = self.mask.begin() {
            return Progress::Ready(self.mask.finish(Err(e)));
        }
        if matches!(self.output, Output::Sets(_))
            && self
                .items
                .iter()
                .any(|item| !files.table.contains_key(&(item.fd as u32)))
        {
            return Progress::Ready(self.mask.finish(Err(9)));
        }
        let eof = memory::eof();
        let mut ready = 0;
        for item in &mut self.items {
            item.ready = item.refresh(files, &mut self.sources, eof);
            // POLLHUP is unconditional in poll, but only the read set
            // observes a hangup. An exception-only pselect must keep waiting.
            let visible = match self.output {
                Output::Array(_) => item.ready != 0,
                Output::Sets(_) => (0..3).any(|i| item.selected(i)),
            };
            ready += u64::from(visible)
        }
        let interrupted = ready == 0 && process::interruptible();
        if ready == 0 && !interrupted && self.deadline.is_none_or(|at| irq::ticks() < at) {
            // Empty sets can still wait for a signal from a sibling
            // thread. A shared VM does not need a child process to wake.
            self.sources.subscribe(files, bit, self.deadline);
            return Progress::Wait;
        }
        // Input was imported at entry. A peer may have replaced the
        // output pages during a wait for readiness.
        if memory::has_cold() {
            let pending = |at, n| vectors::pending_range(&files.root, at, n, true);
            if !interrupted {
                let page = match self.output {
                    Output::Array(base) => {
                        (0..self.items.len()).find_map(|i| pending(base + i as u64 * 8 + 6, 2))
                    }
                    Output::Sets(out) => out
                        .into_iter()
                        .filter(|&at| at != 0)
                        .find_map(|at| pending(at, 8)),
                };
                if let Some(page) = page {
                    return Progress::Page(page);
                }
            }
            if self.timeout != 0 {
                if let Some(page) = pending(self.timeout, 16) {
                    return Progress::Page(page);
                }
            }
        }
        if let Some(at) = self.deadline {
            // Raw Linux ppoll and pselect6 write the remaining time,
            // including on EINTR. A read-only timeout is permitted.
            let ticks = at.saturating_sub(irq::ticks());
            let hz = irq::hz();
            let mut bytes = [0; 16];
            bytes[..8].copy_from_slice(&(ticks / hz).to_le_bytes());
            bytes[8..].copy_from_slice(&((ticks % hz) * 1_000_000_000 / hz).to_le_bytes());
            let _ = memory::store(self.timeout, &bytes);
        }
        let result = if interrupted {
            Err(4)
        } else {
            self.publish(ready)
        };
        Progress::Ready(self.mask.finish(result))
    }

    fn publish(&self, ready: u64) -> ResultCode {
        match self.output {
            Output::Array(base) => {
                for (i, item) in self.items.iter().enumerate() {
                    memory::store(base + i as u64 * 8 + 6, &item.ready.to_le_bytes())?
                }
                Ok(ready)
            }
            Output::Sets(out) => {
                let mut count = 0;
                for (i, at) in out.into_iter().enumerate() {
                    if at == 0 {
                        continue;
                    }
                    let mut result = 0u64;
                    for item in &self.items {
                        if item.selected(i) {
                            result |= 1 << item.fd;
                            count += 1
                        }
                    }
                    memory::store(at, &result.to_le_bytes())?;
                }
                Ok(count)
            }
        }
    }
}
