// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest residency policy belongs to an mm. Views only query it for MS_INVALIDATE.
//! Ordinary guest accesses use the existing resident backing and fault path.
use super::*;
use trames_shared::state::SingleWriter;
use trames_shared::Published;
use vma_policy::Ranges;

#[derive(Default, Clone)]
pub(super) struct LockedRanges {
    all: Ranges,
    on_fault: Ranges,
}
impl LockedRanges {
    fn remove(&mut self, start: u64, end: u64) {
        self.all.remove(start, end);
        self.on_fault.remove(start, end);
    }
}
pub(super) struct Locks {
    ranges: Published<SingleWriter<LockedRanges>>,
    // Conservative bounding box [min, max) for locked ranges; max == 0 when empty.
    // Eliminates Gate spinlocks on all normal (unlocked) mapping edits and queries.
    min: core::sync::atomic::AtomicU64,
    max: core::sync::atomic::AtomicU64,
}
impl Default for Locks {
    fn default() -> Self {
        Self {
            ranges: Published::default(),
            min: core::sync::atomic::AtomicU64::new(u64::MAX),
            max: core::sync::atomic::AtomicU64::new(0),
        }
    }
}
impl Locks {
    fn compute_bounds(ranges: &LockedRanges) -> (u64, u64) {
        match (
            ranges.all.spans().first_key_value(),
            ranges.all.spans().last_key_value(),
        ) {
            (Some((&a, _)), Some((_, &b))) => (a, b),
            _ => (u64::MAX, 0),
        }
    }
    fn store_bounds(&self, (min, max): (u64, u64)) {
        self.min.store(min, Ordering::Release);
        self.max.store(max, Ordering::Release);
    }
    #[inline]
    fn may_overlap(&self, start: u64, end: u64) -> bool {
        let max = self.max.load(Ordering::Acquire);
        max != 0 && start < max && end > self.min.load(Ordering::Acquire)
    }
    fn read<T: Default>(&self, f: impl FnOnce(&LockedRanges) -> T) -> T {
        self.ranges.get().map_or_else(T::default, |s| f(&s.read()))
    }
    pub(super) fn overlaps(&self, start: u64, end: u64) -> bool {
        if !self.may_overlap(start, end) {
            return false;
        }
        self.read(|r| r.all.pieces(start, end).next().is_some())
    }
    pub(super) fn remove(&self, start: u64, end: u64) {
        if !self.may_overlap(start, end) {
            return;
        }
        if let Some(s) = self.ranges.get() {
            let mut bounds = (u64::MAX, 0);
            s.edit(|r| {
                r.remove(start, end);
                bounds = Locks::compute_bounds(r);
            });
            self.store_bounds(bounds);
        }
    }
    pub(super) fn moved(&self, old: u64, len: u64, new: u64, new_len: u64) -> LockedRanges {
        if !self.may_overlap(old, old.saturating_add(len)) {
            return LockedRanges::default();
        }
        self.read(|r| {
            let mut moved = LockedRanges::default();
            for (source, dest) in [(&r.all, &mut moved.all), (&r.on_fault, &mut moved.on_fault)] {
                for (a, b) in source.pieces(old, old + len.min(new_len)) {
                    dest.insert(new + (a - old), new + (b - old));
                }
                if new_len > len && source.contains(old + len - 1) {
                    dest.insert(new + len, new + new_len);
                }
            }
            moved
        })
    }
    pub(super) fn finish_move(
        &self,
        old: u64,
        len: u64,
        new: u64,
        new_len: u64,
        moved: LockedRanges,
    ) {
        if moved.all.spans().is_empty()
            && !self.may_overlap(old, old.saturating_add(len))
            && !self.may_overlap(new, new.saturating_add(new_len))
        {
            return;
        }
        if let Some(s) = self.ranges.get() {
            let mut bounds = (u64::MAX, 0);
            s.edit(|r| {
                r.remove(old, old + len);
                r.remove(new, new + new_len);
                for (&a, &b) in moved.all.spans() {
                    r.all.insert(a, b);
                }
                for (&a, &b) in moved.on_fault.spans() {
                    r.on_fault.insert(a, b);
                }
                bounds = Locks::compute_bounds(r);
            });
            self.store_bounds(bounds);
        }
    }
}
impl Memory {
    pub fn locked_bytes_in(&self, start: u64, len: u64) -> u64 {
        if let Some(s) = self.owner.shared() {
            return s.borrow().locked_bytes_in(start, len);
        }
        if !self
            .owner
            .mm
            .locks
            .may_overlap(start, start.saturating_add(len))
        {
            return 0;
        }
        self.owner.mm.locks.read(|r| {
            r.all
                .pieces(start, start.saturating_add(len))
                .map(|(a, b)| b - a)
                .sum()
        })
    }
    /// Some(true) marks future mappings on fault; Some(false) eagerly populates.
    pub fn future_lock(&self) -> Option<bool> {
        if let Some(s) = self.owner.shared() {
            return s.borrow().future_lock();
        }
        self.owner.future_lock
    }
    pub fn lock_mode_at(&self, address: u64) -> Option<bool> {
        if let Some(s) = self.owner.shared() {
            return s.borrow().lock_mode_at(address);
        }
        if !self
            .owner
            .mm
            .locks
            .may_overlap(address, address.saturating_add(1))
        {
            return None;
        }
        self.owner.mm.locks.read(|r| {
            r.all
                .contains(address)
                .then(|| r.on_fault.contains(address))
        })
    }
    pub fn set_range_lock(
        &mut self,
        start: u64,
        len: u64,
        mode: Option<bool>,
    ) -> Result<(), MemoryError> {
        if let Some(s) = self.owner.shared() {
            return s.borrow_mut().set_range_lock(start, len, mode);
        }
        let end = Self::mapping_end(start, len)?;
        self.check_mapped_range(start, end)?;
        let Some(on_fault) = mode else {
            self.owner.mm.locks.remove(start, end);
            return Ok(());
        };
        let mut bounds = (u64::MAX, 0);
        self.owner
            .mm
            .locks
            .ranges
            .get_or_publish(Default::default)
            .edit(|ranges| {
                ranges.all.insert(start, end);
                if on_fault {
                    ranges.on_fault.insert(start, end);
                } else {
                    ranges.on_fault.remove(start, end);
                }
                bounds = Locks::compute_bounds(ranges);
            });
        self.owner.mm.locks.store_bounds(bounds);
        if !on_fault {
            self.populate_range(start, end - start)?;
        }
        Ok(())
    }
    /// Stop on the first failed population. mlock reports it after marking the
    /// VMA, while mmap and mlockall perform best-effort population.
    pub fn populate_range(&self, start: u64, len: u64) -> Result<(), MemoryError> {
        if let Some(s) = self.owner.shared() {
            return s.borrow().populate_range(start, len);
        }
        let end = Self::mapping_end(start, len)?;
        let hardware = self.hardware_mappings();
        for base in (start..end).step_by(PAGE_SIZE as usize) {
            // Population owns no PTE and requests no write grant. Resolve
            // the resident under its normal VMA owner. In particular, never
            // replace a descriptor a concurrent fault may be installing.
            if hardware && !self.owner.pages.contains_key(&base) {
                if let Some((_, range)) = self.owner.anonymous.containing(base) {
                    let template = &range.template;
                    if template.page.permissions == Permissions::NONE {
                        return Err(MemoryError::Permission {
                            address: base,
                            access: Access::Read,
                        });
                    }
                    if template.page.backing.is_some() {
                        let (_, page) = template.store.file_owner(base, &template.page)?;
                        page.check_backing(base)?;
                        page.prepare_source(base)?;
                        page.access_charge().ensure()?;
                        page.read_bytes(0, &mut [0])
                            .map_err(|e| e.at_access(base))?;
                    } else {
                        let resident = template.store.get(base);
                        resident.charge().ensure()?;
                        resident.charge().read_anonymous()?;
                    }
                    continue;
                }
            }
            let desc = self
                .page_for_access_unchecked(base)
                .ok_or(MemoryError::Unmapped(base))?;
            let access = if desc.permissions.read {
                Access::Read
            } else if desc.permissions.write {
                Access::Write
            } else {
                Access::Execute
            };
            let page = self.page_for_access(base, 1, access)?;
            page.prepare_source(base)?;
            page.access_charge().ensure()?;
            page.read_bytes(0, &mut [0])
                .map_err(|e| e.at_access(base))?;
        }
        Ok(())
    }
    pub fn set_all_locks(&mut self, current: bool, future: bool, on_fault: bool) {
        if let Some(s) = self.owner.shared() {
            return s.borrow_mut().set_all_locks(current, future, on_fault);
        }
        self.owner.future_lock = future.then_some(on_fault);
        if current {
            for (a, b, _) in self.regions() {
                // Linux marks every VMA and attempts population of accessible pages.
                let _ = self.set_range_lock(a, b - a, Some(on_fault));
            }
        } else if !future {
            if let Some(ranges) = self.owner.mm.locks.ranges.get() {
                ranges.edit(|r| *r = Default::default());
                self.owner.mm.locks.store_bounds((u64::MAX, 0));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn eager_lock_stops_at_inaccessible_vma_and_preserves_lock_policy() {
        let a = 0x10000;
        let guard = a + PAGE_SIZE;
        let after = guard + PAGE_SIZE;
        for hardware in [false, true] {
            for reservation in [false, true] {
                let mut m = if hardware {
                    let mut mm = Memory::unprojected(1 << 24);
                    mm.prepare_hardware().unwrap();
                    mm
                } else {
                    Memory::default()
                };
                m.map(a, PAGE_SIZE, Permissions::R).unwrap();
                if reservation {
                    m.reserve(guard, PAGE_SIZE, false).unwrap();
                } else {
                    m.map(guard, PAGE_SIZE, Permissions::NONE).unwrap();
                }
                m.map(after, PAGE_SIZE, Permissions::RW).unwrap();
                assert!(m.set_range_lock(a, 3 * PAGE_SIZE, Some(false)).is_err());
                assert_eq!(m.locked_bytes_in(a, 3 * PAGE_SIZE), 3 * PAGE_SIZE);
                assert_eq!(m.resident(a, PAGE_SIZE).unwrap(), [1]);
                assert_eq!(m.resident(after, PAGE_SIZE).unwrap(), [0]);
                m.set_range_lock(a, 3 * PAGE_SIZE, None).unwrap();
                m.set_range_lock(guard, PAGE_SIZE, Some(true)).unwrap();
                assert_eq!(m.lock_mode_at(guard), Some(true));
                m.set_all_locks(true, false, false);
                assert_eq!(m.lock_mode_at(guard), Some(false));
                assert_eq!(m.resident(after, PAGE_SIZE).unwrap(), [1]);
                m.set_all_locks(false, false, false);
                assert_eq!(m.locked_bytes_in(a, 3 * PAGE_SIZE), 0);
            }
        }
    }
    #[test]
    fn live_hardware_and_software_users_observe_one_residency_policy() {
        for hardware in [false, true] {
            let mut m = Memory::unprojected(1 << 24);
            let base = 0x10000;
            m.map(base, 2 * PAGE_SIZE, Permissions::RW).unwrap();
            let mut peer = m.share();
            let mut registry = parallel::Registry::default();
            if hardware {
                registry.use_fastmem();
                peer.prepare_hardware().unwrap();
            }
            let view = peer.parallel_view(&mut registry).unwrap();
            assert!(!view.range_locked(base, PAGE_SIZE));
            m.set_range_lock(base, PAGE_SIZE, Some(true)).unwrap();
            assert!(view.range_locked(base, PAGE_SIZE));
            assert!(!view.range_locked(base + PAGE_SIZE, PAGE_SIZE));
            assert_eq!(peer.lock_mode_at(base), Some(true));
            let child = peer.try_fork().unwrap();
            assert_eq!(child.lock_mode_at(base), None);
            peer.set_all_locks(false, false, false);
            assert!(!view.range_locked(base, PAGE_SIZE));
            assert_eq!(m.locked_bytes_in(base, 2 * PAGE_SIZE), 0);
        }
    }
    #[test]
    fn overlapping_locks_keep_cow_data_and_relocated_policy_but_forks_start_unlocked() {
        let mut m = Memory::default();
        let a = 0x10000;
        let b = 0x80000;
        m.map(a, 4 * PAGE_SIZE, Permissions::RW).unwrap();
        m.write(a, &[93]).unwrap();
        m.set_range_lock(a, 2 * PAGE_SIZE, Some(false)).unwrap();
        m.set_range_lock(a + PAGE_SIZE, 3 * PAGE_SIZE, Some(true))
            .unwrap();
        assert_eq!(m.resident(a, 4 * PAGE_SIZE).unwrap(), [1, 1, 0, 0]);
        assert_eq!(m.locked_bytes_in(0, ADDRESS_LIMIT), 4 * PAGE_SIZE);
        let child = m.try_fork().unwrap();
        assert_eq!(child.locked_bytes_in(0, ADDRESS_LIMIT), 0);
        m.remap(a, 4 * PAGE_SIZE, b, 5 * PAGE_SIZE, true).unwrap();
        assert_eq!(m.lock_mode_at(b), Some(false));
        assert_eq!(m.lock_mode_at(b + 4 * PAGE_SIZE), Some(true));
        assert_eq!(m.read_array::<1>(b).unwrap(), [93]);
        m.set_range_lock(b + PAGE_SIZE, PAGE_SIZE, None).unwrap();
        m.map_fixed(b, PAGE_SIZE, Permissions::RW).unwrap();
        assert_eq!(m.locked_bytes_in(0, ADDRESS_LIMIT), 3 * PAGE_SIZE);
    }
}
