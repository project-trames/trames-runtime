// SPDX-License-Identifier: GPL-3.0-or-later
//! Reverse mappings for one mm and inode. Coordinates are file bytes.
//! Adjacent pages with the same set of VA displacements share a run.
//! A mutation outside the mapped spans visits no virtual aliases.
use super::*;
use trames_shared::intervals::Ranges;

#[derive(Clone, Default)]
pub(super) struct Aliases {
    // The current linear mapping is a complete reverse mapping by itself.
    // Readers see it immediately. Partition by file offset only when a
    // different run arrives or a structural edit needs the owner sets.
    linear: Option<(Range<u64>, u64)>,
    runs: Index<(u64, Index<()>)>,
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
    pub(super) fn covers(&self, va: u64, at: Option<u64>) -> bool {
        let Some(at) = at else {
            return self.unpositioned.contains(va);
        };
        self.linear
            .as_ref()
            .is_some_and(|(span, delta)| span.contains(&at) && *delta == va.wrapping_sub(at))
            || self
                .runs
                .range(..=at)
                .next_back()
                .is_some_and(|(_, (end, aliases))| {
                    *end > at && aliases.contains_key(&va.wrapping_sub(at))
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
        if self.covers(va, at) {
            return;
        }
        let Some(at) = at else {
            self.unpositioned.insert(va, va + PAGE_SIZE);
            return;
        };
        if !self.extend(va, at) {
            self.partition();
            self.linear = Some((at..at.saturating_add(PAGE_SIZE), va.wrapping_sub(at)));
        }
    }
    // No allocation, destruction or provider calls under the layout gate.
    pub(super) fn extend(&mut self, va: u64, at: u64) -> bool {
        let Some((span, delta)) = &mut self.linear else {
            return false;
        };
        if *delta != va.wrapping_sub(at) {
            return false;
        }
        let end = at.saturating_add(PAGE_SIZE);
        if span.end == at {
            span.end = end;
        } else if span.start == end {
            span.start = at;
        } else {
            return false;
        }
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
                owners.insert(delta, ());
                *end
            } else {
                let end = self
                    .runs
                    .range(pos..span.end)
                    .next()
                    .map_or(span.end, |(&at, _)| at);
                let mut owners = Index::default();
                owners.insert(delta, ());
                self.runs.insert(pos, (end, owners));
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
            if aliases.remove(&old).is_some() {
                aliases.insert(new, ());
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
            if aliases.remove(&delta).is_some() && active {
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
            changed.extend(
                owners
                    .keys()
                    .map(|d| at.wrapping_add(*d)..end.wrapping_add(*d)),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
