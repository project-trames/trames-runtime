// SPDX-License-Identifier: GPL-3.0-or-later
//! IPC IDs combine a slot with an allocation sequence. Statistics enumerate
//! slots, whereas operations must match the entire published identity.
use super::{Errno, Result};
use alloc::sync::Arc;
use trames_shared::intervals::Ordered;

const MASK: u32 = 32767;
pub(crate) struct Directory<T> {
    next: u32,
    slots: Ordered<u32, (u32, Arc<T>)>,
    keys: Ordered<i32, u32>,
    pub(crate) units: u64,
}
impl<T> Default for Directory<T> {
    fn default() -> Self {
        Self {
            next: 0,
            slots: Default::default(),
            keys: Default::default(),
            units: 0,
        }
    }
}
impl<T> Clone for Directory<T> {
    fn clone(&self) -> Self {
        Self {
            next: self.next,
            slots: self.slots.clone(),
            keys: self.keys.clone(),
            units: self.units,
        }
    }
}
impl<T> Directory<T> {
    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }
    pub(crate) fn last(&self) -> u64 {
        self.slots
            .last_key_value()
            .map_or(0, |(&slot, _)| slot.into())
    }
    pub(crate) fn entries(&self) -> impl Iterator<Item = &Arc<T>> {
        self.slots.iter().map(|(_, (_, obj))| obj)
    }
    pub(crate) fn lookup(&self, id: u32, by_index: bool) -> Result<&Arc<T>> {
        let index = if by_index { id } else { id & MASK };
        self.slots
            .get(&index)
            .filter(|(live, _)| by_index || *live == id)
            .map(|(_, obj)| obj)
            .ok_or(Errno(22))
    }
    pub(crate) fn find(&self, key: i32, flags: u32) -> Result<Option<(u32, &Arc<T>)>> {
        if key == 0 {
            return Ok(None);
        }
        match self.keys.get(&key) {
            Some(_) if flags & 0x600 == 0x600 => Err(Errno(17)),
            Some(&id) => Ok(Some((id, self.lookup(id, false)?))),
            None if flags & 0x200 == 0 => Err(Errno(2)),
            None => Ok(None),
        }
    }
    pub(crate) fn create(
        &mut self,
        key: i32,
        maximum: usize,
        build: impl FnOnce(u32) -> T,
    ) -> Result<u32> {
        if self.len() >= maximum || self.len() > MASK as usize {
            return Err(Errno(28));
        }
        let id = loop {
            let id = self.next;
            self.next = (id + 1) & 0x7fff_ffff;
            if !self.slots.contains_key(&(id & MASK)) {
                break id;
            }
        };
        self.slots.insert(id & MASK, (id, Arc::new(build(id))));
        if key != 0 {
            self.keys.insert(key, id);
        }
        Ok(id)
    }
    // A deleted segment can outlive a new binding of the same key.
    pub(crate) fn unlink(&mut self, key: i32, id: u32) {
        if self.keys.get(&key) == Some(&id) {
            self.keys.remove(&key);
        }
    }
    pub(crate) fn remove(&mut self, key: i32, id: u32) {
        self.lookup(id, false).expect("live IPC identity");
        self.unlink(key, id);
        self.slots.remove(&(id & MASK));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reused_slot_is_enumerable_but_never_accepts_the_old_id() {
        let mut d = Directory::default();
        let id = d.create(9, 32000, |_| 41).unwrap();
        d.remove(9, id);
        d.next = MASK + 1;
        let new = d.create(9, 32000, |_| 42).unwrap();
        assert_eq!(d.lookup(id, false), Err(Errno(22)));
        assert_eq!(**d.lookup(id, true).unwrap(), 42);
        assert_eq!(**d.lookup(new, false).unwrap(), 42);
        assert_eq!(d.lookup(new, true), Err(Errno(22)));
        assert_eq!(d.last(), 0);
        d.unlink(9, id);
        assert_eq!(d.find(9, 0).unwrap().unwrap().0, new);
        assert!(matches!(d.find(9, 0x600), Err(Errno(17))));
    }
}
