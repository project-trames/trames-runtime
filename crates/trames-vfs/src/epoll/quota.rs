// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux epoll watches are charged to the real uid of the epoll creator.
//! Independent of the process installing or closing a transferred file.
use super::*;
use alloc::sync::Weak;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use trames_shared::{collections::CatalogMap, state::Catalog};

pub(crate) const PATH: &[u8] = b"/proc/sys/fs/epoll/max_user_watches";
const AUTO: usize = usize::MAX;
pub(crate) struct Limits {
    maximum: AtomicUsize,
    users: Catalog<CatalogMap<u32, Weak<User>>>,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            maximum: AtomicUsize::new(AUTO),
            users: Default::default(),
        }
    }
}
impl Limits {
    pub(crate) fn initialize(&self, memory: usize) {
        if memory == 0 {
            return;
        }
        // Linux 7.0 arm64 reference: eventpoll_epi and eventpoll_pwq
        // object sizes. This is the guest policy, independent of host ABI.
        const ITEM_BYTES: usize = 120 + 64;
        let page = trames_memory::PAGE_SIZE as usize;
        let watches = (memory / page / 25) * page / ITEM_BYTES;
        let _ = self
            .maximum
            .compare_exchange(AUTO, watches, Relaxed, Relaxed);
    }
    pub(crate) fn get(&self) -> usize {
        self.maximum.load(Relaxed).min(isize::MAX as usize)
    }
    pub(crate) fn set(&self, value: usize) {
        self.maximum.store(value, Relaxed)
    }
    pub(super) fn user(self: &Arc<Self>, uid: u32) -> Arc<User> {
        if let Some(user) = self
            .users
            .inspect(|map| map.get(&uid).and_then(Weak::upgrade))
        {
            return user;
        }
        let candidate = Arc::new(User {
            uid,
            limits: self.clone(),
            count: AtomicUsize::new(0),
        });
        self.users.edit(|map| {
            if let Some(user) = map.get(&uid).and_then(Weak::upgrade) {
                return user;
            }
            map.insert(uid, Arc::downgrade(&candidate));
            candidate.clone()
        })
    }
}
pub(super) struct User {
    uid: u32,
    limits: Arc<Limits>,
    count: AtomicUsize,
}
impl Drop for User {
    fn drop(&mut self) {
        self.limits.users.edit(|users| {
            if users
                .get(&self.uid)
                .is_some_and(|user| core::ptr::eq(user.as_ptr(), self))
            {
                users.remove(&self.uid);
            }
        });
    }
}
impl User {
    pub(super) fn charge(self: &Arc<Self>) -> Result<Charge> {
        self.count
            .try_update(Relaxed, Relaxed, |used| {
                (used < self.limits.get()).then(|| used + 1)
            })
            .map_err(|_| Errno(28))?;
        Ok(Charge(self.clone()))
    }
}
pub(super) struct Charge(Arc<User>);
impl Drop for Charge {
    fn drop(&mut self) {
        self.0.count.fetch_sub(1, Relaxed);
    }
}
