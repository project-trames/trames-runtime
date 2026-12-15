// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold VMA policy. Ordinary loads, stores and native calls never consult it.
use super::*;
#[cfg(test)]
#[path = "vma_policy_tests.rs"]
mod tests;

pub(super) use trames_shared::intervals::Ranges;
/// Most address spaces never bind a range. Fork and worker views share the
/// immutable table until the original mm edits placement metadata.
#[derive(Clone, Default)]
pub(super) struct NodePolicies(Option<Arc<BTreeMap<u32, Ranges>>>);
impl NodePolicies {
    pub(super) fn overlaps(&self, start: u64, end: u64) -> bool {
        self.ranges()
            .any(|(_, ranges)| ranges.pieces(start, end).next().is_some())
    }
    fn ranges(&self) -> impl Iterator<Item = (&u32, &Ranges)> {
        self.0.iter().flat_map(|policies| policies.iter())
    }
    pub(super) fn at(&self, address: u64) -> u32 {
        self.ranges()
            .find(|(_, r)| r.contains(address))
            .map_or(0, |(&mode, _)| mode)
    }
    fn insert(&mut self, mode: u32, start: u64, end: u64) {
        Arc::make_mut(self.0.get_or_insert_with(Default::default))
            .entry(mode)
            .or_default()
            .insert(start, end);
    }
    fn remove(&mut self, start: u64, end: u64) {
        if !self
            .ranges()
            .any(|(_, r)| r.pieces(start, end).next().is_some())
        {
            return;
        }
        let modes = Arc::make_mut(self.0.as_mut().unwrap());
        modes.retain(|_, ranges| {
            ranges.remove(start, end);
            !ranges.is_empty()
        });
        if modes.is_empty() {
            self.0 = None;
        }
    }
}
#[derive(Clone, Default)]
pub(super) struct Policy {
    pub nodes: NodePolicies,
    pub nofork: Ranges,
    pub wipe: Ranges,
    pub nodump: Ranges,
}
impl Policy {
    pub fn remove(&mut self, start: u64, end: u64) {
        self.nodes.remove(start, end);
        self.nofork.remove(start, end);
        self.wipe.remove(start, end);
        self.nodump.remove(start, end);
    }
    pub fn moved(&self, old: u64, old_len: u64, new: u64, new_len: u64) -> Self {
        let mut out = Self::default();
        for (source, target) in [
            (&self.nofork, &mut out.nofork),
            (&self.wipe, &mut out.wipe),
            (&self.nodump, &mut out.nodump),
        ] {
            for (start, end) in source.pieces(old, old + old_len.min(new_len)) {
                target.insert(new + start - old, new + end - old);
            }
            if new_len > old_len && source.contains(old + old_len - PAGE_SIZE) {
                target.insert(new + old_len, new + new_len);
            }
        }
        for (&mode, ranges) in self.nodes.ranges() {
            for (a, b) in ranges.pieces(old, old + old_len.min(new_len)) {
                out.nodes.insert(mode, new + (a - old), new + (b - old));
            }
            if new_len > old_len && ranges.contains(old + old_len - 1) {
                out.nodes.insert(mode, new + old_len, new + new_len);
            }
        }
        out
    }
    pub fn extend(&mut self, other: Self) {
        for (&mode, ranges) in other.nodes.ranges() {
            for (&a, &b) in ranges.spans() {
                self.nodes.insert(mode, a, b);
            }
        }
        for (&a, &b) in other.nofork.spans() {
            self.nofork.insert(a, b);
        }
        for (&a, &b) in other.wipe.spans() {
            self.wipe.insert(a, b);
        }
        for (&a, &b) in other.nodump.spans() {
            self.nodump.insert(a, b);
        }
    }
}
impl Memory {
    pub fn bind_numa_policy(&mut self, start: u64, len: u64, mode: u32) -> Result<(), MemoryError> {
        if let Some(shared) = &self.shared {
            return shared.borrow_mut().bind_numa_policy(start, len, mode);
        }
        let end = Self::mapping_end(start, len)?;
        if mode != 0 {
            self.check_mapped_range(start, end)?;
        } else if self.is_free(start, len) {
            return Err(MemoryError::Unmapped(start));
        }
        self.vma_policy.nodes.remove(start, end);
        if mode != 0 {
            self.vma_policy.nodes.insert(mode, start, end);
        }
        Ok(())
    }
    /// A single-node guest already uses node zero as the home of every bound
    /// range. Report the policies intersected without walking or faulting pages.
    pub fn numa_modes_in(&self, start: u64, end: u64) -> Vec<u32> {
        if let Some(shared) = &self.shared {
            return shared.borrow().numa_modes_in(start, end);
        }
        self.vma_policy
            .nodes
            .ranges()
            .filter_map(|(&m, r)| r.pieces(start, end).next().map(|_| m))
            .collect()
    }
    pub fn advise_fork(&mut self, address: u64, len: u64, advice: u32) -> Result<(), MemoryError> {
        if let Some(shared) = &self.shared {
            return shared.borrow_mut().advise_fork(address, len, advice);
        }
        let end = Self::mapping_end(address, len)?;
        self.check_mapped_range(address, end)?;
        if advice == 18
            && self
                .pages
                .range(address..end)
                .any(|(_, i)| self.frames[*i].as_ref().unwrap().backing.is_some())
        {
            return Err(MemoryError::InvalidRange);
        }
        if advice == 17
            && self.pages.range(address..end).any(|(_, i)| {
                self.frames[*i]
                    .as_ref()
                    .unwrap()
                    .backing
                    .as_ref()
                    .is_some_and(|b| !b.object.dumpable())
            })
        {
            return Err(MemoryError::InvalidRange);
        }
        match advice {
            16 => self.vma_policy.nodump.insert(address, end),
            17 => self.vma_policy.nodump.remove(address, end),
            10 => self.vma_policy.nofork.insert(address, end),
            11 => self.vma_policy.nofork.remove(address, end),
            18 => self.vma_policy.wipe.insert(address, end),
            19 => self.vma_policy.wipe.remove(address, end),
            _ => return Err(MemoryError::InvalidRange),
        }
        Ok(())
    }
    pub(super) fn apply_fork_policy(&mut self, source: &Policy) -> Result<(), MemoryError> {
        for (&a, &b) in source.nofork.spans() {
            self.unmap(a, b - a)?;
        }
        // DONTFORK takes precedence, so wipe only the surviving mapped pieces.
        let mut wipe = source.wipe.clone();
        for (&a, &b) in source.nofork.spans() {
            wipe.remove(a, b);
        }
        for (&a, &b) in wipe.spans() {
            self.discard(a, b - a)?;
        }
        Ok(())
    }
}
