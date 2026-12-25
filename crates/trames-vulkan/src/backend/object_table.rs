// SPDX-License-Identifier: GPL-3.0-or-later
//! Owner-local generational handles. The ordinary bank is a single array probe;
//! additional banks avoid imposing a million-object ceiling on host-managed use.
use super::{Arc, BTreeMap, Ordering, DOMAIN};
use alloc::vec::Vec;
use std::collections::HashMap;
pub(super) const CLIENT_ID_BIT: u64 = 1u64 << 63;
const INDEX_BITS: u32 = 20;
const CAPACITY: usize = 1 << INDEX_BITS;
const GENERATIONS: u32 = (1 << (32 - INDEX_BITS)) - 1;
struct Slot<T> {
    generation: u32,
    object: Option<Arc<T>>,
}
struct Bank<T> {
    domain: u64,
    slots: Vec<Slot<T>>,
    free: Vec<u32>,
}
fn domain() -> u64 {
    let value = DOMAIN.fetch_add(1, Ordering::Relaxed);
    assert!(
        value > 0 && value < (1u64 << 31),
        "native handle domain exhausted"
    );
    value
}
impl<T> Bank<T> {
    fn new() -> Self {
        Self {
            domain: domain(),
            slots: Vec::new(),
            free: Vec::new(),
        }
    }
    fn available(&self) -> bool {
        !self.free.is_empty() || self.slots.len() < CAPACITY
    }
    fn insert(&mut self, object: Arc<T>) -> u64 {
        let index = if let Some(i) = self.free.pop() {
            i as usize
        } else {
            let i = self.slots.len();
            self.slots.push(Slot {
                generation: 1,
                object: None,
            });
            i
        };
        let slot = &mut self.slots[index];
        slot.object = Some(object);
        (self.domain << 32) | ((slot.generation as u64) << INDEX_BITS) | index as u64
    }
    fn index(id: u64) -> usize {
        (id as usize) & (CAPACITY - 1)
    }
    fn get(&self, id: u64) -> Option<&Arc<T>> {
        let slot = self.slots.get(Self::index(id))?;
        (slot.generation == ((id as u32) >> INDEX_BITS))
            .then_some(slot.object.as_ref())
            .flatten()
    }
    #[cfg(any(windows, target_vendor = "apple"))]
    fn get_mut(&mut self, id: u64) -> Option<&mut Arc<T>> {
        let slot = self.slots.get_mut(Self::index(id))?;
        (slot.generation == ((id as u32) >> INDEX_BITS))
            .then_some(slot.object.as_mut())
            .flatten()
    }
    fn remove(&mut self, id: u64) -> Option<Arc<T>> {
        let index = Self::index(id);
        let slot = self.slots.get_mut(index)?;
        if slot.generation != ((id as u32) >> INDEX_BITS) {
            return None;
        }
        let object = slot.object.take()?;
        slot.generation += 1;
        if slot.generation <= GENERATIONS {
            self.free.push(index as u32);
        }
        Some(object)
    }
    fn clear(&mut self) {
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if slot.object.take().is_some() {
                slot.generation += 1;
                if slot.generation <= GENERATIONS {
                    self.free.push(index as u32);
                }
            }
        }
    }
}
enum Store<T> {
    Slab {
        first: Bank<T>,
        others: BTreeMap<u64, Bank<T>>,
        current: u64,
    },
    Tree {
        domain: u64,
        next: u64,
        objects: BTreeMap<u64, Arc<T>>,
    },
}
pub(super) struct ObjectTable<T> {
    store: Store<T>,
    client: HashMap<u64, Arc<T>>,
    len: usize,
}
impl<T> Default for ObjectTable<T> {
    fn default() -> Self {
        let slab = crate::acceleration::enabled();
        Self::new(slab)
    }
}
impl<T> ObjectTable<T> {
    fn new(slab: bool) -> Self {
        Self {
            store: if slab {
                let first = Bank::new();
                let current = first.domain;
                Store::Slab {
                    first,
                    others: BTreeMap::new(),
                    current,
                }
            } else {
                Store::Tree {
                    domain: domain(),
                    next: 1,
                    objects: BTreeMap::new(),
                }
            },
            client: HashMap::new(),
            len: 0,
        }
    }
    pub(super) fn insert_at(&mut self, id: u64, object: Arc<T>) -> bool {
        if id & CLIENT_ID_BIT == 0 || self.client.contains_key(&id) {
            return false;
        }
        self.client.insert(id, object);
        self.len += 1;
        true
    }
    pub(super) fn insert(&mut self, object: Arc<T>) -> u64 {
        let id = match &mut self.store {
            Store::Tree {
                domain,
                next,
                objects,
            } => {
                assert!(
                    *next <= u32::MAX as u64,
                    "native tree handle domain exhausted"
                );
                let id = (*domain << 32) | *next;
                *next += 1;
                objects.insert(id, object);
                id
            }
            Store::Slab {
                first,
                others,
                current,
            } => {
                if first.available() {
                    first.insert(object)
                } else {
                    if !others.get(current).is_some_and(Bank::available) {
                        // Only reached when a full million-slot bank exhausts
                        // capacity. Reuse an available overflow bank before growth.
                        if let Some((&id, _)) = others.iter().find(|(_, b)| b.available()) {
                            *current = id;
                        } else {
                            let bank = Bank::new();
                            *current = bank.domain;
                            others.insert(*current, bank);
                        }
                    }
                    others.get_mut(current).unwrap().insert(object)
                }
            }
        };
        self.len += 1;
        id
    }
    pub(super) fn get(&self, id: &u64) -> Option<&Arc<T>> {
        if *id & CLIENT_ID_BIT != 0 {
            return self.client.get(id);
        }
        match &self.store {
            Store::Tree { objects, .. } => objects.get(id),
            Store::Slab { first, others, .. } => {
                let domain = *id >> 32;
                if domain == first.domain {
                    first.get(*id)
                } else {
                    others.get(&domain)?.get(*id)
                }
            }
        }
    }
    #[cfg(any(windows, target_vendor = "apple"))]
    pub(super) fn get_mut(&mut self, id: &u64) -> Option<&mut Arc<T>> {
        if *id & CLIENT_ID_BIT != 0 {
            return self.client.get_mut(id);
        }
        match &mut self.store {
            Store::Tree { objects, .. } => objects.get_mut(id),
            Store::Slab { first, others, .. } => {
                let domain = *id >> 32;
                if domain == first.domain {
                    first.get_mut(*id)
                } else {
                    others.get_mut(&domain)?.get_mut(*id)
                }
            }
        }
    }
    pub(super) fn remove(&mut self, id: &u64) -> Option<Arc<T>> {
        let value = if *id & CLIENT_ID_BIT != 0 {
            self.client.remove(id)
        } else {
            match &mut self.store {
                Store::Tree { objects, .. } => objects.remove(id),
                Store::Slab { first, others, .. } => {
                    let domain = *id >> 32;
                    if domain == first.domain {
                        first.remove(*id)
                    } else {
                        others.get_mut(&domain)?.remove(*id)
                    }
                }
            }
        };
        if value.is_some() {
            self.len -= 1;
        }
        value
    }
    pub(super) fn clear(&mut self) {
        self.client.clear();
        match &mut self.store {
            Store::Tree { objects, .. } => objects.clear(),
            Store::Slab { first, others, .. } => {
                first.clear();
                for bank in others.values_mut() {
                    bank.clear();
                }
            }
        }
        self.len = 0;
    }
    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }
    // Explicit rollback adapters. The default pool paths use their own children
    // and live recording interests, never these whole-table scans.
    pub(super) fn values(&self) -> impl Iterator<Item = &Arc<T>> {
        let (tree, first, others) = match &self.store {
            Store::Tree { objects, .. } => (Some(objects), None, None),
            Store::Slab { first, others, .. } => (None, Some(first), Some(others)),
        };
        self.client
            .values()
            .chain(tree.into_iter().flat_map(|t| t.values()))
            .chain(
                first
                    .into_iter()
                    .flat_map(|b| b.slots.iter().filter_map(|s| s.object.as_ref())),
            )
            .chain(
                others
                    .into_iter()
                    .flat_map(|o| o.values())
                    .flat_map(|b| b.slots.iter().filter_map(|s| s.object.as_ref())),
            )
    }
    pub(super) fn retain(&mut self, mut keep: impl FnMut(&u64, &mut Arc<T>) -> bool) {
        let before_client = self.client.len();
        self.client.retain(|id, o| keep(id, o));
        self.len -= before_client - self.client.len();
        match &mut self.store {
            Store::Tree { objects, .. } => {
                let before = objects.len();
                objects.retain(|id, o| keep(id, o));
                self.len -= before - objects.len();
            }
            Store::Slab { first, others, .. } => {
                for bank in std::iter::once(first).chain(others.values_mut()) {
                    for index in 0..bank.slots.len() {
                        let slot = &mut bank.slots[index];
                        if let Some(object) = slot.object.as_mut() {
                            let id = (bank.domain << 32)
                                | ((slot.generation as u64) << INDEX_BITS)
                                | index as u64;
                            if !keep(&id, object) {
                                bank.remove(id);
                                self.len -= 1;
                            }
                        }
                    }
                }
            }
        }
    }
}
impl<T> std::ops::Index<&u64> for ObjectTable<T> {
    type Output = Arc<T>;
    fn index(&self, id: &u64) -> &Self::Output {
        self.get(id).expect("owned native object handle")
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_foreign_clear_and_exhausted_generation_handles_never_alias() {
        for slab in [false, true] {
            let mut table = ObjectTable::new(slab);
            let mut other = ObjectTable::new(slab);
            let id = table.insert(Arc::new(7));
            let foreign = other.insert(Arc::new(9));
            assert!(table.get(&foreign).is_none());
            assert!(table.get(&0).is_none());
            assert_eq!(**table.get(&id).unwrap(), 7);
            table.remove(&id).unwrap();
            assert!(table.get(&id).is_none());
            let fresh = table.insert(Arc::new(11));
            assert_ne!(fresh, id);
            table.clear();
            assert!(table.get(&fresh).is_none());
            let after = table.insert(Arc::new(12));
            assert_ne!(after, fresh);
        }
        let mut bank = Bank::new();
        let object = Arc::new(0);
        let first = bank.insert(object.clone());
        bank.remove(first).unwrap();
        for _ in 1..GENERATIONS {
            let id = bank.insert(object.clone());
            bank.remove(id).unwrap();
        }
        assert!(bank.free.is_empty());
        let next = bank.insert(object);
        assert_eq!(Bank::<usize>::index(next), 1);
        assert!(bank.get(first).is_none());
    }
    #[test]
    fn host_managed_tables_can_grow_past_one_bank_without_a_new_smoke_limit() {
        let mut table = ObjectTable::new(true);
        let object = Arc::new(17);
        let mut last = 0;
        for _ in 0..=CAPACITY {
            last = table.insert(object.clone());
        }
        assert_eq!(**table.get(&last).unwrap(), 17);
        assert_eq!(table.len, CAPACITY + 1);
        table.remove(&last).unwrap();
        assert!(table.get(&last).is_none());
        table.clear();
        assert!(table.is_empty());
    }
    #[test]
    fn client_assigned_handles_stay_disjoint_and_reject_collisions() {
        for slab in [false, true] {
            let mut table = ObjectTable::new(slab);
            let host_id = table.insert(Arc::new(1));
            assert_eq!(host_id & CLIENT_ID_BIT, 0);
            assert!(!table.insert_at(42, Arc::new(2)));
            let cid = CLIENT_ID_BIT | 1;
            assert!(table.insert_at(cid, Arc::new(3)));
            assert!(!table.insert_at(cid, Arc::new(4)));
            assert_eq!(**table.get(&cid).unwrap(), 3);
            assert_eq!(table.len, 2);
            assert_eq!(*table.remove(&cid).unwrap(), 3);
            assert!(table.get(&cid).is_none());
            assert_eq!(table.len, 1);
            assert!(table.insert_at(CLIENT_ID_BIT | 2, Arc::new(5)));
            table.retain(|id, _| *id == host_id);
            assert_eq!(table.len, 1);
            assert!(table.get(&(CLIENT_ID_BIT | 2)).is_none());
            table.clear();
            assert!(table.is_empty());
        }
    }
}
