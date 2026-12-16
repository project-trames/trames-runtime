// SPDX-License-Identifier: GPL-3.0-or-later
//! Compact half-open ranges used by VMA ownership, policy and view publication.
//! No per-page allocation, host locks or page access.
mod index;
use alloc::vec::Vec;
pub use index::{Index, Ordered};
#[cfg(feature = "hosted")]
type Runs<T> = alloc::collections::BTreeMap<u64, T>;
#[cfg(not(feature = "hosted"))]
type Runs<T> = Index<T>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ranges(Runs<u64>);
impl Ranges {
    pub fn spans(&self) -> &Runs<u64> {
        &self.0
    }
    pub fn end_at(&self, address: u64) -> Option<u64> {
        self.0
            .range(..=address)
            .next_back()
            .and_then(|(_, &end)| (address < end).then_some(end))
    }

    pub fn pieces(&self, start: u64, end: u64) -> impl Iterator<Item = (u64, u64)> + '_ {
        let first = self.0.range(..start).next_back().into_iter();
        first
            .chain(self.0.range(start..end))
            .filter_map(move |(&a, &b)| {
                let piece = (start.max(a), end.min(b));
                (piece.0 < piece.1).then_some(piece)
            })
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn contains(&self, address: u64) -> bool {
        self.end_at(address).is_some()
    }
    pub fn remove(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        if let Some((&a, &b)) = self.0.range(..start).next_back() {
            if b > start {
                self.0.insert(a, start);
                if b > end {
                    self.0.insert(end, b);
                    return;
                }
            }
        }
        while let Some((&a, &b)) = self.0.range(start..end).next() {
            self.0.remove(&a);
            if b > end {
                self.0.insert(end, b);
                break;
            }
        }
    }
    pub fn insert(&mut self, mut start: u64, mut end: u64) {
        if start >= end {
            return;
        }
        if let Some((&a, &b)) = self.0.range(..=start).next_back() {
            if b >= start {
                if b >= end {
                    return;
                }
                start = a;
            }
        }
        while let Some((&a, &b)) = self.0.range(start..=end).next() {
            self.0.remove(&a);
            end = end.max(b);
        }
        self.0.insert(start, end);
    }

    /// Apply only edited spans of the original index to a retained reader.
    /// Edits can overlap, cancel, join neighbours or split an old interval.
    pub fn refresh(&mut self, source: &Self, changes: &mut Self) {
        for (&a, &b) in &core::mem::take(&mut changes.0) {
            self.remove(a, b);
            for (lo, hi) in source.pieces(a, b) {
                self.insert(lo, hi);
            }
        }
    }
}

/// Disjoint runs with identical adjacent attributes coalesced.
#[derive(Clone)]
pub struct Regions<P> {
    ranges: Runs<(u64, P)>,
    virtual_bytes: u64,
}
impl<P> Default for Regions<P> {
    fn default() -> Self {
        Self {
            ranges: Runs::default(),
            virtual_bytes: 0,
        }
    }
}
impl<P: Copy + Eq> Regions<P> {
    pub fn regions(&self) -> Vec<(u64, u64, P)> {
        self.iter().collect()
    }
    pub fn overlapping(&self, start: u64, end: u64) -> impl Iterator<Item = (u64, u64, P)> + '_ {
        let first = self
            .ranges
            .range(..=start)
            .next_back()
            .filter(|(_, (stop, _))| *stop > start)
            .map_or(start, |(&a, _)| a);
        self.ranges.range(first..end).map(|(&a, &(b, p))| (a, b, p))
    }
    pub fn bounds(&self) -> Option<(u64, u64)> {
        let (&start, _) = self.ranges.first_key_value()?;
        let (_, &(end, _)) = self.ranges.last_key_value()?;
        Some((start, end))
    }
    pub fn bytes(&self) -> u64 {
        self.virtual_bytes
    }
    pub fn count(&self) -> usize {
        self.ranges.len()
    }
    pub fn iter(&self) -> impl Iterator<Item = (u64, u64, P)> + '_ {
        self.ranges.iter().map(|(&a, &(b, p))| (a, b, p))
    }
    /// The nearest run beginning before the address, even across a hole.
    pub fn preceding(&self, address: u64) -> Option<(u64, u64, P)> {
        self.ranges
            .range(..address)
            .next_back()
            .map(|(&a, &(b, p))| (a, b, p))
    }
    pub fn vacant(&self, range: core::ops::Range<u64>) -> bool {
        self.preceding(range.end)
            .is_none_or(|(_, end, _)| end <= range.start)
    }
    pub fn covers_with(&self, range: core::ops::Range<u64>, accept: impl Fn(P) -> bool) -> bool {
        let mut cursor = range.start;
        for (start, end, rights) in self.overlapping(range.start, range.end) {
            if start > cursor || !accept(rights) {
                return false;
            }
            cursor = end;
        }
        cursor >= range.end
    }
    pub fn covers(&self, range: core::ops::Range<u64>) -> bool {
        self.covers_with(range, |_| true)
    }
    /// Find the highest complete gap inside the caller's address window.
    pub fn top_down(&self, window: core::ops::Range<u64>, len: u64) -> Option<u64> {
        let mut end = window.end;
        for (&start, &(stop, _)) in self.ranges.range(..end).rev() {
            if stop <= window.start {
                break;
            }
            let base = end.checked_sub(len)?;
            if base >= stop {
                return Some(base);
            }
            end = start;
        }
        end.checked_sub(len).filter(|&base| base >= window.start)
    }
    pub fn covered(&self, start: u64, end: u64) -> u64 {
        if start >= end {
            return 0;
        }
        self.overlapping(start, end)
            .map(|(a, b, _)| b.min(end) - a.max(start))
            .sum()
    }
    pub fn at(&self, address: u64) -> Option<P> {
        self.ranges
            .range(..=address)
            .next_back()
            .and_then(|(_, &(b, p))| (address < b).then_some(p))
    }
    /// Count the runs after a sorted set of non-overlapping edits. Only starts
    /// inside an edit and at its right edge can change. Adjacent edits share
    /// that boundary. Do not allocate another copy of a nearly full mm.
    pub fn projected_count(&self, edits: &[(u64, u64, Option<P>)]) -> usize {
        let mut count = self.count();
        let mut previous_end = 0;
        let mut previous = None;
        for (index, &(start, end, value)) in edits.iter().enumerate() {
            assert!(previous_end <= start && start < end);
            let left = if previous_end == start {
                previous
            } else {
                self.at(start - 1)
            };
            count -= self.ranges.range(start..end).count();
            count += usize::from(value.is_some() && value != left);
            if edits.get(index + 1).is_none_or(|e| e.0 != end) {
                count -= usize::from(self.ranges.contains_key(&end));
                let right = self.at(end);
                count += usize::from(right.is_some() && right != value);
            }
            previous_end = end;
            previous = value;
        }
        count
    }
    fn insert(&mut self, mut start: u64, mut end: u64, permissions: P) {
        if let Some((&a, &(b, p))) = self.ranges.range(..start).next_back() {
            if b == start && p == permissions {
                self.ranges.remove(&a);
                self.virtual_bytes -= b - a;
                start = a;
            }
        }
        if let Some(&(b, p)) = self.ranges.get(&end) {
            if p == permissions {
                self.ranges.remove(&end);
                self.virtual_bytes -= b - end;
                end = b;
            }
        }
        self.virtual_bytes += end - start;
        self.ranges.insert(start, (end, permissions));
    }
    pub fn replace(&mut self, start: u64, end: u64, permissions: Option<P>) {
        assert!(start < end);
        // At most the two boundary fragments survive; all interior entries are
        // genuinely overlapped by this edit. Unrelated VMAs are never copied.
        let mut cursor = self
            .ranges
            .range(..=start)
            .next_back()
            .filter(|(_, (stop, _))| *stop > start)
            .map_or(start, |(&a, _)| a);
        let mut left = None;
        let mut right = None;
        while let Some((&a, &(b, p))) = self.ranges.range(cursor..end).next() {
            self.ranges.remove(&a);
            self.virtual_bytes -= b - a;
            if a < start {
                left = Some((a, start, p));
            }
            if b > end {
                right = Some((end, b, p));
            }
            cursor = b;
            if cursor >= end {
                break;
            }
        }
        for (a, b, p) in left
            .into_iter()
            .chain(permissions.map(|p| (start, end, p)))
            .chain(right)
        {
            self.insert(a, b, p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn final_count_includes_both_boundaries_for_single_and_paired_edits() {
        for encoding in 0..81 {
            let mut source = Regions::default();
            let mut bits = encoding;
            for a in 0..4 {
                let value = bits % 3;
                if value > 0 {
                    source.replace(a, a + 1, Some(value));
                }
                bits /= 3;
            }
            for a in 0..4 {
                for b in a + 1..=4 {
                    for p in [None, Some(1), Some(2)] {
                        let mut result = source.clone();
                        result.replace(a, b, p);
                        assert_eq!(source.projected_count(&[(a, b, p)]), result.count());
                        assert_eq!(
                            result.bytes(),
                            source.bytes() - source.covered(a, b)
                                + if p.is_some() { b - a } else { 0 }
                        );
                        for c in b..5 {
                            for q in [None, Some(1), Some(2)] {
                                let mut both = result.clone();
                                both.replace(c, 5, q);
                                assert_eq!(
                                    source.projected_count(&[(a, b, p), (c, 5, q)]),
                                    both.count()
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn retained_copy_applies_overlapping_edits_without_disturbing_unrelated_ranges() {
        let mut original = Ranges::default();
        let mut pending = Ranges::default();
        let mut retained = Ranges::default();
        let mut expected = [false; 64];
        let mut seed = 53u32;
        for i in 0..4096 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let a = u64::from(seed >> 26);
            let b = (a + 1 + u64::from((seed >> 16) & 15)).min(64);
            let insert = seed & 8 != 0;
            if insert {
                original.insert(a, b);
            } else {
                original.remove(a, b);
            }
            expected[a as usize..b as usize].fill(insert);
            pending.insert(a, b);
            if i % 7 == 0 || i == 4095 {
                retained.refresh(&original, &mut pending);
                assert_eq!(retained, original);
                assert!(pending.is_empty());
                for (addr, present) in expected.iter().enumerate() {
                    assert_eq!(retained.contains(addr as u64), *present);
                }
            }
        }
    }
}
