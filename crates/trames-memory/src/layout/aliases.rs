// SPDX-License-Identifier: GPL-3.0-or-later
//! Reverse mappings for one mm and inode. Coordinates are file bytes.
//! Adjacent pages with the same set of VA displacements share a run.
//! A mutation outside the mapped spans visits no virtual aliases.
use super::*;
use trames_shared::intervals::Ranges;

#[derive(Clone, Default)]
pub(super) struct Aliases {
    runs: Index<(u64, Index<()>)>,
    // Providers without a file position cannot promise disjoint changes.
    unpositioned: Ranges,
    // Old translations and dirty writes can outlive VA reuse. Keep file
    // offsets only, never the old VA in the active reverse index.
    retiring: Ranges,
}
impl Aliases {
    pub(super) fn intersects(&self, bytes: &Range<u64>) -> bool {
        !self.unpositioned.is_empty()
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
        self.runs.is_empty() && self.unpositioned.is_empty() && self.retiring.is_empty()
    }
    pub(super) fn covers(&self, va: u64, at: Option<u64>) -> bool {
        let Some(at) = at else {
            return self.unpositioned.contains(va);
        };
        self.runs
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
        let end = at.saturating_add(PAGE_SIZE);
        self.split(at);
        self.split(end);
        let mut owners = self.runs.remove(&at).map(|(_, a)| a).unwrap_or_default();
        owners.insert(va.wrapping_sub(at), ());
        self.runs.insert(at, (end, owners));
        self.merge(end);
        self.merge(at);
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
