// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared wake selection. The embedding supplies the actual runnable queue.
use crate::Lock;
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

pub trait IoWake: Send + Sync {
    fn register_protocol(&self, _protocol: Arc<dyn crate::Protocol>) -> crate::io::Result<()> {
        Ok(())
    }
    fn wake_io(&self, signal: &Arc<IoSignal>);
    /// Request a new scheduling decision on a tickless user CPU.
    #[cfg(any(target_os = "none", test))]
    fn interrupt_user(&self, _cpu: usize) {}
    #[cfg(feature = "hosted")]
    fn host_events(&self) -> crate::io::Result<Option<Arc<crate::HostEvents>>> {
        Ok(None)
    }
}
/// Reader handover is keyed by registration, not by signal address. Two
/// successive readers may deliberately reuse the same execution slot.
#[derive(Default)]
pub struct DriverSlot(crate::state::Slot<(u64, Weak<IoSignal>)>);
pub struct DriverKey(u64);
impl DriverSlot {
    pub fn bind(&self, signal: &Arc<IoSignal>) -> DriverKey {
        let mut next = Arc::downgrade(signal);
        self.0.with(|(generation, current)| {
            *generation = generation.wrapping_add(1);
            core::mem::swap(current, &mut next);
            DriverKey(*generation)
        })
    }
    pub fn target(&self) -> Option<Arc<IoSignal>> {
        self.0.with(|(_, current)| current.upgrade())
    }
    /// A readiness hint only. Selection rechecks identity before reset.
    pub fn current(&self, key: &DriverKey, signal: &IoSignal) -> bool {
        self.0.with(|(generation, target)| {
            *generation == key.0 && core::ptr::eq(target.as_ptr(), signal)
        })
    }
    pub fn release(&self, key: &DriverKey) -> bool {
        self.0
            .with(|(generation, current)| {
                (*generation == key.0 && current.strong_count() != 0)
                    .then(|| core::mem::take(current))
            })
            .is_some()
    }
    /// The work owner holds its own membership lock through selection and
    /// removal. Only reset the selected signal. Never wake under either lock.
    pub fn select(
        &self,
        reader: Option<(&DriverKey, &IoSignal)>,
        owner: Option<&IoSignal>,
    ) -> bool {
        self.select_with(reader, owner, || ()).is_some()
    }
    /// Atomically detach ready FIFOs with reader replacement. The closure
    /// must only move list heads, never run work, subscribe or drop owners.
    pub fn select_with<T>(
        &self,
        reader: Option<(&DriverKey, &IoSignal)>,
        owner: Option<&IoSignal>,
        detach: impl FnOnce() -> T,
    ) -> Option<T> {
        self.0.with(|(generation, current)| {
            if let Some((key, signal)) = reader {
                if *generation != key.0 || !core::ptr::eq(current.as_ptr(), signal) {
                    return None;
                }
                signal.reset();
            } else if current.strong_count() != 0 {
                return None;
            } else if let Some(signal) = owner {
                signal.reset();
            }
            Some(detach())
        })
    }
}

pub struct IoSignal {
    pub pid: u32,
    // A routing hint for the task's own signal only. The target queue must
    // still match this exact Arc before withdrawing a runnable task.
    ready_cpu: core::sync::atomic::AtomicUsize,
    // Running and queued ownership are distinct. Only task control
    // changes (signals, affinity) interrupt a running slice.
    #[cfg(any(target_os = "none", test))]
    executing: AtomicUsize,
    fired: AtomicBool,
    target: Weak<dyn IoWake>,
    exclusive: Option<Box<ExclusiveWake>>,
}
struct ExclusiveWake {
    key: u64,
    parent: Weak<IoSignal>,
    ready: Box<dyn Fn() -> bool + Send + Sync>,
}
impl IoSignal {
    pub fn wake_target(&self) -> &Weak<dyn IoWake> {
        &self.target
    }
    pub fn publish_queue(&self, cpu: Option<usize>) {
        self.ready_cpu
            .store(cpu.unwrap_or(usize::MAX), Ordering::Relaxed);
    }
    /// The CPU is changing ownership without the epoch lock. Pair with
    /// notify_affinity before sampling the task's effective mask again.
    pub fn begin_rotation(&self, cpu: usize) {
        self.ready_cpu.swap(cpu, Ordering::Acquire);
    }
    /// An already runnable task may still have an outstanding ordinary
    /// notification. A change to its legal CPUs cannot coalesce with that
    /// earlier wake. Either the rotator observes this update, or the callback
    /// sees its CPU and waits for that queue to finish transferring ownership.
    pub fn notify_affinity(self: &Arc<Self>) {
        #[cfg(any(target_os = "none", test))]
        let _ = self.interrupt_owner();
        self.ready_cpu.fetch_or(0, Ordering::Release);
        self.fired.store(true, Ordering::Release);
        if let Some(target) = self.target.upgrade() {
            target.wake_io(self);
        }
    }
    // Pair with interrupt_owner across migration. A control change
    // published before dispatch is visible to the new owner's entry check.
    #[cfg(any(target_os = "none", test))]
    pub fn dispatch(&self, cpu: usize) {
        self.executing.swap(cpu, Ordering::Acquire);
    }
    #[cfg(any(target_os = "none", test))]
    pub fn deschedule(&self) {
        self.executing.swap(usize::MAX, Ordering::Acquire);
    }
    #[cfg(any(target_os = "none", test))]
    fn interrupt_owner(&self) -> bool {
        let cpu = self.executing.fetch_or(0, Ordering::Release);
        if cpu != usize::MAX {
            if let Some(target) = self.target.upgrade() {
                target.interrupt_user(cpu);
            }
            return true;
        }
        false
    }
    pub fn notify_control(self: &Arc<Self>) {
        // A coalesced file wake cannot stand in for an interrupt. The
        // actual pending signal stays on the original task throughout.
        #[cfg(any(target_os = "none", test))]
        {
            // The owner checks the original pending state after deschedule
            // and before parking. Racing dispatch observes this publication.
            // A running task cannot also belong to a sleeper bucket.
            let fired = self.fired.swap(true, Ordering::Release);
            if !self.interrupt_owner() && !fired {
                if let Some(target) = self.target.upgrade() {
                    target.wake_io(self);
                }
            }
        }
        #[cfg(not(any(target_os = "none", test)))]
        self.notify();
    }
    pub fn ready_cpu(&self) -> Option<usize> {
        let slot = self.ready_cpu.load(Ordering::Relaxed);
        (slot != usize::MAX).then_some(slot)
    }
    /// A missing embedding capability differs from a failed native backend.
    #[cfg(feature = "hosted")]
    pub fn host_events(&self) -> crate::io::Result<Option<Arc<crate::HostEvents>>> {
        self.target
            .upgrade()
            .map_or(Ok(None), |target| target.host_events())
    }
    #[cfg(feature = "hosted")]
    pub fn subscribe_host(
        self: &Arc<Self>,
        fd: impl FnOnce() -> crate::io::Result<crate::HostFd>,
        write: bool,
    ) -> crate::io::Result<Option<crate::HostSubscription>> {
        self.host_events()?
            .map(|events| events.subscribe(fd()?, write, self))
            .transpose()
    }
    pub fn new(pid: u32, target: Weak<dyn IoWake>) -> Arc<Self> {
        Arc::new(Self {
            pid,
            ready_cpu: core::sync::atomic::AtomicUsize::new(usize::MAX),
            #[cfg(any(target_os = "none", test))]
            executing: AtomicUsize::new(usize::MAX),
            fired: AtomicBool::new(false),
            target,
            exclusive: None,
        })
    }
    /// A wait-scoped exclusive interest. The predicate checks the original
    /// resource after its mutation lock has been released. Weak ownership must
    /// not keep an epoll target or a sleeping task alive after last close.
    pub fn exclusive(
        parent: &Arc<Self>,
        key: u64,
        ready: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            pid: parent.pid,
            ready_cpu: core::sync::atomic::AtomicUsize::new(usize::MAX),
            #[cfg(any(target_os = "none", test))]
            executing: AtomicUsize::new(usize::MAX),
            fired: AtomicBool::new(false),
            target: parent.target.clone(),
            exclusive: Some(Box::new(ExclusiveWake {
                key,
                parent: Arc::downgrade(parent),
                ready: Box::new(ready),
            })),
        })
    }
    pub(crate) fn exclusive_key(&self) -> Option<u64> {
        self.exclusive.as_ref().map(|w| w.key)
    }
    /// A failed admission has not registered the file interest yet. Its
    /// unlock must retry registration, even if the file is not ready. Running
    /// the exclusive predicate here could reacquire and release the same lock.
    pub(crate) fn retry_parent(&self) -> Option<Arc<Self>> {
        self.exclusive.as_ref()?.parent.upgrade()
    }
    pub fn ready(&self) -> bool {
        self.fired.load(Ordering::Relaxed)
    }
    pub fn reset(&self) {
        // A coalesced notification can precede this retry while the task is
        // already running. Acquire its release RMW before checking an atomic
        // resource again; otherwise clearing a separate relaxed flag can lose
        // both the notification and the counter update on ARM.
        self.fired.swap(false, Ordering::Acquire);
    }
    pub fn notify(self: &Arc<Self>) {
        self.fire();
    }
    pub(crate) fn fire(self: &Arc<Self>) -> bool {
        if let Some(wake) = &self.exclusive {
            return wake
                .parent
                .upgrade()
                .is_some_and(|p| (wake.ready)() && p.fire());
        }
        if !self.fired.swap(true, Ordering::Release) {
            if let Some(target) = self.target.upgrade() {
                target.wake_io(self);
                return true;
            }
        }
        false
    }
}
/// Wake ordinary listeners and one eligible exclusive listener per original
/// open description. Already-woken tasks do not consume another wakeup.
pub(crate) fn notify(signals: &[Arc<IoSignal>]) -> BTreeSet<u64> {
    let mut selected = BTreeSet::new();
    for signal in signals {
        if let Some(key) = signal.exclusive_key() {
            if !selected.contains(&key) && signal.fire() {
                selected.insert(key);
            }
        } else {
            signal.fire();
        }
    }
    selected
}

// Most providers have a single waiter. Complete the snapshot before the
// first callback, including when a wake cancels a later registration.
pub type Signals = smallvec::SmallVec<[Arc<IoSignal>; 8]>;
pub type Listeners = BTreeMap<u64, Weak<IoSignal>>;

/// Listener storage only. Queue owns the register/retry handshake and
/// selection policy. Publish and disarm while holding the registry guard.
pub trait Registry {
    type Key;
    fn insert(&self, signal: &Arc<IoSignal>, publish: impl FnOnce()) -> Self::Key;
    fn remove(&self, key: &Self::Key, disarm: impl FnOnce());
    fn snapshot(&self) -> Signals;
    #[cfg(test)]
    fn is_empty(&self) -> bool;
}

pub struct Map<L> {
    next: AtomicU64,
    listeners: L,
}
impl<L: Lock<Listeners>> Default for Map<L> {
    fn default() -> Self {
        Self {
            next: AtomicU64::new(0),
            listeners: L::from(Listeners::new()),
        }
    }
}
impl<L: Lock<Listeners>> Registry for Map<L> {
    type Key = u64;
    fn insert(&self, signal: &Arc<IoSignal>, publish: impl FnOnce()) -> u64 {
        let mut listeners = self.listeners.guard();
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        listeners.insert(id, Arc::downgrade(signal));
        publish();
        id
    }
    fn remove(&self, id: &u64, disarm: impl FnOnce()) {
        let mut listeners = self.listeners.guard();
        let retired = listeners.remove(id);
        if listeners.is_empty() {
            disarm();
        }
        drop(listeners);
        drop(retired);
    }
    fn snapshot(&self) -> Signals {
        self.listeners
            .guard()
            .values()
            .filter_map(Weak::upgrade)
            .collect()
    }
    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.listeners.guard().is_empty()
    }
}

/// Map insertion and snapshotting require a gate that permits allocation.
pub type WakeQueue<L> = Queue<Map<L>>;

#[cfg(not(feature = "hosted"))]
pub(crate) mod resident;

#[derive(Default)]
pub struct Queue<R> {
    armed: AtomicUsize,
    listeners: R,
}
impl<R: Registry> Queue<R> {
    #[must_use = "keep the registration until retry, cancellation or completion"]
    pub fn subscribe(&self, signal: &Arc<IoSignal>) -> R::Key {
        self.listeners.insert(signal, || {
            // Subscribe, then retry the resource before parking. Atomic resources
            // pair this RMW with notify_atomic: either the retry sees the change,
            // or the changer sees this subscription. Separate flag/counter loads
            // would allow store buffering and a lost wake on ARM.
            self.armed.fetch_or(1, Ordering::AcqRel);
        })
    }
    pub fn unsubscribe(&self, id: R::Key) {
        self.unsubscribe_ref(&id)
    }
    pub(crate) fn unsubscribe_ref(&self, id: &R::Key) {
        self.listeners.remove(id, || {
            self.armed.fetch_and(!1, Ordering::Relaxed);
        });
    }
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        let empty = self.listeners.is_empty();
        assert_eq!(empty, self.armed.load(Ordering::Relaxed) == 0);
        empty
    }
    /// Subscribe then retry an actual mutex before parking. The AArch64 full
    /// fence is paid only by wait registration and orders publication before
    /// even a relaxed unsuccessful native mutex probe.
    pub fn before_mutex_retry(&self) {
        #[cfg(target_arch = "aarch64")]
        core::sync::atomic::fence(Ordering::SeqCst);
    }
    /// Only after releasing the mutex paired with subscribe_mutex. ARM orders
    /// that release before the acquire arm load (L -> A); the waiter fence
    /// closes the other side of the store-buffering cycle. The compiler fence
    /// preserves that instruction order without a hot hardware DMB. Other
    /// architectures retain the original same-word RMW handshake.
    pub fn notify_mutex_unlock(&self) {
        #[cfg(target_arch = "aarch64")]
        {
            core::sync::atomic::compiler_fence(Ordering::SeqCst);
            // Rust Acquire may lower to RCpc LDAPR on Apple CPUs. This
            // store->load handshake specifically needs RCsc LDAR (L -> A).
            // The aligned word is the original AtomicUsize; no payload is
            // published through this load, and the actual mutex still owns
            // Rust synchronization. Keep this instruction explicit.
            let armed: usize;
            unsafe {
                core::arch::asm!(
                    "ldar {armed}, [{address}]",
                    armed = out(reg) armed,
                    address = in(reg) self.armed.as_ptr(),
                    options(nostack, preserves_flags, readonly),
                );
            }
            if armed != 0 {
                self.notify();
            }
        }
        #[cfg(not(target_arch = "aarch64"))]
        self.notify_atomic();
    }
    pub fn notify_atomic(&self) {
        // Also publishes an eventfd change when nobody is subscribed yet.
        if self.armed.fetch_or(0, Ordering::Release) != 0 {
            self.notify();
        }
    }
    /// Publish a resource unlock while excluding its own maintenance listener.
    /// Normal waiters and exclusive-wake selection keep their original behavior.
    /// This is only used by an actual completion handler, not ordinary I/O.
    pub fn notify_atomic_except(&self, excluded: &Arc<IoSignal>) {
        if self.armed.fetch_or(0, Ordering::Release) == 0 {
            return;
        }
        let mut signals = self.listeners.snapshot();
        signals.retain(|s| !Arc::ptr_eq(s, excluded));
        notify(&signals);
    }
    pub(crate) fn observed(&self) -> bool {
        self.armed.load(Ordering::Relaxed) != 0
    }
    pub fn notify_locked(&self) {
        // Pipe retries and mutations already synchronize through the pipe lock.
        if self.observed() {
            self.notify();
        }
    }
    fn notify(&self) {
        let signals = self.listeners.snapshot();
        // Never enter the scheduler holding a resource or subscription lock.
        notify(&signals);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::RefCell;

    #[derive(Default)]
    struct Task(AtomicUsize);
    impl IoWake for Task {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn snapshots_stay_inline_then_spill_without_losing_waiters() {
        let queue = WakeQueue::<RefCell<Listeners>>::default();
        let task = Arc::new(Task::default());
        let target: Arc<dyn IoWake> = task.clone();
        let signals =
            core::array::from_fn::<_, 9, _>(|i| IoSignal::new(i as u32, Arc::downgrade(&target)));
        let keys = signals.each_ref().map(|signal| queue.subscribe(signal));
        assert!(queue.listeners.snapshot().spilled());
        queue.notify_locked();
        assert_eq!(task.0.load(Ordering::Relaxed), 9);
        queue.unsubscribe(keys[2]);
        assert!(!queue.listeners.snapshot().spilled());
        for s in &signals {
            s.reset();
        }
        queue.notify_locked();
        assert_eq!(task.0.load(Ordering::Relaxed), 17);
    }

    #[test]
    fn control_interrupt_tracks_the_running_owner_even_after_a_file_wake() {
        struct Cpu(AtomicUsize, AtomicUsize);
        impl IoWake for Cpu {
            fn wake_io(&self, _: &Arc<IoSignal>) {
                self.1.fetch_add(1, Ordering::Relaxed);
            }
            fn interrupt_user(&self, cpu: usize) {
                self.0.fetch_or(1 << cpu, Ordering::Relaxed);
            }
        }
        let cpu = Arc::new(Cpu(AtomicUsize::new(0), AtomicUsize::new(0)));
        let target: Arc<dyn IoWake> = cpu.clone();
        let signal = IoSignal::new(2, Arc::downgrade(&target));
        signal.dispatch(1);
        signal.notify_control();
        assert_eq!(cpu.1.load(Ordering::Relaxed), 0);
        assert_eq!(cpu.0.swap(0, Ordering::Relaxed), 2);
        signal.reset();
        signal.notify();
        assert_eq!(cpu.0.load(Ordering::Relaxed), 0);
        signal.notify_control();
        assert_eq!(cpu.0.swap(0, Ordering::Relaxed), 2);
        signal.deschedule();
        signal.reset();
        signal.notify_control();
        assert_eq!(cpu.1.load(Ordering::Relaxed), 2);
        assert_eq!(cpu.0.load(Ordering::Relaxed), 0);
        signal.dispatch(3);
        signal.notify_affinity();
        assert_eq!(cpu.0.load(Ordering::Relaxed), 8);
    }

    #[test]
    fn exclusive_selection_coalesces_and_cancellation_removes_the_original_id() {
        let queue = WakeQueue::<RefCell<Listeners>>::default();
        let task = Arc::new(Task::default());
        let target: Arc<dyn IoWake> = task.clone();
        let signal = |pid| IoSignal::new(pid, Arc::downgrade(&target));
        let (a, b, ordinary) = (signal(1), signal(2), signal(3));
        let first = IoSignal::exclusive(&a, 10, || true);
        let second = IoSignal::exclusive(&b, 10, || true);
        let ids = [&first, &second, &ordinary].map(|s| queue.subscribe(s));
        queue.notify_atomic();
        assert!(a.ready() && !b.ready() && ordinary.ready());
        queue.notify_atomic();
        assert!(b.ready());
        assert_eq!(task.0.load(Ordering::Relaxed), 3);
        a.reset();
        b.reset();
        ordinary.reset();
        queue.unsubscribe(ids[0]);
        queue.notify_atomic_except(&ordinary);
        assert!(!a.ready() && b.ready() && !ordinary.ready());
        queue.unsubscribe(ids[1]);
        queue.unsubscribe(ids[2]);
        assert!(queue.is_empty());
        queue.notify_locked();
        assert_eq!(task.0.load(Ordering::Relaxed), 4);
    }

    #[cfg(feature = "hosted")]
    #[test]
    fn exclusive_predicates_can_reenter_after_the_snapshot() {
        let queue = Arc::new(WakeQueue::<std::sync::Mutex<Listeners>>::default());
        let task: Arc<dyn IoWake> = Arc::new(Task::default());
        let parent = IoSignal::new(1, Arc::downgrade(&task));
        let old = queue.subscribe(&parent);
        let q = queue.clone();
        let exclusive = IoSignal::exclusive(&parent, 17, move || {
            q.unsubscribe(old);
            true
        });
        let id = queue.subscribe(&exclusive);
        queue.notify_atomic_except(&parent);
        assert!(parent.ready());
        drop(parent);
        queue.notify_atomic();
        queue.unsubscribe(id);
        assert!(queue.is_empty());
    }
}
