// SPDX-License-Identifier: GPL-3.0-or-later
//! Sparse Linux descriptor membership. The enclosing files_struct serializes
//! table transactions. Return removed resources to the caller for teardown
//! after unlocking. Neither numeric reservations nor duplicates borrow a slot.
#![no_std]
extern crate alloc;

pub mod abi;
pub mod acl;
pub mod advice;
pub mod cgroup;
pub mod credentials;
pub mod epoll;
mod errno;
pub mod operation;
pub use errno::Errno;
pub mod eventfd;
pub mod handle;
pub mod inotify;
pub mod io;
pub mod iovec;
pub mod keyrings;
pub mod limits;
pub mod locks;
pub mod memfd;
pub mod mount;
mod numbers;
pub mod oom;
pub mod open;
pub mod perf;
pub mod permission;
pub mod pid;
pub mod pipe;
pub mod poll_mask;
mod position;
pub mod quota;
pub mod staging;
pub mod statfs;
pub mod status;
pub mod statx;
pub mod sysctl;
pub mod terminal;
pub mod timerfd;
pub mod times;
pub mod tmpfs;
pub mod uring;
pub mod xattr;
use alloc::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    vec::Vec,
};
use core::{
    ops::Deref,
    sync::atomic::{AtomicBool, Ordering},
};
use numbers::FreeFds;
pub use position::{PositionState, Seek, SeekError};

/// Initial fs.nr_open and RLIMIT_NOFILE hard limit for the LP64 ABI.
pub const DEFAULT_NR_OPEN: u32 = 1 << 20;
pub const MIN_NR_OPEN: u32 = u64::BITS;
/// Round the number of descriptors down to a whole bitmap word.
/// Higher numbers are private aliases, never guest allocation candidates.
pub const MAX_FDS: u32 = (i32::MAX as u32) & !(u64::BITS - 1);

/// Descriptor identity is independent of its open file description. A
/// duplicate referring to the same OFD must receive a fresh flag cell.
#[derive(Clone)]
pub struct CloseOnExec(Arc<AtomicBool>);
impl From<bool> for CloseOnExec {
    fn from(value: bool) -> Self {
        Self(Arc::new(AtomicBool::new(value)))
    }
}
impl CloseOnExec {
    pub fn same_slot(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
    pub fn set(&self, value: bool) {
        self.0.store(value, Ordering::Relaxed);
    }
    pub fn fork(&self) -> Self {
        self.get().into()
    }
}
pub trait FileSlot {
    fn flag(&self) -> &CloseOnExec;
    fn copy_with(&self, flag: CloseOnExec) -> Self;
}

/// Keep this unique ticket with the original table reference until either
/// publish or cancel. It must not be copied into a forked table.
#[must_use]
pub struct Reservation<const N: usize>([u32; N]);
impl<const N: usize> Reservation<N> {
    pub fn numbers(&self) -> [u32; N] {
        self.0
    }
}

pub struct Table<S> {
    slots: BTreeMap<u32, S>,
    free: FreeFds,
    reserved: BTreeSet<u32>,
    select_capacity: u32,
}
impl<S> Default for Table<S> {
    fn default() -> Self {
        Self {
            slots: BTreeMap::new(),
            free: FreeFds::default(),
            reserved: BTreeSet::new(),
            select_capacity: 0,
        }
    }
}
impl<S> Deref for Table<S> {
    type Target = BTreeMap<u32, S>;
    fn deref(&self) -> &Self::Target {
        &self.slots
    }
}
impl<S> Table<S> {
    pub fn select_capacity(&self) -> u32 {
        self.select_capacity.max(64)
    }
    pub fn available(&self, min: u32, limit: u32) -> Option<u32> {
        self.free.next(min).filter(|&fd| fd < limit)
    }
    pub fn reserved(&self, fd: u32) -> bool {
        self.reserved.contains(&fd)
    }
    pub fn pending(&self) -> usize {
        self.reserved.len()
    }
    /// The caller supplies the allocating task's soft limit. Lowering it
    /// later cannot revoke a reservation or close an existing descriptor.
    pub fn reserve<const N: usize>(&mut self, limit: u32) -> Result<Reservation<N>, u32> {
        let mut fds = [0; N];
        {
            let mut free = self.free.numbers();
            for fd in &mut fds {
                *fd = free.next().filter(|&n| n < limit).ok_or(24u32)?;
            }
        }
        for fd in fds {
            self.free.reserve(fd);
            self.reserved.insert(fd);
        }
        Ok(Reservation(fds))
    }
    pub fn cancel<const N: usize>(&mut self, ticket: Reservation<N>) {
        for fd in ticket.0 {
            assert!(self.reserved.remove(&fd));
            self.free.release(fd);
        }
    }
    pub fn publish<const N: usize>(&mut self, ticket: Reservation<N>, slots: [S; N]) -> [u32; N] {
        for (fd, slot) in ticket.0.into_iter().zip(slots) {
            assert!(self.reserved.remove(&fd));
            self.grow(fd);
            assert!(self.slots.insert(fd, slot).is_none());
        }
        ticket.0
    }
    fn grow(&mut self, fd: u32) {
        if fd >= self.select_capacity && fd < MAX_FDS {
            self.select_capacity = (fd + 1).next_power_of_two();
        }
    }
    /// Immediate install within the same transaction as selection. Fixed
    /// guest destinations must go through duplicate_to for collision handling.
    pub fn insert(&mut self, fd: u32, slot: S) -> Option<S> {
        assert!(!self.reserved(fd));
        self.grow(fd);
        let old = self.slots.insert(fd, slot);
        if old.is_none() {
            self.free.reserve(fd);
        }
        old
    }
    /// Publish a prefix of received descriptors. Excess resources stay in
    /// the caller's iterator and are released outside the membership lock.
    pub fn receive(
        &mut self,
        slots: &mut impl ExactSizeIterator<Item = S>,
        limit: u32,
    ) -> Vec<u32> {
        let mut fds = Vec::with_capacity(slots.len());
        while slots.len() != 0 {
            let Some(fd) = self.available(0, limit) else {
                break;
            };
            assert!(self.insert(fd, slots.next().unwrap()).is_none());
            fds.push(fd);
        }
        fds
    }
    pub fn remove(&mut self, fd: &u32) -> Option<S> {
        let old = self.slots.remove(fd)?;
        self.free.release(*fd);
        Some(old)
    }
    /// close_all affects published slots only. In-flight opens keep their
    /// original numbers until publication or cancellation by their owner.
    pub fn drain(&mut self) -> BTreeMap<u32, S> {
        let removed = core::mem::take(&mut self.slots);
        self.free.clear();
        for &fd in &self.reserved {
            self.free.reserve(fd);
        }
        removed
    }
    pub fn take_range(&mut self, first: u32, last: u32) -> Vec<S> {
        if first > last {
            return Vec::new();
        }
        let fds: Vec<_> = self.slots.range(first..=last).map(|(&fd, _)| fd).collect();
        fds.into_iter()
            .map(|fd| self.remove(&fd).unwrap())
            .collect()
    }
    pub fn set_ceiling(&mut self, limit: u32) {
        let mut free = FreeFds::new(limit.min(MAX_FDS));
        for &fd in self.slots.keys().chain(&self.reserved) {
            free.reserve(fd);
        }
        self.free = free;
    }
}

impl<S: FileSlot> Table<S> {
    pub fn remove_same(&mut self, fd: u32, identity: &CloseOnExec) -> Option<S> {
        if self.slots.get(&fd)?.flag().same_slot(identity) {
            self.remove(&fd)
        } else {
            None
        }
    }
    pub fn duplicate(&mut self, old: u32, min: u32, limit: u32, cloexec: bool) -> Result<u32, u32> {
        let source = self.get(&old).ok_or(9u32)?;
        if min >= MAX_FDS {
            return Err(22);
        }
        let fd = self.available(min, limit).ok_or(24u32)?;
        let copy = source.copy_with(cloexec.into());
        assert!(self.insert(fd, copy).is_none());
        Ok(fd)
    }
    pub fn duplicate_to(&mut self, old: u32, new: u32, cloexec: bool) -> Result<Option<S>, u32> {
        if old == new {
            return Err(22);
        }
        let source = self.get(&old).ok_or(9u32)?;
        if self.reserved(new) {
            return Err(16);
        }
        let copy = source.copy_with(cloexec.into());
        Ok(self.insert(new, copy))
    }
    pub fn mark_exec(&self, first: u32, last: u32) -> Result<(), u32> {
        if first > last {
            return Err(22);
        }
        for (_, slot) in self.slots.range(first..=last) {
            slot.flag().set(true);
        }
        Ok(())
    }
    pub fn take_exec(&mut self) -> Vec<S> {
        let fds: Vec<_> = self
            .slots
            .iter()
            .filter_map(|(&fd, s)| s.flag().get().then_some(fd))
            .collect();
        fds.into_iter()
            .map(|fd| self.remove(&fd).unwrap())
            .collect()
    }
    fn copies(&self) -> impl Iterator<Item = (u32, S)> + '_ {
        self.slots
            .iter()
            .map(|(&fd, slot)| (fd, slot.copy_with(slot.flag().fork())))
    }
    pub fn fork(&self) -> Self {
        self.child(self.copies().collect())
    }
    /// Copy directly into tree nodes when the allocator cannot guarantee
    /// a contiguous temporary vector for BTreeMap::from_iter.
    pub fn fork_incremental(&self) -> Self {
        let mut slots = BTreeMap::new();
        for (fd, slot) in self.copies() {
            slots.insert(fd, slot);
        }
        self.child(slots)
    }
    fn child(&self, slots: BTreeMap<u32, S>) -> Self {
        let mut free = self.free.clone();
        for &fd in &self.reserved {
            free.release(fd);
        }
        let select_capacity = self
            .slots
            .range(..MAX_FDS)
            .next_back()
            .map_or(0, |(&fd, _)| (fd + 1).next_power_of_two());
        Self {
            slots,
            select_capacity,
            free,
            reserved: BTreeSet::new(),
        }
    }
}
#[cfg(test)]
mod tests;
