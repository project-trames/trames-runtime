// SPDX-License-Identifier: GPL-3.0-or-later
//! Admission for synchronous scopes over independently synchronized objects.
//! No protected data or mutable references are exposed by these permits.
//! A failed attempt has no side effects on the object. Retain only the
//! subscription across a scheduling point and retry the original operation.
use crate::{try_or_wait, IoSignal, IoSubscription, Readiness, ResourceWait};
use alloc::{sync::Arc, vec, vec::Vec};
use core::marker::PhantomData;

#[cfg(not(feature = "hosted"))]
use core::sync::atomic::{AtomicUsize, Ordering::*};

// An even reader count in units of two. The low bit requests a single
// quiescence notification. A writer excludes both readers and upgrades.
#[cfg(not(feature = "hosted"))]
const WRITER: usize = usize::MAX;
#[cfg(not(feature = "hosted"))]
const DRAIN: usize = 1;

/// Socket writers can always subscribe. Mapping writers ask for one
/// quiescent edge only when a short page-table installation conflicts.
#[derive(Default)]
pub struct Gate<const WAIT_WRITERS: bool = true> {
    #[cfg(feature = "hosted")]
    scopes: parking_lot::RwLock<()>,
    #[cfg(not(feature = "hosted"))]
    scopes: AtomicUsize,
    changed: Arc<Readiness>,
}

#[must_use]
pub struct Reader<'a, const W: bool> {
    gate: &'a Gate<W>,
    #[cfg(feature = "hosted")]
    guard: core::cell::Cell<Option<parking_lot::RwLockReadGuard<'a, ()>>>,
    local: PhantomData<*mut ()>,
}
impl<const W: bool> Drop for Reader<'_, W> {
    fn drop(&mut self) {
        #[cfg(feature = "hosted")]
        let last = {
            drop(self.guard.take());
            W && !self.gate.scopes.is_locked()
        };
        #[cfg(not(feature = "hosted"))]
        let last = {
            let old = self.gate.scopes.fetch_sub(2, Release);
            debug_assert!(old >= 2 && old != WRITER);
            // Never clear a pending drain behind a reader that just entered.
            // That reader now owns the last-release notification.
            W && old == 2
                || old == 2 + DRAIN
                    && self
                        .gate
                        .scopes
                        .compare_exchange(DRAIN, 0, AcqRel, Relaxed)
                        .is_ok()
        };
        if last {
            self.gate.changed.notify_mutex_unlock();
        }
    }
}
// A mapping fault may replace physical storage only when every other
// walker has detached. Do not drop and reacquire the read permit: even
// a brief gap admits a VMA change behind the current CPU's page tables.
impl Reader<'_, false> {
    pub fn try_exclusive<R>(&self, run: impl FnOnce() -> R) -> Option<R> {
        #[cfg(feature = "hosted")]
        {
            // Obtain the upgradable permit *before* returning our shared
            // permit. A queued writer or another installer simply wins. No
            // gap opens, and recursive readers never wait behind a writer.
            use parking_lot::{RwLockUpgradableReadGuard as Upgradable, RwLockWriteGuard};
            let promotion = self.gate.scopes.try_upgradable_read()?;
            drop(self.guard.take());
            let writer = match Upgradable::try_upgrade(promotion) {
                Ok(guard) => guard,
                Err(read) => {
                    self.guard.set(Some(Upgradable::downgrade(read)));
                    return None;
                }
            };
            struct Restore<'r, 'a>(&'r Reader<'a, false>, Option<RwLockWriteGuard<'a, ()>>);
            impl Drop for Restore<'_, '_> {
                fn drop(&mut self) {
                    let read = RwLockWriteGuard::downgrade(self.1.take().unwrap());
                    self.0.guard.set(Some(read));
                    self.0.gate.changed.notify_mutex_unlock();
                }
            }
            let _restore = Restore(self, Some(writer));
            Some(run())
        }
        #[cfg(not(feature = "hosted"))]
        {
            struct Restore<'a>(&'a Gate<false>);
            impl Drop for Restore<'_> {
                fn drop(&mut self) {
                    debug_assert_eq!(self.0.scopes.load(Relaxed), WRITER);
                    self.0.scopes.store(2, Release);
                    self.0.changed.notify_mutex_unlock();
                }
            }
            // A successful promotion establishes quiescence for any
            // pending drain. Restore publishes that event to its waiters.
            self.gate
                .scopes
                .try_update(Acquire, Relaxed, |current| {
                    (current >> 1 == 1).then_some(WRITER)
                })
                .ok()?;
            let _restore = Restore(self.gate);
            Some(run())
        }
    }
}

#[must_use]
pub struct Writer<'a, const W: bool> {
    gate: &'a Gate<W>,
    #[cfg(feature = "hosted")]
    guard: Option<parking_lot::RwLockWriteGuard<'a, ()>>,
    local: PhantomData<*mut ()>,
}
impl<const W: bool> Drop for Writer<'_, W> {
    fn drop(&mut self) {
        #[cfg(feature = "hosted")]
        drop(self.guard.take());
        #[cfg(not(feature = "hosted"))]
        self.gate.scopes.store(0, Release);
        self.gate.changed.notify_mutex_unlock();
    }
}
impl<const W: bool> Gate<W> {
    // A nested read cannot queue behind a writer waiting on the outer read.
    #[cfg(feature = "hosted")]
    pub fn read(&self) -> Reader<'_, W> {
        Reader {
            gate: self,
            guard: core::cell::Cell::new(Some(self.scopes.read_recursive())),
            local: PhantomData,
        }
    }
    #[cfg(not(feature = "hosted"))]
    fn admit_reader(&self, recursive: bool) -> Option<()> {
        // Retry only if another admission/release committed. Never poll a
        // writer. Keep the top pair reserved even with forgotten readers.
        self.scopes
            .try_update(Acquire, Relaxed, |current| {
                if !recursive && current & DRAIN != 0 {
                    return None;
                }
                current.checked_add(2).filter(|&next| next < WRITER - 1)
            })
            .ok()
            .map(|_| ())
    }
    pub fn try_read(&self) -> Option<Reader<'_, W>> {
        #[cfg(not(feature = "hosted"))]
        self.admit_reader(true)?;
        Some(Reader {
            gate: self,
            #[cfg(feature = "hosted")]
            guard: core::cell::Cell::new(Some(self.scopes.try_read_recursive()?)),
            local: PhantomData,
        })
    }
    pub fn try_write(&self) -> Option<Writer<'_, W>> {
        #[cfg(not(feature = "hosted"))]
        self.scopes
            .compare_exchange(0, WRITER, Acquire, Relaxed)
            .ok()?;
        Some(Writer {
            gate: self,
            #[cfg(feature = "hosted")]
            guard: Some(self.scopes.try_write()?),
            local: PhantomData,
        })
    }
    pub fn enter(&self) -> Option<Reader<'_, W>> {
        #[cfg(feature = "hosted")]
        {
            Some(self.read())
        }
        #[cfg(not(feature = "hosted"))]
        {
            self.try_read()
        }
    }
    #[track_caller]
    pub fn write(&self) -> Option<Writer<'_, W>> {
        #[cfg(feature = "hosted")]
        {
            Some(Writer {
                gate: self,
                guard: Some(self.scopes.write()),
                local: PhantomData,
            })
        }
        #[cfg(not(feature = "hosted"))]
        {
            self.try_write()
        }
    }
    pub fn read_on(&self, signal: &Arc<IoSignal>) -> Result<Reader<'_, W>, IoSubscription> {
        try_or_wait(|| self.try_read(), || self.changed.subscribe_mutex(signal))
    }
}
#[cfg(not(feature = "hosted"))]
struct Drain(Arc<Gate<false>>);

#[cfg(not(feature = "hosted"))]
impl ResourceWait for Drain {
    fn event_only(&self) -> bool {
        true
    }
    fn ready(&self) -> bool {
        // Quiescence is an edge. A fresh admission need not keep the
        // previous cohort waiting. The caller retries the full transaction.
        self.0.scopes.load(Acquire) & DRAIN == 0
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        vec![self.0.changed.subscribe_mutex(signal)]
    }
}

#[cfg(not(feature = "hosted"))]
impl Gate<false> {
    /// A diagnostic check under an independent join or the writer. Does
    /// not acquire permission to mutate anything by itself.
    pub fn has_readers(&self) -> bool {
        let state = self.scopes.load(Acquire);
        state != WRITER && state >= 2
    }

    /// Request a retry after the existing readers leave or one of them
    /// becomes the sole writer. Mark the same word the last reader releases.
    pub fn drain(self: &Arc<Self>) -> Arc<dyn ResourceWait> {
        let _ = self.scopes.try_update(AcqRel, Relaxed, |current| {
            (current != 0).then_some(current | DRAIN)
        });
        Arc::new(Drain(self.clone()))
    }
}
impl Gate<false> {
    /// First-level installers must not prolong a drain. Reads already under
    /// an installer still use try_read/enter so they can finish and release it.
    pub fn install(self: &Arc<Self>) -> Result<Reader<'_, false>, Arc<dyn ResourceWait>> {
        #[cfg(feature = "hosted")]
        {
            self.try_read()
                .ok_or_else(|| self.clone() as Arc<dyn ResourceWait>)
        }
        #[cfg(not(feature = "hosted"))]
        {
            self.admit_reader(false).ok_or_else(|| self.drain())?;
            Ok(Reader {
                gate: self,
                local: PhantomData,
            })
        }
    }

    /// No edit has started on failure. The caller can drop mm custody,
    /// subscribe, recheck and retry the entire operation after the drain.
    pub fn edit(self: &Arc<Self>) -> Result<Writer<'_, false>, Arc<dyn ResourceWait>> {
        #[cfg(feature = "hosted")]
        {
            Ok(self.write().expect("blocking mapping writer"))
        }
        #[cfg(not(feature = "hosted"))]
        {
            self.try_write().ok_or_else(|| self.drain())
        }
    }
}
impl Gate<true> {
    pub fn write_on(&self, signal: &Arc<IoSignal>) -> Result<Writer<'_, true>, IoSubscription> {
        try_or_wait(|| self.try_write(), || self.changed.subscribe_mutex(signal))
    }
}
impl<const W: bool> ResourceWait for Gate<W> {
    fn event_only(&self) -> bool {
        true
    }
    fn ready(&self) -> bool {
        #[cfg(feature = "hosted")]
        {
            !self.scopes.is_locked_exclusive()
        }
        #[cfg(not(feature = "hosted"))]
        {
            self.scopes.load(Acquire) != WRITER
        }
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        vec![self.changed.subscribe_mutex(signal)]
    }
}

// Only a caller that already owns the exclusive permit can enter the
// original synchronous methods without acquiring it again. Keep the set
// on the execution CPU (Hosted thread). No entry survives a park or unwind.
// Keys are compared only while an immutable borrow pins the original gate.
crate::thread_local! {
    static EXCLUSIVE: core::cell::RefCell<Vec<usize>> = const { core::cell::RefCell::new(Vec::new()) };
}
struct Scope(usize);
impl Drop for Scope {
    fn drop(&mut self) {
        EXCLUSIVE.with(|stack| assert_eq!(stack.borrow_mut().pop(), Some(self.0)));
    }
}

/// Data operations can overlap. A control operation spans multiple calls
/// to the same original object. It can also use a different admitted object
/// without changing this object's identity. There is no lock upgrade.
#[derive(Default)]
pub struct Operations(Gate);

impl Operations {
    fn key(&self) -> usize {
        core::ptr::from_ref(self).addr()
    }
    #[cold]
    fn covered(&self) -> bool {
        EXCLUSIVE.with(|stack| stack.borrow().contains(&self.key()))
    }
    pub fn with_data<R>(
        &self,
        signal: &Arc<IoSignal>,
        f: impl FnOnce() -> R,
    ) -> Result<R, IoSubscription> {
        let _permit = self.0.read_on(signal)?;
        Ok(f())
    }
    pub fn with_control<R>(
        &self,
        signal: &Arc<IoSignal>,
        f: impl FnOnce() -> R,
    ) -> Result<R, IoSubscription> {
        let _permit = self.0.write_on(signal)?;
        let key = self.key();
        EXCLUSIVE.with(|stack| stack.borrow_mut().push(key));
        let _scope = Scope(key);
        Ok(f())
    }
    /// Synchronous readiness and metadata snapshots have no task continuation.
    /// They may wait for the current control turn to finish, never for data,
    /// transport progress, or a syscall retry. Take this before backend locks.
    #[inline]
    #[must_use]
    pub fn observe(&self) -> Option<Reader<'_, true>> {
        #[cfg(feature = "hosted")]
        {
            self.read_recursive()
        }
        #[cfg(not(feature = "hosted"))]
        {
            if let Some(guard) = self.0.try_read() {
                return Some(guard);
            }
            if self.covered() {
                return None;
            }
            Some(crate::sync::wait_control(|signal| self.0.read_on(signal)))
        }
    }
    /// Synchronous entries are for private objects, admitted operations,
    /// and blocking Hosted callers. A Guest caller facing contention must
    /// enter with_data / with_control before its first observable effect.
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn read_recursive(&self) -> Option<Reader<'_, true>> {
        if let Some(guard) = self.0.try_read() {
            return Some(guard);
        }
        if self.covered() {
            return None;
        }
        #[cfg(feature = "hosted")]
        {
            Some(self.0.read())
        }
        #[cfg(not(feature = "hosted"))]
        {
            panic!("shared Guest data operation requires admission")
        }
    }
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn write(&self) -> Option<Writer<'_, true>> {
        if let Some(guard) = self.0.try_write() {
            return Some(guard);
        }
        if self.covered() {
            return None;
        }
        #[cfg(feature = "hosted")]
        {
            self.0.write()
        }
        #[cfg(not(feature = "hosted"))]
        {
            panic!("shared Guest control operation requires admission")
        }
    }
}
#[cfg(test)]
mod tests {
    extern crate std;

    #[cfg(not(feature = "hosted"))]
    #[test]
    fn mapping_drain_wakes_once_for_the_whole_cohort_and_survives_reentry() {
        let gate = Arc::new(Gate::<false>::default());
        assert!(gate.drain().ready());
        let a = gate.try_read().unwrap();
        let b = gate.try_read().unwrap();
        let (_owner, signal) = waiter();
        let (_other, cancelled) = waiter();
        let wait = gate.drain();
        let _subscriptions = wait.subscribe(&signal);
        drop(gate.drain().subscribe(&cancelled));
        assert!(a.try_exclusive(|| unreachable!()).is_none());
        assert!(!wait.ready());
        drop(b);
        assert!(!signal.ready());
        let late = gate.try_read().unwrap();
        drop(a);
        assert!(!wait.ready());
        drop(late);
        let next = gate.try_read().unwrap();
        assert!(wait.ready() && signal.ready() && !cancelled.ready());
        assert!(gate.try_write().is_none());
        signal.reset();
        let drain = gate.drain();
        assert!(!drain.ready());
        assert_eq!(
            next.try_exclusive(|| {
                assert!(!drain.ready());
                assert!(gate.try_read().is_none());
                assert!(gate.try_write().is_none());
                9
            }),
            Some(9)
        );
        assert!(drain.ready() && signal.ready());
        drop(next);
        let writer = gate.try_write().unwrap();
        let wait = gate.drain();
        assert!(!wait.ready());
        drop(writer);
        assert!(wait.ready());
    }

    #[cfg(not(feature = "hosted"))]
    #[test]
    fn pending_edit_excludes_new_installers_but_allows_nested_walks_and_cancellation() {
        let gate = Arc::new(Gate::<false>::default());
        let a = gate.install().ok().unwrap();
        let b = gate.install().ok().unwrap();
        let edit = gate.edit().err().unwrap();
        let (_owner, signal) = waiter();
        let _subscriptions = edit.subscribe(&signal);
        let delayed = gate.install().err().unwrap();
        assert!(!delayed.ready());
        let nested = gate.enter().unwrap();
        drop((a, b));
        assert!(!edit.ready() && !signal.ready());
        assert!(gate.install().is_err());
        drop(nested);
        assert!(edit.ready() && signal.ready() && delayed.ready());
        let writer = gate.edit().ok().unwrap();
        let blocked = gate.install().err().unwrap();
        assert!(!blocked.ready());
        drop(writer);
        assert!(blocked.ready());
        let next = gate.install().ok().unwrap();
        drop(gate.edit().err().unwrap());
        drop(next);
        assert!(gate.install().is_ok());
    }

    #[cfg(not(feature = "hosted"))]
    #[test]
    fn racing_last_release_and_mapping_drain_never_strands_the_subscriber() {
        use std::{sync::Barrier, thread};
        let gate = Arc::new(Gate::<false>::default());
        let start = Barrier::new(2);
        let finish = Barrier::new(2);
        let retry = Barrier::new(2);
        thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..2048 {
                    let a = gate.try_read().unwrap();
                    start.wait();
                    drop(a);
                    finish.wait();
                    retry.wait();
                }
            });
            for _ in 0..2048 {
                let (_owner, signal) = waiter();
                start.wait();
                let wait = gate.drain();
                let _subscriptions = wait.subscribe(&signal);
                let ready = wait.ready();
                let b = gate.try_read().unwrap();
                drop(b);
                finish.wait();
                assert!(ready || signal.ready());
                assert!(wait.ready());
                assert!(gate.try_write().is_some());
                retry.wait();
            }
        });
    }

    #[cfg(not(feature = "hosted"))]
    #[test]
    fn admission_cannot_wrap_a_read_count_into_writer_or_idle() {
        let gate = Gate::<false>::default();
        for state in [WRITER - 3, WRITER - 2, WRITER] {
            gate.scopes.store(state, Relaxed);
            assert!(gate.try_read().is_none());
            assert!(gate.try_write().is_none());
            assert_eq!(gate.scopes.load(Relaxed), state);
        }
    }

    #[test]
    fn promotion_never_releases_the_current_read_or_waits_for_another() {
        let gate = Gate::<false>::default();
        let first = gate.try_read().unwrap();
        let peer = gate.try_read().unwrap();
        assert!(first.try_exclusive(|| unreachable!()).is_none());
        drop(peer);
        let (_owner, signal) = waiter();
        let wait = first
            .try_exclusive(|| {
                assert!(gate.try_write().is_none());
                assert!(gate.try_read().is_none());
                gate.read_on(&signal).err().unwrap()
            })
            .unwrap();
        assert!(signal.ready());
        drop(wait);
        assert!(gate.try_read().is_some());
        assert!(gate.try_write().is_none());
        assert!(std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
            first.try_exclusive(|| panic!("unwind a mapping edit"));
        }))
        .is_err());
        assert!(gate.try_read().is_some());
        assert!(gate.try_write().is_none());
        drop(first);
        assert!(gate.try_write().is_some());
    }

    #[cfg(not(feature = "hosted"))]
    #[test]
    fn installer_excludes_writers_and_upgrades_only_after_the_last_peer() {
        let gate = Gate::<false>::default();
        let writer = gate.try_write().unwrap();
        assert!(gate.try_read().is_none());
        drop(writer);
        let installer = gate.try_read().unwrap();
        let peer = gate.try_read().unwrap();
        assert!(installer.try_exclusive(|| unreachable!()).is_none());
        drop(peer);
        assert!(gate.try_write().is_none());
        assert_eq!(installer.try_exclusive(|| 7), Some(7));
        drop(installer);
        assert!(gate.try_write().is_some());
    }

    use super::*;
    use crate::IoWake;
    struct Wake;
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    fn waiter() -> (Arc<dyn IoWake>, Arc<IoSignal>) {
        let owner: Arc<dyn IoWake> = Arc::new(Wake);
        let signal = IoSignal::new(7, Arc::downgrade(&owner));
        (owner, signal)
    }
    #[test]
    fn last_reader_wakes_a_writer_and_cancel_keeps_the_next_waiter() {
        let gate = Gate::<true>::default();
        let (_one, signal) = waiter();
        let (_two, cancelled) = waiter();
        let a = gate.try_read().unwrap();
        let b = gate.try_read().unwrap();
        drop(gate.write_on(&cancelled).err().unwrap());
        let wait = gate.write_on(&signal).err().unwrap();
        assert!(gate.ready());
        drop(a);
        assert!(!signal.ready());
        drop(b);
        assert!(signal.ready());
        assert!(!cancelled.ready());
        drop(wait);
        signal.reset();
        let writer = gate.write_on(&signal).ok().unwrap();
        assert!(!gate.ready());
        let waiting = gate.read_on(&signal).err().unwrap();
        assert!(!signal.ready());
        drop(writer);
        assert!(signal.ready());
        drop(waiting);
        assert!(gate.try_read().is_some());
    }
    #[test]
    fn control_scope_covers_only_the_original_object_on_the_admitted_cpu() {
        let a = Operations::default();
        let b = Operations::default();
        let (_one, signal) = waiter();
        let (_two, other) = waiter();
        let wait = a
            .with_control(&signal, || {
                assert!(a.write().is_none());
                assert!(a.observe().is_none());
                assert!(a.read_recursive().is_none());
                assert!(b.write().is_some());
                b.with_control(&signal, || {
                    assert!(b.write().is_none());
                    assert!(a.read_recursive().is_none());
                })
                .ok()
                .unwrap();
                let wait = std::thread::scope(|s| {
                    s.spawn(|| {
                        assert!(!a.covered());
                        a.with_data(&other, || panic!("premature entry"))
                            .err()
                            .unwrap()
                    })
                    .join()
                    .unwrap()
                });
                assert!(!other.ready());
                wait
            })
            .ok()
            .unwrap();
        assert!(other.ready());
        drop(wait);
        assert!(!a.covered());
        other.reset();
        a.with_data(&other, || {
            assert!(a.read_recursive().is_some());
            assert!(a.observe().is_some());
            std::thread::scope(|s| {
                s.spawn(|| {
                    a.with_data(&signal, || assert!(a.read_recursive().is_some()))
                        .ok()
                        .unwrap()
                })
                .join()
                .unwrap();
            });
        })
        .ok()
        .unwrap();
    }
    #[test]
    fn writer_release_racing_registration_never_loses_the_retry() {
        for _ in 0..64 {
            let gate = Gate::<true>::default();
            let (_owner, signal) = waiter();
            let writer = gate.try_write().unwrap();
            let barrier = std::sync::Barrier::new(2);
            let subscription = std::thread::scope(|s| {
                let worker = s.spawn(|| {
                    barrier.wait();
                    gate.read_on(&signal).err()
                });
                barrier.wait();
                drop(writer);
                worker.join().unwrap()
            });
            assert!(subscription.is_none() || signal.ready());
            assert!(gate.try_read().is_some());
        }
    }
}
