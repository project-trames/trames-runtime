// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-address-space publication journal. Physical byte masks can be drained
//! by another alias, so a hardware obligation also needs its own retained bit.
//! The execution join supplies ordering. Relaxed bits never publish bytes.
extern crate alloc;
use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// Inspect only registered 4 KiB writers within one 2 MiB leaf table.
/// All hardware users have joined. A lost descriptor is conservatively
/// published, but does not by itself require a new TLB generation.
/// The caller must invalidate any cleared entries before re-entry.
#[inline]
pub fn harvest_chunk(
    base: u64,
    mask: &[u64; 8],
    mut inspect: impl FnMut(usize) -> Option<bool>,
    mark: &mut dyn FnMut(u64),
) -> bool {
    let mut changed = false;
    for (word, &bits) in mask.iter().enumerate() {
        let mut pending = bits;
        while pending != 0 {
            let index = word * 64 + pending.trailing_zeros() as usize;
            pending &= pending - 1;
            match inspect(index) {
                Some(false) => continue,
                Some(true) => changed = true,
                None => {}
            }
            mark(base + (index as u64) * 4096);
        }
    }
    changed
}

/// Inspect the word obtained when an amd64 leaf was atomically removed.
/// The exchange, not an earlier load, orders us against the final D update.
#[inline]
pub fn x86_dirty(flags: u64) -> Option<bool> {
    (flags & 3 == 3).then_some(flags & (1 << 6) != 0)
}

/// Only the owner of the joined page table may clear the hardware bit.
#[inline]
pub fn take_x86_dirty(pte: &AtomicU64) -> Option<bool> {
    let dirty = x86_dirty(pte.load(Relaxed))?;
    if dirty {
        pte.fetch_and(!(1 << 6), Relaxed);
    }
    Some(dirty)
}

pub struct DirtyPages {
    // Software fragments and whole hardware grants are independent.
    // A hardware-only word never touches the fragment bitmap. A mixed
    // word drains both in slot order under the same join.
    words: Box<[AtomicU64]>,
    hardware: Box<[AtomicU64]>,
    // One bit per 64 frames. A summary word covers 4096 frames (16 MiB).
    // Small address spaces avoid this second level entirely.
    summary: Box<[AtomicU64]>,
    stamp: AtomicU64,
    // Valid until the last hardware bit in this publication drains.
    // A later reuse of the same slot does not name the old allocation.
    round: AtomicU64,
    aliases: AtomicBool,
    // Structural edits consult the root before allowing a slot to be
    // reused. An empty set must not require a scan proportional to mm size.
    present: AtomicBool,
    // Retained borrows can keep valid work after a successful publication.
    // A failed provider, in contrast, must be retried before a new admission.
    retry: AtomicBool,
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
            round: AtomicU64::new(0),
            aliases: AtomicBool::new(false),
            present: AtomicBool::new(false),
            retry: AtomicBool::new(false),
        }
    }
    /// A conservative grant may outlive its mapping. Software fastmem
    /// also needs to renew its writable loans after a successful drain.
    /// Zero denotes a journal without either kind of observer. They opt
    /// in once, under the same admission that excludes a full join.
    pub fn grant_round(&self) -> u64 {
        let round = self.round.load(Relaxed);
        if round != 0 {
            return round;
        }
        self.round
            .compare_exchange(0, 1, Relaxed, Relaxed)
            .err()
            .unwrap_or(1)
    }

    /// An enlarged, clean bitmap keeps the original observers' round.
    pub fn resized(&self, pages: usize) -> Self {
        debug_assert!(!self.pending());
        let next = Self::new(pages);
        next.round.store(self.round.load(Relaxed), Relaxed);
        next
    }
    pub fn still_armed(&self, frame: usize, round: u64) -> bool {
        self.armed(frame) && self.grant_round() == round
    }

    pub fn word_count(&self) -> usize {
        self.words.len()
    }
    pub fn retry_required(&self) -> bool {
        self.retry.load(Relaxed)
    }
    pub fn pending(&self) -> bool {
        self.present.load(Relaxed)
    }
    /// Called after a provider failure with the hardware actors stopped.
    /// A second address of an already published allocation may follow the failed
    /// page. Do not replay it. Software fragments remain independently live.
    pub fn retire_published(&self, mut published: impl FnMut(usize) -> bool) {
        for (word, hardware) in self.hardware.iter().enumerate() {
            let bits = hardware.load(Relaxed);
            let mut check = bits;
            let mut keep = bits;
            while check != 0 {
                let index = check.trailing_zeros() as usize;
                if published(word * 64 + index) {
                    keep &= !(1 << index);
                }
                check &= check - 1;
            }
            if keep != bits {
                hardware.store(keep, Relaxed);
            }
        }
    }
    pub fn stamp(&self) -> u64 {
        self.stamp.load(Relaxed)
    }
    pub fn set_stamp(&self, stamp: u64) {
        if stamp == 0 {
            self.stamp.store(0, Relaxed);
        } else {
            let old = self.stamp.swap(stamp, Relaxed);
            // Even two individually unique sets of grants may refer to
            // the same physical page through different root slots.
            if old != 0 && old != stamp {
                self.require_coalescing();
            }
        }
    }
    pub fn require_coalescing(&self) {
        self.aliases.store(true, Relaxed);
    }
    pub fn may_alias(&self) -> bool {
        self.aliases.load(Relaxed)
    }
    #[inline]
    pub fn has_fragments(&self, frame: usize) -> bool {
        self.words[frame / 64].load(Relaxed) & (1 << (frame % 64)) != 0
    }
    #[inline]
    pub fn armed(&self, frame: usize) -> bool {
        self.hardware[frame / 64].load(Relaxed) & (1 << (frame % 64)) != 0
    }
    #[inline]
    fn first(&self, index: usize) {
        if !self.present.load(Relaxed) {
            self.present.store(true, Relaxed);
        }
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
        if bits != 0 && self.hardware[index].fetch_or(bits, Relaxed) == 0 {
            self.first(index);
        }
    }

    /// The full join already excludes writers to this mm's bitmap. Unlike
    /// live fault publication, harvesting here needs no atomic RMW operations.
    #[inline]
    pub fn arm_joined(&self, frame: usize) {
        let index = frame / 64;
        let bit = 1 << (frame % 64);
        let word = &self.hardware[index];
        let old = word.load(Relaxed);
        word.store(old | bit, Relaxed);
        if old == 0 && !self.present.load(Relaxed) {
            self.present.store(true, Relaxed);
        }
        if old == 0 && !self.summary.is_empty() {
            let summary = &self.summary[index / 64];
            summary.store(summary.load(Relaxed) | 1 << (index % 64), Relaxed);
        }
    }

    /// End an idle round without walking a bitmap, retaining a writer
    /// reference or visiting a page. Full joins exclude all writers.
    pub fn finish_empty(&self) -> bool {
        if self.pending() {
            return false;
        }
        if self.stamp() != 0 {
            self.set_stamp(0);
        }
        self.finish_round();
        true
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
        if self.finish_empty() {
            return Ok(());
        }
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
        if !retain {
            self.present.store(false, Relaxed);
        }
        self.finish_round();
        Ok(())
    }
    fn finish_round(&self) {
        if self.retry_required() {
            self.retry.store(false, Relaxed);
        }
        // An error exits before this point. Keep the unvisited suffix
        // observable on retry. Even a retained join drained all hardware.
        let ambiguous = self.may_alias();
        if ambiguous {
            self.aliases.store(false, Relaxed);
        }
        let round = self.round.load(Relaxed);
        if round != 0 {
            self.round.store(round.wrapping_add(1).max(1), Relaxed);
        }
    }
    #[inline]
    fn commit_word<E>(
        &self,
        index: usize,
        retain: bool,
        publish: &mut impl FnMut(usize, bool) -> Result<(), E>,
    ) -> Result<(), E> {
        let word = &self.words[index];
        let fragments = word.load(Relaxed);
        let hardware = &self.hardware[index];
        let armed = hardware.load(Relaxed);
        let mut pending = fragments | armed;
        if pending == 0 {
            return Ok(());
        }
        // Hardware actors have joined even for retirement. Clear only the
        // successfully published prefix, once per word on either outcome.
        let finish = |remaining| {
            if armed != 0 {
                hardware.store(armed & remaining, Relaxed);
            }
            if !retain && fragments != 0 {
                word.store(fragments & remaining, Relaxed);
            }
        };
        while pending != 0 {
            let offset = pending.trailing_zeros() as usize;
            if let Err(error) = publish(index * 64 + offset, armed & (1 << offset) != 0) {
                // A retry may also harvest a different set of PTEs.
                self.require_coalescing();
                self.retry.store(true, Relaxed);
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
    fn observation_is_lazy_and_advances_only_after_a_successful_join() {
        let journal = DirtyPages::new(65);
        for _ in 0..8 {
            journal.arm_joined(64);
            journal.commit(false, |_, _| Ok::<_, ()>(())).unwrap();
        }
        assert_eq!(journal.round.load(Relaxed), 0);
        let first = journal.grant_round();
        assert_eq!(first, journal.grant_round());
        journal.arm(64);
        assert_eq!(journal.commit(false, |_, _| Err(1)), Err(1));
        assert_eq!(first, journal.grant_round());
        journal.commit(false, |_, _| Ok::<_, ()>(())).unwrap();
        let next = journal.grant_round();
        assert_ne!(first, next);
        let larger = journal.resized(129);
        assert_eq!(larger.grant_round(), next);
        larger.commit(false, |_, _| Ok::<_, ()>(())).unwrap();
        assert_ne!(larger.grant_round(), next);
        larger.round.store(u64::MAX, Relaxed);
        larger.commit(false, |_, _| Ok::<_, ()>(())).unwrap();
        assert_eq!(larger.round.load(Relaxed), 1);
    }
    #[test]
    fn detached_observation_expires_after_retry_even_if_its_slot_is_rearmed() {
        for retain in [false, true] {
            let journal = DirtyPages::new(128);
            journal.arm(1);
            journal.arm(67);
            journal.set_stamp(11);
            journal.set_stamp(11);
            assert!(!journal.may_alias());
            let round = journal.grant_round();
            journal.set_stamp(12);
            assert!(journal.may_alias());
            let failed =
                journal.commit(retain, |root, _| if root == 67 { Err(()) } else { Ok(()) });
            assert!(failed.is_err());
            assert!(journal.may_alias());
            assert!(!journal.still_armed(1, round));
            assert!(journal.still_armed(67, round));
            journal.commit(retain, |_, _| Ok::<_, ()>(())).unwrap();
            assert!(!journal.may_alias());
            journal.arm(67);
            assert!(!journal.still_armed(67, round));
            assert!(journal.still_armed(67, journal.grant_round()));
        }
    }

    #[test]
    fn joined_leaf_scan_rearms_only_registered_writers_and_keeps_other_bits() {
        let mut ptes = [const { AtomicU64::new(0) }; 512];
        let flags = (1 << 63) | 0x1234_5027;
        let dirty = 1 << 6;
        for pte in &mut ptes {
            *pte.get_mut() = flags | dirty;
        }
        let mut mask = [0u64; 8];
        mask[0] = 1 | (1 << 63);
        mask[1] = 1;
        mask[7] = 1 << 63;
        let base = 1 << 40;
        let mut seen = Vec::new();
        let mut scan = || {
            seen.clear();
            let changed = harvest_chunk(base, &mask, |i| take_x86_dirty(&ptes[i]), &mut |va| {
                seen.push((va - base) / 4096);
            });
            (changed, seen.clone())
        };
        assert_eq!(scan(), (true, alloc::vec![0, 63, 64, 511]));
        assert_eq!(ptes[511].load(Relaxed), flags);
        assert_eq!(ptes[1].load(Relaxed), flags | dirty);
        assert_eq!(scan(), (false, Vec::new()));
        ptes[64].fetch_or(dirty, Relaxed);
        assert_eq!(scan(), (true, alloc::vec![64]));
        ptes[0].store(0, Relaxed);
        ptes[511].store(flags & !2, Relaxed);
        assert_eq!(scan(), (false, alloc::vec![0, 511]));
    }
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
        // 4096 only had a hardware grant. Once harvested, it has no
        // software fragments to revisit even under a retained borrow.
        assert_eq!(calls, [1]);
        assert!(!journal.pending());
    }
    #[test]
    fn hardware_retirement_preserves_independent_fragments_after_a_fault() {
        for last in [67, 8194] {
            let journal = DirtyPages::new(last + 1);
            journal.arm(1);
            journal.arm_joined(63);
            journal.arm(64);
            journal.arm_joined(last);
            journal.mark(last, false);
            assert!(!journal.has_fragments(1));
            assert!(journal.has_fragments(last));
            assert_eq!(
                journal.commit(false, |root, _| if root == 63 { Err(5) } else { Ok(()) }),
                Err(5)
            );
            assert!(journal.retry_required());
            journal.retire_published(|root| root == 64 || root == last);
            journal.mark(1, false);
            let mut calls = Vec::new();
            journal
                .commit(false, |root, armed| {
                    calls.push((root, armed, journal.has_fragments(root)));
                    Ok::<_, ()>(())
                })
                .unwrap();
            assert_eq!(
                calls,
                [(1, false, true), (63, true, false), (last, false, true)]
            );
            assert!(!journal.retry_required());
            assert!(!journal.pending());
        }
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
