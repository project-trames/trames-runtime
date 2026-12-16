// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux VMA ownership independent of page tables and backing providers.
//! The caller owns the mm throughout admission and publication.
pub use crate::{region_layout::RegionLayout, MapCount};
use crate::{
    region_layout::{Mapping, Origin},
    Permissions, PAGE_SIZE,
};
use core::ops::Range;
use trames_shared::intervals::Regions;

mod limits;
pub use limits::MemoryPolicy;

pub const GUARD: u64 = 256 * PAGE_SIZE;

/// setup_arg_pages expands the argument VMA by up to another 128 KiB.
/// Existing argument pages survive a low or unaligned soft limit.
pub fn initial_stack(top: u64, sp: u64, soft: u64) -> Range<u64> {
    let first = sp & !(PAGE_SIZE - 1);
    let budget = soft & !(PAGE_SIZE - 1);
    first
        .saturating_sub(131072)
        .max(first.min(top.saturating_sub(budget)))..top
}

#[derive(Clone, Copy)]
pub enum Change {
    Anonymous(Permissions),
    /// Distinct backing owned by the page provider, even if rights match.
    Backed(Permissions),
    Protect(Permissions),
    Unmap,
}

impl Mapping {
    pub(super) fn stack(start: u64, end: u64) -> Self {
        Self {
            origin: Origin::Stack,
            offset: start,
            ..Self::private(end)
        }
    }
}

impl RegionLayout {
    pub fn regions(&self) -> &Regions<Permissions> {
        &self.index
    }
    /// RLIMIT_AS counts all owned pages, even PROT_NONE. A fixed mapping
    /// replaces only the covered portion of its destination. Check and count
    /// against a single layout snapshot without building a complete map.
    pub fn admits_growth(&self, limit: u64, len: u64, replace: Option<u64>) -> bool {
        if limit == u64::MAX || len == 0 {
            return true;
        }
        let removed = replace.map_or(0, |start| {
            self.index.covered(start, start.saturating_add(len))
        });
        (self.index.bytes() - removed)
            .checked_add(len)
            .is_some_and(|bytes| bytes <= limit)
    }
    pub fn change(&mut self, range: Range<u64>, change: Change, limit: usize) -> Result<(), u32> {
        if range.is_empty() {
            return Err(22);
        }
        let Range { start, end } = range;
        let rights = match change {
            Change::Unmap => None,
            Change::Protect(p) => {
                if !self.index.covers(start..end) {
                    return Err(12);
                }
                Some(p)
            }
            Change::Anonymous(p) | Change::Backed(p) => Some(p),
        };
        let edit = |origins: &mut crate::region_layout::Mappings| match change {
            Change::Protect(_) => (),
            Change::Backed(_) => origins.insert(
                start,
                Mapping {
                    origin: Origin::Other,
                    ..Mapping::private(end)
                },
            ),
            Change::Unmap | Change::Anonymous(_) => origins.remove(start, end),
        };
        if !self.admits(limit, &[(start, end, rights)], 1, edit) {
            return Err(12);
        }
        edit(&mut self.origins);
        self.index.replace(start, end, rights);
        Ok(())
    }
    pub fn install_stack(&mut self, range: Range<u64>) {
        self.index
            .replace(range.start, range.end, Some(Permissions::RW));
        self.origins
            .insert(range.start, Mapping::stack(range.start, range.end));
    }
    pub fn stack_at(&self, address: u64) -> Option<Range<u64>> {
        let (&base, m) = self.origins.spans().range(..=address).next_back()?;
        (address < m.end && m.origin == Origin::Stack).then_some(base..m.end)
    }
    /// A real hole immediately below a grow-down VMA. Only its predecessor
    /// contributes a guard gap. A PROT_NONE reservation still owns its bytes.
    pub fn expansion(
        &self,
        address: u64,
        soft: u64,
        space: u64,
    ) -> Option<(Range<u64>, Permissions)> {
        let start = address & !(PAGE_SIZE - 1);
        let (base, stop, p) = self.index.overlapping(start, u64::MAX).next()?;
        if base <= start {
            return None;
        }
        let stack = self.stack_at(base)?;
        if stop.min(stack.end) - start > soft || !self.admits_growth(space, base - start, None) {
            return None;
        }
        if let Some((_, end, prior)) = self.index.preceding(start) {
            if prior != Permissions::NONE && start - end < GUARD && self.stack_at(end - 1).is_none()
            {
                return None;
            }
        }
        Some((start..base, p))
    }
    /// Extend only the bottom run. The original upper pieces may have
    /// different permissions or names after mprotect or anonymous naming.
    pub(super) fn extend_origin(&mut self, range: Range<u64>) {
        let mut m = self
            .origins
            .spans()
            .get(&range.end)
            .expect("grow-down VMA")
            .clone();
        m.end = range.end;
        m.offset = range.start;
        self.origins.insert(range.start, m);
    }
    pub fn grow_stack(&mut self, address: u64, soft: u64, space: u64) -> Option<Permissions> {
        let (range, p) = self.expansion(address, soft, space)?;
        self.index.replace(range.start, range.end, Some(p));
        self.extend_origin(range);
        Some(p)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::Permissions;
    fn put(
        map: &mut RegionLayout,
        range: Range<u64>,
        p: Option<Permissions>,
        limit: usize,
    ) -> Result<(), u32> {
        let change = p.map_or(Change::Unmap, Change::Anonymous);
        map.change(range, change, limit)
    }

    #[test]
    fn capacity_is_checked_after_coalescing_and_before_publication() {
        let mut map = RegionLayout::default();
        put(&mut map, 100..200, Some(Permissions::NONE), 2).unwrap();
        assert_eq!(put(&mut map, 120..130, Some(Permissions::RW), 2), Err(12));
        assert_eq!(map.regions().at(120), Some(Permissions::NONE));
        put(&mut map, 120..130, None, 2).unwrap();
        assert_eq!(map.regions().top_down(100..200, 10), Some(120));
        assert_eq!(map.regions().top_down(110..190, 11), None);
        assert!(!map.regions().covers(110..190));
        assert!(map.regions().vacant(120..130));
        put(&mut map, 120..130, Some(Permissions::NONE), 2).unwrap();
        assert_eq!(map.regions().count(), 1);
        put(&mut map, 110..200, Some(Permissions::RW), 2).unwrap();
        assert!(map.regions().covers(100..200));
        let mut child = map.clone();
        put(&mut child, 100..200, None, 0).unwrap();
        assert!(child.regions().vacant(100..200));
        assert_eq!(map.regions().at(199), Some(Permissions::RW));
    }

    #[test]
    fn interval_edits_match_a_dense_reference() {
        let mut map = RegionLayout::default();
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
                map.regions().covers(r.clone()),
                dense[i..j].iter().all(Option::is_some)
            );
            assert_eq!(
                map.regions().vacant(r.clone()),
                dense[i..j].iter().all(Option::is_none)
            );
            let p = [
                None,
                Some(Permissions::NONE),
                Some(Permissions::RW),
                Some(Permissions::RX),
            ][next() % 4];
            put(&mut map, r, p, 64).unwrap();
            dense[i..j].fill(p);
            assert_eq!(map.regions().bytes(), dense.iter().flatten().count() as u64);
            assert!(map
                .regions()
                .regions()
                .windows(2)
                .all(|a| a[0].1 < a[1].0 || a[0].1 == a[1].0 && a[0].2 != a[1].2));
            for (at, &v) in dense.iter().enumerate() {
                assert_eq!(map.regions().at(at as u64), v);
            }
            let n = next() % 64 + 1;
            assert_eq!(
                map.regions().top_down(0..64, n as u64),
                dense
                    .windows(n)
                    .rposition(|w| w.iter().all(Option::is_none))
                    .map(|v| v as u64)
            );
        }
    }
}
