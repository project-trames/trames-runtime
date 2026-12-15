// SPDX-License-Identifier: GPL-3.0-or-later
//! Capture vector metadata once. Payload addresses remain user addresses,
//! resolved against the issuing task when the transfer can make progress.
use super::{memory, Files, ResultCode};
use alloc::rc::Rc;
use alloc::vec::Vec;
use trames_execution::GuestAbi;
use trames_kernel::files::{iovec, Errno};

// Reject ranges outside the ABI before a device consumes an event.
// Missing mappings inside the range are still resolved at copy time.
pub(super) fn range(base: u64, count: u64) -> Result<(), u32> {
    if base > super::FileAbi::ADDRESS_LIMIT || count > super::FileAbi::ADDRESS_LIMIT - base {
        return Err(14);
    }
    Ok(())
}

pub(super) use iovec::MAX_RW_COUNT as MAX;

pub(super) fn pending_range(
    root: &crate::root::Root,
    at: u64,
    len: usize,
    write: bool,
) -> Option<memory::FileFrame> {
    while let Some(source) = memory::cold_buffer(at, len, write) {
        if !source.supply(root) {
            return Some(source);
        }
    }
    None
}

pub(super) struct Buffers {
    // Fixed spans carry offsets into retained frames. Never resolve their
    // original virtual address, even when a task has reused the mapping.
    pin: Option<Rc<memory::PinnedPages>>,
    single: (u64, usize),
    parts: Vec<(u64, usize)>,
    current: usize,
    pub remaining: usize,
}

impl Buffers {
    pub fn import(vector: bool, at: u64, count: u64) -> Result<Self, u32> {
        if !vector {
            if count > i64::MAX as u64 {
                return Err(22);
            }
            range(at, count)?;
            let remaining = MAX.min(count as usize);
            return Ok(Self {
                pin: None,
                single: (at, remaining),
                parts: Vec::new(),
                current: 0,
                remaining,
            });
        }
        let v = iovec::Import::default()
            .read(
                at,
                count,
                MAX,
                |at, b| memory::read(at, b).map_err(Errno),
                |base, len, take| range(base, len).map(|()| take).map_err(Errno),
            )
            .map_err(|e| e.0)?;
        Ok(Self::vector(v))
    }
    pub fn vector(v: iovec::Vector) -> Self {
        Self {
            pin: None,
            single: (0, 0),
            parts: v.parts,
            current: 0,
            remaining: v.total,
        }
    }
    pub fn fixed(pin: Rc<memory::PinnedPages>, at: u64, count: usize) -> Result<Self, u32> {
        range(at, count as u64)?;
        let offset = pin.offset(at, count)?;
        let remaining = count.min(MAX);
        Ok(Self {
            pin: Some(pin),
            single: (offset as u64, remaining),
            parts: Vec::new(),
            current: 0,
            remaining,
        })
    }
    pub fn stream(&self, channel: u32) -> ResultCode {
        if let Some(pin) = &self.pin {
            return memory::pinned_stream(channel, pin, self.single.0 as usize, self.remaining);
        }
        memory::stream(channel, self.spans())
    }
    pub fn spans(&self) -> &[(u64, usize)] {
        if self.parts.is_empty() {
            core::slice::from_ref(&self.single)
        } else {
            &self.parts[self.current..]
        }
    }

    // Only probe the prefix the endpoint can transfer now. Importing an
    // iovec doesn't imply reading any of the pages named by that iovec.
    pub fn pending(
        &self,
        root: &crate::root::Root,
        count: usize,
        write: bool,
    ) -> Option<memory::FileFrame> {
        if self.pin.is_some() || count == 0 || !memory::has_cold() {
            return None;
        }
        let mut left = count.min(self.remaining);
        for &(at, len) in self.spans() {
            let n = left.min(len);
            if let Some(source) = pending_range(root, at, n, write) {
                return Some(source);
            }
            left -= n;
            if left == 0 {
                break;
            }
        }
        None
    }
    pub fn peek_prefix(&self, out: &mut [u8]) -> Result<usize, u32> {
        if let Some(pin) = &self.pin {
            let n = out.len().min(self.remaining);
            pin.read_into(self.single.0 as usize, &mut out[..n])?;
            return Ok(n);
        }
        let mut copied = 0;
        for &(mut at, mut len) in self.spans() {
            while len > 0 && copied < out.len() {
                let n = len.min(out.len() - copied).min(4096 - (at as usize & 4095));
                if let Err(e) = memory::read(at, &mut out[copied..copied + n]) {
                    return if copied == 0 { Err(e) } else { Ok(copied) };
                }
                copied += n;
                len -= n;
                at += n as u64;
            }
            if copied == out.len() {
                break;
            }
        }
        Ok(copied)
    }
    pub fn peek(&self, mut out: &mut [u8]) -> Result<(), u32> {
        if self.parts.is_empty() {
            if let Some(pin) = &self.pin {
                return pin.read_into(self.single.0 as usize, out);
            }
            return memory::read(self.single.0, out);
        }
        for &(at, len) in &self.parts[self.current..] {
            if out.is_empty() {
                break;
            }
            let n = out.len().min(len);
            memory::read(at, &mut out[..n])?;
            out = &mut out[n..];
        }
        Ok(())
    }
    pub fn check_write(&self, mut count: usize) -> Result<(), u32> {
        if self.parts.is_empty() {
            if self.pin.is_some() {
                return if count <= self.remaining {
                    Ok(())
                } else {
                    Err(14)
                };
            }
            return memory::check_store(self.single.0, count);
        }
        for &(at, len) in &self.parts[self.current..] {
            if count == 0 {
                break;
            }
            let n = count.min(len);
            memory::check_store(at, n)?;
            count -= n;
        }
        Ok(())
    }
    // Copy exactly the requested prefix or leave the cursor at the
    // first fault. A caller must commit at most the successful prefix.
    pub fn copy(&mut self, write: bool, mut bytes: &mut [u8]) -> Result<(), u32> {
        self.consume(bytes.len(), |pin, base, n| {
            let (part, tail) = core::mem::take(&mut bytes).split_at_mut(n);
            bytes = tail;
            match (pin, write) {
                (Some(pin), true) => pin.read_into(base as usize, part),
                (Some(pin), false) => pin.write(base as usize, part),
                (None, true) => memory::read(base, part),
                (None, false) => memory::store(base, part),
            }
        })
    }
    pub fn advance(&mut self, count: usize) {
        self.consume(count, |_, _, _| Ok(())).unwrap();
    }
    pub fn store(&mut self, mut data: &[u8]) -> Result<(), u32> {
        self.consume(data.len(), |pin, base, n| {
            let (part, tail) = data.split_at(n);
            data = tail;
            if let Some(pin) = pin {
                pin.write(base as usize, part)
            } else {
                memory::store(base, part)
            }
        })
    }
    fn consume(
        &mut self,
        mut count: usize,
        mut copy: impl FnMut(Option<&memory::PinnedPages>, u64, usize) -> Result<(), u32>,
    ) -> Result<(), u32> {
        while count > 0 {
            let (base, len) = if self.parts.is_empty() {
                &mut self.single
            } else {
                &mut self.parts[self.current]
            };
            let n = count.min(*len).min(4096 - (*base as usize & 4095));
            copy(self.pin.as_deref(), *base, n)?;
            *base += n as u64;
            *len -= n;
            self.remaining -= n;
            if *len == 0 {
                self.current += 1
            }
            count -= n;
        }
        Ok(())
    }
}

impl Files {
    // Immutable files without cold buffers can complete synchronously.
    pub(super) fn readv(&mut self, args: [u64; 6]) -> ResultCode {
        let flags = self.slot(args[0] as u32)?.open.flags.get();
        if !trames_kernel::files::status::fd_can_read(flags) {
            return Err(9);
        }
        let buffers = Buffers::import(true, args[1], args[2])?;
        let mut done = 0;
        for (at, len) in buffers.parts {
            match self.call(63, [args[0], at, len as u64, 0, 0, 0]) {
                Err(e) if done == 0 => return Err(e),
                Err(_) => break,
                Ok(n) => {
                    done += n;
                    if n < len as u64 {
                        break;
                    }
                }
            }
        }
        Ok(done)
    }
}
