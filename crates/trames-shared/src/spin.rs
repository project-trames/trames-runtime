// SPDX-License-Identifier: GPL-3.0-or-later
//! Resident queue links and other bounded Guest critical sections.
//! The entry path supplies the current vCPU and defers any interrupt which
//! could reenter the same gate. Only an explicit scheduler boundary consumes
//! a preemption request. Unlocking must never switch stacks or run callbacks.
use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    sync::atomic::{
        AtomicUsize,
        Ordering::{AcqRel, Acquire, Relaxed, Release},
    },
};

#[cfg(not(any(test, feature = "hosted")))]
pub(crate) fn current() -> &'static Preemption {
    unsafe extern "Rust" {
        fn trames_guest_preemption() -> &'static Preemption;
    }
    // SAFETY: the entry layer returns the resident scheduling word for
    // this kernel stack, which cannot migrate across an active call.
    unsafe { trames_guest_preemption() }
}

#[cfg(all(test, not(feature = "hosted")))]
pub(crate) fn current() -> &'static Preemption {
    crate::thread_local! {
        static CPU: &'static Preemption = alloc::boxed::Box::leak(alloc::boxed::Box::default());
    }
    CPU.with(|cpu| *cpu)
}

const REQUESTED: usize = 1;
const LEVEL: usize = 2;

/// One word per vCPU. The low bit latches a scheduling hint across nested
/// critical sections. Protected data is published by the actual object lock.
pub struct Preemption(AtomicUsize);
impl Preemption {
    pub const fn new() -> Self {
        Self(AtomicUsize::new(0))
    }

    pub fn request(&self) {
        self.0.fetch_or(REQUESTED, Relaxed);
    }

    pub fn disabled(&self) -> bool {
        self.0.load(Relaxed) >= LEVEL
    }

    /// Called on the owning CPU after returning to a safe scheduling point.
    pub fn take_request(&self) -> bool {
        self.0
            .compare_exchange(REQUESTED, 0, Relaxed, Relaxed)
            .is_ok()
    }

    pub(crate) fn pin(&self) -> Pin<'_> {
        // Keep lock acquisition after disabling preemption, even when inlined.
        self.0
            .try_update(Acquire, Relaxed, |v| v.checked_add(LEVEL))
            .expect("preemption nesting overflow");
        Pin {
            state: &self.0,
            _local: PhantomData,
        }
    }
}
impl Default for Preemption {
    fn default() -> Self {
        Self::new()
    }
}

// A guard cannot restore local state on a different vCPU.
pub(crate) struct Pin<'a> {
    state: &'a AtomicUsize,
    _local: PhantomData<*mut ()>,
}
impl Drop for Pin<'_> {
    fn drop(&mut self) {
        self.state.fetch_sub(LEVEL, Release);
    }
}

// High half issues tickets and low half names the current owner. One
// word lets try_lock validate both in a single acquire even after wrap.
// Only pinned CPUs may queue, so the live ticket set cannot wrap onto itself.
const NEXT: usize = 1 << (usize::BITS / 2);
const OWNER: usize = NEXT - 1;
pub struct SpinLock<T> {
    tickets: AtomicUsize,
    data: UnsafeCell<T>,
}

// SAFETY: Access to the cell requires winning the exclusive acquire below.
// A release publishes every mutation before the next owner can obtain a
// reference. Transfer between owners requires T: Send. No guard is Send or
// Sync, and neither the pin nor scheduling hints grant access to the cell.
unsafe impl<T: Send> Sync for SpinLock<T> {}

impl<T> SpinLock<T> {
    pub const fn new(value: T) -> Self {
        Self {
            tickets: AtomicUsize::new(0),
            data: UnsafeCell::new(value),
        }
    }
    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }

    /// One immediate attempt, then at most `retries` pause instructions.
    /// On failure release any outer guards before yielding or retrying.
    pub fn try_lock<'a>(&'a self, cpu: &'a Preemption, retries: u8) -> Option<Guard<'a, T>> {
        let pin = cpu.pin();
        for attempt in 0..=retries {
            if attempt != 0 {
                core::hint::spin_loop();
            }
            let state = self.tickets.load(Relaxed);
            let ticket = state / NEXT;
            // Never reserve a ticket on a failed opportunistic acquisition.
            if state & OWNER == ticket
                && self
                    .tickets
                    .compare_exchange(state, state.wrapping_add(NEXT), Acquire, Relaxed)
                    .is_ok()
            {
                return Some(Guard {
                    lock: self,
                    ticket,
                    _pin: pin,
                });
            }
        }
        None
    }

    /// Only for non-sleeping queue bookkeeping. The number of predecessors
    /// is bounded by the number of executing CPUs, including across wrap.
    #[cfg(not(feature = "hosted"))]
    pub(crate) fn queue_guard<'a>(&'a self, cpu: &'a Preemption) -> Guard<'a, T> {
        let pin = cpu.pin();
        let ticket = self.tickets.fetch_add(NEXT, Relaxed) / NEXT;
        while self.tickets.load(Acquire) & OWNER != ticket {
            core::hint::spin_loop();
        }
        Guard {
            lock: self,
            ticket,
            _pin: pin,
        }
    }
}

#[must_use]
pub struct Guard<'a, T> {
    lock: &'a SpinLock<T>,
    ticket: usize,
    _pin: Pin<'a>,
}
impl<T> Deref for Guard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: This guard exclusively owns the lock for this borrow.
        unsafe { &*self.lock.data.get() }
    }
}
impl<T> DerefMut for Guard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: The exclusive borrow of this guard excludes all aliases.
        unsafe { &mut *self.lock.data.get() }
    }
}
impl<T> Drop for Guard<'_, T> {
    fn drop(&mut self) {
        // Clear the low half on wrap without carrying into the issuer.
        if self.ticket == OWNER {
            self.lock.tickets.fetch_sub(OWNER, Release);
        } else {
            self.lock.tickets.fetch_add(1, Release);
        }
        // Field drop restores the previous nesting level after publication.
    }
}

/// One consumer per vCPU, multiple concurrent producers. The ready queue
/// owns work and its ordering. This word only coalesces idle notifications.
#[derive(Default)]
pub struct Idle(AtomicUsize);

impl Idle {
    const WAITING: usize = 1;
    const PENDING: usize = 2;

    pub const fn new() -> Self {
        Self(AtomicUsize::new(0))
    }

    /// After publishing work, send an interrupt only for the first pending
    /// event to an armed CPU. The acquire also observes its interrupt target.
    #[must_use]
    pub fn notify(&self) -> bool {
        self.0.fetch_or(Self::PENDING, AcqRel) == Self::WAITING
    }

    #[inline]
    pub fn has_pending(&self) -> bool {
        self.0.load(Acquire) & Self::PENDING != 0
    }

    /// Wait with an optional bounded adaptive poll before arming `WAITING` and
    /// entering architectural sleep. If `poll` observes `PENDING` before
    /// `WAITING` is set, the producer skips the hardware IPI and this CPU
    /// skips `WFI`/`HLT` altogether.
    #[must_use]
    pub fn wait_with_poll(&self, poll: impl FnOnce(&Self) -> bool, sleep: impl FnOnce()) -> bool {
        if self.has_pending() || poll(self) {
            return self.0.swap(0, Acquire) & Self::PENDING != 0;
        }
        self.wait(sleep)
    }

    /// Enter with interrupts masked, after finding no work. The architecture
    /// must atomically enable interrupts and sleep (or observe an interrupt
    /// already pending), then restore the mask. No object guard spans this
    /// call. False indicates an unrelated interrupt; recheck work before idle.
    #[must_use]
    pub fn wait(&self, sleep: impl FnOnce()) -> bool {
        if self.0.fetch_or(Self::WAITING, AcqRel) & Self::PENDING == 0 {
            sleep();
        }
        self.0.swap(0, Acquire) & Self::PENDING != 0
    }
}

#[cfg(all(test, not(feature = "hosted")))]
#[test]
fn queued_waiters_cannot_be_overtaken_and_try_does_not_leave_a_hole() {
    extern crate std;
    let mut gate = SpinLock::new(0u32);
    *gate.tickets.get_mut() = (OWNER - 1) * NEXT + (OWNER - 1);
    let cpu = Preemption::new();
    let owner = gate.queue_guard(&cpu);
    std::thread::scope(|s| {
        for i in 0..4 {
            let lock = &gate;
            s.spawn(move || {
                let peer = Preemption::new();
                let mut guard = lock.queue_guard(&peer);
                assert!(peer.disabled());
                assert_eq!(*guard, i);
                *guard += 1;
            });
            while gate.tickets.load(Relaxed) / NEXT != i as usize {
                std::thread::yield_now();
            }
            let peer = Preemption::new();
            assert!(gate.try_lock(&peer, 8).is_none());
            assert!(!peer.disabled());
        }
        drop(owner);
    });
    assert!(!cpu.disabled());
    assert_eq!(*gate.try_lock(&cpu, 0).unwrap(), 4);
}

#[cfg(test)]
#[test]
fn idle_handoff_needs_an_interrupt_only_after_arming() {
    let idle = Idle::new();
    let no_sleep = || panic!("a pending wake must prevent sleep");
    assert!(!idle.notify());
    assert!(idle.wait_with_poll(|_| panic!("already pending"), no_sleep));

    // Both observing the wake inside the poll and racing its last check
    // must consume the published event without an architectural sleep.
    for observed in [true, false] {
        assert!(idle.wait_with_poll(
            |word| {
                assert!(!word.notify());
                observed
            },
            no_sleep,
        ));
        assert!(!idle.has_pending());
    }
    assert!(idle.wait_with_poll(
        |_| false,
        || {
            assert!(idle.notify());
            assert!(!idle.notify());
        },
    ));
    assert!(!idle.has_pending());
    assert!(!idle.wait_with_poll(|_| false, || {}));
}
