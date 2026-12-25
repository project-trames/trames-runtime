// SPDX-License-Identifier: GPL-3.0-or-later
//! Named zero extents own allocated guest pages without eagerly allocating
//! host buffers. Materialized byte pins inherit slices of that same resource.
use super::*;
use trames_shared::intervals::{Index, Ranges};

#[derive(Clone, Default)]
struct Slice {
    objects: usize,
    cached: Weak<PhysicalCharge>,
}
#[derive(Clone, Default)]
struct State {
    pages: usize,
    // Only interior removals require an interval directory. An ordinary
    // suffix truncate and a never-punched reservation allocate no nodes.
    holes: Ranges,
    slices: Index<Slice>,
}
struct Reservation {
    group: Option<Arc<MemoryCgroup>>,
    kind: CgroupMemoryKind,
    state: Catalog<State>,
}
/// The inode's allocation owner. Dropping it retires the extent; retained
/// physical slices keep only their own pages charged until their last pin.
pub struct CgroupReservation(Arc<Reservation>);
pub(super) struct ReservedSlice {
    reservation: Arc<Reservation>,
    index: u64,
    admitted: AtomicBool,
}
impl Reservation {
    fn release(&self, pages: usize) {
        if let Some(group) = &self.group {
            let bytes = pages * PAGE_SIZE as usize;
            group.account_kind(self.kind, bytes, false);
            group.release_bytes(bytes);
        }
    }
}
impl CgroupReservation {
    pub fn new(pages: usize, kind: CgroupMemoryKind) -> Result<Self, MemoryError> {
        Ok(Self::for_extent(pages, kind)?.unwrap_or_else(|| Self::from_group(pages, kind, None)))
    }

    /// Range owners that already track their bounds need no reservation
    /// directory for an uncharged extent. Resolve the actual allocation
    /// binding once, including a group that currently has no hard limit.
    pub fn for_extent(pages: usize, kind: CgroupMemoryKind) -> Result<Option<Self>, MemoryError> {
        let bytes = pages
            .checked_mul(PAGE_SIZE as usize)
            .ok_or(MemoryError::Limit)?;
        let Some(group) = CgroupMemoryTarget::charge_bytes(bytes, None)? else {
            return Ok(None);
        };
        group.account_kind(kind, bytes, true);
        Ok(Some(Self::from_group(pages, kind, Some(group))))
    }

    fn from_group(pages: usize, kind: CgroupMemoryKind, group: Option<Arc<MemoryCgroup>>) -> Self {
        Self(Arc::new(Reservation {
            group,
            kind,
            state: Catalog::new(State {
                pages,
                ..State::default()
            }),
        }))
    }
    pub fn pages(&self) -> usize {
        self.0.state.inspect(|s| s.pages)
    }
    pub fn controlled(&self) -> bool {
        self.0.group.is_some()
    }
    pub fn page(&self, index: usize) -> Result<CgroupPageCharge, MemoryError> {
        let key = index as u64;
        let existing = self.0.state.inspect(|state| {
            if index >= state.pages || state.holes.contains(key) {
                return Err(MemoryError::InvalidRange);
            }
            Ok(state.slices.get(&key).and_then(|s| s.cached.upgrade()))
        })?;
        if existing.is_some() || self.0.group.is_none() {
            return Ok(CgroupPageCharge(existing));
        }
        // A losing candidate owns no part of the reservation. Keep a local
        // strong reference until the winner is armed, even if a concurrent
        // truncate retires the inode immediately after publication.
        let candidate = Arc::new(PhysicalCharge(
            self.0.group.clone(),
            self.0.kind,
            Some(ReservedSlice {
                reservation: self.0.clone(),
                index: key,
                admitted: AtomicBool::new(false),
            }),
            AtomicBool::new(false),
        ));
        let existing = self.0.state.edit(|state| {
            if index >= state.pages || state.holes.contains(key) {
                return Err(MemoryError::InvalidRange);
            }
            let mut slice = state.slices.get(&key).cloned().unwrap_or_default();
            if let Some(existing) = slice.cached.upgrade() {
                return Ok(Some(existing));
            }
            // A former Arc's destructor may still be retiring that object.
            slice.objects += 1;
            slice.cached = Arc::downgrade(&candidate);
            state.slices.insert(key, slice);
            Ok(None)
        })?;
        if let Some(winner) = existing {
            return Ok(CgroupPageCharge(Some(winner)));
        }
        candidate.2.as_ref().unwrap().admitted.store(true, Relaxed);
        Ok(CgroupPageCharge(Some(candidate)))
    }
    /// Retire a range in the ORIGINAL extent coordinate space. Any physical
    /// pin keeps exactly its own charge until that pin's last reference dies.
    pub fn punch(&self, start: usize, end: usize) {
        let refund = self.0.state.edit(|state| {
            let end = end.min(state.pages);
            if start >= end {
                return 0;
            }
            let range = start as u64..end as u64;
            let missing = state
                .holes
                .pieces(range.start, range.end)
                .map(|(a, b)| (b - a) as usize)
                .sum::<usize>();
            let pinned = state
                .slices
                .range(range.clone())
                .filter(|(index, _)| !state.holes.contains(**index))
                .count();
            if end == state.pages {
                state.pages = start;
                state.holes.remove(range.start, range.end);
            } else {
                state.holes.insert(range.start, range.end);
            }
            end - start - missing - pinned
        });
        if refund != 0 {
            self.0.release(refund);
        }
    }
    pub fn truncate(&self, pages: usize) {
        self.punch(pages, usize::MAX);
    }
}
impl Drop for CgroupReservation {
    fn drop(&mut self) {
        self.truncate(0);
    }
}
impl ReservedSlice {
    pub(super) fn release(&self) {
        if !self.admitted.load(Relaxed) {
            return;
        }
        let refund = self.reservation.state.edit(|state| {
            let mut slice = state
                .slices
                .remove(&self.index)
                .expect("original reservation slice");
            slice.objects -= 1;
            if slice.objects != 0 {
                state.slices.insert(self.index, slice);
                false
            } else {
                self.index >= state.pages as u64 || state.holes.contains(self.index)
            }
        });
        if refund {
            self.reservation.release(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn concurrent_initial_slices_share_one_lease_until_last_drop() {
        let group = MemoryCgroup::new(None);
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let _scope = target.scope();
        let extent = CgroupReservation::new(17, CgroupMemoryKind::Shmem).unwrap();
        let start = std::sync::Barrier::new(8);
        let pins: Vec<_> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        extent.page(16).unwrap().0.unwrap()
                    })
                })
                .collect();
            workers.into_iter().map(|w| w.join().unwrap()).collect()
        });
        assert!(pins.iter().all(|pin| Arc::ptr_eq(pin, &pins[0])));
        extent.truncate(0);
        assert!(matches!(extent.page(16), Err(MemoryError::InvalidRange)));
        assert_eq!(group.current(), PAGE_SIZE as usize);
        drop(pins);
        assert_eq!(group.current(), 0);
    }
    #[test]
    fn concurrent_last_slice_drop_and_extent_retirement_refund_once() {
        let group = MemoryCgroup::new(None);
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let _scope = target.scope();
        for _ in 0..64 {
            let extent = CgroupReservation::new(1, CgroupMemoryKind::Shmem).unwrap();
            let pin = extent.page(0).unwrap();
            let start = Arc::new(std::sync::Barrier::new(2));
            let worker_start = start.clone();
            let worker = std::thread::spawn(move || {
                worker_start.wait();
                drop(pin);
            });
            start.wait();
            extent.truncate(0);
            worker.join().unwrap();
            drop(extent);
            assert_eq!(group.current(), 0);
        }
    }
    #[test]
    fn zero_extents_keep_first_owner_and_retire_only_unpinned_slices() {
        let parent = MemoryCgroup::new(None);
        let first = MemoryCgroup::new(Some(parent.clone()));
        let second = MemoryCgroup::new(None);
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(first.clone()));
        let _scope = target.scope();
        let extent = CgroupReservation::new(4, CgroupMemoryKind::Shmem).unwrap();
        target.set(Some(second.clone()));
        let pin = extent.page(3).unwrap();
        let alias = pin.clone();
        extent.truncate(1);
        assert_eq!(first.current(), 2 * PAGE_SIZE as usize);
        assert_eq!(parent.current(), first.current());
        assert_eq!(second.current(), 0);
        drop(extent);
        assert_eq!(first.current(), PAGE_SIZE as usize);
        drop(pin);
        assert_eq!(first.current(), PAGE_SIZE as usize);
        drop(alias);
        assert_eq!(first.current(), 0);
        assert_eq!(parent.current(), 0);
    }
    #[test]
    fn overlapping_holes_and_truncate_preserve_late_pins_and_sibling_slices() {
        let group = MemoryCgroup::new(None);
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let _scope = target.scope();
        let extent = CgroupReservation::new(16, CgroupMemoryKind::Shmem).unwrap();
        let page = PAGE_SIZE as usize;
        let held = extent.page(6).unwrap();
        extent.punch(2, 8);
        assert_eq!(group.current(), 11 * page);
        assert!(matches!(extent.page(6), Err(MemoryError::InvalidRange)));
        extent.punch(3, 13);
        extent.punch(3, 13);
        assert_eq!(group.current(), 6 * page);
        let tail = extent.page(14).unwrap();
        extent.truncate(5);
        assert_eq!(group.current(), 4 * page);
        drop(held);
        drop(extent);
        assert_eq!(group.current(), page);
        drop(tail);
        assert_eq!(group.current(), 0);
    }
    #[test]
    fn overlapping_holes_and_tail_keep_only_pinned_slices_in_the_original_group() {
        let group = MemoryCgroup::new(None);
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let _scope = target.scope();
        let extent = CgroupReservation::new(64, CgroupMemoryKind::Shmem).unwrap();
        let p = PAGE_SIZE as usize;
        let a = extent.page(6).unwrap();
        let b = extent.page(12).unwrap();
        let c = extent.page(42).unwrap();
        extent.punch(4, 16);
        extent.punch(8, 20);
        extent.punch(40, 48);
        assert_eq!(group.current(), (64 - 16 - 8 + 3) * p);
        assert!(matches!(extent.page(6), Err(MemoryError::InvalidRange)));
        assert!(matches!(extent.page(19), Err(MemoryError::InvalidRange)));
        extent.truncate(10);
        assert_eq!(group.current(), 7 * p);
        extent.truncate(5);
        assert_eq!(group.current(), 7 * p);
        drop(b);
        assert_eq!(group.current(), 6 * p);
        drop(extent);
        assert_eq!(group.current(), 2 * p);
        drop((a, c));
        assert_eq!(group.current(), 0);
    }
    #[test]
    fn ancestor_rejection_rolls_back_whole_extent_without_page_descriptors() {
        let parent = MemoryCgroup::new(None);
        let child = MemoryCgroup::new(Some(parent.clone()));
        parent.set_limit(3 * PAGE_SIZE as usize);
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(child.clone()));
        let _scope = target.scope();
        assert!(CgroupReservation::new(1 << 28, CgroupMemoryKind::Shmem).is_err());
        assert_eq!(parent.current(), 0);
        assert_eq!(child.current(), 0);
        let extent = CgroupReservation::new(3, CgroupMemoryKind::Shmem).unwrap();
        assert_eq!(extent.0.state.inspect(|state| state.slices.len()), 0);
        assert_eq!(child.current(), 3 * PAGE_SIZE as usize);
        assert!(child
            .format_stat()
            .contains(&format!("shmem {}\n", 3 * PAGE_SIZE)));
    }
}
