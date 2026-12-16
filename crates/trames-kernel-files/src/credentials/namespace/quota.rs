// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux user namespace accounting. A namespace keeps the exact accounts
//! it charged, so a descendant does not resolve ancestor UIDs a second time.
use super::Result;
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::{
    cell::RefCell,
    sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
};

#[derive(Clone, Default)]
pub struct Accounts(BTreeMap<u32, Arc<AtomicU32>>);

/// Per-namespace directory for additional creator UIDs only. This is an
/// allocation-capable object transaction, never a short spin critical section.
/// Neither acquisition nor rollback holds two directories at once.
pub trait Registry: Default {
    /// Directory edits can replay on contention. Never charge a published
    /// counter or perform other externally visible work inside the edit.
    fn with<T>(&self, f: impl Fn(&mut Accounts) -> T) -> T;
    fn inspect<T>(&self, f: impl Fn(&Accounts) -> T) -> T {
        self.with(|accounts| f(accounts))
    }
}
impl Registry for RefCell<Accounts> {
    fn with<T>(&self, f: impl Fn(&mut Accounts) -> T) -> T {
        f(&mut self.borrow_mut())
    }
}

/// Separate Linux ucounts resources. UIDs are kernel identities, never
/// remapped on release or for a watch added through a transferred FD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    User,
    Mount,
    Pid,
    Uts,
    Ipc,
    Network,
    Cgroup,
    InotifyInstances,
    InotifyWatches,
}
impl Kind {
    pub const ALL: [Self; 9] = [
        Self::User,
        Self::Mount,
        Self::Pid,
        Self::Uts,
        Self::Ipc,
        Self::Network,
        Self::Cgroup,
        Self::InotifyInstances,
        Self::InotifyWatches,
    ];
    pub const fn name(self) -> &'static [u8] {
        match self {
            Self::User => b"max_user_namespaces",
            Self::Mount => b"max_mnt_namespaces",
            Self::Pid => b"max_pid_namespaces",
            Self::Uts => b"max_uts_namespaces",
            Self::Ipc => b"max_ipc_namespaces",
            Self::Network => b"max_net_namespaces",
            Self::Cgroup => b"max_cgroup_namespaces",
            Self::InotifyInstances => b"max_inotify_instances",
            Self::InotifyWatches => b"max_inotify_watches",
        }
    }
    pub fn at(path: &[u8]) -> Option<Self> {
        let name = path.strip_prefix(b"/proc/sys/user/")?;
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

pub struct Limits<R> {
    buckets: [Bucket<R>; Kind::ALL.len()],
}
struct Bucket<R> {
    maximum: AtomicU64,
    // The first valid UID owns an inline counter for this namespace's life.
    // Never recycle it: a returning UID must not acquire two counters.
    first: AtomicU32,
    used: AtomicU32,
    others: R,
}

impl<R: Registry> Limits<R> {
    pub fn new(max: u32) -> Self {
        Self {
            buckets: Kind::ALL.map(|_| Bucket {
                maximum: AtomicU64::new(max as u64),
                first: AtomicU32::new(u32::MAX),
                used: AtomicU32::new(0),
                others: R::default(),
            }),
        }
    }
    // One extra bit distinguishes a pending memory policy from an explicit
    // write of the very same ceiling. Late runtime snapshots never reset it.
    const AUTO_WATCHES: u64 = (1 << 32) | (1 << 20);
    pub fn initial(max: u32) -> Self {
        let limits = Self::new(max);
        limits.set_for(Kind::InotifyInstances, crate::inotify::DEFAULT_INSTANCES);
        limits
            .bucket(Kind::InotifyWatches)
            .maximum
            .store(Self::AUTO_WATCHES, Relaxed);
        limits
    }
    pub fn initialize_watches(&self, memory: usize, page: usize) {
        if memory != 0 {
            let value = crate::inotify::default_watches(memory, page);
            let _ = self.bucket(Kind::InotifyWatches).maximum.compare_exchange(
                Self::AUTO_WATCHES,
                value as u64,
                Relaxed,
                Relaxed,
            );
        }
    }
    fn bucket(&self, kind: Kind) -> &Bucket<R> {
        &self.buckets[kind as usize]
    }
    pub fn max_for(&self, kind: Kind) -> u32 {
        self.bucket(kind).limit()
    }
    pub fn set_for(&self, kind: Kind, max: u32) {
        self.bucket(kind).maximum.store(max as u64, Relaxed);
    }
    pub fn max(&self) -> u32 {
        self.max_for(Kind::User)
    }
    pub fn set(&self, max: u32) {
        self.set_for(Kind::User, max)
    }

    fn acquire(self: &Arc<Self>, kind: Kind, uid: u32) -> Result<Charge<R>> {
        let bucket = self.bucket(kind);
        if uid == u32::MAX {
            return Err(1);
        }
        let first = match bucket.first.load(Relaxed) {
            u32::MAX => bucket
                .first
                .compare_exchange(u32::MAX, uid, Relaxed, Relaxed)
                .map_or_else(|old| old, |_| uid),
            id => id,
        };
        let other = if first == uid {
            bucket.increment(&bucket.used)?;
            None
        } else {
            Some((uid, bucket.acquire_other(uid)?))
        };
        Ok(Charge {
            limits: self.clone(),
            kind,
            uid,
            other,
        })
    }

    /// Charge the immediate parent under the new creator, then each
    /// ancestor under its original creator. A failed prefix unwinds via Drop.
    pub fn charge(self: &Arc<Self>, uid: u32, parent: Option<&Charges<R>>) -> Result<Charges<R>> {
        self.charge_for(Kind::User, uid, parent)
    }

    /// Each ancestor's creator is taken from the immutable user-namespace
    /// chain. Other resource types have independent counters for that UID.
    pub fn charge_for(
        self: &Arc<Self>,
        kind: Kind,
        uid: u32,
        parent: Option<&Charges<R>>,
    ) -> Result<Charges<R>> {
        let ancestors = parent.map_or(&[][..], |p| p.0.as_slice());
        let mut charges = Vec::new();
        charges
            .try_reserve_exact(1 + ancestors.len())
            .map_err(|_| 12u32)?;
        charges.push(self.acquire(kind, uid)?);
        for ancestor in ancestors {
            if kind != ancestor.kind {
                charges.push(ancestor.limits.acquire(kind, ancestor.uid)?);
                continue;
            }
            ancestor.limits.bucket(kind).increment(ancestor.counter())?;
            charges.push(Charge {
                limits: ancestor.limits.clone(),
                kind,
                uid: ancestor.uid,
                other: ancestor.other.clone(),
            });
        }
        Ok(Charges(charges))
    }
}

impl<R: Registry> Bucket<R> {
    fn acquire_other(&self, uid: u32) -> Result<Arc<AtomicU32>> {
        let mut found = self.others.inspect(|users| users.0.get(&uid).cloned());
        loop {
            if let Some(count) = found {
                // Zero retires this exact counter. If the last release won
                // the race, the UID needs a new entry, never a resurrection.
                match count.try_update(Relaxed, Relaxed, |n| {
                    (n != 0 && n < self.limit()).then(|| n + 1)
                }) {
                    Ok(_) => return Ok(count),
                    Err(0) => {}
                    Err(_) => return Err(28),
                }
            }
            // Publish the first receipt with its entry. Discarded directory
            // versions only hold a private candidate, so no rollback is due.
            let candidate = Arc::new(AtomicU32::new(1));
            found = self.others.with(|users| {
                if let Some(live) = users.0.get(&uid).filter(|n| n.load(Relaxed) != 0) {
                    return Ok(Some(live.clone()));
                }
                if self.limit() == 0 {
                    return Err(28u32);
                }
                users.0.insert(uid, candidate.clone());
                Ok(None)
            })?;
            if found.is_none() {
                return Ok(candidate);
            }
        }
    }
}

impl<R> Bucket<R> {
    fn limit(&self) -> u32 {
        self.maximum.load(Relaxed) as u32
    }
    fn increment(&self, used: &AtomicU32) -> Result<()> {
        used.try_update(Relaxed, Relaxed, |n| (n < self.limit()).then(|| n + 1))
            .map(|_| ())
            .map_err(|_| 28)
    }
}

#[must_use]
pub struct Charges<R: Registry>(Vec<Charge<R>>);

impl<R: Registry> Charges<R> {
    /// A new resource owned by this exact creator and its original ancestors.
    /// Partial acquisition rolls back on failure, including the leaf charge.
    pub fn related(&self, kind: Kind) -> Result<Self> {
        let mut charges = Vec::new();
        charges.try_reserve_exact(self.0.len()).map_err(|_| 12u32)?;
        for creator in &self.0 {
            charges.push(creator.limits.acquire(kind, creator.uid)?);
        }
        Ok(Self(charges))
    }
}

struct Charge<R: Registry> {
    limits: Arc<Limits<R>>,
    kind: Kind,
    uid: u32,
    other: Option<(u32, Arc<AtomicU32>)>,
}
impl<R: Registry> Charge<R> {
    fn counter(&self) -> &AtomicU32 {
        self.other
            .as_ref()
            .map_or(&self.limits.bucket(self.kind).used, |(_, count)| count)
    }
}
impl<R: Registry> Drop for Charge<R> {
    fn drop(&mut self) {
        if self.counter().fetch_sub(1, Relaxed) != 1 {
            return;
        }
        if let Some((uid, count)) = &self.other {
            self.limits.bucket(self.kind).others.with(|users| {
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
