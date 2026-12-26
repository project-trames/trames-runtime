//! Datagram queues account separately for records and payload, including
//! empty messages. Shrinking only restricts subsequent admission.
use crate::wire::{Error, Result};
use alloc::{collections::VecDeque, vec, vec::Vec};

#[derive(Debug)]
pub struct PacketQueue<M> {
    items: VecDeque<(M, Vec<u8>)>,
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
    pub fn enqueue(&mut self, size: usize, meta: M) -> Result<&mut [u8]> {
        if !self.admits(size) {
            return Err(Error::Exhausted);
        }
        self.items.push_back((meta, vec![0; size]));
        self.bytes += size;
        Ok(&mut self.items.back_mut().unwrap().1)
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
        if !(self.admits(bytes.len())
            || allow_oversized && self.items.is_empty() && self.records > 0 && self.limit > 0)
        {
            return Err(Error::Exhausted);
        }
        self.items.push_back((meta, bytes.to_vec()));
        self.bytes += bytes.len();
        Ok(())
    }
    pub fn peek(&self) -> Result<(&M, &[u8])> {
        self.items
            .front()
            .map(|(m, b)| (m, b.as_slice()))
            .ok_or(Error::Exhausted)
    }
    pub fn dequeue(&mut self) -> Result<(M, Vec<u8>)> {
        let (m, data) = self.items.pop_front().ok_or(Error::Exhausted)?;
        self.bytes -= data.len();
        Ok((m, data))
    }
}
