// SPDX-License-Identifier: GPL-3.0-or-later
//! Object state only. Scalar metadata uses relaxed atomics; owned compound
//! values use their own mutex. These cells never publish guest memory.
use alloc::sync::Arc;
use core::{net::SocketAddr, sync::atomic::*, time::Duration};
#[cfg(not(target_os = "none"))]
use parking_lot::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use trames_shared::prelude::*;
use trames_shared::state::Slot;
#[cfg(target_os = "none")]
use trames_shared::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use trames_shared::{Custody, CustodyWrite, IoSignal, IoSubscription};

pub(crate) trait Value: Copy {
    type Storage: Send + Sync;
    fn storage(value: Self) -> Self::Storage;
    fn load(storage: &Self::Storage) -> Self;
    fn store(storage: &Self::Storage, value: Self);
    fn swap(storage: &Self::Storage, value: Self) -> Self;
    fn update(storage: &Self::Storage, f: impl FnMut(Self) -> Self) -> Self;
}
pub(crate) struct Cell<T: Value>(T::Storage);
impl<T: Value> Cell<T> {
    pub fn new(value: T) -> Self {
        Self(T::storage(value))
    }
    pub fn get(&self) -> T {
        T::load(&self.0)
    }
    pub fn set(&self, value: T) {
        T::store(&self.0, value);
    }
    pub fn replace(&self, value: T) -> T {
        T::swap(&self.0, value)
    }
    /// Only scalar transformations. A native atomic may retry the callback,
    /// and a compound value keeps its short object-local gate for the call.
    pub fn update(&self, f: impl FnMut(T) -> T) -> T {
        T::update(&self.0, f)
    }
}
impl<T: Value + Default> Default for Cell<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}
macro_rules! atomic {
    ($($value:ty => $storage:ty),*) => {$(
        impl Value for $value {
            type Storage = $storage;
            fn storage(value: Self) -> Self::Storage { <$storage>::new(value) }
            fn load(storage: &Self::Storage) -> Self { storage.load(Ordering::Relaxed) }
            fn store(storage: &Self::Storage, value: Self) { storage.store(value, Ordering::Relaxed); }
            fn swap(storage: &Self::Storage, value: Self) -> Self { storage.swap(value, Ordering::Relaxed) }
            fn update(storage: &Self::Storage, mut f: impl FnMut(Self) -> Self) -> Self {
                storage.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| Some(f(v))).unwrap()
            }
        }
    )*};
}
atomic!(bool => AtomicBool, u8 => AtomicU8, u16 => AtomicU16, u32 => AtomicU32,
    u64 => AtomicU64, usize => AtomicUsize, i32 => AtomicI32);
impl Value for [u32; 2] {
    type Storage = AtomicU64;
    fn storage(v: Self) -> Self::Storage {
        AtomicU64::new(v[0] as u64 | ((v[1] as u64) << 32))
    }
    fn load(s: &Self::Storage) -> Self {
        let v = s.load(Ordering::Relaxed);
        [v as u32, (v >> 32) as u32]
    }
    fn store(s: &Self::Storage, v: Self) {
        s.store(v[0] as u64 | ((v[1] as u64) << 32), Ordering::Relaxed);
    }
    fn swap(s: &Self::Storage, v: Self) -> Self {
        let v = s.swap(v[0] as u64 | ((v[1] as u64) << 32), Ordering::Relaxed);
        [v as u32, (v >> 32) as u32]
    }
    fn update(s: &Self::Storage, mut f: impl FnMut(Self) -> Self) -> Self {
        let v = s
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                let v = f([v as u32, (v >> 32) as u32]);
                Some(v[0] as u64 | ((v[1] as u64) << 32))
            })
            .unwrap();
        [v as u32, (v >> 32) as u32]
    }
}
macro_rules! compound {
    ($($value:ty),*) => {$(
        impl Value for $value {
            type Storage = Slot<Self>;
            fn storage(value: Self) -> Self::Storage { Slot::new(value) }
            fn load(s: &Self::Storage) -> Self { s.get() }
            fn store(s: &Self::Storage, value: Self) { s.replace(value); }
            fn swap(s: &Self::Storage, value: Self) -> Self { s.replace(value) }
            fn update(s: &Self::Storage, mut f: impl FnMut(Self) -> Self) -> Self {
                s.with(|v| { let old = *v; *v = f(old); old })
            }
        }
    )*};
}
compound!(SocketAddr, Option<SocketAddr>, Option<Duration>);

/// Preserves legitimate nested immutable state access, including when another
/// writer is queued. Writers remain exclusive; no mutable guard is reentered.
#[derive(Default)]
pub(crate) struct State<T>(RwLock<T>);
impl<T> State<T> {
    pub fn new(value: T) -> Self {
        Self(RwLock::new(value))
    }
    pub fn try_borrow(&self) -> Option<RwLockReadGuard<'_, T>> {
        #[cfg(not(target_os = "none"))]
        {
            self.0.try_read_recursive()
        }
        #[cfg(target_os = "none")]
        {
            self.0.try_read().ok()
        }
    }
    pub fn borrow(&self) -> RwLockReadGuard<'_, T> {
        #[cfg(not(target_os = "none"))]
        {
            self.0.read_recursive()
        }
        #[cfg(target_os = "none")]
        {
            self.0
                .read()
                .expect("read outside admitted socket operation")
        }
    }
    pub fn borrow_mut(&self) -> RwLockWriteGuard<'_, T> {
        #[cfg(not(target_os = "none"))]
        {
            self.0.write()
        }
        #[cfg(target_os = "none")]
        {
            self.0
                .write()
                .expect("write outside admitted socket operation")
        }
    }
}
/// The registry serializes control and packet processing on one fabric.
/// Active local TCP exchanges have their own per-connection custody.
pub(crate) trait AfterUnlock {
    /// Enter the full control plane only after any independently driven
    /// transports have returned their state to the original socket slots.
    fn prepare(&mut self, _signal: Option<&Arc<IoSignal>>) -> Result<(), IoSubscription> {
        Ok(())
    }
    fn take_callbacks(&mut self) -> Vec<Box<dyn FnOnce() + Send>> {
        vec![]
    }
    fn take_notifications(&mut self) -> Vec<alloc::sync::Arc<trames_shared::Readiness>>;
}
pub(crate) struct Body<T> {
    value: T,
    scoped: bool,
}
pub(crate) struct FabricState<T: AfterUnlock>(Custody<Body<T>>);
pub(crate) type FabricMember<T, U> = trames_shared::CustodyMember<Body<T>, U>;
impl<T: AfterUnlock> Clone for FabricState<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
pub(crate) struct FabricGuard<'a, T: AfterUnlock>(Option<CustodyWrite<'a, Body<T>>>);
impl<T: AfterUnlock> FabricGuard<'_, T> {
    /// Give a waiting consumer priority when a UDP queue is filling.
    /// An outer admission keeps custody until its own release. Never
    /// yield the CPU while holding that permit or inside a Guest turn.
    pub fn handoff_udp(mut self) {
        let body = self.0.take().unwrap();
        #[cfg(not(target_os = "none"))]
        let released = !body.scoped;
        finish(body, CustodyWrite::unlock_fair);
        #[cfg(not(target_os = "none"))]
        if released {
            // A runnable reader may be between calls rather than parked
            // on the lock. Only a successful high-water delivery asks
            // for this hint. No retries or waits on a full queue.
            std::thread::yield_now();
        }
    }
}
impl<T: AfterUnlock> core::ops::Deref for FabricGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0.as_ref().unwrap().value
    }
}
impl<T: AfterUnlock> core::ops::DerefMut for FabricGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0.as_mut().unwrap().value
    }
}
impl<T: AfterUnlock> Drop for FabricGuard<'_, T> {
    fn drop(&mut self) {
        if let Some(body) = self.0.take() {
            finish(body, drop);
        }
    }
}

// Delay all callbacks until the last enclosing operation has released custody.
// This also covers a synchronous error, unwinding, and nested helper calls.
fn finish<T: AfterUnlock, B: core::ops::DerefMut<Target = Body<T>>>(
    mut body: B,
    unlock: impl FnOnce(B),
) {
    if body.scoped {
        return;
    }
    let mut wakes = body.value.take_notifications();
    let callbacks = body.value.take_callbacks();
    unlock(body);
    for callback in callbacks {
        callback();
    }
    wakes.sort_unstable_by_key(Arc::as_ptr);
    wakes.dedup_by(|a, b| Arc::ptr_eq(a, b));
    for source in wakes {
        source.notify_locked();
    }
}
struct Scope<T: AfterUnlock + 'static> {
    permit: Option<trames_shared::Admission<Body<T>>>,
    outer: bool,
}
impl<T: AfterUnlock> Scope<T> {
    fn begin(mut body: trames_shared::OwnedWrite<Body<T>>) -> Self {
        let outer = core::mem::replace(&mut body.scoped, true);
        Self {
            permit: Some(body.into_admission()),
            outer,
        }
    }
}
impl<T: AfterUnlock> Drop for Scope<T> {
    fn drop(&mut self) {
        let mut body = self.permit.take().unwrap().write();
        body.scoped = self.outer;
        finish(body, drop);
    }
}
impl<T: AfterUnlock> FabricState<T> {
    pub fn new(value: T) -> Self {
        Self(Custody::new(Body {
            value,
            scoped: false,
        }))
    }
    pub fn member<U>(&self, value: U) -> FabricMember<T, U> {
        self.0.member(value)
    }
    #[cfg(any(test, not(target_os = "none")))]
    pub fn same(&self, other: &Self) -> bool {
        self.0.same(&other.0)
    }
    pub fn borrow_on(&self, signal: &Arc<IoSignal>) -> Result<FabricGuard<'_, T>, IoSubscription> {
        let mut guard = self.borrow_registry_on(signal)?;
        guard.prepare(Some(signal))?;
        Ok(guard)
    }
    pub(crate) fn borrow_registry_on(
        &self,
        signal: &Arc<IoSignal>,
    ) -> Result<FabricGuard<'_, T>, IoSubscription> {
        Ok(FabricGuard(Some(self.0.borrow_mut_on(signal)?)))
    }
    pub fn with_admission<R>(
        &self,
        signal: &Arc<IoSignal>,
        f: impl FnOnce() -> R,
    ) -> Result<R, IoSubscription>
    where
        T: 'static,
    {
        let _scope = Scope::begin(self.0.admit_on(signal)?.write());
        // Never begin a resumable control operation while a data owner
        // would force its first socket access to wait synchronously.
        self.borrow_registry_on(signal)?.prepare(Some(signal))?;
        Ok(f())
    }
    /// Keep custody, never a borrow, between steps of a synchronous
    /// transaction. The protocol driver and resumable calls still use
    /// borrow_on / with_admission. Socket helpers and final close also
    /// run outside a driver turn and can race it on another CPU. Only
    /// wait for the fabric owner, never for packet readiness or I/O.
    #[must_use]
    pub fn transaction(&self) -> impl Drop + '_
    where
        T: 'static,
    {
        Scope::begin(self.0.write_owned_control())
    }
    pub fn borrow(&self) -> FabricGuard<'_, T> {
        self.borrow_mut()
    }
    pub(crate) fn try_borrow_mut(&self) -> Option<FabricGuard<'_, T>> {
        let mut guard = FabricGuard(Some(self.0.try_borrow_mut()?));
        guard.prepare(None).ok()?;
        Some(guard)
    }
    pub fn borrow_mut(&self) -> FabricGuard<'_, T> {
        let mut guard = self.borrow_registry();
        if guard.prepare(None).is_err() {
            unreachable!("synchronous control has no subscription");
        }
        guard
    }
    /// Registration only. Other connections may own their transport slots.
    pub(crate) fn borrow_registry(&self) -> FabricGuard<'_, T> {
        FabricGuard(Some(self.0.borrow_mut_control()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_shared::{IoWake, Readiness};
    #[derive(Default)]
    struct StateUnderTest(Vec<Box<dyn FnOnce() + Send>>);
    impl AfterUnlock for StateUnderTest {
        fn take_callbacks(&mut self) -> Vec<Box<dyn FnOnce() + Send>> {
            core::mem::take(&mut self.0)
        }
        fn take_notifications(&mut self) -> Vec<Arc<Readiness>> {
            vec![]
        }
    }
    struct Wake;
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            panic!("uncontended transaction woke its own task")
        }
    }
    #[test]
    fn callbacks_follow_outermost_unlock_even_on_error() {
        let state = FabricState::new(StateUnderTest::default());
        let completed = Arc::new(AtomicBool::new(false));
        let target: Arc<dyn IoWake> = Arc::new(Wake);
        let signal = IoSignal::new(1, Arc::downgrade(&target));
        let other = state.clone();
        let remote = signal.clone();
        let done = completed.clone();
        let result = state
            .with_admission(&signal, || {
                state
                    .with_admission(&signal, || {
                        (*state.borrow_mut()).0.push(Box::new(move || {
                            std::thread::spawn(move || {
                                let _guard = other
                                    .borrow_on(&remote)
                                    .ok()
                                    .expect("callback retained original transaction");
                                done.store(true, Ordering::Relaxed);
                            })
                            .join()
                            .unwrap();
                        }));
                    })
                    .ok()
                    .unwrap();
                {
                    let _nested = state.transaction();
                    let _read = state.borrow();
                }
                assert!(!completed.load(Ordering::Relaxed));
                Err::<(), _>(5)
            })
            .ok()
            .unwrap();
        assert_eq!(result, Err(5));
        assert!(completed.load(Ordering::Relaxed));
    }
}
