// SPDX-License-Identifier: GPL-3.0-or-later
//! MAP_SHARED shmem residency. File offsets and virtual addresses need not
//! share an alignment. Limit each interval to one inode window and one leaf
//! table so a fault never locks two stripes or two file accounting objects.
use super::*;
use crate::shmem::{mask, Alias, ShmemAdmission, WINDOW};

#[derive(Clone)]
pub(super) struct Span {
    pub(super) alias: Arc<Alias>,
    // Both offsets are bounded by the 64-bit file dirty mask.
    first: u8,
    count: u8,
    // Contiguous write-fault evidence at the end of this interval.
    written: u8,
}
impl Span {
    pub(super) fn len(&self) -> u64 {
        self.count as u64 * PAGE_SIZE
    }
    pub(super) fn bits(&self) -> u64 {
        mask(self.first.into(), self.count.into())
    }
    fn slice(&self, at: u64, lo: u64, hi: u64) -> Self {
        debug_assert!(at <= lo && lo < hi && hi <= at + self.len());
        Self {
            alias: self.alias.clone(),
            first: self.first + ((lo - at) / PAGE_SIZE) as u8,
            count: ((hi - lo) / PAGE_SIZE) as u8,
            written: if hi == at + self.len() {
                self.written.min(((hi - lo) / PAGE_SIZE) as u8)
            } else {
                0
            },
        }
    }
    fn append(&mut self, at: u64, base: u64, next: &Self) -> bool {
        if at + self.len() != base
            || self.first + self.count != next.first
            || !Arc::ptr_eq(&self.alias, &next.alias)
        {
            return false;
        }
        self.count += next.count;
        self.written = next.written;
        true
    }
    pub(super) fn release(self) {
        self.alias.release(self.bits());
    }
    pub(super) fn transfer(&self, charge: &Charge) {
        debug_assert_eq!(self.count, 1);
        self.alias.transfer(self.bits(), charge);
    }
}

impl Shard {
    fn window_start(&self, va: u64) -> u64 {
        self.shmem
            .range(..=va)
            .next_back()
            .filter(|(at, r)| **at + r.len() > va)
            .map_or(va, |(&at, _)| at)
    }
    pub(super) fn windows(&self, lo: u64, hi: u64) -> impl Iterator<Item = (u64, Span)> + '_ {
        self.shmem
            .range(self.window_start(lo)..hi)
            .map(move |(&at, r)| {
                let start = lo.max(at);
                (start, r.slice(at, start, hi.min(at + r.len())))
            })
    }
    fn room(&self, base: u64, end: u64) -> u64 {
        let stop = self
            .pages
            .range(base..end)
            .next()
            .map_or(end, |(&at, _)| at);
        self.shmem
            .range(self.window_start(base)..stop)
            .next()
            .map_or(stop, |(&at, _)| base.max(at))
    }
    pub(super) fn cut_window(&mut self, lo: u64, hi: u64) -> Option<Span> {
        let at = self.window_start(lo);
        let r = self.shmem.remove(&at)?;
        let end = at + r.len();
        if lo > at {
            self.shmem.insert(at, r.slice(at, at, lo));
        }
        if hi < end {
            self.shmem.insert(hi, r.slice(at, hi, end));
        }
        Some(r.slice(at, lo, hi))
    }
    pub(super) fn detach_windows(
        &mut self,
        lo: u64,
        hi: u64,
        keep_until: u64,
        retire: &mut Vec<Span>,
    ) {
        while let Some((start, span)) = {
            let mut it = self.windows(lo, hi);
            it.next()
        } {
            let end = start + span.len();
            self.cut_window(start, end);
            // mremap stages references to these very same RSS bits. Only
            // an actual unmap (including a shrunk suffix) releases them.
            if end > keep_until {
                retire.push(span.slice(start, start.max(keep_until), end));
            }
        }
    }
    pub(super) fn visit_windows(
        &self,
        lo: u64,
        hi: u64,
        mut visit: impl FnMut(u64, &Arc<Alias>, usize),
    ) {
        for (at, r) in self.windows(lo, hi) {
            let mut bits = r.alias.live() & r.bits();
            while bits != 0 {
                let i = bits.trailing_zeros() as usize;
                visit(at + (i - r.first as usize) as u64 * PAGE_SIZE, &r.alias, i);
                bits &= bits - 1;
            }
        }
    }
}

impl Store {
    pub(super) fn forget_windows(&self, lo: u64, hi: u64) {
        for shard in self.shards.populated() {
            if !shard.inspect(|s| s.windows(lo, hi).next().is_some()) {
                continue;
            }
            let retired = shard.edit(|s| {
                let mut retired = Vec::new();
                s.detach_windows(lo, hi, 0, &mut retired);
                retired
            });
            for span in retired {
                span.release();
            }
        }
    }
    // Split a relocated span only at real hardware table boundaries.
    pub(super) fn install_window(&self, base: u64, r: Span) {
        let mut start = base;
        let end = base + r.len();
        while start < end {
            let stripe = if self.coarse {
                HARDWARE_MAPPING_CHUNK_SIZE
            } else {
                PAGE_SIZE
            };
            let next = end.min((start | (stripe - 1)) + 1);
            let part = r.slice(base, start, next);
            let old = self
                .shard(start)
                .edit(|s| s.shmem.insert(start, part.clone()));
            debug_assert!(old.is_none());
            start = next;
        }
    }
    pub(super) fn rebind_windows(&self, target: &Store) -> Result<(), MemoryError> {
        for shard in self.snapshots(0, ADDRESS_LIMIT) {
            for (at, mut r) in shard.windows(0, ADDRESS_LIMIT) {
                if !Arc::ptr_eq(&self.account, &target.account) {
                    r.alias = r.alias.rebind(&target.account, r.bits())?;
                }
                target.install_window(at, r);
            }
        }
        Ok(())
    }
}

impl Anonymous {
    // No byte or descriptor copy at fork. The child owns an independent
    // per-mm RSS mask and writer queue on the same physical file window.
    pub(crate) fn inherit_windows(&self, child: &Self, mm: &Mm) -> Result<(), MemoryError> {
        for (&at, range) in &child.ranges {
            let Some(b) = range
                .template
                .page
                .backing
                .as_ref()
                .filter(|b| b.shared && b.object.shmem().is_some())
            else {
                continue;
            };
            let Some((_, parent)) = self.containing(at) else {
                continue;
            };
            for shard in parent.template.store.snapshots(at, range.end) {
                for (base, window) in shard.windows(at, range.end) {
                    let mut live = window.alias.live() & window.bits();
                    while live != 0 {
                        let first = live.trailing_zeros() as usize;
                        let count = (live >> first).trailing_ones() as usize;
                        live &= !mask(first, count);
                        let start = base + (first - window.first as usize) as u64 * PAGE_SIZE;
                        let end = start + count as u64 * PAGE_SIZE;
                        let mut r = window.slice(base, start, end);
                        r.written = 0;
                        let layout = b.object.layout().ok_or(MemoryError::InvalidRange)?;
                        let (_, events) =
                            b.object.mapping_events().ok_or(MemoryError::InvalidRange)?;
                        mm.file_mappings.admit_range(
                            mm,
                            &layout,
                            events,
                            start..end,
                            b.file_offset(start),
                            true,
                        )?;
                        r.alias =
                            Alias::new(mm, &b.object, r.alias.set.clone(), r.alias.base, r.bits())?;
                        range.template.store.install_window(start, r);
                    }
                }
            }
        }
        Ok(())
    }
}

impl crate::RootRead<'_> {
    /// Resolve a shared file fault without a software execution descriptor.
    /// Unsupported geometry, sparse conflicts or speculative failures defer
    /// to the ordinary, one-page protocol with its original error semantics.
    ///
    /// # Safety
    /// `acquire` pins the original inode frames. The mapping reader covers
    /// lookup, admission and installation, including all writable bindings.
    pub unsafe fn resolve_shmem<T>(
        &self,
        task: &crate::HardwareFault<'_>,
        address: u64,
        access: Access,
        hardware_dirty: bool,
        acquire: impl FnOnce(&trames_shared::SharedFile, usize, usize) -> trames_shared::io::Result<T>,
    ) -> Result<Option<ShmemAdmission<T>>, MemoryError> {
        let mm = self.mm();
        if !core::ptr::eq(task.mm(), mm) {
            return Err(MemoryError::InvalidRange);
        }
        let base = address & !(PAGE_SIZE - 1);
        let Some(index) = mm.mappings.load() else {
            return Ok(None);
        };
        if !index.hardware || index.pages.contains_key(&base) {
            return Ok(None);
        }
        let Some((start, range)) =
            covering(&index.read().ranges, base).map(|(a, r)| (a, r.clone()))
        else {
            return Ok(None);
        };
        let p = &range.template.page;
        let Some(b) = p.backing.as_ref().filter(|b| b.shared && !b.private_copy) else {
            return Ok(None);
        };
        if !p.permissions.read || p.permissions.execute || !p.permissions.allows(access) {
            return Ok(None);
        }
        let Some(file) = b.object.shmem() else {
            return Ok(None);
        };
        let writable = p.permissions.write && file.writable();
        if access == Access::Write && !writable {
            return Ok(None);
        }
        let Some(offset) = b.file_offset(base) else {
            return Ok(None);
        };
        let len = file.file().len() as u64;
        if !offset.is_multiple_of(PAGE_SIZE) || offset >= len {
            return Ok(None);
        }
        let store = &range.template.store;
        let first = ((offset % WINDOW) / PAGE_SIZE) as usize;
        let stop = range
            .end
            .min((base | (HARDWARE_MAPPING_CHUNK_SIZE - 1)) + 1)
            .min(base + WINDOW - offset % WINDOW)
            .min(base + (len - offset).div_ceil(PAGE_SIZE) * PAGE_SIZE);
        if mm.userfault_range(base, stop) {
            return Ok(None);
        }
        let shard = store.shard(base);
        let (old, room, previous) = shard.inspect(|s| {
            if s.pages.contains_key(&base) {
                return (None, base, None);
            }
            if let Some((_, r)) = s.windows(base, stop).next().filter(|(at, _)| *at == base) {
                return (Some(r), stop, None);
            }
            // A read sequence, a hole, and an unrelated mapping are not
            // evidence of streaming writes. One predecessor suffices.
            let prev = s
                .shmem
                .range(..base)
                .next_back()
                .filter(|(at, r)| **at >= start && r.alias.live() & r.bits() == r.bits())
                .map(|(&at, r)| (at, r.clone()));
            (None, s.room(base, stop), prev)
        });
        // Only an adjacent interval can establish a streaming pattern.
        // Across a hole we can still share the same window's RSS and
        // dirty masks. Never admit the untouched pages between them.
        let sequential = previous
            .as_ref()
            .filter(|(at, r)| *at + r.len() == base)
            .map_or(0, |(_, r)| r.written);
        if room == base {
            return Ok(None);
        }
        let count = if let Some(r) = &old {
            if r.first as usize != first || r.alias.live() & r.bits() != r.bits() {
                return Ok(None);
            }
            // A write-protection exception promotes exactly one existing
            // PTE on CPUs without hardware dirty bits. Reacquiring its
            // entire suffix on each successive store would be quadratic.
            if access == Access::Write && !hardware_dirty {
                1
            } else {
                usize::from(r.count)
            }
        } else {
            let available = ((room - base) / PAGE_SIZE) as usize;
            let small = len < 16 * PAGE_SIZE || range.end - start < 16 * PAGE_SIZE;
            let hit = if small {
                1
            } else {
                file.allocated(offset, available)
            };
            // Prefault already allocated offsets on all aliases. Populate
            // fresh pages only after a sequence of actual write faults and
            // never speculate against a cgroup or a small mapping.
            let count = if hit != 0 {
                hit
            } else if sequential >= 3
                && access == Access::Write
                && store.account.block_allowed()
                && file.file().can_prefault()
            {
                available.min(if sequential >= 16 { 64 } else { 16 })
            } else {
                1
            };
            if count > 1 && !store.account.can_prefault(count * PAGE_SIZE as usize) {
                1
            } else {
                count
            }
        };
        let end = base + count as u64 * PAGE_SIZE;
        if index.pages.range(base..end).next().is_some() {
            return Ok(None);
        }
        let Some((layout, (_, events))) = b.object.layout().zip(b.object.mapping_events()) else {
            return Ok(None);
        };
        if let Err(error) =
            mm.file_mappings
                .admit_range(mm, &layout, events, base..end, Some(offset), false)
        {
            return if count > 1 {
                Ok(None)
            } else {
                Err(error.at_access(address))
            };
        }
        if let Some(actor) = CgroupMemoryTarget::pressure_task() {
            actor.admit_provider().map_err(|e| e.at_access(address))?;
        }
        let new = old.is_none();
        let file_base = offset & !(WINDOW - 1);
        let bits = mask(first, count);
        let extension = previous
            .as_ref()
            .filter(|(at, r)| u64::from(r.first) + (base - *at) / PAGE_SIZE == first as u64)
            .and_then(|(at, r)| {
                r.alias
                    .extend(mm, &b.object, file_base, bits)
                    .map(|guard| (*at, &r.alias, guard))
            });
        let alias = if let Some(r) = old {
            r.alias
        } else if let Some((_, prior, _)) = &extension {
            Arc::clone(prior)
        } else {
            let set = file.window(offset).map_err(|e| e.at_access(address))?;
            match Alias::new(mm, &b.object, set, file_base, bits) {
                Ok(alias) => alias,
                Err(_) => return Ok(None),
            }
        };
        let frames = match acquire(file.file(), (offset / PAGE_SIZE) as usize, count) {
            Ok(frames) => frames,
            Err(e) => {
                if let Some(wait) = trames_shared::ResourcePending::from_io(&e) {
                    return Err(crate::PageWait::resource(wait).fault(address));
                }
                return Ok(None);
            }
        };
        // The alias is visible to discard before the inode pins the frames.
        // A fresh frame cannot revive an old RSS or dirty publication bit.
        // Drop the provisional extension (including any unaffected suffix).
        if alias.current(bits) != bits {
            return Ok(None);
        }
        if new {
            let span = Span {
                alias: alias.clone(),
                first: first as u8,
                count: count as u8,
                written: if access == Access::Write {
                    (sequential + count as u8).min(16)
                } else {
                    0
                },
            };
            #[cfg(not(target_os = "none"))]
            let admitted = false;
            #[cfg(target_os = "none")]
            let admitted = shard
                .try_edit_unique(|s| {
                    if s.room(base, end) != end {
                        return None;
                    }
                    if let Some((at, _, _)) = &extension {
                        if s.shmem.get_unique_mut(at)?.append(*at, base, &span) {
                            return Some(());
                        }
                    }
                    s.shmem.insert_spare(base, || span.clone())
                })
                .is_some();
            if !admitted
                && !shard.edit(|s| {
                    if s.room(base, end) != end {
                        return false;
                    }
                    if let Some((at, _, _)) = &extension {
                        if s.shmem
                            .get_mut(at)
                            .is_some_and(|r| r.append(*at, base, &span))
                        {
                            return true;
                        }
                    }
                    s.shmem.insert(base, span.clone());
                    true
                })
            {
                return Ok(None);
            }
            if let Some((_, _, guard)) = extension {
                guard.commit();
            }
            crate::fault_accounting::fault(false);
        }
        Ok(Some(ShmemAdmission {
            frames,
            count,
            writable,
            first,
            alias,
        }))
    }
}
