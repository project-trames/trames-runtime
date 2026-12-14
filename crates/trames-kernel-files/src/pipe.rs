// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux pipe and FIFO transactions. The enclosing endpoint serializes one
//! pipe at a time. Epoch changes are observed and notified after unlocking.
use crate::{
    poll_mask,
    status::{fd_can_read, fd_can_write, O_NONBLOCK},
    Errno,
};
use alloc::{collections::VecDeque, vec::Vec};

type Result<T> = core::result::Result<T, Errno>;
pub const PIPE_CAPACITY: usize = 65536;
pub const PAGE_BYTES: usize = 4096;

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
    capacity: usize,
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
            capacity: PIPE_CAPACITY,
            readers: 0,
            writers: 0,
            read_epoch: 0,
            write_epoch: 0,
            io_epoch: [0; 2],
            read_reserved: false,
            write_reserved: 0,
        }
    }
    /// A fixed-memory embedding can provision the entire queue before
    /// publishing either descriptor. Hosted pipes may still grow lazily.
    pub fn provision(&mut self) -> Result<()> {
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
        self.capacity - self.bytes.len() - self.write_reserved
    }
    // File splice inserts a page buffer. Free bytes at the tail of an
    // occupied page can serve byte writes but cannot accept a file page.
    pub fn transfer_room(&self, file_pages: bool) -> usize {
        let room = self.write_room();
        if file_pages {
            room & !(PAGE_BYTES - 1)
        } else {
            room
        }
    }
    pub fn readable(&self) -> bool {
        !self.read_reserved && !self.bytes.is_empty()
    }
    pub fn poll(&self, read: bool, write: bool, initial_write_epoch: u64, events: u16) -> u16 {
        let mut ready = 0;
        if read {
            if self.readable() {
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
        let n = count.min(self.bytes.len());
        if n != 0 {
            self.consumed();
        }
        Ok(self.bytes.drain(..n).collect())
    }
    /// Decide on the whole remaining request before copying a page.
    /// Small writes must fit in one transaction, including writev.
    pub fn write_count(&self, requested: usize) -> Result<usize> {
        if requested == 0 {
            return Ok(0);
        }
        if self.readers == 0 {
            return Err(Errno(32));
        }
        let room = self.write_room();
        if room == 0 || requested <= PAGE_BYTES && room < requested {
            return Err(Errno(11));
        }
        Ok(room.min(requested))
    }
    pub fn write(&mut self, bytes: &[u8]) -> Result<usize> {
        let n = self.write_count(bytes.len())?;
        self.append(&bytes[..n]);
        Ok(n)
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
            self.bytes.clear();
        }
    }
    pub fn resize(&mut self, argument: u64, can_raise: impl FnOnce() -> bool) -> Result<()> {
        let requested = argument as u32;
        if requested > i32::MAX as u32 {
            return Err(Errno(22));
        }
        let size = requested
            .max(4096)
            .checked_next_power_of_two()
            .ok_or(Errno(22))? as usize;
        if size > 1024 * 1024 && !can_raise() {
            return Err(Errno(1));
        }
        if size < self.bytes.len() + self.write_reserved {
            return Err(Errno(16));
        }
        if size != self.capacity {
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
        if count != 0 {
            self.consumed();
        }
    }
    pub fn append(&mut self, bytes: &[u8]) {
        assert!(bytes.len() <= self.write_room());
        if !bytes.is_empty() {
            self.bytes.extend(bytes);
            self.io_epoch[0] = self.io_epoch[0].wrapping_add(1);
        }
    }
    pub fn reserve_read(&mut self, maximum: usize) -> Result<Vec<u8>> {
        if !self.can_read() {
            return Err(Errno(11));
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
    pub fn reserve_write(&mut self, maximum: usize, pages: bool) -> Result<usize> {
        if self.readers == 0 {
            return Err(Errno(32));
        }
        let count = maximum.min(self.transfer_room(pages));
        if count == 0 {
            return Err(Errno(11));
        }
        self.write_reserved += count;
        self.consumed();
        Ok(count)
    }
    pub fn release_write(&mut self, count: usize) {
        self.write_reserved -= count;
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
        self.append(bytes);
        Ok(bytes.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    #[test]
    fn provisioned_queue_peeks_across_wrap_without_consuming() {
        let mut p = PipeData::default();
        p.resize(4096, || false).unwrap();
        p.provision().unwrap();
        p.open(2, false).unwrap();
        p.write(&[1; 4096]).unwrap();
        p.consume(4094);
        p.write(&[2; 3]).unwrap();
        let mut out = [0; 6];
        assert_eq!(p.peek(&mut out), 5);
        assert_eq!(out, [1, 1, 2, 2, 2, 0]);
        p.consume(1);
        assert_eq!(p.read(4).unwrap(), [1, 2, 2, 2]);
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
        let mut a = p.reserve_write(4097, true).unwrap();
        let b = p.reserve_write(usize::MAX, true).unwrap();
        assert_eq!(b, PIPE_CAPACITY - 8192);
        assert_eq!(p.write_room(), 4095);
        assert_eq!(p.write(&[0; 4096]), Err(Errno(11)));
        assert_eq!(p.resize(4096, || unreachable!()), Err(Errno(16)));
        assert_eq!(p.commit_write(&mut a, &vec![0; 4098]), Err(Errno(5)));
        assert_eq!(a, 4097);
        p.release_write(b);
        assert_eq!(p.commit_write(&mut a, b"abc"), Ok(3));
        assert_eq!(a, 0);
        assert_eq!(p.reserved(), 0);
        p.resize(1, || unreachable!()).unwrap();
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
        p.resize(1, || unreachable!()).unwrap();
        p.write(b"!").unwrap();
        assert_eq!(p.write(&[55; 4096]), Err(Errno(11)));
        assert_eq!(p.write(&[55; 4097]), Ok(4095));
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
