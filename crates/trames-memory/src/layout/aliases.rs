// SPDX-License-Identifier: GPL-3.0-or-later
//! Reverse mappings for one mm and inode. Coordinates are file bytes.
//! Adjacent pages with the same set of VA displacements share a run.
//! A mutation outside the mapped spans visits no virtual aliases.
use super::*;
use trames_shared::intervals::Ranges;

// Sparse files often have only one displacement per extent. Keep the
// usual few sorted within the leaf. Larger sets retain logarithmic edits
// and cheap snapshots. Canonical order makes adjacent runs mergeable.
const INLINE: usize = 3;
#[derive(Clone, PartialEq, Eq)]
enum Owners {
    Inline([u64; INLINE], u8),
    Many(Index<()>),
}
impl Owners {
    fn one(d: u64) -> Self {
        let mut entries = [0; INLINE];
        entries[0] = d;
        Self::Inline(entries, 1)
    }
    fn is_empty(&self) -> bool {
        matches!(self, Self::Inline(_, 0))
    }
    fn contains(&self, d: u64) -> bool {
        match self {
            Self::Inline(a, n) => a[..*n as usize].contains(&d),
            Self::Many(set) => set.contains_key(&d),
        }
    }
    fn insert_spare(&mut self, d: u64) -> bool {
        let Self::Inline(a, n) = self else {
            return false;
        };
        let len = *n as usize;
        let Err(at) = a[..len].binary_search(&d) else {
            return true;
        };
        if len == a.len() {
            return false;
        }
        a.copy_within(at..len, at + 1);
        a[at] = d;
        *n += 1;
        true
    }
    fn insert(&mut self, d: u64) {
        if self.insert_spare(d) {
            return;
        }
        if let Self::Inline(a, _) = self {
            let mut set = Index::default();
            for key in *a {
                set.insert(key, ());
            }
            *self = Self::Many(set);
        }
        let Self::Many(set) = self else {
            unreachable!()
        };
        set.insert(d, ());
    }
    fn remove(&mut self, d: u64) -> bool {
        match self {
            Self::Inline(a, n) => {
                let len = *n as usize;
                let Ok(at) = a[..len].binary_search(&d) else {
                    return false;
                };
                a.copy_within(at + 1..len, at);
                a[len - 1] = 0;
                *n -= 1;
            }
            Self::Many(set) => {
                if set.remove(&d).is_none() {
                    return false;
                }
                if set.len() == INLINE {
                    let mut a = [0; INLINE];
                    for (slot, key) in a.iter_mut().zip(set.keys()) {
                        *slot = *key
                    }
                    *self = Self::Inline(a, INLINE as u8);
                }
            }
        }
        true
    }
    fn withdraw(&self, start: u64, end: u64, out: &mut Vec<Range<u64>>) {
        let span = |d: &u64| start.wrapping_add(*d)..end.wrapping_add(*d);
        match self {
            Self::Inline(a, n) => out.extend(a[..*n as usize].iter().map(span)),
            Self::Many(set) => out.extend(set.keys().map(span)),
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Aliases {
    // The current linear mapping is a complete reverse mapping by itself.
    // Readers see it immediately. Partition by file offset only when a
    // different run arrives or a structural edit needs the owner sets.
    linear: Option<(Range<u64>, u64)>,
    runs: Index<(u64, Owners)>,
    // Providers without a file position cannot promise disjoint changes.
    unpositioned: Ranges,
    // Old translations and dirty writes can outlive VA reuse. Keep file
    // offsets only, never the old VA in the active reverse index.
    retiring: Ranges,
}
impl Aliases {
    pub(super) fn intersects(&self, bytes: &Range<u64>) -> bool {
        self.linear.as_ref().is_some_and(|(span, _)| {
            !bytes.is_empty() && span.start < bytes.end && bytes.start < span.end
        }) || !self.unpositioned.is_empty()
            || (!bytes.is_empty()
                && self
                    .retiring
                    .pieces(bytes.start, bytes.end)
                    .next()
                    .is_some())
            || (!bytes.is_empty()
                && self
                    .runs
                    .range(..bytes.end)
                    .next_back()
                    .is_some_and(|(_, (end, _))| *end > bytes.start))
    }
    pub(super) fn empty(&self) -> bool {
        self.linear.is_none()
            && self.runs.is_empty()
            && self.unpositioned.is_empty()
            && self.retiring.is_empty()
    }
    #[cfg(test)]
    pub(super) fn covers(&self, va: u64, at: Option<u64>) -> bool {
        self.covers_range(va, at, PAGE_SIZE)
    }
    pub(super) fn covers_range(&self, va: u64, at: Option<u64>, len: u64) -> bool {
        let Some(at) = at else {
            return len == PAGE_SIZE && self.unpositioned.contains(va);
        };
        self.linear.as_ref().is_some_and(|(span, delta)| {
            span.contains(&at)
                && span.end >= at.saturating_add(len)
                && *delta == va.wrapping_sub(at)
        }) || self
            .runs
            .range(..=at)
            .next_back()
            .is_some_and(|(_, (end, aliases))| {
                *end >= at.saturating_add(len) && aliases.contains(va.wrapping_sub(at))
            })
    }
    fn split(&mut self, at: u64) {
        let Some((&start, (end, aliases))) = self.runs.range(..at).next_back() else {
            return;
        };
        if *end > at {
            let tail = (*end, aliases.clone());
            self.runs.get_mut(&start).unwrap().0 = at;
            self.runs.insert(at, tail);
        }
    }
    fn merge(&mut self, at: u64) {
        let Some((end, aliases)) = self.runs.get(&at) else {
            return;
        };
        let Some((&prev, (stop, before))) = self.runs.range(..at).next_back() else {
            return;
        };
        if *stop == at && before == aliases {
            let end = *end;
            self.runs.remove(&at);
            self.runs.get_mut(&prev).unwrap().0 = end;
        }
    }
    pub(super) fn add(&mut self, va: u64, at: Option<u64>) {
        self.add_range(va, at, PAGE_SIZE)
    }
    pub(super) fn add_range(&mut self, va: u64, at: Option<u64>, len: u64) {
        if self.covers_range(va, at, len) {
            return;
        }
        let Some(at) = at else {
            self.unpositioned.insert(va, va + PAGE_SIZE);
            return;
        };
        if !self.extend(va, at, len) {
            self.partition();
            self.linear = Some((at..at.saturating_add(len), va.wrapping_sub(at)));
        }
    }
    // No allocation, destruction or provider calls under the layout gate.
    pub(super) fn extend(&mut self, va: u64, at: u64, len: u64) -> bool {
        let Some((span, delta)) = &mut self.linear else {
            return false;
        };
        let next = va.wrapping_sub(at);
        let end = at.saturating_add(len);
        if *delta == next && end >= span.start && at <= span.end {
            span.start = span.start.min(at);
            span.end = span.end.max(end);
            return true;
        }
        // Flush the previous span in place only when no split or merge
        // is needed. An edit that may allocate uses partition() instead.
        let prev = self.runs.range(..span.end).next_back();
        let same = prev.is_some_and(|(&s, (e, _))| s == span.start && *e == span.end);
        if self.runs.contains_key(&span.end) {
            return false;
        }
        if same {
            if self
                .runs
                .range(..span.start)
                .next_back()
                .is_some_and(|(_, (e, _))| *e == span.start)
                || !self
                    .runs
                    .get_unique_mut(&span.start)
                    .is_some_and(|(_, owners)| owners.insert_spare(*delta))
            {
                return false;
            }
        } else if prev.is_some_and(|(_, (e, _))| *e >= span.start)
            || self
                .runs
                .insert_spare(span.start, || (span.end, Owners::one(*delta)))
                .is_none()
        {
            return false;
        }
        *span = at..end;
        *delta = next;
        true
    }
    fn partition(&mut self) {
        let Some((span, delta)) = self.linear.take() else {
            return;
        };
        self.split(span.start);
        self.split(span.end);
        let mut pos = span.start;
        while pos < span.end {
            let end = if let Some((end, owners)) = self.runs.get_mut(&pos) {
                owners.insert(delta);
                *end
            } else {
                let end = self
                    .runs
                    .range(pos..span.end)
                    .next()
                    .map_or(span.end, |(&at, _)| at);
                self.runs.insert(pos, (end, Owners::one(delta)));
                end
            };
            self.merge(pos);
            pos = end;
        }
        self.merge(span.end);
    }
    // The destination has already been cleared. Only the VA displacement
    // changes. Keep the file offsets continuously registered, including
    // private copies whose new address has never taken a fault.
    pub(super) fn relocate(&mut self, va: Range<u64>, at: Option<u64>, dest: u64) {
        let Some(at) = at else {
            let spans: Vec<_> = self.unpositioned.pieces(va.start, va.end).collect();
            self.unpositioned.remove(va.start, va.end);
            for (a, b) in spans {
                self.unpositioned
                    .insert(dest + (a - va.start), dest + (b - va.start));
            }
            return;
        };
        self.partition();
        let stop = at.saturating_add(va.end - va.start);
        let old = va.start.wrapping_sub(at);
        let new = dest.wrapping_sub(at);
        self.split(at);
        self.split(stop);
        let mut next = at;
        while let Some((&start, &(end, _))) = self.runs.range(next..stop).next() {
            let aliases = &mut self.runs.get_mut(&start).unwrap().1;
            if aliases.remove(old) {
                aliases.insert(new);
            }
            self.merge(start);
            next = end;
        }
        self.merge(stop);
    }
    pub(super) fn published(&mut self) {
        self.retiring = Ranges::default();
    }
    pub(super) fn forget(&mut self, va: Range<u64>, at: Option<u64>, active: bool) {
        let Some(at) = at else {
            if active && self.unpositioned.pieces(va.start, va.end).next().is_some() {
                self.retiring.insert(0, u64::MAX);
            }
            self.unpositioned.remove(va.start, va.end);
            return;
        };
        let delta = va.start.wrapping_sub(at);
        self.partition();
        let stop = at.saturating_add(va.end - va.start);
        self.split(at);
        self.split(stop);
        let mut from = at;
        while let Some((&base, &(end, _))) = self.runs.range(from..stop).next() {
            let aliases = &mut self.runs.get_mut(&base).unwrap().1;
            if aliases.remove(delta) && active {
                self.retiring.insert(base, end);
            }
            if aliases.is_empty() {
                self.runs.remove(&base);
            } else {
                self.merge(base);
            }
            from = end;
        }
        self.merge(stop);
    }
    pub(super) fn withdraw(&mut self, bytes: &Range<u64>, changed: &mut Vec<Range<u64>>) {
        if bytes.is_empty() {
            return;
        }
        self.partition();
        let start = bytes.start & !(PAGE_SIZE - 1);
        let stop = bytes.end.saturating_add(PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        changed.extend(self.unpositioned.spans().iter().map(|(&a, &b)| a..b));
        self.unpositioned = Ranges::default();
        self.split(start);
        self.split(stop);
        while let Some((&at, _)) = self.runs.range(start..stop).next() {
            let (end, owners) = self.runs.remove(&at).unwrap();
            owners.withdraw(at, end, changed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disjoint_aliases_promote_and_shrink_without_covering_holes() {
        let p = PAGE_SIZE;
        let mut a = Aliases::default();
        // More aliases than the inline set, with an odd insertion order
        // and a VA below the corresponding file offset.
        let vas = [2048, 4096, 1, 8192, 12288, 16384];
        for va in vas {
            for i in (0..128).step_by(2) {
                a.add((va + i) * p, Some((200 + i) * p));
            }
        }
        let snapshot = a.clone();
        for &va in &vas[3..] {
            a.forget(va * p..(va + 128) * p, Some(200 * p), false);
        }
        a.relocate(p..129 * p, Some(200 * p), 32768 * p);
        for i in 0..128 {
            let at = (200 + i) * p;
            for (j, &va) in vas.iter().enumerate() {
                assert_eq!(snapshot.covers((va + i) * p, Some(at)), i % 2 == 0);
                assert_eq!(a.covers((va + i) * p, Some(at)), j < 2 && i % 2 == 0);
            }
            assert_eq!(a.covers((32768 + i) * p, Some(at)), i % 2 == 0);
            assert_eq!(a.intersects(&(at..at + p)), i % 2 == 0);
        }
        let mut changed = Vec::new();
        a.withdraw(&(200 * p..328 * p), &mut changed);
        assert!(a.empty());
        let mut pages: Vec<_> = changed
            .into_iter()
            .map(|r| {
                assert_eq!(r.end - r.start, p);
                r.start / p
            })
            .collect();
        pages.sort_unstable();
        assert_eq!(
            pages,
            [2048, 4096, 32768]
                .into_iter()
                .flat_map(|v| (0..128).step_by(2).map(move |i| v + i))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn linear_faults_publish_immediately_and_partition_only_on_edits() {
        let mut a = Aliases::default();
        let p = PAGE_SIZE;
        for i in (1..128).rev().chain(128..256) {
            a.add((i + 300) * p, Some(i * p));
            assert!(a.intersects(&(i * p..i * p + 1)));
            assert!(a.covers((i + 300) * p, Some(i * p)));
            assert!(a.runs.is_empty());
        }
        assert!(!a.intersects(&(0..p)));
        assert!(!a.intersects(&(256 * p..257 * p)));
        let old = a.clone();
        a.relocate(302 * p..304 * p, Some(2 * p), 700 * p);
        assert!(old.covers(302 * p, Some(2 * p)));
        assert!(!a.covers(302 * p, Some(2 * p)));
        assert!(a.covers(700 * p, Some(2 * p)));
        a.forget(700 * p..702 * p, Some(2 * p), true);
        assert!(a.intersects(&(2 * p..4 * p)));
        a.published();
        assert!(!a.intersects(&(2 * p..4 * p)));
        // Overlap both remaining spans and their hole.
        for i in 0..257 {
            a.add((1000 + i) * p, Some(i * p));
        }
        let mut changed = Vec::new();
        a.withdraw(&(p..5 * p), &mut changed);
        let mut pages: Vec<_> = changed
            .into_iter()
            .flat_map(|r| r.start / p..r.end / p)
            .collect();
        pages.sort_unstable();
        assert_eq!(pages, [301, 304, 1001, 1002, 1003, 1004]);
        assert!(a.covers(1000 * p, Some(0)));
        assert!(a.covers(1005 * p, Some(5 * p)));
        assert!(!a.intersects(&(p..5 * p)));
    }
}
