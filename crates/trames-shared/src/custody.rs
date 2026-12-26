// SPDX-License-Identifier: GPL-3.0-or-later
//! Original object custody with nonblocking admission and resource wakeups.
//! Execution bytes do not use this lock. A parked operation subscribes, retries
//! admission, then releases its executor slot until the resource notifies it.
#[cfg(test)]
use crate::prelude::*;
use crate::{IoSignal, IoSubscription, Readiness};
use alloc::sync::Arc;
use core::cell::{Ref, RefCell, RefMut};
use core::ops::{Deref, DerefMut};
#[cfg(not(feature = "hosted"))]
mod guest;
#[cfg(not(feature = "hosted"))]
use guest::{ReentrantMutex, ReentrantMutexGuard};
#[cfg(feature = "hosted")]
use parking_lot::{ReentrantMutex, ReentrantMutexGuard};

/// Readiness-based admission: register after the first miss, then close
/// the release-before-registration race. The subscription must latch any
/// notification until the scheduler has published the blocked operation.
/// A successful retry drops the temporary subscription before returning.
#[inline]
pub fn try_or_wait<G, W>(
    mut acquire: impl FnMut() -> Option<G>,
    register: impl FnOnce() -> W,
) -> Result<G, W> {
    if let Some(guard) = acquire() {
        return Ok(guard);
    }
    let wait = register();
    acquire().ok_or(wait)
}

struct State<T> {
    value: ReentrantMutex<RefCell<T>>,
    ready: Arc<Readiness>,
}
impl<T> State<T> {
    fn subscribe_retry(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        let parent = signal.retry_parent();
        self.ready.subscribe(parent.as_ref().unwrap_or(signal))
    }
    // Synchronous control paths such as final endpoint retirement cannot
    // return a continuation. Wait only for another executor, never for a
    // conflicting RefCell borrow held on this same stack.
    fn control_lock(&self) -> ReentrantMutexGuard<'_, RefCell<T>> {
        #[cfg(feature = "hosted")]
        {
            self.value.lock()
        }
        #[cfg(not(feature = "hosted"))]
        {
            self.value.try_lock().unwrap_or_else(|| {
                crate::sync::wait_control(|signal| {
                    try_or_wait(|| self.value.try_lock(), || self.subscribe_retry(signal))
                })
            })
        }
    }
}
impl<T: Send> crate::ResourceWait for State<T> {
    fn ready(&self) -> bool {
        !self.value.is_locked()
    }
    fn event_only(&self) -> bool {
        true
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> alloc::vec::Vec<IoSubscription> {
        alloc::vec![self.subscribe_retry(signal)]
    }
}
pub struct Custody<T>(Arc<State<T>>);
pub struct WeakCustody<T>(alloc::sync::Weak<State<T>>);
impl<T> WeakCustody<T> {
    pub fn matches(&self, target: &Custody<T>) -> bool {
        self.0.as_ptr() == Arc::as_ptr(&target.0)
    }
}
impl<T> Clone for Custody<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<T> Custody<T> {
    pub fn new(value: T) -> Self {
        Self(Arc::new(State {
            value: ReentrantMutex::new(RefCell::new(value)),
            ready: Arc::default(),
        }))
    }
    /// Attach a separately borrowed field to the same transaction. The field
    /// can live in a refcounted child without a second lock or wait queue.
    pub fn member<U>(&self, value: U) -> CustodyMember<T, U> {
        CustodyMember {
            parent: self.clone(),
            value: RefCell::new(value),
        }
    }
    pub fn downgrade(&self) -> WeakCustody<T> {
        WeakCustody(Arc::downgrade(&self.0))
    }
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    /// Readiness hint only; the caller must still try_admit after subscription.
    /// Observing readiness must not acquire/release custody and notify its own
    /// waiter while a run-queue lock is held.
    pub fn available(&self) -> bool {
        !self.0.value.is_locked()
    }
    pub fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        self.0.subscribe_retry(signal)
    }
    pub fn borrow(&self) -> CustodyRead<'_, T> {
        let guard = self.0.value.lock();
        // SAFETY: the retained lock excludes other threads; the RefCell rejects
        // conflicting reentrant borrows. Ref drops before unlocking this state.
        let value = unsafe { &*self.0.value.data_ptr() }.borrow();
        CustodyRead {
            value,
            _unlock: BorrowedUnlock {
                guard: Some(guard),
                ready: &self.0.ready,
            },
        }
    }
    /// Try a single borrowed transaction, including any enclosing admission.
    /// A recursive borrow conflict still has an outer guard to publish release.
    /// No allocation or reference to the value survives a failed attempt.
    pub fn borrow_mut_on(
        &self,
        signal: &Arc<IoSignal>,
    ) -> Result<CustodyWrite<'_, T>, IoSubscription> {
        try_or_wait(|| self.try_borrow_mut(), || self.subscribe(signal))
    }
    pub fn try_borrow_mut(&self) -> Option<CustodyWrite<'_, T>> {
        let guard = self.0.value.try_lock()?;
        // SAFETY: the guard pins the cell until after RefMut drops. A
        // recursive conflict leaves its outer owner responsible for wakeup.
        let value = unsafe { &*self.0.value.data_ptr() }.try_borrow_mut().ok()?;
        Some(CustodyWrite {
            value,
            _unlock: BorrowedUnlock {
                guard: Some(guard),
                ready: &self.0.ready,
            },
        })
    }
    /// The waiter observes the same ownership and notification source as
    /// borrow_mut_on. No reference into the data survives a failed attempt.
    pub fn availability(&self) -> Arc<dyn crate::ResourceWait>
    where
        T: Send + 'static,
    {
        self.0.clone()
    }
    pub fn borrow_mut(&self) -> CustodyWrite<'_, T> {
        self.write_guard(self.0.value.lock())
    }
    /// Only for synchronous state transitions that cannot park or call out.
    /// Use borrow_mut_on for operations that can give up the execution slot.
    pub fn borrow_mut_control(&self) -> CustodyWrite<'_, T> {
        self.write_guard(self.0.control_lock())
    }
    fn write_guard<'a>(
        &'a self,
        guard: ReentrantMutexGuard<'a, RefCell<T>>,
    ) -> CustodyWrite<'a, T> {
        // SAFETY: same lock/RefCell/drop ordering as borrow().
        let value = unsafe { &*self.0.value.data_ptr() }.borrow_mut();
        CustodyWrite {
            value,
            _unlock: BorrowedUnlock {
                guard: Some(guard),
                ready: &self.0.ready,
            },
        }
    }
}
impl<T: 'static> Custody<T> {
    fn lock(
        &self,
        acquire: impl FnOnce(&State<T>) -> ReentrantMutexGuard<'_, RefCell<T>>,
    ) -> OwnedUnlock<T> {
        // SAFETY: OwnedUnlock retains this exact stable allocation. Its private
        // guard drops before the retained owner; neither escapes independently.
        let state = unsafe { &*Arc::as_ptr(&self.0) };
        OwnedUnlock {
            guard: Some(acquire(state)),
            owner: Some(self.clone()),
        }
    }
    /// No waiting and no RefCell bypass. An admitted caller may use the same
    /// original object reentrantly, but cannot keep a conflicting Ref/RefMut.
    pub fn try_admit(&self) -> Option<Admission<T>> {
        // SAFETY: the same owned-allocation contract as lock(). Failed attempts
        // retain neither a guard nor an independent reference to the value.
        let state = unsafe { &*Arc::as_ptr(&self.0) };
        let guard = state.value.try_lock()?;
        drop(guard.try_borrow_mut().ok()?);
        Some(Admission(OwnedUnlock {
            guard: Some(guard),
            owner: Some(self.clone()),
        }))
    }
    /// On contention retain the subscription only. The caller gives up
    /// any other permits before parking and retries on the original owner.
    pub fn admit_on(&self, signal: &Arc<IoSignal>) -> Result<Admission<T>, IoSubscription> {
        try_or_wait(|| self.try_admit(), || self.subscribe(signal))
    }
    pub fn read_owned(&self) -> OwnedRead<T> {
        let unlock = self.lock(|state| state.value.lock());
        // SAFETY: unlock owns the stable allocation and the lock. Ref remains
        // private, drops first, and preserves reentrant RefCell exclusion.
        let value = unsafe { &*self.0.value.data_ptr() }.borrow();
        OwnedRead {
            value,
            _unlock: unlock,
        }
    }
    /// Same restrictions as borrow_mut_control. A nested synchronous
    /// operation may keep the permit between steps, never across a yield.
    pub fn write_owned_control(&self) -> OwnedWrite<T> {
        Admission(self.lock(State::control_lock)).write()
    }
    pub fn write_owned(&self) -> OwnedWrite<T> {
        Admission(self.lock(|state| state.value.lock())).write()
    }
}

fn release<T>(guard: ReentrantMutexGuard<'_, RefCell<T>>, ready: &Readiness) {
    release_with(guard, ready, drop);
}

fn release_with<'a, T>(
    guard: ReentrantMutexGuard<'a, RefCell<T>>,
    ready: &Readiness,
    unlock: impl FnOnce(ReentrantMutexGuard<'a, RefCell<T>>),
) {
    let lock = ReentrantMutexGuard::remutex(&guard);
    unlock(guard);
    // A recursive unlock leaves the outer admission live. Waking here
    // would run scheduler callbacks inside the very operation they wait on.
    // Another executor acquiring immediately must still receive *its* wake
    // from the release below. Only our own outer guard can defer it.
    if !lock.is_owned_by_current_thread() {
        ready.notify_atomic();
    }
}
struct BorrowedUnlock<'a, T> {
    guard: Option<ReentrantMutexGuard<'a, RefCell<T>>>,
    ready: &'a Readiness,
}
impl<T> Drop for BorrowedUnlock<'_, T> {
    fn drop(&mut self) {
        if let Some(guard) = self.guard.take() {
            release(guard, self.ready);
        }
    }
}
struct OwnedUnlock<T: 'static> {
    guard: Option<ReentrantMutexGuard<'static, RefCell<T>>>,
    owner: Option<Custody<T>>,
}
impl<T> OwnedUnlock<T> {
    fn into_custody(mut self) -> Custody<T> {
        let owner = self.owner.take().expect("retained custody");
        release(self.guard.take().unwrap(), &owner.0.ready);
        owner
    }
}
impl<T> Drop for OwnedUnlock<T> {
    fn drop(&mut self) {
        if let Some(owner) = &self.owner {
            release(self.guard.take().unwrap(), &owner.0.ready);
        }
    }
}

/// The parent is immutable for the field's entire lifetime. Admission to
/// the parent serializes independent executors. RefCell still detects any
/// conflict between nested uses by that executor, independently per field.
pub struct CustodyMember<P, T> {
    parent: Custody<P>,
    value: RefCell<T>,
}
// SAFETY: every access to value holds this exact parent's reentrant mutex.
// Neither a guard nor a Ref can move to a different executor. Each returned
// guard drops its borrow before it releases the parent and publishes wakes.
unsafe impl<P: Send, T: Send> Sync for CustodyMember<P, T> {}
impl<P, T> CustodyMember<P, T> {
    fn enter(&self) -> BorrowedUnlock<'_, P> {
        let state = &self.parent.0;
        BorrowedUnlock {
            guard: Some(state.control_lock()),
            ready: &state.ready,
        }
    }
    pub fn borrow(&self) -> CustodyRead<'_, T, P> {
        let unlock = self.enter();
        CustodyRead {
            value: self.value.borrow(),
            _unlock: unlock,
        }
    }
    pub fn borrow_mut(&self) -> CustodyWrite<'_, T, P> {
        let unlock = self.enter();
        CustodyWrite {
            value: self.value.borrow_mut(),
            _unlock: unlock,
        }
    }
}
pub struct CustodyRead<'a, T, P = T> {
    value: Ref<'a, T>,
    _unlock: BorrowedUnlock<'a, P>,
}
impl<T, P> Deref for CustodyRead<'_, T, P> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}
pub struct CustodyWrite<'a, T, P = T> {
    value: RefMut<'a, T>,
    _unlock: BorrowedUnlock<'a, P>,
}
impl<T, P> CustodyWrite<'_, T, P> {
    /// When a hosted producer fills a shared queue, allow an already
    /// blocked consumer to run at the outer unlock. Guest admission still
    /// uses the original scheduler readiness notification.
    pub fn unlock_fair(self) {
        #[cfg(feature = "hosted")]
        {
            let Self { value, mut _unlock } = self;
            drop(value);
            let guard = _unlock.guard.take().unwrap();
            release_with(guard, _unlock.ready, ReentrantMutexGuard::unlock_fair);
        }
    }
}
impl<T, P> Deref for CustodyWrite<'_, T, P> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}
impl<T, P> DerefMut for CustodyWrite<'_, T, P> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.value
    }
}
pub struct OwnedRead<T: 'static> {
    value: Ref<'static, T>,
    _unlock: OwnedUnlock<T>,
}
impl<T> Deref for OwnedRead<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}
pub struct OwnedWrite<T: 'static> {
    value: RefMut<'static, T>,
    unlock: OwnedUnlock<T>,
}
impl<T> Deref for OwnedWrite<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}
impl<T> DerefMut for OwnedWrite<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.value
    }
}
impl<T> OwnedWrite<T> {
    pub fn custody(&self) -> &Custody<T> {
        self.unlock.owner.as_ref().expect("retained custody")
    }
    /// End the RefMut while retaining original object custody for a sequence
    /// of reentrant handlers. No mutex reacquisition or value alias escapes.
    pub fn into_admission(self) -> Admission<T> {
        let Self { value, unlock } = self;
        drop(value);
        Admission(unlock)
    }
    pub fn into_custody(self) -> Custody<T> {
        let Self { value, unlock } = self;
        drop(value);
        unlock.into_custody()
    }
}
/// A thread-local structural permit, not an extra guest Memory/Files owner.
/// The original object's normal methods may reenter it on this executor.
pub struct Admission<T: 'static>(OwnedUnlock<T>);
impl<T> Admission<T> {
    pub fn write(self) -> OwnedWrite<T> {
        let owner = self.0.owner.as_ref().expect("retained custody");
        // SAFETY: this owned lock retains the stable cell. RefMut remains
        // private and drops before unlock, as in write_owned().
        let value = unsafe { &*owner.0.value.data_ptr() }.borrow_mut();
        OwnedWrite {
            value,
            unlock: self.0,
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::IoWake;
    use core::time::Duration;
    use std::sync::{mpsc, Barrier};

    struct Wake(mpsc::Sender<()>);
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            self.0.send(()).unwrap();
        }
    }
    fn signal() -> (Arc<dyn IoWake>, Arc<IoSignal>, mpsc::Receiver<()>) {
        let (tx, rx) = mpsc::channel();
        let wake: Arc<dyn IoWake> = Arc::new(Wake(tx));
        let signal = IoSignal::new(1, Arc::downgrade(&wake));
        (wake, signal, rx)
    }
    #[test]
    fn contended_exclusive_registration_retries_without_polling_the_locked_source() {
        let state = Custody::new(());
        let (_wake, parent, events) = signal();
        let exclusive = IoSignal::exclusive(&parent, 17, || {
            panic!("unlock must not run the file readiness callback")
        });
        let held = state.borrow_mut();
        let retry = state.borrow_mut_on(&exclusive).err().unwrap();
        drop(held);
        assert!(parent.ready());
        events.try_recv().unwrap();
        drop(retry);
        parent.reset();
        drop(state.borrow_mut());
        assert!(!parent.ready());
    }
    #[test]
    fn original_owned_guards_and_permits_keep_allocation_and_refcell_exclusion() {
        let object = Custody::new(vec![7]);
        let permit = object.try_admit().unwrap();
        let held = object.read_owned();
        assert!(
            object.try_admit().is_none(),
            "a permit cannot bypass a live Ref"
        );
        assert_eq!(*held, [7]);
        drop(held);
        let mut write = permit.write();
        assert!(write.custody().same(&object));
        write.push(9);
        drop(object);
        let object = write.into_custody();
        assert_eq!(*object.borrow(), [7, 9]);
        let held = object.read_owned();
        drop(object);
        assert_eq!(
            *held,
            [7, 9],
            "owned reference retains the actual allocation"
        );
    }
    #[test]
    fn write_to_admission_keeps_custody_but_releases_the_mutable_borrow() {
        let object = Custody::new(7);
        let mut write = object.write_owned();
        *write = 9;
        let permit = write.into_admission();
        *object.write_owned() += 1;
        let remote = object.clone();
        std::thread::spawn(move || assert!(remote.try_admit().is_none()))
            .join()
            .unwrap();
        drop(object);
        assert_eq!(*permit.write(), 10);
    }
    #[test]
    fn contended_admission_never_waits_and_unlock_wakes_after_custody_ends() {
        let object = Custody::new(7);
        let held = object.borrow_mut();
        let remote = object.clone();
        let (ready, registered) = mpsc::channel();
        let join = std::thread::spawn(move || {
            assert!(remote.try_admit().is_none());
            let (_wake, signal, event) = signal();
            let subscription = remote.subscribe(&signal);
            assert!(remote.try_admit().is_none());
            ready.send(()).unwrap();
            event.recv_timeout(Duration::from_secs(5)).unwrap();
            drop(subscription);
            let mut body = remote
                .try_admit()
                .expect("unlock precedes callback")
                .write();
            *body += 1;
        });
        registered.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(held);
        join.join().unwrap();
        assert_eq!(*object.borrow(), 8);
    }
    #[test]
    fn racing_subscription_and_unlock_cannot_lose_an_admission_wake() {
        let object = Custody::new(0);
        for _ in 0..256 {
            let (_wake, signal, event) = signal();
            let gate = Arc::new(Barrier::new(2));
            let held = object.borrow_mut();
            let remote = object.clone();
            let start = gate.clone();
            let join = std::thread::spawn(move || {
                start.wait();
                let subscription = remote.subscribe(&signal);
                let permit = match remote.try_admit() {
                    Some(permit) => permit,
                    None => {
                        event.recv_timeout(Duration::from_secs(5)).unwrap();
                        remote.try_admit().expect("original holder released")
                    }
                };
                drop(subscription);
                *permit.write() += 1;
                // The original holder may have copied the callback before
                // unsubscribe. Keep its receiver alive through that unlock.
                event
            });
            gate.wait();
            drop(held);
            let _event = join.join().unwrap();
        }
        assert_eq!(*object.borrow(), 256);
    }
    #[test]
    fn only_final_release_notifies_another_executor_and_fast_admission_does_not_subscribe() {
        let object = Custody::new(3);
        let (_wake, signal, event) = signal();
        let outer = object.admit_on(&signal).ok().unwrap();
        let remote = object.clone();
        let peer = signal.clone();
        let subscription = std::thread::spawn(move || {
            remote
                .admit_on(&peer)
                .err()
                .expect("contended admission returns only the subscription")
        })
        .join()
        .unwrap();
        *object.borrow_mut() += 1;
        assert_eq!(*object.read_owned(), 4);
        assert!(!signal.ready() && event.try_recv().is_err());
        drop(outer);
        event.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(subscription);
        signal.reset();
        drop(object.admit_on(&signal).ok().unwrap());
        assert!(!signal.ready() && event.try_recv().is_err());
    }

    #[test]
    fn fair_release_publishes_after_the_mutable_borrow_ends() {
        let object = Custody::new(3);
        let (_wake, signal, event) = signal();
        let remote = object.clone();
        let mut held = object.borrow_mut();
        let retry = signal.clone();
        let _subscription = std::thread::spawn(move || remote.borrow_mut_on(&retry).err().unwrap())
            .join()
            .unwrap();
        *held = 8;
        assert!(event.try_recv().is_err());
        held.unlock_fair();
        event.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(*object.borrow(), 8);
        assert!(event.try_recv().is_err());
    }

    #[test]
    fn borrowed_transaction_retries_on_final_unlock_and_cancels_without_a_wake() {
        let object = Custody::new(3);
        let (_wake, signal, event) = signal();
        let remote = object.clone();
        let held = object.borrow();
        let nested = object.borrow_mut_on(&signal).err().unwrap();
        drop(nested);
        drop(held);
        assert!(event.try_recv().is_err());
        let held = object.borrow_mut();
        let retry = signal.clone();
        let subscription = std::thread::spawn(move || remote.borrow_mut_on(&retry).err().unwrap())
            .join()
            .unwrap();
        assert!(event.try_recv().is_err());
        drop(held);
        event.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(subscription);
        signal.reset();
        *object.borrow_mut_on(&signal).ok().unwrap() += 5;
        assert_eq!(*object.borrow(), 8);
        assert!(!signal.ready());
    }

    #[test]
    fn canceled_wait_does_not_notify_a_reused_signal() {
        let object = Custody::new(0);
        let (_wake, signal, event) = signal();
        let held = object.borrow_mut();
        drop(object.subscribe(&signal));
        drop(held);
        assert!(!signal.ready());
        assert!(event.try_recv().is_err());
    }
}
