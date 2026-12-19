// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-session command batch buffer for Guest-to-Host Vulkan transport.
//! Buffers zero-output prefix calls in order and flushes them piggybacked on
//! the next barrier call (or automatically when capacity is reached).
use super::{append_batch_item, Vec, MAX_BATCH_ITEMS};

#[derive(Default)]
pub(super) struct Batch {
    count: usize,
    bytes: Vec<u8>,
}

impl Batch {
    pub(super) fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.count
    }

    #[cfg(test)]
    pub(super) fn clear(&mut self) {
        self.count = 0;
        self.bytes.clear();
    }

    /// True if a single item of `data_len` bytes can fit in a fresh batch.
    pub(super) fn item_fits(data_len: usize, limit: usize) -> bool {
        8usize
            .checked_add(18 * 8)
            .and_then(|n| n.checked_add(data_len))
            .is_some_and(|total| total <= limit)
    }

    /// True if appending an item of `data_len` bytes fits in the current batch.
    pub(super) fn fits(&self, data_len: usize, limit: usize) -> bool {
        if self.count >= MAX_BATCH_ITEMS {
            return false;
        }
        let header = if self.count == 0 { 8 } else { 0 };
        self.bytes
            .len()
            .checked_add(header)
            .and_then(|n| n.checked_add(18 * 8))
            .and_then(|n| n.checked_add(data_len))
            .is_some_and(|total| total <= limit)
    }

    /// Append a prefix item to the batch. Returns false if capacity or allocation fails.
    pub(super) fn push(&mut self, op: u64, args: &[u64; 16], data: &[u8], limit: usize) -> bool {
        if !self.fits(data.len(), limit) {
            return false;
        }
        if self.count == 0 {
            if self.bytes.try_reserve(8).is_err() {
                return false;
            }
            self.bytes.extend_from_slice(&0u64.to_le_bytes());
        }
        if !append_batch_item(&mut self.bytes, limit, op, args, data) {
            if self.count == 0 {
                self.bytes.clear();
            }
            return false;
        }
        self.count += 1;
        true
    }

    /// True if the current batch combined with a terminal payload fits within `capacity`.
    pub(super) fn fits_with_tail(&self, tail_len: usize, capacity: usize) -> bool {
        self.bytes
            .len()
            .checked_add(tail_len)
            .is_some_and(|total| total <= capacity)
    }

    /// Finalize the prefix header and return the serialized prefix-only payload.
    pub(super) fn take_prefix(&mut self) -> Vec<u8> {
        if self.count == 0 {
            return Vec::new();
        }
        let count = self.count as u64;
        self.bytes[..8].copy_from_slice(&count.to_le_bytes());
        self.count = 0;
        core::mem::take(&mut self.bytes)
    }

    /// Finalize the prefix header and append `tail` for a combined `BATCH_*` call.
    /// Returns `None` (leaving the batch intact) if the combined payload exceeds
    /// `capacity` or allocation fails.
    pub(super) fn take_with_tail(&mut self, tail: &[u8], capacity: usize) -> Option<Vec<u8>> {
        if self.count == 0 || !self.fits_with_tail(tail.len(), capacity) {
            return None;
        }
        if self.bytes.try_reserve(tail.len()).is_err() {
            return None;
        }
        let count = self.count as u64;
        self.bytes[..8].copy_from_slice(&count.to_le_bytes());
        self.bytes.extend_from_slice(tail);
        self.count = 0;
        Some(core::mem::take(&mut self.bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{
        batchable_item, batchable_prefix, next_batch_item, word, BATCH_BYTE_LIMIT, CLIENT_ID_BIT,
        DMA_BATCH_BYTE_LIMIT,
    };

    #[test]
    fn batch_encodes_prefix_and_tail_within_limits() {
        let mut b = Batch::default();
        assert!(b.is_empty());
        assert!(!Batch::item_fits(BATCH_BYTE_LIMIT, BATCH_BYTE_LIMIT));
        assert!(Batch::item_fits(16, 4096));

        let mut a1 = [0u64; 16];
        a1[0] = 7;
        a1[1] = 11;
        let mut a2 = [0u64; 16];
        a2[0] = 7;
        a2[1] = 22;
        assert!(b.push(50, &a1, b"abcd", 4096));
        assert!(b.push(38, &a2, b"xy", 4096));
        assert_eq!(b.len(), 2);

        let combined = b.take_with_tail(b"tail!", 4096).unwrap();
        assert!(b.is_empty());
        assert_eq!(word(&combined, 0), Some(2));
        let (item1, rest) = next_batch_item(&combined[8..]).unwrap();
        assert_eq!(
            (item1.op, item1.args, item1.payload),
            (50, a1, &b"abcd"[..])
        );
        let (item2, tail) = next_batch_item(rest).unwrap();
        assert_eq!(
            (item2.op, item2.args, item2.payload, tail),
            (38, a2, &b"xy"[..], &b"tail!"[..])
        );
    }

    #[test]
    fn batch_enforces_item_count_and_tail_capacity() {
        let mut b = Batch::default();
        let args = [1u64; 16];
        for _ in 0..MAX_BATCH_ITEMS {
            assert!(b.push(49, &args, &[], DMA_BATCH_BYTE_LIMIT));
        }
        assert!(!b.fits(0, DMA_BATCH_BYTE_LIMIT));
        assert!(!b.push(49, &args, &[], DMA_BATCH_BYTE_LIMIT));
        // Tail that exceeds capacity leaves batch intact for a prefix-only flush.
        assert!(b.take_with_tail(&[0; 16], b.bytes.len()).is_none());
        assert_eq!(b.len(), MAX_BATCH_ITEMS);
        let prefix = b.take_prefix();
        assert!(b.is_empty());
        assert_eq!(word(&prefix, 0), Some(MAX_BATCH_ITEMS as u64));
        assert!(b.push(49, &args, &[], BATCH_BYTE_LIMIT));
        b.clear();
        assert!(b.is_empty());
    }

    #[test]
    fn batchable_allowlist_excludes_barriers_and_capabilities() {
        for allowed in [
            12, 15, 16, 18, 33, 38, 39, 40, 41, 46, 49, 50, 53, 63, 219, 250, 276, 277,
        ] {
            assert!(batchable_prefix(allowed), "op {allowed} should be allowed");
        }
        let mut client_buf = [0u64; 16];
        client_buf[15] = CLIENT_ID_BIT | 1;
        assert!(batchable_item(11, &client_buf));
        assert!(batchable_item(127, &client_buf));
        assert!(!batchable_item(11, &[0u64; 16]));
        assert!(!batchable_item(127, &[0u64; 16]));
        client_buf[3] = 0x1000;
        assert!(!batchable_item(11, &client_buf));
        client_buf[3] = 0;
        client_buf[5] = 0x1000;
        assert!(!batchable_item(127, &client_buf));
        for barrier in [
            1, 2, 8, 9, 14, 17, 19, 20, 27, 48, 51, 52, 56, 70, 90, 91, 110, 111, 120, 201, 202,
            240, 251, 259, 271,
        ] {
            assert!(!batchable_prefix(barrier), "op {barrier} must be barrier");
        }
    }
}
