// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-address-space publication journal. Physical byte masks can be drained
//! by another alias, so a hardware obligation also needs its own retained bit.
//! The execution join supplies ordering. Relaxed bits never publish bytes.
extern crate alloc;
use alloc::boxed::Box;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub struct DirtyPages {
    words: Box<[AtomicU64]>,
    hardware: Box<[AtomicU64]>,
    // One bit per 64 frames. A summary word covers 4096 frames (16 MiB).
    // Small address spaces avoid this second level entirely.
    summary: Box<[AtomicU64]>,
    stamp: AtomicU64,
}

impl DirtyPages {
    pub fn new(pages: usize) -> Self {
        let n = pages.div_ceil(64);
        let zeros = |len| (0..len).map(|_| AtomicU64::new(0)).collect();
        Self {
            words: zeros(n),
            hardware: zeros(n),
            summary: zeros(if n > 64 { n.div_ceil(64) } else { 0 }),
            stamp: AtomicU64::new(0),
        }
    }
    pub fn word_count(&self) -> usize {
        self.words.len()
    }
    pub fn pending(&self) -> bool {
        let index = if self.summary.is_empty() {
            &self.words
        } else {
            &self.summary
        };
        index.iter().any(|word| word.load(Relaxed) != 0)
    }
    pub fn stamp(&self) -> u64 {
        self.stamp.load(Relaxed)
    }
    pub fn set_stamp(&self, stamp: u64) {
        self.stamp.store(stamp, Relaxed)
    }
    #[inline]
    pub fn contains(&self, frame: usize) -> bool {
        self.words[frame / 64].load(Relaxed) & (1 << (frame % 64)) != 0
    }
    #[inline]
    pub fn armed(&self, frame: usize) -> bool {
        self.hardware[frame / 64].load(Relaxed) & (1 << (frame % 64)) != 0
    }
    #[inline]
    fn first(&self, index: usize) {
        if !self.summary.is_empty() {
            self.summary[index / 64].fetch_or(1 << (index % 64), Relaxed);
        }
    }
    /// Exclusive software epochs have a single writer. Shared workers can
    /// race on a word even when the guest byte ranges never overlap.
    #[inline]
    pub fn mark(&self, frame: usize, exclusive: bool) {
        let index = frame / 64;
        let bit = 1 << (frame % 64);
        let word = &self.words[index];
        let old = word.load(Relaxed);
        if old & bit == 0 {
            if exclusive {
                word.store(old | bit, Relaxed);
                if old == 0 {
                    self.first(index);
                }
            } else {
                self.mark_word(index, bit);
            }
        }
    }
    #[inline]
    pub fn mark_word(&self, index: usize, bits: u64) {
        if bits != 0 && self.words[index].fetch_or(bits, Relaxed) == 0 {
            self.first(index);
        }
    }
    #[inline]
    pub fn arm(&self, frame: usize) {
        let bit = 1 << (frame % 64);
        self.arm_word(frame / 64, bit);
    }
    /// Re-arm validated grants without walking the pages in each word.
    #[inline]
    pub fn arm_word(&self, index: usize, bits: u64) {
        self.hardware[index].fetch_or(bits, Relaxed);
        self.mark_word(index, bits);
    }

    /// The full join already excludes writers to this mm's bitmap. Unlike
    /// live fault publication, harvesting here needs no atomic RMW operations.
    #[inline]
    pub fn arm_joined(&self, frame: usize) {
        let index = frame / 64;
        let bit = 1 << (frame % 64);
        let hardware = &self.hardware[index];
        hardware.store(hardware.load(Relaxed) | bit, Relaxed);
        let word = &self.words[index];
        let old = word.load(Relaxed);
        word.store(old | bit, Relaxed);
        if old == 0 && !self.summary.is_empty() {
            let summary = &self.summary[index / 64];
            summary.store(summary.load(Relaxed) | 1 << (index % 64), Relaxed);
        }
    }

    /// Consume in ascending frame order. On error, retain the failed page
    /// and all remaining work, even after the backend cleared its dirty bits.
    /// Retired live borrows may still mark words, so only a full join can
    /// clear the page bitmap or its index. All hardware actors must be idle.
    pub fn commit<E>(
        &self,
        retain: bool,
        mut publish: impl FnMut(usize, bool) -> Result<(), E>,
    ) -> Result<(), E> {
        if self.stamp() != 0 {
            self.set_stamp(0);
        }
        if self.summary.is_empty() {
            for index in 0..self.words.len() {
                self.commit_word(index, retain, &mut publish)?;
            }
        } else {
            for (group, summary) in self.summary.iter().enumerate() {
                let mut active = summary.load(Relaxed);
                if active == 0 {
                    continue;
                }
                while active != 0 {
                    let index = group * 64 + active.trailing_zeros() as usize;
                    if let Err(error) = self.commit_word(index, retain, &mut publish) {
                        if !retain {
                            summary.store(active, Relaxed);
                        }
                        return Err(error);
                    }
                    active &= active - 1;
                }
                if !retain {
                    summary.store(0, Relaxed);
                }
            }
        }
        Ok(())
    }
    #[inline]
    fn commit_word<E>(
        &self,
        index: usize,
        retain: bool,
        publish: &mut impl FnMut(usize, bool) -> Result<(), E>,
    ) -> Result<(), E> {
        let word = &self.words[index];
        let mut pending = word.load(Relaxed);
        if pending == 0 {
            return Ok(());
        }
        // Hardware actors have joined even for retirement. Clear only the
        // successfully published prefix, once per word on either outcome.
        let hardware = &self.hardware[index];
        let armed = hardware.load(Relaxed);
        let finish = |remaining| {
            if armed != 0 {
                hardware.store(armed & remaining, Relaxed);
            }
            if !retain {
                word.store(remaining, Relaxed);
            }
        };
        while pending != 0 {
            let offset = pending.trailing_zeros() as usize;
            if let Err(error) = publish(index * 64 + offset, armed & (1 << offset) != 0) {
                finish(pending);
                return Err(error);
            }
            pending &= pending - 1;
        }
        finish(0);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    #[test]
    fn sparse_and_flat_joins_retry_exact_suffix_across_word_boundaries() {
        for size in [4096, 4097, 1 << 20] {
            let journal = DirtyPages::new(size);
            let last = size - 1;
            assert!(!journal.pending());
            journal.mark(last, true);
            journal.arm_joined(65);
            journal.mark_word(0, 1 << 63);
            journal.arm(64);
            journal.set_stamp(23);
            let mut calls = Vec::new();
            assert_eq!(
                journal.commit(false, |frame, armed| {
                    calls.push((frame, armed));
                    if frame == 65 {
                        Err(5)
                    } else {
                        Ok(())
                    }
                }),
                Err(5)
            );
            assert_eq!(calls, [(63, false), (64, true), (65, true)]);
            assert_eq!(journal.stamp(), 0);
            assert!(journal.pending() && journal.armed(65) && !journal.armed(64));
            calls.clear();
            journal
                .commit(false, |f, a| {
                    calls.push((f, a));
                    Ok::<_, ()>(())
                })
                .unwrap();
            assert_eq!(calls, [(65, true), (last, false)]);
            assert!(!journal.pending());
        }
    }
    #[test]
    fn failed_join_preserves_later_groups_and_fresh_marks_in_a_drained_word() {
        let journal = DirtyPages::new(16384);
        for frame in [0, 64, 4095, 4096, 8192, 8256, 16383] {
            journal.arm_joined(frame);
        }
        assert_eq!(
            journal.commit(false, |f, _| if f == 8192 { Err(f) } else { Ok(()) }),
            Err(8192)
        );
        journal.mark(1, false);
        journal.mark(8193, false);
        let mut seen = Vec::new();
        journal
            .commit(false, |f, a| {
                seen.push((f, a));
                Ok::<_, ()>(())
            })
            .unwrap();
        assert_eq!(
            seen,
            [
                (1, false),
                (8192, true),
                (8193, false),
                (8256, true),
                (16383, true)
            ]
        );
        assert!(!journal.pending());
    }
    #[test]
    fn retained_borrow_can_redirty_an_earlier_group_during_retirement() {
        let journal = DirtyPages::new(8192);
        journal.arm(4096);
        journal
            .commit(true, |_, _| {
                journal.mark(1, false);
                Ok::<_, ()>(())
            })
            .unwrap();
        assert!(!journal.armed(4096));
        let mut calls = Vec::new();
        journal
            .commit(false, |f, _| {
                calls.push(f);
                Ok::<_, ()>(())
            })
            .unwrap();
        assert_eq!(calls, [1, 4096]);
        assert!(!journal.pending());
    }
    #[test]
    fn first_writers_share_a_summary_word_without_lost_pages() {
        extern crate std;
        let journal = DirtyPages::new(8192);
        std::thread::scope(|scope| {
            for worker in 0..4 {
                let journal = &journal;
                scope.spawn(move || {
                    for frame in (worker..8192).step_by(4) {
                        journal.mark(frame, false);
                    }
                });
            }
        });
        let mut count = 0;
        journal
            .commit(false, |f, _| {
                assert_eq!(count, f);
                count += 1;
                Ok::<_, ()>(())
            })
            .unwrap();
        assert_eq!(count, 8192);
        assert!(!journal.pending());
    }
}
