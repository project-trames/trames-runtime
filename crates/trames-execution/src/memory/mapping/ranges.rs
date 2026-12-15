// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded anonymous VMA metadata. Equal adjacent permissions coalesce.
//! The owner serializes edits and updates translations after preflight.
use super::Permissions;
use core::ops::Range;

#[derive(Clone, Copy)]
struct Area {
    start: u64,
    end: u64,
    rights: Permissions,
}

/// Sorted disjoint intervals. Empty storage is valid when zero-filled.
/// No references to page tables or resident frames survive an edit.
pub struct Ranges<const N: usize> {
    areas: [Area; N],
    len: usize,
}

impl<const N: usize> Default for Ranges<N> {
    fn default() -> Self {
        Self {
            areas: [Area {
                start: 0,
                end: 0,
                rights: Permissions::NONE,
            }; N],
            len: 0,
        }
    }
}

impl<const N: usize> Ranges<N> {
    fn live(&self) -> &[Area] {
        &self.areas[..self.len]
    }

    /// Virtual mappings include reservations with no resident translations.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (Range<u64>, Permissions)> + '_ {
        self.live().iter().map(|a| (a.start..a.end, a.rights))
    }

    /// Sum disjoint mapping lengths, including inaccessible reservations.
    pub fn mapped_bytes(&self) -> u64 {
        self.live().iter().map(|a| a.end - a.start).sum()
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }

    pub fn copy_from(&mut self, src: &Self) {
        self.areas[..src.len].copy_from_slice(src.live());
        self.len = src.len;
    }

    pub fn rights(&self, at: u64) -> Option<Permissions> {
        let areas = self.live();
        let i = areas.partition_point(|a| a.end <= at);
        areas.get(i).filter(|a| a.start <= at).map(|a| a.rights)
    }

    pub fn vacant(&self, r: Range<u64>) -> bool {
        let areas = self.live();
        let i = areas.partition_point(|a| a.end <= r.start);
        areas.get(i).is_none_or(|a| a.start >= r.end)
    }

    pub fn covers(&self, r: Range<u64>) -> bool {
        self.covers_with(r, |_| true)
    }

    pub fn covers_with(&self, r: Range<u64>, accept: impl Fn(Permissions) -> bool) -> bool {
        let areas = self.live();
        let i = areas.partition_point(|a| a.end <= r.start);
        let mut at = r.start;
        for a in &areas[i..] {
            if a.start > at || !accept(a.rights) {
                return false;
            }
            if a.end >= r.end {
                return true;
            }
            at = a.end;
        }
        false
    }

    pub fn top_down(&self, window: Range<u64>, len: u64) -> Option<u64> {
        let mut end = window.end;
        for a in self.live().iter().rev() {
            if a.start >= end {
                continue;
            }
            if a.end <= window.start {
                break;
            }
            let at = end.checked_sub(len)?;
            if at >= a.end {
                return Some(at);
            }
            end = a.start;
        }
        end.checked_sub(len).filter(|&at| at >= window.start)
    }

    /// Replace or unmap a nonempty range. An exhausted table leaves the
    /// original intervals intact, including both possible split tails.
    pub fn replace(&mut self, r: Range<u64>, rights: Option<Permissions>) -> Result<(), u32> {
        if r.is_empty() {
            return Err(22);
        }
        let areas = self.live();
        let mut first = areas.partition_point(|a| a.end <= r.start);
        let mut last = areas.partition_point(|a| a.start < r.end);
        if first > 0 && areas[first - 1].end == r.start && Some(areas[first - 1].rights) == rights {
            first -= 1;
        }
        if last < areas.len() && areas[last].start == r.end && Some(areas[last].rights) == rights {
            last += 1;
        }
        let cut = &areas[first..last];
        let mut start = r.start;
        let mut end = r.end;
        let left = cut
            .first()
            .copied()
            .filter(|a| a.start < start)
            .and_then(|a| {
                if Some(a.rights) == rights {
                    start = a.start;
                    None
                } else {
                    Some(Area { end: start, ..a })
                }
            });
        let right = cut.last().copied().filter(|a| end < a.end).and_then(|a| {
            if Some(a.rights) == rights {
                end = a.end;
                None
            } else {
                Some(Area { start: end, ..a })
            }
        });
        let middle = rights.map(|rights| Area { start, end, rights });
        let pieces = [left, middle, right];
        let count = pieces.iter().flatten().count();
        let len = self.len - cut.len() + count;
        if len > N {
            return Err(12);
        }
        self.areas.copy_within(last..self.len, first + count);
        for (i, area) in pieces.into_iter().flatten().enumerate() {
            self.areas[first + i] = area;
        }
        self.len = len;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_is_checked_after_coalescing_and_before_publication() {
        let mut map = Ranges::<2>::default();
        map.replace(100..200, Some(Permissions::NONE)).unwrap();
        assert_eq!(map.replace(120..130, Some(Permissions::RW)), Err(12));
        assert_eq!(map.rights(120), Some(Permissions::NONE));
        map.replace(120..130, None).unwrap();
        assert_eq!(map.top_down(100..200, 10), Some(120));
        assert_eq!(map.top_down(110..190, 11), None);
        assert!(!map.covers(110..190));
        assert!(map.vacant(120..130));
        map.replace(120..130, Some(Permissions::NONE)).unwrap();
        assert_eq!(map.len, 1);
        map.replace(110..200, Some(Permissions::RW)).unwrap();
        assert!(map.covers(100..200));
        let mut child = Ranges::default();
        child.copy_from(&map);
        child.clear();
        assert!(child.vacant(100..200));
        assert_eq!(map.rights(199), Some(Permissions::RW));
    }

    #[test]
    fn interval_edits_match_a_dense_reference() {
        let mut map = Ranges::<64>::default();
        let mut dense = [None; 64];
        let mut seed = 31_u32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 16) as usize
        };
        for _ in 0..4096 {
            let i = next() % 64;
            let j = i + 1 + next() % (64 - i);
            let r = i as u64..j as u64;
            assert_eq!(
                map.covers(r.clone()),
                dense[i..j].iter().all(Option::is_some)
            );
            assert_eq!(
                map.vacant(r.clone()),
                dense[i..j].iter().all(Option::is_none)
            );
            let p = [
                None,
                Some(Permissions::NONE),
                Some(Permissions::RW),
                Some(Permissions::RX),
            ][next() % 4];
            map.replace(r, p).unwrap();
            dense[i..j].fill(p);
            assert_eq!(map.mapped_bytes(), dense.iter().flatten().count() as u64);
            assert!(map
                .live()
                .windows(2)
                .all(|a| a[0].end < a[1].start
                    || a[0].end == a[1].start && a[0].rights != a[1].rights));
            for (at, &v) in dense.iter().enumerate() {
                assert_eq!(map.rights(at as u64), v);
            }
            let n = next() % 64 + 1;
            assert_eq!(
                map.top_down(0..64, n as u64),
                dense
                    .windows(n)
                    .rposition(|w| w.iter().all(Option::is_none))
                    .map(|v| v as u64)
            );
        }
    }
}
