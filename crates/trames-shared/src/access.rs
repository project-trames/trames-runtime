// SPDX-License-Identifier: GPL-3.0-or-later
//! Admission for synchronous scopes over independently synchronized objects.
//! No protected data or mutable references are exposed by these permits.
//! A failed attempt has no side effects on the object. Retain only the
//! subscription across a scheduling point and retry the original operation.
use crate::{try_or_wait, IoSignal, IoSubscription, Readiness, ResourceWait};
use alloc::{sync::Arc, vec, vec::Vec};
use core::marker::PhantomData;

#[cfg(not(feature = "hosted"))]
use crate::state::Slot;

#[cfg(not(feature = "hosted"))]
#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Reading(usize),
    Writing,
}

/// Mapping writers already have an owner fallback and never park. Elide
/// reader-side notifications there. Socket writers wait on the object itself.
#[derive(Default)]
pub struct Gate<const WAIT_WRITERS: bool = true> {
    #[cfg(feature = "hosted")]
    scopes: parking_lot::RwLock<()>,
    #[cfg(not(feature = "hosted"))]
    scopes: Slot<Phase>,
    changed: Arc<Readiness>,
}

// Most readers borrow the gate. A resident execution engine may need
// to keep a mapping admission while its View is lent to the dispatcher.
// Only the gate is owned, never the View or the current task's stack.
enum Source<'a, const W: bool> {
    Borrowed(&'a Gate<W>),
    #[cfg(not(feature = "hosted"))]
    Owned(Arc<Gate<W>>),
}
impl<const W: bool> core::ops::Deref for Source<'_, W> {
    type Target = Gate<W>;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(gate) => gate,
            #[cfg(not(feature = "hosted"))]
            Self::Owned(gate) => gate,
        }
    }
}

#[must_use]
pub struct Reader<'a, const W: bool> {
    gate: Source<'a, W>,
    #[cfg(feature = "hosted")]
    guard: Option<parking_lot::RwLockReadGuard<'a, ()>>,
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
        let last = self.gate.scopes.with(|phase| match phase {
            Phase::Reading(1) => {
                *phase = Phase::Idle;
                true
            }
            Phase::Reading(count) => {
                *count -= 1;
                false
            }
            _ => unreachable!("unmatched read release"),
        });
        if W && last {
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
            // Hosted recursive readers have no atomic upgrade. Keep the
            // existing joined fallback rather than releasing a live permit.
            let _ = run;
            None
        }
        #[cfg(not(feature = "hosted"))]
        {
            struct Restore<'a>(&'a Gate<false>);
            impl Drop for Restore<'_> {
                fn drop(&mut self) {
                    self.0.scopes.with(|phase| {
                        debug_assert!(matches!(phase, Phase::Writing));
                        *phase = Phase::Reading(1);
                    });
                    self.0.changed.notify_mutex_unlock();
                }
            }
            self.gate.scopes.with(|phase| {
                if !matches!(phase, Phase::Reading(1)) {
                    return None;
                }
                *phase = Phase::Writing;
                Some(())
            })?;
            let _restore = Restore(&self.gate);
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
        self.gate.scopes.with(|phase| *phase = Phase::Idle);
        self.gate.changed.notify_mutex_unlock();
    }
}
impl<const W: bool> Gate<W> {
    // A nested read cannot queue behind a writer waiting on the outer read.
    #[cfg(feature = "hosted")]
    pub fn read(&self) -> Reader<'_, W> {
        Reader {
            gate: Source::Borrowed(self),
            guard: Some(self.scopes.read_recursive()),
            local: PhantomData,
        }
    }
    #[cfg(not(feature = "hosted"))]
    fn admit_reader(&self) -> Option<()> {
        self.scopes.with(|phase| {
            *phase = Phase::Reading(match phase {
                Phase::Idle => 1,
                Phase::Reading(count) => count.checked_add(1)?,
                Phase::Writing => return None,
            });
            Some(())
        })
    }
    pub fn try_read(&self) -> Option<Reader<'_, W>> {
        #[cfg(not(feature = "hosted"))]
        self.admit_reader()?;
        Some(Reader {
            gate: Source::Borrowed(self),
            #[cfg(feature = "hosted")]
            guard: Some(self.scopes.try_read_recursive()?),
            local: PhantomData,
        })
    }
    pub fn try_write(&self) -> Option<Writer<'_, W>> {
        #[cfg(not(feature = "hosted"))]
        self.scopes.with(|phase| {
            if !matches!(phase, Phase::Idle) {
                return None;
            }
            *phase = Phase::Writing;
            Some(())
        })?;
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
impl Gate<false> {
    /// Non-transferable and nonblocking. Drop on the admitting worker
    /// before any park, task handoff or mutation of the original mappings.
    pub fn try_read_owned(self: &Arc<Self>) -> Option<Reader<'static, false>> {
        self.admit_reader()?;
        Some(Reader {
            gate: Source::Owned(self.clone()),
            local: PhantomData,
        })
    }
}
impl Gate<true> {
    pub fn write_on(&self, signal: &Arc<IoSignal>) -> Result<Writer<'_, true>, IoSubscription> {
        try_or_wait(|| self.try_write(), || self.changed.subscribe_mutex(signal))
    }
}
impl<const W: bool> ResourceWait for Gate<W> {
    fn ready(&self) -> bool {
        #[cfg(feature = "hosted")]
        {
            !self.scopes.is_locked_exclusive()
        }
        #[cfg(not(feature = "hosted"))]
        {
            self.scopes.with(|phase| !matches!(phase, Phase::Writing))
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
    fn owned_mapping_read_shares_admission_and_releases_before_handoff() {
        let gate = Arc::new(Gate::<false>::default());
        let weak = Arc::downgrade(&gate);
        let writer = gate.try_write().unwrap();
        assert!(gate.try_read_owned().is_none());
        drop(writer);
        let resident = gate.try_read_owned().unwrap();
        let peer = gate.try_read().unwrap();
        assert!(resident.try_exclusive(|| unreachable!()).is_none());
        drop(peer);
        assert!(gate.try_write().is_none());
        drop(gate);
        assert_eq!(resident.try_exclusive(|| 7), Some(7));
        drop(resident);
        assert!(weak.upgrade().is_none());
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
