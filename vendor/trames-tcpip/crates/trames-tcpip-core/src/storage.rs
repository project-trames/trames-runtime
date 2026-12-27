//! Datagram queues account separately for records and payload, including
//! empty messages. Shrinking only restricts subsequent admission.
use crate::wire::{Error, Result};
use alloc::{collections::VecDeque, vec, vec::Vec};

#[derive(Debug)]
pub struct PacketQueue<M> {
    items: VecDeque<(M, Vec<u8>, usize)>,
    records: usize,
    limit: usize,
    bytes: usize,
}
impl<M> PacketQueue<M> {
    pub fn new(records: usize, capacity: usize) -> Self {
        Self {
            items: VecDeque::new(),
            records,
            limit: capacity,
            bytes: 0,
        }
    }
    pub fn resize(&mut self, records: usize, bytes: usize) {
        self.records = records;
        self.limit = bytes;
        if self.items.capacity() > records.saturating_mul(2) {
            self.items.shrink_to(records);
        }
    }
    pub fn packet_capacity(&self) -> usize {
        self.records
    }
    pub fn payload_capacity(&self) -> usize {
        self.limit
    }
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    pub fn admits(&self, n: usize) -> bool {
        self.items.len() < self.records
            && self.bytes.checked_add(n).is_some_and(|s| s <= self.limit)
    }
    /// A scheduling hint only. Leave headroom for arrivals while a reader
    /// wakes, including messages with no payload. Admission is unchanged.
    pub(crate) fn under_pressure(&self, next: usize) -> bool {
        !self.admits(next)
            || self.items.len() >= self.records - self.records / 4
            || self.bytes >= self.limit - self.limit / 4
    }
    pub fn enqueue(&mut self, size: usize, meta: M) -> Result<&mut [u8]> {
        self.enqueue_packet(size, meta, 0)
    }
    /// Keep protocol headroom with the owned buffer, but charge only payload
    /// against the byte limit. A caller may have supplied unframed records.
    pub(crate) fn enqueue_packet(
        &mut self,
        size: usize,
        meta: M,
        prefix: usize,
    ) -> Result<&mut [u8]> {
        if !self.admits(size) {
            return Err(Error::Exhausted);
        }
        self.items.push_back((meta, vec![0; prefix + size], prefix));
        self.bytes += size;
        Ok(&mut self.items.back_mut().unwrap().1[prefix..])
    }
    pub fn push(&mut self, meta: M, bytes: &[u8]) -> Result<()> {
        self.push_datagram(meta, bytes, false)
    }
    pub(crate) fn push_datagram(
        &mut self,
        meta: M,
        bytes: &[u8],
        allow_oversized: bool,
    ) -> Result<()> {
        self.check_datagram(bytes.len(), allow_oversized)?;
        self.items.push_back((meta, bytes.to_vec(), 0));
        self.bytes += bytes.len();
        Ok(())
    }
    fn check_datagram(&self, size: usize, allow_oversized: bool) -> Result<()> {
        if self.admits(size)
            || allow_oversized && self.items.is_empty() && self.records > 0 && self.limit > 0
        {
            Ok(())
        } else {
            Err(Error::Exhausted)
        }
    }
    pub(crate) fn push_packet(
        &mut self,
        meta: M,
        mut packet: Vec<u8>,
        range: core::ops::Range<usize>,
        allow_oversized: bool,
    ) -> Result<()> {
        let n = range.len();
        self.check_datagram(n, allow_oversized)?;
        // Reuse the wire allocation for an ordinary IP datagram. Avoid
        // retaining excessive link padding or unused device capacity.
        if packet.capacity().saturating_sub(n) > 128 {
            packet = packet[range].to_vec();
        } else {
            // Compact on the ingress writer. The eventual reader can move
            // the record out without taking write ownership of the data.
            packet.copy_within(range, 0);
            packet.truncate(n);
        }
        self.items.push_back((meta, packet, 0));
        self.bytes += n;
        Ok(())
    }
    pub fn peek(&self) -> Result<(&M, &[u8])> {
        self.items
            .front()
            .map(|(m, b, start)| (m, &b[*start..]))
            .ok_or(Error::Exhausted)
    }
    pub fn dequeue(&mut self) -> Result<(M, Vec<u8>)> {
        let (m, mut data, start) = self.dequeue_packet()?;
        if start != 0 {
            data.drain(..start);
        }
        Ok((m, data))
    }
    pub(crate) fn dequeue_packet(&mut self) -> Result<(M, Vec<u8>, usize)> {
        let record = self.items.pop_front().ok_or(Error::Exhausted)?;
        self.bytes -= record.1.len() - record.2;
        Ok(record)
    }
}
