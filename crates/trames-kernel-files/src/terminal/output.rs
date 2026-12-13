// SPDX-License-Identifier: GPL-3.0-or-later
//! Bytes already accepted from the master but not yet delivered. Move
//! ownership to the writer and back. A short write retains only its suffix
//! as outstanding work, even across a guest flush or session handoff.
use super::{Errno, Terminal};
use alloc::vec::Vec;

#[derive(Default)]
pub struct ConsoleOutput {
    bytes: Vec<u8>,
    offset: usize,
}
impl ConsoleOutput {
    pub fn pending(&self) -> &[u8] {
        &self.bytes[self.offset..]
    }
    pub fn refill(
        &mut self,
        read: impl FnOnce(&mut Vec<u8>) -> Result<(), Errno>,
    ) -> Result<(), Errno> {
        if !self.pending().is_empty() {
            return Err(Errno(16));
        }
        self.bytes.clear();
        self.offset = 0;
        let result = read(&mut self.bytes);
        if result.is_err() {
            self.bytes.clear();
        }
        result
    }
    pub fn advance(&mut self, written: usize) -> Result<(), Errno> {
        if written > self.pending().len() {
            return Err(Errno(5));
        }
        self.offset += written;
        Ok(())
    }
    /// Called once after the writer has stopped and returned ownership.
    pub fn restore(self, terminal: &mut Terminal) {
        for &byte in self.pending().iter().rev() {
            terminal.output_queue.push_front(byte);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn partial_output_is_never_replaced_or_advanced_on_bad_completion() {
        let mut tty = Terminal::default();
        let mut out = ConsoleOutput::default();
        tty.queue_output(b"ab\n").unwrap();
        out.refill(|bytes| tty.master_data_into(4, false, false, bytes))
            .unwrap();
        out.advance(1).unwrap();
        assert_eq!(out.refill(|_| unreachable!()), Err(Errno(16)));
        assert_eq!(out.advance(usize::MAX), Err(Errno(5)));
        out.advance(0).unwrap();
        assert_eq!(out.pending(), b"b\r\n");
        tty.flush_output();
        tty.queue_output(b"last").unwrap();
        out.restore(&mut tty);
        assert_eq!(tty.drain_output(32), b"b\r\nlast");
    }

    #[test]
    fn full_queue_reuses_a_single_buffer_through_stalls_and_short_writes() {
        let mut tty = Terminal::default();
        let mut out = ConsoleOutput::default();
        let pattern: Vec<u8> = (0..65536).map(|i| (i % 251) as u8).collect();
        tty.attributes[4] = 0;
        tty.queue_output(&pattern).unwrap();
        let mut delivered = vec![];
        let mut allocation = None;
        for _ in 0..16 {
            out.refill(|bytes| tty.master_data_into(4096, false, false, bytes))
                .unwrap();
            assert_eq!(
                *allocation.get_or_insert(out.pending().as_ptr()),
                out.pending().as_ptr()
            );
            while !out.pending().is_empty() {
                let n = out.pending().len().min(113);
                delivered.extend_from_slice(&out.pending()[..n]);
                out.advance(n).unwrap();
            }
        }
        assert_eq!(
            out.refill(|bytes| tty.master_data_into(4096, false, false, bytes)),
            Err(Errno(11))
        );
        assert!(out.pending().is_empty());
        assert_eq!(
            out.refill(|bytes| {
                bytes.push(42);
                Err(Errno(5))
            }),
            Err(Errno(5))
        );
        assert!(out.pending().is_empty());
        assert_eq!(delivered, pattern);
    }
}
