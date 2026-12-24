//! One occupancy bit per 32 KiB slice, with 4 KiB detail for page runs.
//! Only the directory visitor mutates Map. Other threads publish page returns.
use crate::protocol;
use core::sync::atomic::AtomicU64;

use crate::{PAGE_SIZE, SEGMENT_SIZE, SLICE_SIZE};

const PAGES: usize = SEGMENT_SIZE / PAGE_SIZE;
const PER_SLICE: usize = SLICE_SIZE / PAGE_SIZE;
const WORDS: usize = PAGES / 64;
const _: () = assert!(PAGES == 512 && PER_SLICE == 8);

fn parts(mut start: usize, count: usize, mut visit: impl FnMut(usize, u64)) {
    let end = start + count;
    debug_assert!(start >= PER_SLICE && end <= PAGES);
    while start < end {
        let offset = start % 64;
        let n = (end - start).min(64 - offset);
        visit(start / 64, (u64::MAX >> (64 - n)) << offset);
        start += n;
    }
}

// Iterate coalesced groups. Group zero is always reserved.
pub(crate) fn runs(mut mask: u64, mut visit: impl FnMut(usize, usize)) {
    while mask != 0 {
        let start = mask.trailing_zeros();
        let count = (mask >> start).trailing_ones();
        debug_assert_ne!(start, 0);
        mask &= !(((1u64 << count) - 1) << start);
        visit(start as usize, count as usize);
    }
}

pub(crate) struct Returns([AtomicU64; WORDS]);

impl Returns {
    pub const fn new() -> Self {
        Self([const { AtomicU64::new(0) }; WORDS])
    }

    pub fn publish(&self, start: usize, count: usize) {
        parts(start, count, |word, bits| {
            protocol::publish_returns(&self.0[word], bits);
        });
    }
}

pub(crate) struct Map {
    words: [u64; WORDS],
    occupied: u64,
    touched: u64,
    discarded: u64,
    cursor: u32,
}

impl Map {
    pub const fn new() -> Self {
        let mut words = [0; WORDS];
        words[0] = 0xff; // Permanent header in slice zero.
        Self {
            words,
            occupied: 1,
            touched: 0,
            discarded: 0,
            cursor: 1,
        }
    }

    pub fn empty(&self) -> bool {
        self.occupied == 1
    }

    pub fn take_slice(&mut self) -> Option<usize> {
        let free = !self.occupied;
        if free == 0 {
            return None;
        }
        let idx = (free.rotate_right(self.cursor).trailing_zeros() + self.cursor) & 63;
        self.cursor = (idx + 1) & 63;
        self.occupied |= 1 << idx;
        self.touched |= 1 << idx;
        self.words[idx as usize / 8] |= 0xff << ((idx % 8) * 8);
        Some(idx as usize)
    }

    pub fn release_slice(&mut self, idx: usize) {
        debug_assert!((1..64).contains(&idx));
        self.occupied &= !(1 << idx);
        self.words[idx / 8] &= !(0xff << ((idx % 8) * 8));
    }

    // Scan downward by runs, carrying the free upper end across words.
    // This keeps slabs and runs growing toward one another. Slice zero
    // always closes the last free interval.
    fn find_pages(&self, count: usize, align: usize) -> Option<usize> {
        // A run may use a partial slice at either boundary. Every
        // intervening slice must be wholly unoccupied. The endpoints
        // of that consecutive interval have to be free.
        if count >= 2 * PER_SLICE - 1 {
            let need = (count + 1) / PER_SLICE - 1;
            let free = !self.occupied;
            if free & (free >> (need - 1)) == 0 {
                return None;
            }
        }
        let mut end = PAGES;
        for (i, &word) in self.words.iter().enumerate().rev() {
            let base = i * 64;
            let mut used = word;
            while used != 0 {
                let high = used.leading_zeros();
                let low = base + 64 - high as usize;
                // [low, end) is free. Prefer its highest aligned start.
                if end >= low + count {
                    let start = (end - count) & !(align - 1);
                    if start >= low {
                        return Some(start);
                    }
                }

                // Skip the entire occupied run below low. If free == 0
                // the rest of this word is occupied, including bit zero.
                let free = !used & (u64::MAX >> high);
                if free == 0 {
                    end = base;
                    break;
                }
                let skipped = free.leading_zeros();
                end = base + 64 - skipped as usize;
                used &= u64::MAX >> skipped;
            }
        }
        None
    }

    pub fn take_pages(&mut self, count: usize, align: usize) -> Option<usize> {
        let start = self.find_pages(count, align)?;
        self.reserve(start, count);
        Some(start)
    }

    // Check the entire suffix before changing even the first word.
    pub fn try_extend(&mut self, start: usize, count: usize) -> bool {
        let mut free = true;
        parts(start, count, |word, bits| {
            free &= self.words[word] & bits == 0
        });
        if free {
            self.reserve(start, count);
        }
        free
    }

    fn reserve(&mut self, start: usize, count: usize) {
        parts(start, count, |word, bits| self.words[word] |= bits);
        let first = start / PER_SLICE;
        let last = (start + count - 1) / PER_SLICE;
        let mask = (u64::MAX << first) & (u64::MAX >> (63 - last));
        self.occupied |= mask;
        self.touched |= mask;
    }

    pub fn advice(&mut self, kind: crate::Advice) -> u64 {
        match kind {
            crate::Advice::Discard => {
                let mask = self.touched & !self.occupied;
                self.discarded |= mask;
                self.touched &= !mask;
                mask
            }
            crate::Advice::Reuse => {
                let mask = self.discarded & self.occupied;
                self.discarded &= !mask;
                mask
            }
        }
    }

    pub fn reap(&mut self, returns: &Returns) {
        for (i, pending) in returns.0.iter().enumerate() {
            let bits = protocol::take_returns(pending);
            if bits == 0 {
                continue;
            }
            debug_assert_eq!(self.words[i] & bits, bits);
            self.words[i] &= !bits;
            for byte in 0..8 {
                if self.words[i] & (0xff << (byte * 8)) == 0 {
                    self.occupied &= !(1 << (i * 8 + byte));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_search_handles_fragmentation_and_word_boundaries() {
        let mut map = Map::new();
        for word in [
            0,
            u64::MAX,
            0x5555_5555_5555_5555,
            0x0000_ffff_ffff_0000,
            1 << 63,
            1,
            0xfe00_7fff_8000_0f10,
        ] {
            map.words.fill(word);
            map.words[0] |= 0xff;
            // Include a free run crossing multiple word boundaries.
            map.words[3] = 0;
            map.words[4] = 0;
            for count in 1..=256 {
                for alignment in 0..=8 {
                    let align = 1 << alignment;
                    let expected = (0..PAGES + 1 - count).step_by(align).rev().find(|&at| {
                        (at..at + count).all(|i| map.words[i / 64] & (1 << (i % 64)) == 0)
                    });
                    assert_eq!(
                        map.find_pages(count, align),
                        expected,
                        "word={word:x} count={count} align={align}"
                    );
                }
            }
        }
    }

    #[test]
    fn summary_filter_keeps_every_partial_slice_boundary() {
        // The two ends may each contribute up to seven unoccupied
        // pages. Construct runs crossing every possible slice count.
        for start in PER_SLICE..2 * PER_SLICE {
            for count in 1..=PAGES - start {
                let mut map = Map::new();
                map.words.fill(u64::MAX);
                map.occupied = u64::MAX;
                let returns = Returns::new();
                returns.publish(start, count);
                map.reap(&returns);
                assert_eq!(map.find_pages(count, 1), Some(start));
                if count < PAGES - PER_SLICE {
                    assert_eq!(map.find_pages(count + 1, 1), None);
                }
                assert_eq!(map.take_pages(count, 1), Some(start));
                assert_eq!(map.occupied, u64::MAX);
            }
        }
    }

    #[test]
    fn mixed_runs_and_slices_match_reference_occupancy() {
        let mut map = Map::new();
        let returns = Returns::new();
        let mut used = [false; PAGES];
        used[..PER_SLICE].fill(true);
        let mut live = [(0, 0, false); PAGES];
        let mut length = 0;
        let mut seed = 42_u64;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize
        };
        for _ in 0..if cfg!(miri) { 50 } else { 20_000 } {
            if length != 0 && random() % 3 == 0 {
                let index = random() % length;
                let (start, count, slab) = live[index];
                if slab {
                    map.release_slice(start / PER_SLICE);
                } else {
                    returns.publish(start, count);
                    map.reap(&returns);
                }
                used[start..start + count].fill(false);
                length -= 1;
                live[index] = live[length];
            } else {
                let slab = random() % 4 == 0;
                let (count, align) = if slab {
                    (PER_SLICE, PER_SLICE)
                } else {
                    (1 + random() % 256, 1 << (random() % 9))
                };
                let highest = (0..PAGES + 1 - count)
                    .step_by(align)
                    .rev()
                    .find(|&i| !used[i..i + count].contains(&true));
                let found = if slab {
                    map.take_slice().map(|s| s * PER_SLICE)
                } else {
                    map.take_pages(count, align)
                };
                if slab {
                    assert_eq!(highest.is_some(), found.is_some());
                } else {
                    assert_eq!(highest, found);
                }
                if let Some(start) = found {
                    assert_eq!(start % align, 0);
                    assert!(!used[start..start + count].contains(&true));
                    used[start..start + count].fill(true);
                    live[length] = (start, count, slab);
                    length += 1;
                }
            }
            assert_eq!(map.empty(), length == 0);
            for (idx, pages) in used.chunks_exact(PER_SLICE).enumerate() {
                assert_eq!(map.occupied & (1 << idx) != 0, pages.contains(&true));
            }
        }
    }
}
