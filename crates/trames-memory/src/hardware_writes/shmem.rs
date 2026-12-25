// SPDX-License-Identifier: GPL-3.0-or-later
//! Writable shmem PTEs. The table editor owns disjoint VA intervals. Their
//! dirty masks, writer clocks and charge lifetimes are in file coordinates.
use super::*;
use crate::{
    shmem::{Alias, ShmemAdmission},
    PAGE_SIZE,
};

pub(super) struct Binding {
    pub(super) end: u64,
    first: usize,
    alias: Arc<Alias>,
}

impl Binding {
    fn index(&self, start: u64, va: u64) -> usize {
        self.first + ((va - start) / PAGE_SIZE) as usize
    }
    fn fragment(&self, start: u64, lo: u64, hi: u64) -> Self {
        Self {
            end: hi,
            first: self.index(start, lo),
            alias: self.alias.clone(),
        }
    }
    pub(super) fn unbind(&self, batch: &mut Batch) {
        batch.aliased -= usize::from(self.alias.set.writers.unbind(
            &batch.clock,
            usize::MAX,
            false,
        ));
        batch.count -= 1;
    }
}

// A leaf walk holds the original bindings throughout the break phase.
// Flush each dirty interval once, before the TLB barrier and withdrawal.
struct Removed<'a> {
    base: u64,
    binding: &'a Binding,
    bits: u64,
}
impl Drop for Removed<'_> {
    fn drop(&mut self) {
        self.binding.alias.mark(self.bits);
    }
}

impl HardwareWrites {
    fn attach_shmem(&mut self, va: u64, b: Binding) {
        let batch = &mut self.batch;
        batch.aliased += usize::from(b.alias.set.writers.bind(&batch.clock, usize::MAX, false));
        batch.count += 1;
        let old = self.shmem.insert(va, b);
        debug_assert!(old.is_none());
    }
    /// An unharvested write belongs to the file offset. A second VA can
    /// reuse the corresponding live dirty bits in this same harvest cycle.
    /// Never borrow another mm's PTE or use the inode dirty cache for this.
    pub fn prior_shmem<T>(&self, va: u64, grant: &ShmemAdmission<T>) -> Option<u64> {
        let hint = grant.alias.set.last_va.load(Relaxed);
        if hint == u64::MAX {
            return None;
        }
        let at = hint.wrapping_add(grant.first as u64 * PAGE_SIZE);
        let end = at.checked_add(grant.count as u64 * PAGE_SIZE)?;
        if at == va
            || at / crate::HARDWARE_MAPPING_CHUNK_SIZE
                != (end - 1) / crate::HARDWARE_MAPPING_CHUNK_SIZE
        {
            return None;
        }
        // A new alias can cover a sequence of earlier, smaller faults.
        // Walk bindings, not pages, and reject holes and stale hints.
        let mut cursor = at;
        while cursor < end {
            let (&base, b) = self.shmem.range(..=cursor).next_back()?;
            if cursor >= b.end
                || !Arc::ptr_eq(&b.alias.set, &grant.alias.set)
                || b.index(base, cursor) != grant.first + ((cursor - at) / PAGE_SIZE) as usize
            {
                return None;
            }
            cursor = b.end;
        }
        Some(at)
    }
    /// Register all write-eligible PTEs under the table writer. A read-only
    /// leaf on a software-dirty CPU only publishes after actual promotion.
    pub fn bind_shmem<T>(&mut self, va: u64, grant: &ShmemAdmission<T>) {
        let count = grant.count;
        debug_assert!(self.batch.tracked.is_some());
        debug_assert!(grant.writable && count > 0);
        grant
            .alias
            .set
            .last_va
            .store(va.wrapping_sub(grant.first as u64 * PAGE_SIZE), Relaxed);
        let end = va + count as u64 * PAGE_SIZE;
        if let Some((&base, b)) = self.shmem.range(..=va).next_back() {
            if b.end >= end
                && Arc::ptr_eq(&b.alias, &grant.alias)
                && b.index(base, va) == grant.first
            {
                return;
            }
        }
        if self
            .shmem
            .range(..end)
            .next_back()
            .is_some_and(|(_, b)| b.end > va)
            || self.bindings.range(va..end).next().is_some()
        {
            self.remove_range(va..end);
        }
        // Adjacent faults can extend one original charge and writer.
        // Keep each harvest callback within the same hardware table.
        if let Some((&base, b)) = self.shmem.range_mut(..va).next_back() {
            if b.end == va
                && Arc::ptr_eq(&b.alias, &grant.alias)
                && b.index(base, va) == grant.first
                && base / crate::HARDWARE_MAPPING_CHUNK_SIZE
                    == (end - 1) / crate::HARDWARE_MAPPING_CHUNK_SIZE
            {
                b.end = end;
                return;
            }
        }
        self.attach_shmem(
            va,
            Binding {
                end,
                first: grant.first,
                alias: grant.alias.clone(),
            },
        );
        self.refresh_entry();
    }
    pub(super) fn withdraw_shmem(&mut self, range: Range<u64>) {
        if self.shmem.is_empty() || range.is_empty() {
            return;
        }
        let lo = self
            .shmem
            .range(..=range.start)
            .next_back()
            .filter(|(_, b)| b.end > range.start)
            .map_or(range.start, |(&a, _)| a);
        let mut left = None;
        let mut right = None;
        for (at, b) in self.shmem.extract_if(lo..range.end, |_, _| true) {
            if at < range.start {
                left = Some((at, b.fragment(at, at, range.start)));
            }
            if b.end > range.end {
                right = Some(b.fragment(at, range.end, b.end));
            }
            b.unbind(&mut self.batch);
        }
        if let Some((at, b)) = left {
            self.attach_shmem(at, b);
        }
        if let Some(b) = right {
            self.attach_shmem(range.end, b);
        }
    }
    /// Feed only leaves whose final dirty bit was set. Use the current
    /// interval for sequential PTEs, falling back to the original per-page
    /// owner for ordinary files. Dropping the callback flushes its last run.
    pub fn retirements(&self) -> impl FnMut(u64) + '_ {
        let mut pending = None::<Removed<'_>>;
        move |va| {
            if let Some(r) = &mut pending {
                if (r.base..r.binding.end).contains(&va) {
                    r.bits |= 1 << r.binding.index(r.base, va);
                    return;
                }
            }
            if let Some((&base, b)) = self
                .shmem
                .range(..=va)
                .next_back()
                .filter(|(_, b)| va < b.end)
            {
                pending = Some(Removed {
                    base,
                    binding: b,
                    bits: 1 << b.index(base, va),
                });
            } else if let Some(writer) = self.bindings.get(&va).and_then(|t| t.direct.as_ref()) {
                writer.mark(u64::MAX).expect("retiring file owner");
            }
        }
    }
    pub(super) fn detach_shmem(&self, range: Range<u64>, take_dirty: &mut impl FnMut(u64) -> bool) {
        let lo = self
            .shmem
            .range(..range.start)
            .next_back()
            .filter(|(_, b)| b.end > range.start)
            .map_or(range.start, |(&at, _)| at);
        for (&at, b) in self.shmem.range(lo..range.end) {
            let mut bits = 0;
            for va in (at.max(range.start)..b.end.min(range.end)).step_by(PAGE_SIZE as usize) {
                if take_dirty(va) {
                    bits |= 1 << b.index(at, va);
                }
            }
            if bits != 0 {
                b.alias.mark(bits);
            }
        }
    }
    /// Collect the exact dirty bitmask while the original table is pinned.
    /// A callback never crosses a leaf table or a 64-page inode window.
    pub fn harvest_shmem(&self, mut harvest: impl FnMut(u64, usize) -> u64) -> bool {
        let mut changed = false;
        for (&base, b) in &self.shmem {
            let bits = harvest(base, ((b.end - base) / PAGE_SIZE) as usize);
            if bits != 0 {
                changed = true;
                b.alias.mark(bits << b.first);
            }
        }
        changed
    }
}
