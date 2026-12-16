// SPDX-License-Identifier: GPL-3.0-or-later
//! Synchronous borrowing inside a nonblocking admission. Only the owner
//! word and borrow counts live under the resident gate. Object code runs
//! with the caller's preemption state and may perform one-shot effects.
use crate::{
    spin::{current, Preemption},
    state::Slot,
    try_or_wait, IoSignal, IoSubscription, Published, Readiness,
};
use alloc::sync::Arc;
use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    ops::{Deref, DerefMut},
};

/// A scheduling condition, never a Linux errno. Direct synchronous calls
/// require an admitted scope or provably private/exclusive access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Busy;
pub type LockResult<T> = Result<T, Busy>;

#[derive(Clone, Copy)]
enum Kind {
    Read,
    Write,
    Reserve,
}
#[derive(Default)]
struct State {
    owner: Option<&'static Preemption>,
    depth: usize,
    readers: usize,
    writing: bool,
}
impl State {
    fn acquire(&mut self, kind: Kind) -> bool {
        if self.writing || self.owner.is_some_and(|cpu| !core::ptr::eq(cpu, current())) {
            return false;
        }
        match kind {
            Kind::Read => self.readers = self.readers.checked_add(1).expect("reader overflow"),
            _ if self.readers != 0 => return false,
            Kind::Write => self.writing = true,
            Kind::Reserve => {
                self.depth = self.depth.checked_add(1).expect("reservation overflow");
                self.owner = Some(current());
            }
        }
        true
    }
    fn release(&mut self, kind: Kind) -> bool {
        match kind {
            Kind::Read => self.readers -= 1,
            Kind::Write => self.writing = false,
            Kind::Reserve => {
                self.depth -= 1;
                if self.depth == 0 {
                    self.owner = None;
                }
            }
        }
        // A reservation may end before its loan. An outstanding writer
        // still excludes every peer. Surviving readers permit other reads.
        self.depth == 0 && !self.writing && (self.readers == 0 || matches!(kind, Kind::Reserve))
    }
}
#[derive(Default)]
struct Access {
    state: Slot<State>,
    changed: Published<Arc<Readiness>>,
}
impl Access {
    fn acquire(&self, kind: Kind) -> LockResult<Permit<'_>> {
        if !self.state.with(|s| s.acquire(kind)) {
            return Err(Busy);
        }
        Ok(Permit {
            access: self,
            kind,
            local: PhantomData,
        })
    }
    fn on(&self, kind: Kind, signal: &Arc<IoSignal>) -> Result<Permit<'_>, IoSubscription> {
        try_or_wait(
            || self.acquire(kind).ok(),
            || {
                self.changed
                    .get_or_publish(Arc::default)
                    .subscribe_mutex(signal)
            },
        )
    }
}
#[must_use]
struct Permit<'a> {
    access: &'a Access,
    kind: Kind,
    local: PhantomData<*mut ()>,
}
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        if self.access.state.with(|s| s.release(self.kind)) {
            if let Some(changed) = self.access.changed.get() {
                changed.notify_mutex_unlock();
            }
        }
    }
}
/// Excludes other executors without handing out a reference. Nested calls
/// on this vCPU still have to acquire each actual shared or unique borrow.
#[must_use]
pub struct Reservation<'a> {
    _permit: Permit<'a>,
}

pub struct RwLock<T> {
    access: Access,
    value: UnsafeCell<T>,
}
// SAFETY: the same Slot orders every grant/release. At most one writer
// or any number of readers may reach the cell. CPU identity only controls
// reservations and never bypasses the borrow counts. Guards cannot migrate.
unsafe impl<T: Send + Sync> Sync for RwLock<T> {}
impl<T: Default> Default for RwLock<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}
impl<T> RwLock<T> {
    pub fn new(value: T) -> Self {
        Self {
            access: Access::default(),
            value: UnsafeCell::new(value),
        }
    }
    /// Admission for a sequence which may write, including helpers which
    /// read before writing. Retry only before any of the sequence has run.
    pub fn reserve_on(&self, signal: &Arc<IoSignal>) -> Result<Reservation<'_>, IoSubscription> {
        Ok(Reservation {
            _permit: self.access.on(Kind::Reserve, signal)?,
        })
    }
    pub fn read_on(
        &self,
        signal: &Arc<IoSignal>,
    ) -> Result<RwLockReadGuard<'_, T>, IoSubscription> {
        let permit = self.access.on(Kind::Read, signal)?;
        Ok(RwLockReadGuard {
            cell: &self.value,
            _permit: permit,
        })
    }
    pub fn write_on(
        &self,
        signal: &Arc<IoSignal>,
    ) -> Result<RwLockWriteGuard<'_, T>, IoSubscription> {
        let permit = self.access.on(Kind::Write, signal)?;
        Ok(RwLockWriteGuard {
            cell: &self.value,
            _permit: permit,
        })
    }
    pub fn try_read(&self) -> LockResult<RwLockReadGuard<'_, T>> {
        self.read()
    }
    pub fn try_write(&self) -> LockResult<RwLockWriteGuard<'_, T>> {
        self.write()
    }
    pub fn read(&self) -> LockResult<RwLockReadGuard<'_, T>> {
        Ok(RwLockReadGuard {
            cell: &self.value,
            _permit: self.access.acquire(Kind::Read)?,
        })
    }
    pub fn write(&self) -> LockResult<RwLockWriteGuard<'_, T>> {
        Ok(RwLockWriteGuard {
            cell: &self.value,
            _permit: self.access.acquire(Kind::Write)?,
        })
    }
    pub fn get_mut(&mut self) -> LockResult<&mut T> {
        Ok(self.value.get_mut())
    }
    pub fn into_inner(self) -> LockResult<T> {
        Ok(self.value.into_inner())
    }
}
#[must_use]
pub struct RwLockReadGuard<'a, T> {
    cell: &'a UnsafeCell<T>,
    _permit: Permit<'a>,
}
impl<T> Deref for RwLockReadGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: this counted loan excludes mutable access until Drop.
        unsafe { &*self.cell.get() }
    }
}
#[must_use]
pub struct RwLockWriteGuard<'a, T> {
    cell: &'a UnsafeCell<T>,
    _permit: Permit<'a>,
}
impl<T> Deref for RwLockWriteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the write loan excludes all other loans, even locally.
        unsafe { &*self.cell.get() }
    }
}
impl<T> DerefMut for RwLockWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the unique guard is mutably borrowed for this lifetime.
        unsafe { &mut *self.cell.get() }
    }
}

#[derive(Default)]
pub struct Mutex<T>(RwLock<T>);
pub type MutexGuard<'a, T> = RwLockWriteGuard<'a, T>;
// SAFETY: only unique loans are exposed. Neither a reservation nor a
// guard can give another thread access to the inner reader interface.
unsafe impl<T: Send> Sync for Mutex<T> {}
impl<T> Mutex<T> {
    pub fn new(value: T) -> Self {
        Self(RwLock::new(value))
    }
    pub fn try_lock(&self) -> LockResult<MutexGuard<'_, T>> {
        self.lock()
    }
    pub fn lock(&self) -> LockResult<MutexGuard<'_, T>> {
        self.0.write()
    }
    pub fn lock_on(&self, signal: &Arc<IoSignal>) -> Result<MutexGuard<'_, T>, IoSubscription> {
        self.0.write_on(signal)
    }
    pub fn reserve_on(&self, signal: &Arc<IoSignal>) -> Result<Reservation<'_>, IoSubscription> {
        self.0.reserve_on(signal)
    }
    pub fn get_mut(&mut self) -> LockResult<&mut T> {
        self.0.get_mut()
    }
    pub fn into_inner(self) -> LockResult<T> {
        self.0.into_inner()
    }
}
// A failed exclusive admission can be retained by a resource operation.
// Readiness never takes a loan and therefore cannot wake its own subscriber.
impl<T: Send> crate::ResourceWait for Mutex<T> {
    fn ready(&self) -> bool {
        self.0
            .access
            .state
            .with(|state| !state.writing && state.readers == 0 && state.depth == 0)
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> alloc::vec::Vec<IoSubscription> {
        alloc::vec![self
            .0
            .access
            .changed
            .get_or_publish(Arc::default)
            .subscribe_mutex(signal)]
    }
}
#[cfg(test)]
#[path = "tests.rs"]
mod tests;
