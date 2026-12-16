// SPDX-License-Identifier: GPL-3.0-or-later
//! A pipe owns its capacity charge, including empty slots. Only first
//! admission needs the instance's real-UID directory. Closing and resizing
//! use the original per-user counter directly, even after credentials change.
use super::{Errno, Result, PAGE_BYTES, PIPE_CAPACITY};
use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

const DEFAULT_MAX: u32 = 1 << 20;
const DEFAULT_PAGES: u64 = (PIPE_CAPACITY / PAGE_BYTES) as u64;

#[derive(Clone, Copy, Default)]
pub struct Privileges {
    pub resource: bool,
    pub admin: bool,
}
impl Privileges {
    pub fn from_caps(has: impl Fn(u32) -> bool) -> Self {
        use crate::credentials::capabilities::{SYS_ADMIN, SYS_RESOURCE};
        Self {
            resource: has(SYS_RESOURCE),
            admin: has(SYS_ADMIN),
        }
    }
    fn limited(self) -> bool {
        !self.resource && !self.admin
    }
}

#[derive(Clone, Copy)]
pub enum Setting {
    MaxSize,
    Soft,
    Hard,
}
impl Setting {
    pub fn at(path: &[u8]) -> Option<Self> {
        match path {
            b"/proc/sys/fs/pipe-max-size" => Some(Self::MaxSize),
            b"/proc/sys/fs/pipe-user-pages-soft" => Some(Self::Soft),
            b"/proc/sys/fs/pipe-user-pages-hard" => Some(Self::Hard),
            _ => None,
        }
    }
}

pub struct Limits {
    max: AtomicU32,
    soft: AtomicU64,
    hard: AtomicU64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max: AtomicU32::new(DEFAULT_MAX),
            soft: AtomicU64::new(1024 * DEFAULT_PAGES),
            hard: AtomicU64::new(0),
        }
    }
}
pub(super) fn rounded(value: u32) -> Result<u32> {
    value
        .max(PAGE_BYTES as u32)
        .checked_next_power_of_two()
        .ok_or(Errno(22))
}
impl Limits {
    pub fn read(&self, setting: Setting) -> u64 {
        match setting {
            Setting::MaxSize => self.max.load(Relaxed).into(),
            Setting::Soft => self.soft.load(Relaxed),
            Setting::Hard => self.hard.load(Relaxed),
        }
    }
    pub fn write(&self, setting: Setting, bytes: &[u8], position: u64) -> Result<usize> {
        let (value, n) = crate::sysctl::unsigned(bytes, position, 0, u64::MAX)?;
        if let Some(value) = value {
            match setting {
                Setting::MaxSize => self.max.store(
                    rounded(u32::try_from(value).map_err(|_| Errno(22))?)?,
                    Relaxed,
                ),
                Setting::Soft => self.soft.store(value, Relaxed),
                Setting::Hard => self.hard.store(value, Relaxed),
            }
        }
        Ok(n)
    }
    fn over(&self, setting: Setting, total: u64) -> bool {
        let limit = self.read(setting);
        limit != 0 && total > limit
    }
}

#[derive(Clone, Default)]
pub struct Users {
    pub limits: Arc<Limits>,
    entries: BTreeMap<u32, Weak<User>>,
    sweep: usize,
}
impl Users {
    pub fn find(&self, uid: u32) -> Option<Arc<User>> {
        self.entries.get(&uid).and_then(Weak::upgrade)
    }
    pub fn get(&mut self, uid: u32) -> Arc<User> {
        if let Some(user) = self.find(uid) {
            return user;
        }
        // Amortize cleanup for short-lived UIDs without a fixed user limit.
        if self.entries.len() >= self.sweep {
            self.entries.retain(|_, user| user.strong_count() != 0);
            self.sweep = self.entries.len().saturating_mul(2).max(32);
        }
        let user = Arc::new(User {
            limits: self.limits.clone(),
            pages: AtomicU64::new(0),
        });
        self.entries.insert(uid, Arc::downgrade(&user));
        user
    }
}
pub struct User {
    limits: Arc<Limits>,
    pages: AtomicU64,
}
pub(super) struct Charge {
    user: Arc<User>,
    pages: u64,
}
impl Charge {
    pub(super) fn new(user: Arc<User>, caps: Privileges, fifo: bool) -> Result<Self> {
        let limits = &user.limits;
        let mut pages = DEFAULT_PAGES;
        if !caps.resource {
            pages = pages.min(limits.read(Setting::MaxSize) / PAGE_BYTES as u64);
        }
        let mut total = user.pages.fetch_add(pages, Relaxed) + pages;
        if caps.limited() && limits.over(Setting::Soft, total) {
            // Linux re-accounts the reduced default before checking hard.
            const MIN: u64 = 2;
            let delta = MIN.wrapping_sub(pages);
            total = user.pages.fetch_add(delta, Relaxed).wrapping_add(delta);
            pages = MIN;
        }
        if caps.limited() && limits.over(Setting::Hard, total) {
            user.pages.fetch_sub(pages, Relaxed);
            return Err(Errno(if fifo { 12 } else { 23 }));
        }
        Ok(Self { user, pages })
    }
    pub(super) fn capacity(&self) -> usize {
        self.pages as usize * PAGE_BYTES
    }
    pub(super) fn resize(&mut self, bytes: usize, caps: Privileges) -> Result<()> {
        if bytes > self.capacity()
            && !caps.resource
            && bytes as u64 > self.user.limits.read(Setting::MaxSize)
        {
            return Err(Errno(1));
        }
        self.resize_queue(bytes, caps)
    }
    pub(super) fn resize_queue(&mut self, bytes: usize, caps: Privileges) -> Result<()> {
        let pages = (bytes / PAGE_BYTES) as u64;
        if pages > self.pages {
            let limits = &self.user.limits;
            let delta = pages - self.pages;
            let total = self.user.pages.fetch_add(delta, Relaxed) + delta;
            if caps.limited()
                && (limits.over(Setting::Soft, total) || limits.over(Setting::Hard, total))
            {
                self.user.pages.fetch_sub(delta, Relaxed);
                return Err(Errno(1));
            }
        } else if pages < self.pages {
            self.user.pages.fetch_sub(self.pages - pages, Relaxed);
        }
        self.pages = pages;
        Ok(())
    }
}
impl Drop for Charge {
    fn drop(&mut self) {
        self.user.pages.fetch_sub(self.pages, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipe::PipeData;
    use Setting::*;
    const USER: Privileges = Privileges {
        resource: false,
        admin: false,
    };
    const ADMIN: Privileges = Privileges {
        resource: false,
        admin: true,
    };
    const RESOURCE: Privileges = Privileges {
        resource: true,
        admin: false,
    };

    #[test]
    fn pipe_limits_round_bytes_keep_64_bit_counts_and_use_linux_defaults() {
        let limits = Limits::default();
        assert_eq!(
            (limits.read(MaxSize), limits.read(Soft), limits.read(Hard)),
            (1048576, 16384, 0)
        );
        assert_eq!(limits.write(MaxSize, b"0", 0), Ok(1));
        assert_eq!(limits.read(MaxSize), 4096);
        assert_eq!(limits.write(MaxSize, b"4097\n", 0), Ok(5));
        assert_eq!(limits.read(MaxSize), 8192);
        assert_eq!(limits.write(MaxSize, b"bad", 5), Ok(3));
        assert!(limits.write(MaxSize, b"2147483649", 0).is_err());
        assert_eq!(limits.read(MaxSize), 8192);
        assert_eq!(limits.write(Soft, b"4294967296", 0), Ok(10));
        assert_eq!(limits.read(Soft), 1 << 32);
        assert_eq!(limits.write(Hard, b"0x20", 0), Ok(4));
        assert_eq!(limits.read(Hard), 32);
    }

    #[test]
    fn pipe_creator_quota_distinguishes_resource_admin_and_both_limits() {
        let mut users = Users::default();
        let uid = users.get(500);
        let limits = &users.limits;
        limits.write(MaxSize, b"16384", 0).unwrap();
        limits.write(Soft, b"4", 0).unwrap();
        limits.write(Hard, b"6", 0).unwrap();
        let mut a = PipeData::charged(uid.clone(), USER).unwrap();
        assert_eq!(a.capacity(), 16384);
        let mut b = PipeData::charged(users.get(500), USER).unwrap();
        assert_eq!(b.capacity(), 8192);
        assert!(matches!(
            PipeData::charged(uid.clone(), USER),
            Err(Errno(23))
        ));
        assert_eq!(b.resize(16384, USER), Err(Errno(1)));
        assert_eq!(b.resize(16384, ADMIN), Ok(()));
        assert_eq!(b.resize(32768, ADMIN), Err(Errno(1)));
        assert_eq!(b.resize(32768, RESOURCE), Ok(()));
        assert_eq!(
            PipeData::charged(uid.clone(), ADMIN).unwrap().capacity(),
            16384
        );
        assert_eq!(
            PipeData::charged(uid.clone(), RESOURCE).unwrap().capacity(),
            65536
        );
        assert_eq!(uid.pages.load(Relaxed), 12);
        assert_eq!(b.resize(4096, USER), Ok(()));
        assert_eq!(a.resize(8192, USER), Ok(()));
        assert_eq!(b.resize(8192, USER), Ok(()));
        assert_eq!(uid.pages.load(Relaxed), 4);
        drop((a, b));
        assert_eq!(uid.pages.load(Relaxed), 0);
    }

    #[test]
    fn pipe_fifo_and_packet_resize_refunds_are_exact() {
        let mut users = Users::default();
        users.limits.write(Hard, b"16", 0).unwrap();
        let owner = users.get(1);
        let other = users.get(2);
        let mut p = PipeData::new();
        assert!(matches!(
            p.open_fifo(0x801, owner.clone(), USER),
            Err(Errno(6))
        ));
        assert_eq!(owner.pages.load(Relaxed), 0);
        p.open_fifo(0, owner.clone(), USER).unwrap();
        p.open_fifo(1, other.clone(), USER).unwrap();
        let mut q = PipeData::new();
        assert!(matches!(
            q.open_fifo(2, owner.clone(), USER),
            Err(Errno(12))
        ));
        p.write_mode(b"a", true).unwrap();
        p.write_mode(b"b", true).unwrap();
        assert_eq!(p.resize(4096, USER), Err(Errno(16)));
        assert_eq!(owner.pages.load(Relaxed), 16);
        assert_eq!(other.pages.load(Relaxed), 0);
        p.close(true, false);
        assert_eq!(owner.pages.load(Relaxed), 16);
        p.close(false, true);
        assert_eq!(owner.pages.load(Relaxed), 0);
        p.open_fifo(2, other.clone(), USER).unwrap();
        assert_eq!(other.pages.load(Relaxed), 16);
        drop(p);
        assert_eq!(other.pages.load(Relaxed), 0);
    }
}
