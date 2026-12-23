// SPDX-License-Identifier: GPL-3.0-or-later
//! Indexed metadata in small allocations, independent of host VA contiguity.
use alloc::sync::Arc;
use core::{
    cell::Cell,
    ops::{Deref, DerefMut, Index, IndexMut},
};
use trames_shared::prelude::*;

// Hosted allocators can back contiguous virtual ranges with unrelated pages.
// Keep their shift/mask lookup. On physically backed heaps split both leaves
// and directories at page boundaries. Only the list of directories grows
// contiguously, with one entry per several thousand frames.
const PAGE: usize = crate::PAGE_SIZE as usize;
const LEAVES: usize = PAGE / core::mem::size_of::<Vec<usize>>();
pub(super) type Slots<T> = Table<T, { cfg!(target_os = "none") }>;

// The original mapping owns the only slot array. A reader may copy
// physical references under a short loan, but cannot keep a reference to
// the array, its Page records or the PageBytes COW owners. There is no
// second VA index, page walk, allocation or byte access under this lock.
type TablePages = Slots<Option<crate::Page>>;

#[derive(Default)]
pub(super) struct Readers(trames_shared::state::Slot<Option<Arc<TablePages>>>);

impl Readers {
    pub(super) fn inspect<R>(
        &self,
        slot: usize,
        read: impl FnOnce(&crate::Page) -> R,
    ) -> Option<R> {
        self.0
            .with(|pages| pages.as_ref()?.get(slot)?.as_ref().map(read))
    }
}

pub(super) struct Pages {
    table: Option<Arc<TablePages>>,
    readers: Cell<Option<Arc<Readers>>>,
}
impl Pages {
    pub(super) fn new() -> Self {
        Self {
            table: None,
            readers: Cell::new(None),
        }
    }
    pub(super) fn from_table(table: TablePages) -> Result<Self, crate::MemoryError> {
        if table.is_empty() {
            return Ok(Self::new());
        }
        Ok(Self {
            table: Some(crate::fork::try_arc(table)?),
            readers: Cell::new(None),
        })
    }
    pub(super) fn try_push(
        &mut self,
        value: Option<crate::Page>,
    ) -> Result<(), crate::MemoryError> {
        if self.table.is_none() {
            self.table = Some(crate::fork::try_arc(TablePages::new())?);
        }
        self.deref_mut().try_push(value)
    }
    pub(super) fn readers(&mut self) -> Option<Arc<Readers>> {
        self.readers.get_mut().clone()
    }
    pub(super) fn expose(&self, next: Option<&Arc<Readers>>) {
        let Some(next) = next else {
            return;
        };
        if let Some(old) = self.readers.take() {
            if Arc::ptr_eq(&old, next) {
                self.readers.set(Some(old));
                return;
            }
            drop(old.0.take());
        }
        let previous = next.0.replace(self.table.clone());
        debug_assert!(previous.is_none());
        self.readers.set(Some(next.clone()));
    }
    // Joined copyout can borrow the table mutably without changing the
    // VA index. Return it to the *current* root before running another task.
    pub(super) fn resume(&mut self, mm: &crate::Mm) {
        if self.readers.get_mut().is_none() && !self.is_empty() {
            let readers = mm.mappings.with(|root| root.as_ref()?.slots.clone());
            self.expose(readers.as_ref());
        }
    }
    fn withdraw(&mut self) {
        if let Some(readers) = self.readers.get_mut().take() {
            drop(readers.0.take());
        }
    }
}
impl Drop for Pages {
    fn drop(&mut self) {
        self.withdraw();
    }
}
impl Deref for Pages {
    type Target = TablePages;
    fn deref(&self) -> &Self::Target {
        static EMPTY: TablePages = TablePages::new();
        self.table.as_deref().unwrap_or(&EMPTY)
    }
}
impl DerefMut for Pages {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.withdraw();
        let table = self
            .table
            .get_or_insert_with(|| Arc::new(TablePages::new()));
        Arc::get_mut(table).expect("exclusive original slots")
    }
}

pub(super) struct Table<T, const PAGED: bool> {
    first: Vec<Vec<T>>,
    more: Vec<Vec<Vec<T>>>,
    len: usize,
}

impl<T, const PAGED: bool> Table<T, PAGED> {
    const CHUNK: usize = {
        let size = core::mem::size_of::<T>();
        if !PAGED || size == 0 {
            256
        } else if size > PAGE {
            1
        } else {
            PAGE / size
        }
    };

    pub(super) const fn new() -> Self {
        Self {
            first: Vec::new(),
            more: Vec::new(),
            len: 0,
        }
    }
    pub(super) fn len(&self) -> usize {
        self.len
    }
    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }
    #[inline]
    fn at(index: usize) -> (usize, usize, usize) {
        let leaf = index / Self::CHUNK;
        if PAGED {
            (leaf / LEAVES, leaf % LEAVES, index % Self::CHUNK)
        } else {
            (0, leaf, index % Self::CHUNK)
        }
    }
    #[inline]
    fn directory(&self, group: usize) -> &[Vec<T>] {
        if group == 0 {
            &self.first
        } else {
            &self.more[group - 1]
        }
    }
    #[inline]
    fn directory_mut(&mut self, group: usize) -> &mut [Vec<T>] {
        if group == 0 {
            &mut self.first
        } else {
            &mut self.more[group - 1]
        }
    }
    pub(super) fn push(&mut self, value: T) {
        self.try_push(value).expect("slot storage exhausted");
    }
    /// Grow a complete leaf before publishing its directory entry. On
    /// failure even pop() on the previous last leaf must still be valid.
    pub(super) fn try_push(&mut self, value: T) -> Result<(), crate::MemoryError> {
        let (group, _, offset) = Self::at(self.len);
        if offset == 0 {
            self.try_leaf(group)?;
        }
        self.directory_mut(group).last_mut().unwrap().push(value);
        self.len += 1;
        Ok(())
    }
    fn try_leaf(&mut self, group: usize) -> Result<(), crate::MemoryError> {
        let limit = |_| crate::MemoryError::Limit;
        let mut leaf = Vec::new();
        leaf.try_reserve_exact(Self::CHUNK).map_err(limit)?;
        let mut next = Vec::new();
        let fresh = group > self.more.len();
        let dir = if fresh {
            self.more.try_reserve(1).map_err(limit)?;
            &mut next
        } else if group == 0 {
            &mut self.first
        } else {
            &mut self.more[group - 1]
        };
        if dir.len() == dir.capacity() {
            if PAGED {
                dir.try_reserve_exact(dir.len().max(4).min(LEAVES - dir.len()))
                    .map_err(limit)?;
            } else {
                dir.try_reserve(1).map_err(limit)?;
            }
        }
        dir.push(leaf);
        if fresh {
            self.more.push(next);
        }
        Ok(())
    }
    pub(super) fn pop(&mut self) -> Option<T> {
        let dir = self.more.last_mut().unwrap_or(&mut self.first);
        let chunk = dir.last_mut()?;
        let value = chunk.pop();
        self.len -= 1;
        if chunk.is_empty() {
            dir.pop();
            if dir.is_empty() {
                self.more.pop();
            }
        }
        value
    }
    pub(super) fn get(&self, index: usize) -> Option<&T> {
        let (g, c, i) = Self::at(index);
        if index >= self.len {
            return None;
        }
        self.directory(g)[c].get(i)
    }
    pub(super) fn get_mut(&mut self, index: usize) -> Option<&mut T> {
        let (g, c, i) = Self::at(index);
        if index >= self.len {
            return None;
        }
        self.directory_mut(g)[c].get_mut(i)
    }
    /// # Safety
    /// `index` must be below len, as established by the caller's live TLB.
    #[inline]
    pub(super) unsafe fn get_unchecked(&self, index: usize) -> &T {
        let (g, c, i) = Self::at(index);
        unsafe { self.directory(g).get_unchecked(c).get_unchecked(i) }
    }
    /// # Safety
    /// Same index contract as get_unchecked, with exclusive metadata ownership.
    #[inline]
    pub(super) unsafe fn get_unchecked_mut(&mut self, index: usize) -> &mut T {
        let (g, c, i) = Self::at(index);
        unsafe {
            self.directory_mut(g)
                .get_unchecked_mut(c)
                .get_unchecked_mut(i)
        }
    }
    pub(super) fn pair_mut(&mut self, first: usize, second: usize) -> (&mut T, &mut T) {
        let (a, x, i) = Self::at(first);
        let (b, y, j) = Self::at(second);
        if a != b {
            let [left, right] = match (a, b) {
                (0, b) => [&mut self.first, &mut self.more[b - 1]],
                (a, 0) => [&mut self.more[a - 1], &mut self.first],
                _ => self.more.get_disjoint_mut([a - 1, b - 1]).unwrap(),
            };
            (&mut left[x][i], &mut right[y][j])
        } else if x != y {
            let [left, right] = self.directory_mut(a).get_disjoint_mut([x, y]).unwrap();
            (&mut left[i], &mut right[j])
        } else {
            let [left, right] = self.directory_mut(a)[x].get_disjoint_mut([i, j]).unwrap();
            (left, right)
        }
    }
    pub(super) fn iter(&self) -> impl Iterator<Item = &T> {
        self.first
            .iter()
            .chain(self.more.iter().flatten())
            .flatten()
    }
    pub(super) fn iter_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.first
            .iter_mut()
            .chain(self.more.iter_mut().flatten())
            .flatten()
    }
}

// Preserve spare capacity in the final leaf on fork. Cloning Vec directly
// could move already published slots on the next push.
impl<T: Clone, const PAGED: bool> Clone for Table<T, PAGED> {
    fn clone(&self) -> Self {
        self.iter().cloned().collect()
    }
}

impl<T, const PAGED: bool> Index<usize> for Table<T, PAGED> {
    type Output = T;
    #[inline]
    fn index(&self, index: usize) -> &T {
        self.get(index).expect("slot index")
    }
}
impl<T, const PAGED: bool> IndexMut<usize> for Table<T, PAGED> {
    #[inline]
    fn index_mut(&mut self, index: usize) -> &mut T {
        self.get_mut(index).expect("slot index")
    }
}
impl<T, const PAGED: bool> FromIterator<T> for Table<T, PAGED> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        let mut slots = Self::new();
        for value in iter {
            slots.push(value);
        }
        slots
    }
}
impl<T, const PAGED: bool> IntoIterator for Table<T, PAGED> {
    type Item = T;
    type IntoIter = core::iter::Flatten<
        core::iter::Chain<
            alloc::vec::IntoIter<Vec<T>>,
            core::iter::Flatten<alloc::vec::IntoIter<Vec<Vec<T>>>>,
        >,
    >;
    fn into_iter(self) -> Self::IntoIter {
        self.first
            .into_iter()
            .chain(self.more.into_iter().flatten())
            .flatten()
    }
}

/// Stable, independently revocable slots. The original owner supplies the
/// index, so retiring a record never renumbers or moves another record.
/// Only the directory spans holes. A leaf holds at most one page of slots.
#[cfg(any(feature = "software-execution", test))]
pub(super) struct Sparse<T> {
    leaves: Slots<Leaf<T>>,
}

#[cfg(any(feature = "software-execution", test))]
struct Leaf<T> {
    slots: Vec<Option<T>>,
    live: usize,
}

#[cfg(any(feature = "software-execution", test))]
impl<T> Sparse<T> {
    const PER_LEAF: usize = {
        let size = core::mem::size_of::<Option<T>>();
        if size == 0 || size > PAGE {
            1
        } else {
            PAGE / size
        }
    };

    pub(super) fn new() -> Self {
        Self {
            leaves: Slots::new(),
        }
    }

    #[inline]
    pub(super) fn get(&self, id: usize) -> Option<&T> {
        self.leaves
            .get(id / Self::PER_LEAF)?
            .slots
            .get(id % Self::PER_LEAF)?
            .as_ref()
    }

    pub(super) fn insert(&mut self, id: usize, value: T) -> Result<(), crate::MemoryError> {
        let index = id / Self::PER_LEAF;
        while self.leaves.len() <= index {
            self.leaves.try_push(Leaf {
                slots: Vec::new(),
                live: 0,
            })?;
        }
        let leaf = &mut self.leaves[index];
        if leaf.live == 0 {
            leaf.slots
                .try_reserve_exact(Self::PER_LEAF)
                .map_err(|_| crate::MemoryError::Limit)?;
            leaf.slots.resize_with(Self::PER_LEAF, || None);
        }
        let slot = &mut leaf.slots[id % Self::PER_LEAF];
        assert!(slot.is_none(), "occupied original slot");
        *slot = Some(value);
        leaf.live += 1;
        Ok(())
    }

    pub(super) fn remove(&mut self, id: usize) -> Option<T> {
        let leaf = self.leaves.get_mut(id / Self::PER_LEAF)?;
        let value = leaf.slots.get_mut(id % Self::PER_LEAF)?.take()?;
        leaf.live -= 1;
        if leaf.live == 0 {
            leaf.slots = Vec::new();
            while !self.leaves.is_empty() && self.leaves[self.leaves.len() - 1].live == 0 {
                self.leaves.pop();
            }
        }
        Some(value)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &T> {
        self.leaves
            .iter()
            .flat_map(|leaf| leaf.slots.iter().flatten())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_slots_reclaim_holes_without_moving_a_neighbor() {
        type SparseRecords = Sparse<[usize; 19]>;
        let width = SparseRecords::PER_LEAF;
        let high = width * (LEAVES * Slots::<Leaf<[usize; 19]>>::CHUNK + 2);
        let mut records = SparseRecords::new();
        records.insert(1, [3; 19]).unwrap();
        let first = core::ptr::from_ref(records.get(1).unwrap());
        for i in [high, width, high + 1] {
            records.insert(i, [i; 19]).unwrap();
        }
        assert_eq!(
            records
                .leaves
                .iter()
                .filter(|l| l.slots.capacity() != 0)
                .count(),
            3
        );
        assert_eq!(records.remove(width), Some([width; 19]));
        assert_eq!(records.leaves[1].slots.capacity(), 0);
        assert_eq!(records.remove(high), Some([high; 19]));
        assert_eq!(records.remove(high), None);
        assert_eq!(records.get(high + 1), Some(&[high + 1; 19]));
        assert_eq!(records.get(usize::MAX), None);
        assert_eq!(records.remove(high + 1), Some([high + 1; 19]));
        assert_eq!(records.leaves.len(), 1);
        assert_eq!(first, core::ptr::from_ref(records.get(1).unwrap()));
        assert_eq!(records.remove(1), Some([3; 19]));
        assert!(records.leaves.is_empty());
    }

    #[test]
    fn growth_keeps_existing_slots_in_place_and_pairs_cross_chunks() {
        const CHUNK: usize = Slots::<usize>::CHUNK;
        let mut slots: Slots<_> = (0..CHUNK).collect();
        let first = &slots[0] as *const usize;
        for value in CHUNK..CHUNK * 3 {
            slots.push(value);
        }
        assert_eq!(first, &slots[0] as *const usize);
        for (a, b) in [(0, 1), (CHUNK - 1, CHUNK), (CHUNK * 2, 0)] {
            let (left, right) = slots.pair_mut(a, b);
            core::mem::swap(left, right);
            assert_eq!(slots[a], b);
            assert_eq!(slots[b], a);
            let (left, right) = slots.pair_mut(a, b);
            core::mem::swap(left, right);
        }
        let mut clone = slots.clone();
        while clone.len() > 1 {
            assert_eq!(clone.pop().unwrap(), clone.len());
        }
        for _ in 1..=CHUNK {
            clone.push(7);
        }
        assert_eq!(clone[CHUNK], 7);
        assert_eq!(slots.iter().copied().sum::<usize>(), (0..CHUNK * 3).sum());
    }
    #[test]
    fn directory_growth_fork_and_retirement_preserve_dense_frame_indexes() {
        // Non-power-of-two geometry, like the execution frame table.
        type Record = [usize; 19];
        type Table = super::Table<Record, true>;
        let leaf = Table::CHUNK;
        let group = leaf * LEAVES;
        let len = group * 2 + leaf / 2;
        let mut table: Table = (0..len).map(|i| [i; 19]).collect();
        assert_eq!(table.more.len(), 2);
        for directory in core::iter::once(&table.first).chain(&table.more) {
            assert!(directory.capacity() * core::mem::size_of::<Vec<Record>>() <= PAGE);
            for block in directory {
                assert!(block.capacity() * core::mem::size_of::<Record>() <= PAGE);
            }
        }
        let mut fork = table.clone();
        let last = &fork[len - 1] as *const Record;
        fork.push([len; 19]);
        assert_eq!(last, &fork[len - 1] as *const Record);
        for (a, b) in [
            (0, leaf - 1),
            (leaf, leaf - 1),
            (group - 1, group),
            (2 * group, 0),
            (group, 2 * group),
        ] {
            let (first, second) = fork.pair_mut(a, b);
            core::mem::swap(first, second);
            // SAFETY: both slots belong to the live fork prefix.
            unsafe {
                assert_eq!(fork.get_unchecked(a), &[b; 19]);
                assert_eq!(fork.get_unchecked(b), &[a; 19]);
                *fork.get_unchecked_mut(a) = [a; 19];
                *fork.get_unchecked_mut(b) = [b; 19];
            }
        }
        assert_eq!(fork.get(usize::MAX), None);
        assert!(fork.get_mut(len + 1).is_none());
        assert_eq!(table[group], [group; 19]);
        while fork.len() > group {
            assert_eq!(fork.pop().unwrap(), [fork.len(); 19]);
        }
        assert_eq!(fork.more.len(), 0);
        assert!(fork.into_iter().enumerate().all(|(i, r)| r == [i; 19]));
        for (i, v) in table.iter_mut().enumerate() {
            v[0] = len - i;
        }
        for i in 1..=len {
            assert_eq!(table.pop().unwrap()[0], i);
        }
        assert!(table.first.is_empty() && table.more.is_empty());
        assert!(table.pop().is_none());
    }
}
