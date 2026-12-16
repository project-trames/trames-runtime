// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-CPU identity and user/mm charges. Only prepared values participate
//! in retries. A losing candidate or a live mapping drops outside publication.
use super::{Errno, Result};
use alloc::sync::Arc;
use trames_shared::{collections::CatalogMap, state::Catalog};

pub(super) struct Cpus<T>(Catalog<CatalogMap<u32, Arc<T>>>);
impl<T> Default for Cpus<T> {
    fn default() -> Self {
        Self(Default::default())
    }
}
impl<T> Cpus<T> {
    pub(super) fn get(&self, id: u32) -> Option<Arc<T>> {
        self.0.inspect(|map| map.get(&id).cloned())
    }
    pub(super) fn get_or_insert(&self, id: u32, prepare: impl FnOnce() -> T) -> Arc<T> {
        if let Some(existing) = self.get(id) {
            return existing;
        }
        let prepared = Arc::new(prepare());
        self.0.edit(|map| {
            if let Some(existing) = map.get(&id) {
                return existing.clone();
            }
            map.insert(id, prepared.clone());
            prepared.clone()
        })
    }
}

#[derive(Clone, Default)]
pub(super) struct Usage {
    user: CatalogMap<u32, u64>,
    pinned: CatalogMap<u64, u64>,
}
impl Usage {
    pub(super) fn alias(&mut self, uid: u32, bytes: u64) {
        let used = self.user.get(&uid).copied().unwrap_or(0);
        self.user.insert(uid, used + bytes);
    }
    pub(super) fn reserve(
        &mut self,
        uid: u32,
        mm: u64,
        bytes: u64,
        allowance: u64,
        limit: Option<u64>,
    ) -> Result<(u64, u64)> {
        let used = self.user.get(&uid).copied().unwrap_or(0);
        let user = bytes.min(allowance.saturating_sub(used));
        let extra = bytes - user;
        let pinned = self.pinned.get(&mm).copied().unwrap_or(0);
        let next = pinned.checked_add(extra).ok_or(Errno(12))?;
        if limit.is_some_and(|limit| next > limit) {
            return Err(Errno(1));
        }
        if user != 0 {
            self.user.insert(uid, used + user);
        }
        if extra != 0 {
            self.pinned.insert(mm, next);
        }
        Ok((user, extra))
    }
    pub(super) fn release(&mut self, uid: u32, mm: u64, user: u64, pinned: u64) {
        if user != 0 {
            let used = self.user.get_mut(&uid).unwrap();
            *used -= user;
            if *used == 0 {
                self.user.remove(&uid);
            }
        }
        if pinned != 0 {
            let used = self.pinned.get_mut(&mm).unwrap();
            *used -= pinned;
            if *used == 0 {
                self.pinned.remove(&mm);
            }
        }
    }
}
