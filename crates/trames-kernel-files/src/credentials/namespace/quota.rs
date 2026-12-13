// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux user namespace accounting. A namespace keeps the exact accounts
//! it charged, so a descendant does not resolve ancestor UIDs a second time.
use super::Result;
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::{
    cell::RefCell,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};

#[derive(Default)]
pub struct Accounts(BTreeMap<u32, Arc<AtomicU32>>);

/// Per-namespace directory for additional creator UIDs only. This is an
/// allocation-capable object transaction, never a short spin critical section.
/// Neither acquisition nor rollback holds two directories at once.
pub trait Registry: Default {
    fn with<T>(&self, f: impl FnOnce(&mut Accounts) -> T) -> T;
}
impl Registry for RefCell<Accounts> {
    fn with<T>(&self, f: impl FnOnce(&mut Accounts) -> T) -> T {
        f(&mut self.borrow_mut())
    }
}

pub struct Limits<R> {
    maximum: AtomicU32,
    // The first valid UID owns an inline counter for this namespace's life.
    // Never recycle it: a returning UID must not acquire two counters.
    first: AtomicU32,
    used: AtomicU32,
    others: R,
}

impl<R: Registry> Limits<R> {
    pub fn new(max: u32) -> Self {
        Self {
            maximum: AtomicU32::new(max),
            first: AtomicU32::new(u32::MAX),
            used: AtomicU32::new(0),
            others: R::default(),
        }
    }
    pub fn max(&self) -> u32 {
        self.maximum.load(Relaxed)
    }
    pub fn set(&self, max: u32) {
        self.maximum.store(max, Relaxed);
    }

    fn increment(&self, used: &AtomicU32) -> Result<()> {
        used.try_update(Relaxed, Relaxed, |n| (n < self.max()).then(|| n + 1))
            .map(|_| ())
            .map_err(|_| 28)
    }

    fn acquire(self: &Arc<Self>, uid: u32) -> Result<Charge<R>> {
        if uid == u32::MAX {
            return Err(1);
        }
        let first = match self.first.load(Relaxed) {
            u32::MAX => self
                .first
                .compare_exchange(u32::MAX, uid, Relaxed, Relaxed)
                .map_or_else(|old| old, |_| uid),
            id => id,
        };
        let other = if first == uid {
            self.increment(&self.used)?;
            None
        } else {
            Some(self.others.with(|users| {
                let count = match users.0.get(&uid) {
                    Some(count) => {
                        self.increment(count)?;
                        count.clone()
                    }
                    None => {
                        let count = Arc::new(AtomicU32::new(0));
                        self.increment(&count)?;
                        users.0.insert(uid, count.clone());
                        count
                    }
                };
                Ok::<_, u32>((uid, count))
            })?)
        };
        Ok(Charge {
            limits: self.clone(),
            other,
        })
    }

    /// Charge the immediate parent under the new creator, then each
    /// ancestor under its original creator. A failed prefix unwinds via Drop.
    pub fn charge(self: &Arc<Self>, uid: u32, parent: Option<&Charges<R>>) -> Result<Charges<R>> {
        let ancestors = parent.map_or(&[][..], |p| p.0.as_slice());
        let mut charges = Vec::with_capacity(1 + ancestors.len());
        charges.push(self.acquire(uid)?);
        for ancestor in ancestors {
            ancestor.limits.increment(ancestor.counter())?;
            charges.push(Charge {
                limits: ancestor.limits.clone(),
                other: ancestor.other.clone(),
            });
        }
        Ok(Charges(charges))
    }
}

#[must_use]
pub struct Charges<R: Registry>(Vec<Charge<R>>);

struct Charge<R: Registry> {
    limits: Arc<Limits<R>>,
    other: Option<(u32, Arc<AtomicU32>)>,
}
impl<R: Registry> Charge<R> {
    fn counter(&self) -> &AtomicU32 {
        self.other
            .as_ref()
            .map_or(&self.limits.used, |(_, count)| count)
    }
}
impl<R: Registry> Drop for Charge<R> {
    fn drop(&mut self) {
        if self.counter().fetch_sub(1, Relaxed) != 1 {
            return;
        }
        if let Some((uid, count)) = &self.other {
            self.limits.others.with(|users| {
                // An immediate creator can reuse this UID between decrement
                // and removal. An ancestor receipt always pins a live count.
                if users
                    .0
                    .get(uid)
                    .is_some_and(|entry| Arc::ptr_eq(entry, count) && entry.load(Relaxed) == 0)
                {
                    users.0.remove(uid);
                }
            });
        }
    }
}
