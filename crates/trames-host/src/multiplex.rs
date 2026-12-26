// SPDX-License-Identifier: GPL-3.0-or-later
//! A private monitor stream carries independent TRMEXEC1 byte streams. A
//! window belongs to one direction of one client. An idle reader must not
//! prevent other sessions from reaching the scheduler or draining output.
use crate::exec::{Stream, LIMIT};
use alloc::{collections::VecDeque, vec::Vec};
use trames_linux::io::{self, Read, Write};

pub const OPEN: u8 = 1;
pub const DATA: u8 = 2;
pub const CREDIT: u8 = 3;
pub const FIN: u8 = 4;
pub const DROP: u8 = 5;
pub const READY: u8 = 6;
pub const STOP: u8 = 7;
/// Signal for an embedding's foreground PID 1. Other owners reject it.
pub const SIGNAL: u8 = 8;
/// Explicit process-wide broadcast to a single foreground Session.
pub const SIGNAL_ALL: u8 = 9;
const HEADER: usize = 13;
const CHUNK: usize = 16384;

pub struct Frame {
    pub kind: u8,
    pub id: u64,
    pub value: u32,
    pub data: Vec<u8>,
}
#[derive(Default)]
pub struct Bus {
    pub incoming: Vec<u8>,
    pub outgoing: VecDeque<u8>,
}
impl Bus {
    fn header(&mut self, kind: u8, id: u64, value: usize) {
        self.outgoing.push_back(kind);
        self.outgoing.extend(id.to_le_bytes());
        self.outgoing.extend((value as u32).to_le_bytes());
    }
    pub fn command(&mut self, kind: u8, id: u64) {
        self.header(kind, id, 0);
    }
    pub fn next_frame(&mut self) -> io::Result<Option<Frame>> {
        let bytes = &self.incoming;
        if bytes.len() < HEADER {
            return Ok(None);
        }
        let kind = bytes[0];
        let id = u64::from_le_bytes(bytes[1..9].try_into().unwrap());
        let value = u32::from_le_bytes(bytes[9..13].try_into().unwrap());
        let len = match (kind, id, value as usize) {
            (READY | STOP, 0, 0) | (SIGNAL | SIGNAL_ALL, 1..=64, 0) => 0,
            (_, 0, _) => return Err(io::ErrorKind::InvalidData.into()),
            (DATA, _, n @ 1..=CHUNK) => n,
            (CREDIT, _, 1..=LIMIT) | (OPEN | FIN | DROP, _, 0) => 0,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        if bytes.len() < HEADER + len {
            return Ok(None);
        }
        let data = bytes[HEADER..HEADER + len].to_vec();
        self.incoming.drain(..HEADER + len);
        Ok(Some(Frame {
            kind,
            id,
            value,
            data,
        }))
    }
}

pub struct Channel {
    rx: VecDeque<u8>,
    tx: VecDeque<u8>,
    allowance: usize,
    consumed: usize,
    closing: bool,
    closed: bool,
}
impl Default for Channel {
    fn default() -> Self {
        Self {
            rx: VecDeque::new(),
            tx: VecDeque::new(),
            allowance: LIMIT,
            consumed: 0,
            closing: false,
            closed: false,
        }
    }
}
impl Channel {
    pub fn ingest(&mut self, frame: Frame) -> io::Result<()> {
        match frame.kind {
            DATA if self.rx.len() + self.consumed + frame.data.len() <= LIMIT => {
                self.rx.extend(frame.data)
            }
            CREDIT if self.allowance + frame.value as usize <= LIMIT => {
                self.allowance += frame.value as usize
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
        Ok(())
    }
    pub fn publish(&mut self, bus: &mut Bus, id: u64) {
        if self.consumed != 0 {
            bus.header(CREDIT, id, core::mem::take(&mut self.consumed));
        }
        while !self.tx.is_empty() {
            let n = self.tx.len().min(CHUNK);
            bus.header(DATA, id, n);
            bus.outgoing.extend(self.tx.drain(..n));
        }
        if self.closing && !self.closed {
            self.closed = true;
            bus.command(FIN, id);
        }
    }
    pub fn capacity(&self) -> usize {
        self.allowance
    }
    pub fn pending_bytes(&self) -> &[u8] {
        self.rx.as_slices().0
    }
    pub fn consume(&mut self, n: usize) {
        self.rx.drain(..n);
        self.consumed += n;
    }
}
impl Read for Channel {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let n = bytes.len().min(self.pending_bytes().len());
        if n == 0 && !bytes.is_empty() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        bytes[..n].copy_from_slice(&self.pending_bytes()[..n]);
        self.consume(n);
        Ok(n)
    }
}
impl Write for Channel {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.closing {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let n = bytes.len().min(self.allowance);
        if n == 0 && !bytes.is_empty() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.tx.extend(&bytes[..n]);
        self.allowance -= n;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Stream for Channel {
    fn close_output(&mut self) -> io::Result<()> {
        self.closing = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmented_output_credit_and_half_close_are_ordered_per_peer() {
        let (mut slow, mut fast) = (Channel::default(), Channel::default());
        let mut bus = Bus::default();
        let payload = vec![7; LIMIT];
        slow.write_all(&payload).unwrap();
        slow.publish(&mut bus, 9);
        assert_eq!(
            slow.write(b"x").unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        fast.write_all(b"ok").unwrap();
        fast.close_output().unwrap();
        fast.publish(&mut bus, 10);
        fast.publish(&mut bus, 10);
        assert!(fast.write(b"x").is_err());
        let mut received = Channel::default();
        let mut kinds = Vec::new();
        while let Some(byte) = bus.outgoing.pop_front() {
            bus.incoming.push(byte);
            if let Some(frame) = bus.next_frame().unwrap() {
                if frame.id == 9 {
                    received.ingest(frame).unwrap();
                } else {
                    assert_eq!(frame.id, 10);
                    kinds.push((frame.kind, frame.data));
                }
            }
        }
        assert_eq!(kinds, [(DATA, b"ok".to_vec()), (FIN, vec![])]);
        let mut bytes = vec![0; LIMIT];
        received.read_exact(&mut bytes).unwrap();
        assert_eq!(payload, bytes);
        received.publish(&mut bus, 9);
        bus.incoming.extend(bus.outgoing.drain(..));
        slow.ingest(bus.next_frame().unwrap().unwrap()).unwrap();
        assert_eq!(slow.capacity(), LIMIT);
        assert!(bus.next_frame().unwrap().is_none());
    }

    #[test]
    fn reject_invalid_lengths_ids_and_overcredit() {
        for (kind, id, amount) in [
            (DATA, 1, CHUNK + 1),
            (OPEN, 0, 0),
            (STOP, 1, 0),
            (CREDIT, 1, 0),
            (SIGNAL_ALL, 0, 0),
            (SIGNAL_ALL, 65, 0),
            (SIGNAL_ALL, 9, 1),
        ] {
            let mut bus = Bus::default();
            bus.header(kind, id, amount);
            bus.incoming.extend(bus.outgoing.drain(..));
            assert!(bus.next_frame().is_err());
        }
        let mut c = Channel::default();
        assert!(c
            .ingest(Frame {
                kind: CREDIT,
                id: 1,
                value: 1,
                data: Vec::new()
            })
            .is_err());
    }
}
