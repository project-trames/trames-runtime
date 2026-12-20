// SPDX-License-Identifier: GPL-3.0-or-later
//! Joined mapping changes. The journal contains half-open byte intervals.
//! An unavailable journal requires revalidation, an empty one requires none.
extern crate alloc;
use alloc::{borrow::Cow, vec::Vec};
use core::ops::Range;

/// Sort once and coalesce overlapping or adjacent ranges in place.
pub fn merge_ranges(ranges: &mut Vec<Range<u64>>) {
    ranges.retain(|r| !r.is_empty());
    ranges.sort_unstable_by_key(|r| r.start);
    ranges.dedup_by(|next, previous| {
        if next.start > previous.end {
            return false;
        }
        previous.end = previous.end.max(next.end);
        true
    });
}

/// The joined table owner's refresh obligation. An expired interval log
/// permits skipping only installed blocks with no edits since validation.
/// Independent writers always need a full refresh if exact ranges are lost.
#[derive(Debug, PartialEq, Eq)]
pub enum TableRefresh {
    All,
    Ranges(Vec<Range<u64>>),
    Expired { since: u64 },
}
impl TableRefresh {
    pub fn ranges(&self) -> Option<&[Range<u64>]> {
        match self {
            Self::Ranges(ranges) => Some(ranges),
            _ => None,
        }
    }

    pub fn needs_check(&self, last_edit: u64) -> bool {
        !matches!(self, Self::Expired { since } if last_edit <= *since)
    }
}

/// A normalized journal, borrowed when the owner already merged the changes.
pub struct MappingChanges<'a>(Option<Cow<'a, [Range<u64>]>>);

impl<'a> MappingChanges<'a> {
    pub fn new(changes: Option<&'a [Range<u64>]>) -> Self {
        Self(changes.map(|ranges| {
            if ranges.iter().all(|r| !r.is_empty())
                && ranges.windows(2).all(|pair| pair[0].end < pair[1].start)
            {
                Cow::Borrowed(ranges)
            } else {
                let mut owned = ranges.to_vec();
                merge_ranges(&mut owned);
                Cow::Owned(owned)
            }
        }))
    }

    /// Round outward before coalescing. Several disjoint guest pages may
    /// revoke the same host mapping. Never enumerate the holes in a VMA.
    pub fn aligned(
        ranges: impl Iterator<Item = Range<u64>>,
        granule: u64,
        limit: u64,
    ) -> Vec<Range<u64>> {
        assert!(granule.is_power_of_two() && limit.is_multiple_of(granule));
        let mut result = ranges
            .filter_map(|r| {
                let end = r.end.min(limit);
                (r.start < end).then(|| (r.start & !(granule - 1))..end.div_ceil(granule) * granule)
            })
            .collect();
        merge_ranges(&mut result);
        result
    }

    /// Joined edits usually touch one shard. Probe those blocks directly.
    /// For edits spanning more than a pass over the shards, the caller visits
    /// installed blocks instead. The two paths have identical coverage.
    pub fn direct_blocks(
        &self,
        block: u64,
        limit: usize,
    ) -> Option<impl Iterator<Item = u64> + '_> {
        let ranges = self.0.as_deref()?;
        let mut previous = None;
        let mut left = limit as u64;
        for range in ranges {
            let first = range.start / block;
            let last = (range.end - 1) / block;
            left = left.checked_sub(last - first + u64::from(Some(first) != previous))?;
            previous = Some(last);
        }
        let mut last = None;
        Some(
            ranges
                .iter()
                .flat_map(move |r| r.start / block..=(r.end - 1) / block)
                .filter(move |&key| last.replace(key) != Some(key)),
        )
    }

    pub fn intersects(&self, base: u64, block: u64) -> bool {
        self.0.as_deref().is_none_or(|ranges| {
            let i = ranges.partition_point(|r| r.end <= base);
            ranges.get(i).is_some_and(|r| r.start < base + block)
        })
    }

    /// Return each cached block in this interleaved table shard at most
    /// once. Probe small edits directly. For large edits visit only existing
    /// keys, even if the journal spans the entire guest virtual address space.
    pub fn block_keys(
        &self,
        block: u64,
        shard: usize,
        shards: usize,
        cached: impl ExactSizeIterator<Item = u64>,
        mut contains: impl FnMut(u64) -> bool,
    ) -> Vec<u64> {
        debug_assert!(shards.is_power_of_two() && shard < shards);
        if cached.len() == 0 {
            return Vec::new();
        }
        let mut keys = Vec::new();
        if let Some(ranges) = self.0.as_deref() {
            let mut probes = 0u64;
            let stripes = || {
                ranges.iter().filter_map(|range| {
                    let first = range.start / block;
                    let last = (range.end - 1) / block;
                    let skip = (shard as u64).wrapping_sub(first) & (shards as u64 - 1);
                    (skip <= last - first).then(|| (first + skip, last))
                })
            };
            for (first, last) in stripes() {
                probes += 1 + (last - first) / shards as u64;
                if probes > cached.len() as u64 {
                    break;
                }
            }
            if probes <= cached.len() as u64 {
                let mut previous = None;
                for (first, last) in stripes() {
                    for key in (first..=last).step_by(shards) {
                        if previous != Some(key) && contains(key) {
                            keys.push(key);
                        }
                        previous = Some(key);
                    }
                }
                return keys;
            }
            keys.extend(cached.filter(|&key| self.intersects(key * block, block)));
        } else {
            keys.extend(cached);
        }
        keys.sort_unstable();
        keys
    }

    /// Clip the union to one block. An expired journal selects the whole block.
    pub fn intersections(&self, base: u64, block: u64) -> impl Iterator<Item = Range<u64>> + '_ {
        let end = base + block;
        let all = self.0.is_none().then_some(base..end);
        let ranges = self.0.as_deref().unwrap_or_default();
        let first = ranges.partition_point(|r| r.end <= base);
        let overlap = ranges[first..]
            .iter()
            .take_while(move |r| r.start < end)
            .map(move |r| r.start.max(base)..r.end.min(end));
        all.into_iter().chain(overlap)
    }

    /// Select precisely the leaf bases in the union, without a journal scan
    /// for each of the 512 possible leaves. Mapping edits are page aligned.
    pub fn leaves(&self, base: u64, block: u64, page: u64) -> impl Iterator<Item = usize> + '_ {
        self.intersections(base, block).flat_map(move |range| {
            let start = (range.start - base).div_ceil(page);
            let end = (range.end - base).div_ceil(page);
            start as usize..end as usize
        })
    }

    pub fn covers(&self, base: u64, block: u64) -> bool {
        self.0.as_deref().is_none_or(|ranges| {
            let first = ranges.partition_point(|r| r.end <= base);
            ranges
                .get(first)
                .is_some_and(|r| r.start <= base && r.end >= base + block)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    const PAGE: u64 = 4096;
    const BLOCK: u64 = 512 * PAGE;
    #[test]
    fn unavailable_empty_overlapping_and_sparse_journals_match_a_linear_scan() {
        let edits = [
            9 * BLOCK..9 * BLOCK + PAGE,
            0..0,
            BLOCK - PAGE..BLOCK + 2 * PAGE,
            BLOCK..BLOCK + PAGE,
            2 * PAGE..4 * PAGE,
            PAGE..2 * PAGE,
            9 * BLOCK + 3 * PAGE..10 * BLOCK,
        ];
        let huge = PAGE..1 << 47;
        let cached = [129, 9, 0, 1, 17, 130];
        for ranges in [
            None,
            Some(&[][..]),
            Some(edits.as_slice()),
            Some(core::slice::from_ref(&huge)),
        ] {
            let delta = MappingChanges::new(ranges);
            for n in [1, 2, 8, 64] {
                for shard in 0..n {
                    let keys: Vec<_> = cached
                        .iter()
                        .copied()
                        .filter(|k| (*k as usize) % n == shard)
                        .collect();
                    let got = delta
                        .block_keys(BLOCK, shard, n, keys.iter().copied(), |k| keys.contains(&k));
                    let mut expected = Vec::new();
                    for &key in &keys {
                        let base = key * BLOCK;
                        let indices: Vec<_> = (0..512)
                            .filter(|&i| {
                                ranges.is_none_or(|rs| {
                                    rs.iter().any(|r| r.contains(&(base + i as u64 * PAGE)))
                                })
                            })
                            .collect();
                        assert_eq!(delta.leaves(base, BLOCK, PAGE).collect::<Vec<_>>(), indices);
                        assert_eq!(delta.covers(base, BLOCK), indices.len() == 512);
                        if !indices.is_empty() {
                            expected.push(key)
                        }
                    }
                    expected.sort_unstable();
                    assert_eq!(got, expected);
                }
            }
        }
    }

    #[test]
    fn sparse_edits_probe_only_the_touched_shard_and_never_scan_the_cache() {
        let edits = [
            PAGE..2 * PAGE,
            7 * PAGE..8 * PAGE,
            BLOCK - PAGE..BLOCK + PAGE,
        ];
        let delta = MappingChanges::new(Some(&edits));
        for shard in 0..64 {
            let keys = (0..64).map(|_| panic!("walked the resident table"));
            let mut probes = 0;
            let keys = delta.block_keys(BLOCK, shard, 64, keys, |key| {
                assert_eq!(key, shard as u64);
                probes += 1;
                true
            });
            assert_eq!(probes, usize::from(shard < 2));
            assert_eq!(keys.len(), probes);
        }
        assert_eq!(
            delta.leaves(0, BLOCK, PAGE).collect::<Vec<_>>(),
            [1, 7, 511]
        );
        assert_eq!(
            delta.intersections(BLOCK, BLOCK).next(),
            Some(BLOCK..BLOCK + PAGE)
        );
    }

    #[test]
    fn align_before_merging_and_clip_before_rounding() {
        let changes = [
            8 * PAGE..u64::MAX,
            3 * PAGE..4 * PAGE,
            PAGE..2 * PAGE,
            9 * PAGE..10 * PAGE,
            u64::MAX..u64::MAX,
        ];
        assert_eq!(
            MappingChanges::aligned(changes.into_iter(), 4 * PAGE, 12 * PAGE),
            vec![0..4 * PAGE, 8 * PAGE..12 * PAGE]
        );
    }
}
