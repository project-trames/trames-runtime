// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux pipe and FIFO transactions. The enclosing endpoint serializes one
//! pipe at a time. Epoch changes are observed and notified after unlocking.
use crate::{
    poll_mask,
    status::{fd_can_read, fd_can_write, O_NONBLOCK},
    Errno,
};
use alloc::{collections::VecDeque, vec::Vec};

pub mod quota;
pub mod watch;
use alloc::sync::Arc;
use quota::{Charge, Privileges, User};

type Result<T> = core::result::Result<T, Errno>;
pub const PIPE_CAPACITY: usize = 65536;
pub const PAGE_BYTES: usize = 4096;

/// Linux stores a pipe_buffer per occupied page. Keep payload packed but
/// retain page offsets and flags even after a partial read or F_SETFL.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Stream,
    Packet,
    Imported,
    Whole,
    Loss,
}
#[derive(Clone, Copy)]
pub struct Segment {
    offset: u16,
    len: u16,
    kind: Kind,
}
impl Segment {
    fn new(len: usize, kind: Kind) -> Self {
        Self {
            offset: 0,
            len: len as u16,
            kind,
        }
    }
}

pub fn validate_flags(flags: u32) -> Result<()> {
    use crate::{open::O_CLOEXEC, status::O_DIRECT};
    if flags & !(O_NONBLOCK | O_CLOEXEC | O_DIRECT | watch::FLAG) != 0 {
        return Err(Errno(22));
    }
    Ok(())
}

pub struct Admission {
    pub read: bool,
    pub write: bool,
    pub initial_write_epoch: u64,
    pub waiting: Option<u64>,
}
impl Default for PipeData {
    fn default() -> Self {
        Self::new()
    }
}
pub struct PipeData {
    bytes: VecDeque<u8>,
    pages: VecDeque<Segment>,
    reserved_pages: usize,
    capacity: usize,
    charge: Option<Charge>,
    watch: Option<alloc::boxed::Box<watch::Queue>>,
    pub readers: u32,
    pub writers: u32,
    read_epoch: u64,
    write_epoch: u64,
    pub io_epoch: [u64; 2],
    read_reserved: bool,
    write_reserved: usize,
}
impl PipeData {
    pub fn new() -> Self {
        Self {
            bytes: VecDeque::new(),
            pages: VecDeque::new(),
            reserved_pages: 0,
            capacity: PIPE_CAPACITY,
            charge: None,
            watch: None,
            readers: 0,
            writers: 0,
            read_epoch: 0,
            write_epoch: 0,
            io_epoch: [0; 2],
            read_reserved: false,
            write_reserved: 0,
        }
    }
    /// Charge anonymous pipes before reserving descriptors. Any later
    /// error drops the unpublished object and restores its page quota.
    pub fn charged(user: Arc<User>, caps: Privileges) -> Result<Self> {
        let charge = Charge::new(user, caps, false)?;
        Ok(Self {
            capacity: charge.capacity(),
            charge: Some(charge),
            ..Self::new()
        })
    }
    /// The first FIFO opener owns the charge, including a waiting peer.
    /// An unsuccessful nonblocking open never pins an inactive FIFO.
    pub fn open_fifo(
        &mut self,
        flags: u32,
        user: Arc<User>,
        caps: Privileges,
    ) -> Result<Admission> {
        if self.charge.is_some() {
            return self.open(flags, true);
        }
        let charge = Charge::new(user, caps, true)?;
        let admission = self.open(flags, true)?;
        self.capacity = charge.capacity();
        self.charge = Some(charge);
        Ok(admission)
    }
    /// A fixed-memory embedding can provision the entire queue before
    /// publishing either descriptor. Hosted pipes may still grow lazily.
    pub fn provision(&mut self) -> Result<()> {
        self.pages
            .try_reserve_exact(self.capacity / PAGE_BYTES - self.pages.len())
            .map_err(|_| Errno(12))?;
        self.bytes
            .try_reserve_exact(self.capacity - self.bytes.len())
            .map_err(|_| Errno(12))
    }
    /// Peek into resident scratch space without allocating or consuming.
    /// The owner commits only bytes actually delivered to the reader.
    pub fn peek(&self, out: &mut [u8]) -> usize {
        let (first, second) = self.bytes.as_slices();
        let a = first.len().min(out.len());
        let b = second.len().min(out.len() - a);
        out[..a].copy_from_slice(&first[..a]);
        out[a..a + b].copy_from_slice(&second[..b]);
        a + b
    }
    pub fn write_room(&self) -> usize {
        self.capacity
            .saturating_sub((self.notes() + self.reserved_pages) * PAGE_BYTES)
    }
    fn merge(&self, requested: usize) -> usize {
        let prefix = requested % PAGE_BYTES;
        if self.pages.back().is_some_and(|tail| {
            tail.kind == Kind::Stream
                && tail.offset as usize + tail.len as usize + prefix <= PAGE_BYTES
        }) {
            prefix
        } else {
            0
        }
    }
    /// At most one packet can terminate a byte read. Splice and tee
    /// instead walk raw segments and preserve their packet bits.
    pub fn read_limit(&self, count: usize) -> usize {
        let mut next = 0;
        for page in &self.pages {
            // After the last real note Linux returns the bytes already
            // copied. A pending loss is then reported by the next read.
            if page.kind == Kind::Loss && next != 0 && next + 8 == self.bytes.len() {
                break;
            }
            if matches!(page.kind, Kind::Whole | Kind::Loss) && next + page.len as usize > count {
                break;
            }
            next += page.len as usize;
            if next >= count || page.kind == Kind::Packet {
                break;
            }
        }
        next.min(count)
    }
    pub fn front(&self) -> Option<(usize, bool)> {
        self.pages
            .front()
            .map(|p| (p.len as usize, p.kind == Kind::Packet))
    }
    pub fn consume_read(&mut self, count: usize) {
        if self.notification() {
            self.consume(self.read_limit(count));
            return;
        }
        let mut left = count;
        let mut discard = 0;
        for page in &self.pages {
            if left == 0 {
                break;
            }
            let len = page.len as usize;
            if left < len {
                if page.kind == Kind::Packet {
                    discard = len - left;
                }
                break;
            }
            left -= len;
        }
        self.consume(count + discard)
    }
    pub fn readable(&self) -> bool {
        !self.read_reserved && !self.bytes.is_empty()
    }
    pub fn poll(&self, read: bool, write: bool, initial_write_epoch: u64, events: u16) -> u16 {
        let mut ready = 0;
        if read {
            if self.readable() && self.available() != 0 {
                ready |= events & poll_mask::READ_NORMAL;
            }
            if self.writers == 0 && self.write_epoch != initial_write_epoch {
                ready |= 16;
            }
        }
        if write {
            if self.write_room() >= 4096 {
                ready |= events & poll_mask::WRITE_NORMAL;
            }
            if self.readers == 0 {
                ready |= 8;
            }
        }
        ready
    }
    // The original pipe algorithms, shared by VFS and worker-local calls.
    pub fn read(&mut self, count: usize) -> Result<Vec<u8>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        if !self.can_read() {
            return Err(Errno(11));
        }
        let n = self.read_limit(count);
        if n == 0 && self.readable() {
            return Err(Errno(105));
        }
        let bytes = self.prefix(n);
        self.consume_read(n);
        Ok(bytes)
    }
    /// Decide on the whole remaining request before copying a page.
    /// Small writes must fit in one transaction, including writev.
    pub fn write_count(&self, requested: usize) -> Result<usize> {
        if self.notification() {
            return Err(Errno(18));
        }
        if requested == 0 {
            return Ok(0);
        }
        if self.readers == 0 {
            return Err(Errno(32));
        }
        let n = requested.min(self.merge(requested) + self.write_room());
        if n == 0 {
            return Err(Errno(11));
        }
        Ok(n)
    }
    pub fn write_chunk(&self, requested: usize) -> Result<usize> {
        let count = self.write_count(requested)?;
        let prefix = self.merge(requested);
        Ok(if prefix != 0 {
            prefix
        } else {
            count.min(PAGE_BYTES)
        })
    }
    pub fn write(&mut self, bytes: &[u8]) -> Result<usize> {
        self.write_mode(bytes, false)
    }
    fn prepare(&mut self, bytes: usize, pages: usize) -> Result<()> {
        self.pages.try_reserve(pages).map_err(|_| Errno(12))?;
        self.bytes.try_reserve(bytes).map_err(|_| Errno(12))
    }
    fn publish(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.bytes.extend(bytes);
            self.io_epoch[0] = self.io_epoch[0].wrapping_add(1);
        }
    }
    pub fn write_mode(&mut self, bytes: &[u8], packet: bool) -> Result<usize> {
        let n = self.write_count(bytes.len())?;
        let prefix = self.merge(bytes.len());
        self.prepare(n, (n - prefix).div_ceil(PAGE_BYTES))?;
        if prefix != 0 {
            self.pages.back_mut().unwrap().len += prefix as u16;
        }
        let kind = if packet { Kind::Packet } else { Kind::Stream };
        for chunk in bytes[prefix..n].chunks(PAGE_BYTES) {
            self.pages.push_back(Segment::new(chunk.len(), kind));
        }
        self.publish(&bytes[..n]);
        Ok(n)
    }
    /// Copy the layout while the source prefix is leased. A tee or a
    /// split buffer cannot be merged into by a later destination writer.
    pub fn layout(&self, count: usize, duplicate: bool) -> Vec<Segment> {
        let mut left = count;
        self.pages
            .iter()
            .copied()
            .map_while(|mut page| {
                if left == 0 {
                    return None;
                }
                if (duplicate || left < page.len as usize) && page.kind == Kind::Stream {
                    page.kind = Kind::Imported;
                }
                page.len = left.min(page.len as usize) as u16;
                left -= page.len as usize;
                Some(page)
            })
            .collect()
    }
}

impl PipeData {
    pub fn open(&mut self, flags: u32, fifo: bool) -> Result<Admission> {
        let read = fd_can_read(flags);
        let write = fd_can_write(flags);
        if !read && !write {
            return Err(Errno(22));
        }
        // Admission and reader/writer publication form one pipe transaction.
        // Another worker's last close cannot fit between the ENXIO check and
        // installing the newly opened FIFO endpoint.
        if fifo && write && !read && flags & O_NONBLOCK != 0 && self.readers == 0 {
            return Err(Errno(6));
        }
        let initial_write_epoch = self.write_epoch.wrapping_sub(u64::from(self.writers != 0));
        let waiting = if fifo && flags & O_NONBLOCK == 0 {
            if read && !write && self.writers == 0 {
                Some(self.write_epoch)
            } else if write && !read && self.readers == 0 {
                Some(self.read_epoch)
            } else {
                None
            }
        } else {
            None
        };
        if read {
            self.readers += 1;
            self.read_epoch = self.read_epoch.wrapping_add(1);
            self.io_epoch[1] = self.io_epoch[1].wrapping_add(1);
        }
        if write {
            self.writers += 1;
            self.write_epoch = self.write_epoch.wrapping_add(1);
            self.io_epoch[0] = self.io_epoch[0].wrapping_add(1);
        }

        Ok(Admission {
            read,
            write,
            initial_write_epoch,
            waiting,
        })
    }
    pub fn open_ready(&self, read: bool, epoch: u64) -> bool {
        if read {
            self.writers != 0 || self.write_epoch != epoch
        } else {
            self.readers != 0 || self.read_epoch != epoch
        }
    }
    pub fn close(&mut self, read: bool, write: bool) {
        self.readers -= u32::from(read);
        self.writers -= u32::from(write);
        if read {
            self.io_epoch[1] = self.io_epoch[1].wrapping_add(1);
        }
        if write {
            self.io_epoch[0] = self.io_epoch[0].wrapping_add(1);
        }
        if self.readers == 0 && self.writers == 0 {
            // A FIFO inode may survive its last open description. A new
            // group starts with the default capacity and no retained data.
            self.bytes = VecDeque::new();
            self.pages = VecDeque::new();
            self.capacity = PIPE_CAPACITY;
            self.charge = None;
            self.watch = None;
        }
    }
    pub fn resize(&mut self, argument: u64, caps: Privileges) -> Result<()> {
        if self.notification() {
            return Err(Errno(16));
        }
        let size = quota::rounded(argument as u32)? as usize;
        if size < (self.pages.len() + self.reserved_pages) * PAGE_BYTES {
            return Err(Errno(16));
        }
        if size != self.capacity {
            if let Some(charge) = &mut self.charge {
                charge.resize(size, caps)?;
            }
            self.capacity = size;
            self.io_epoch[1] = self.io_epoch[1].wrapping_add(1);
        }

        Ok(())
    }
    pub fn capacity(&self) -> usize {
        self.capacity
    }
    pub fn buffered(&self) -> usize {
        self.bytes.len()
    }
    pub fn reserved(&self) -> usize {
        self.write_reserved
    }
    pub fn can_read(&self) -> bool {
        !self.read_reserved && (!self.bytes.is_empty() || self.writers == 0)
    }
    pub fn eof(&self) -> bool {
        !self.read_reserved && self.bytes.is_empty() && self.writers == 0
    }
    fn consumed(&mut self) {
        self.io_epoch[1] = self.io_epoch[1].wrapping_add(1);
    }
    pub fn prefix(&self, maximum: usize) -> Vec<u8> {
        self.bytes.iter().take(maximum).copied().collect()
    }
    pub fn consume(&mut self, count: usize) {
        self.bytes.drain(..count);
        let mut left = count;
        while left > 0 {
            let front = self.pages.front_mut().unwrap();
            if left < front.len as usize {
                front.len -= left as u16;
                front.offset += left as u16;
                break;
            }
            left -= front.len as usize;
            if self.pages.pop_front().unwrap().kind == Kind::Loss {
                self.release_loss();
            }
        }
        if count != 0 {
            self.consumed();
        }
    }
    pub fn reserve_read(&mut self, maximum: usize) -> Result<Vec<u8>> {
        if !self.can_read() {
            return Err(Errno(11));
        }
        if self.notification() && self.readable() && maximum == 0 {
            return Err(Errno(105));
        }
        let bytes = self.prefix(maximum);
        self.read_reserved = true;
        self.io_epoch[0] = self.io_epoch[0].wrapping_add(1);
        Ok(bytes)
    }
    pub fn release_read(&mut self) {
        self.read_reserved = false;
        self.io_epoch[0] = self.io_epoch[0].wrapping_add(1);
    }
    pub fn reserve_write(&mut self, maximum: usize) -> Result<usize> {
        if self.notification() {
            return Err(Errno(22));
        }
        if self.readers == 0 {
            return Err(Errno(32));
        }
        let count = maximum.min(self.write_room());
        if count == 0 {
            return Err(Errno(11));
        }
        self.write_reserved += count;
        self.reserved_pages += count.div_ceil(PAGE_BYTES);
        self.consumed();
        Ok(count)
    }
    pub fn release_write(&mut self, count: usize) {
        self.write_reserved -= count;
        self.reserved_pages -= count.div_ceil(PAGE_BYTES);
        self.consumed();
    }
    pub fn commit_write(&mut self, reserved: &mut usize, bytes: &[u8]) -> Result<usize> {
        if self.readers == 0 {
            return Err(Errno(32));
        }
        if bytes.len() > *reserved {
            return Err(Errno(5));
        }
        self.release_write(core::mem::take(reserved));
        self.write(bytes)
    }
    pub fn commit_transfer(
        &mut self,
        reserved: &mut usize,
        bytes: &[u8],
        layout: Option<&[Segment]>,
    ) -> Result<usize> {
        if self.readers == 0 {
            return Err(Errno(32));
        }
        let slots = reserved.div_ceil(PAGE_BYTES);
        let (n, pages) = if let Some(layout) = layout {
            let pages = slots.min(layout.len());
            (
                layout[..pages]
                    .iter()
                    .map(|p| p.len as usize)
                    .sum::<usize>(),
                pages,
            )
        } else {
            (bytes.len(), bytes.len().div_ceil(PAGE_BYTES))
        };
        if n > *reserved || n > bytes.len() {
            return Err(Errno(5));
        }
        self.prepare(n, pages)?;
        self.release_write(core::mem::take(reserved));
        if let Some(layout) = layout {
            self.pages.extend(&layout[..pages]);
        } else {
            for part in bytes.chunks(PAGE_BYTES) {
                self.pages
                    .push_back(Segment::new(part.len(), Kind::Imported));
            }
        }
        self.publish(&bytes[..n]);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    #[test]
    fn provisioned_queue_peeks_across_wrap_without_consuming() {
        let mut p = PipeData::default();
        p.resize(8192, Privileges::default()).unwrap();
        p.provision().unwrap();
        p.open(2, false).unwrap();
        p.write(&[1; 8192]).unwrap();
        p.consume(8190);
        p.write(&[2; 3]).unwrap();
        let mut out = [0; 6];
        assert_eq!(p.peek(&mut out), 5);
        assert_eq!(out, [1, 1, 2, 2, 2, 0]);
        p.consume(1);
        assert_eq!(p.read(4).unwrap(), [1, 2, 2, 2]);
    }
    #[test]
    fn fifo_last_close_releases_packet_storage_and_capacity() {
        let mut p = PipeData::default();
        p.open(2, true).unwrap();
        p.resize(4096, Privileges::default()).unwrap();
        p.write_mode(b"packet", true).unwrap();
        assert_eq!(p.write(b"x"), Err(Errno(11)));
        p.close(true, true);
        p.open(2, true).unwrap();
        assert_eq!(p.capacity(), PIPE_CAPACITY);
        assert_eq!(p.buffered(), 0);
        assert_eq!(p.write_room(), PIPE_CAPACITY);
    }
    #[test]
    fn fifo_open_remembers_even_a_transient_peer_and_hangup() {
        let mut p = PipeData::default();
        assert!(matches!(p.open(1 | O_NONBLOCK, true), Err(Errno(6))));
        let reader = p.open(0, true).unwrap();
        let wait = reader.waiting.unwrap();
        assert!(!p.open_ready(reader.read, wait));
        assert_eq!(p.poll(true, false, reader.initial_write_epoch, 1), 0);
        let writer = p.open(1, true).unwrap();
        assert!(writer.waiting.is_none());
        p.write(b"ready").unwrap();
        p.close(false, true);
        assert!(p.open_ready(reader.read, wait));
        assert_eq!(p.poll(true, false, reader.initial_write_epoch, 1), 17);
        assert_eq!(p.read(8).unwrap(), b"ready");
        assert!(p.eof());
        p.close(true, false);
    }
    #[test]
    fn reservations_prevent_shrink_and_overcommit_and_release_on_cancel() {
        let mut p = PipeData::default();
        p.open(2, false).unwrap();
        let mut a = p.reserve_write(4097).unwrap();
        let b = p.reserve_write(usize::MAX).unwrap();
        assert_eq!(b, PIPE_CAPACITY - 8192);
        assert_eq!(p.write_room(), 0);
        assert_eq!(p.write(&[0; 4096]), Err(Errno(11)));
        assert_eq!(p.resize(4096, Privileges::default()), Err(Errno(16)));
        assert_eq!(p.commit_write(&mut a, &vec![0; 4098]), Err(Errno(5)));
        assert_eq!(a, 4097);
        p.release_write(b);
        assert_eq!(p.commit_write(&mut a, b"abc"), Ok(3));
        assert_eq!(a, 0);
        assert_eq!(p.reserved(), 0);
        p.resize(1, Privileges::default()).unwrap();
        assert_eq!(p.capacity(), 4096);
        assert_eq!(p.reserve_read(2).unwrap(), b"ab");
        assert_eq!(p.read(1), Err(Errno(11)));
        assert_eq!(p.write(b"def"), Ok(3));
        p.consume(1);
        p.release_read();
        assert_eq!(p.read(16).unwrap(), b"bcdef");
    }
    #[test]
    fn short_writes_and_empty_writes_use_linux_pipe_buf_rules() {
        let mut p = PipeData::default();
        p.open(0, false).unwrap();
        p.open(1, false).unwrap();
        p.resize(1, Privileges::default()).unwrap();
        p.write(b"!").unwrap();
        assert_eq!(p.write(&[55; 4096]), Err(Errno(11)));
        assert_eq!(p.write(&[55; 4097]), Ok(1));
        assert_eq!(p.read(2).unwrap(), [b'!', 55]);
        p.close(true, false);
        let epochs = p.io_epoch;
        assert_eq!(p.write(b""), Ok(0));
        assert_eq!(p.write(b"x"), Err(Errno(32)));
        assert_eq!(p.io_epoch, epochs);
        p.close(false, true);
        assert_eq!(p.buffered(), 0);
    }
}
