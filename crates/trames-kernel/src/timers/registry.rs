// SPDX-License-Identifier: GPL-3.0-or-later
use alloc::{collections::BTreeMap, vec::Vec};

/// Positive POSIX IDs are never reused. Negative IDs refer to ITIMER_REAL.
/// Reserve before copyout and publish only after the original copy succeeds.
pub struct Registry<T> {
    next_id: i32,
    pub(crate) timers: BTreeMap<i32, (u32, T)>,
    pub(crate) reserved: BTreeMap<i32, u32>,
}
impl<T> Default for Registry<T> {
    fn default() -> Self {
        Self {
            next_id: 1,
            timers: BTreeMap::new(),
            reserved: BTreeMap::new(),
        }
    }
}
impl<T> Registry<T> {
    pub fn reserve(&mut self, owner: u32) -> Result<i32, u32> {
        if self.timers.range(1..).count() + self.reserved.len() >= 32 {
            return Err(11);
        }
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or(11u32)?;
        self.reserved.insert(id, owner);
        Ok(id)
    }
    pub fn cancel(&mut self, id: i32) {
        self.reserved.remove(&id);
    }
    pub fn publish(&mut self, id: i32, owner: u32, timer: T) -> Result<(), u32> {
        if self.reserved.get(&id) != Some(&owner) {
            return Err(22);
        }
        self.reserved.remove(&id);
        self.timers.insert(id, (owner, timer));
        Ok(())
    }
    pub fn real(&mut self, owner: u32, create: impl FnOnce() -> T) -> &T {
        &self
            .timers
            .entry(-(owner as i32))
            .or_insert_with(|| (owner, create()))
            .1
    }
    pub fn lookup(&self, owner: u32, id: i32) -> Option<&T> {
        self.timers
            .get(&id)
            .filter(|(tgid, _)| *tgid == owner)
            .map(|(_, t)| t)
    }
    pub fn scheduled(&self, id: i32) -> Option<&T> {
        self.timers.get(&id).map(|(_, t)| t)
    }
    pub fn remove(&mut self, id: i32) -> Option<T> {
        self.timers.remove(&id).map(|(_, t)| t)
    }
    /// A pending old-image copy may finish after exec, or even after PID reuse.
    /// Invalidate its reservation in the same transaction as the live timers.
    pub fn clear_process(&mut self, owner: u32, exec: bool) -> Vec<(i32, T)> {
        self.reserved.retain(|_, tgid| *tgid != owner);
        let ids: Vec<_> = self
            .timers
            .iter()
            .filter_map(|(&id, (tgid, _))| (*tgid == owner && (!exec || id > 0)).then_some(id))
            .collect();
        ids.into_iter()
            .map(|id| (id, self.remove(id).unwrap()))
            .collect()
    }
}
