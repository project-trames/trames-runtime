// SPDX-License-Identifier: GPL-3.0-or-later
//! One physical region mask. Guest waiters use the same atomic word as
//! synchronous copies, including partial acquisitions rolled back by stripes.
use core::sync::atomic::{AtomicU64, Ordering};
#[cfg(any(test, target_os = "none"))]
use {
    crate::PageWait, alloc::sync::Arc, core::sync::atomic::AtomicBool, trames_shared::state::Slot,
};

#[repr(C)]
#[derive(Default)]
pub(super) struct Word {
    bits: AtomicU64,
    #[cfg(any(test, target_os = "none"))]
    waiting: AtomicBool,
    #[cfg(any(test, target_os = "none"))]
    pending: Slot<Option<(u64, Arc<PageWait>)>>,
}
impl core::ops::Deref for Word {
    type Target = AtomicU64;
    fn deref(&self) -> &AtomicU64 {
        &self.bits
    }
}
impl Word {
    #[inline(always)]
    pub(super) fn acquire(&self, mask: u64) -> bool {
        if mask.is_power_of_two() {
            self.bits.fetch_or(mask, Ordering::Acquire) & mask == 0
        } else {
            self.bits
                .try_update(Ordering::Acquire, Ordering::Relaxed, |v| {
                    (v & mask == 0).then_some(v | mask)
                })
                .is_ok()
        }
    }
    #[inline(always)]
    pub(super) fn release(&self, mask: u64) {
        #[cfg(not(any(test, target_os = "none")))]
        self.bits.fetch_and(!mask, Ordering::Release);
        #[cfg(any(test, target_os = "none"))]
        {
            // Acquire pairs with the waiter's release RMW below. Either it
            // saw the release, or this unlock observes the published hint.
            self.bits.fetch_and(!mask, Ordering::AcqRel);
            if self.waiting.load(Ordering::Relaxed) {
                self.wake(mask);
            }
        }
    }
    #[cfg(any(test, target_os = "none"))]
    #[cold]
    fn wake(&self, mask: u64) {
        let ready = self.pending.with(|slot| {
            if slot
                .as_ref()
                .is_some_and(|(requested, _)| requested & mask != 0)
            {
                self.waiting.store(false, Ordering::Relaxed);
                slot.take()
            } else {
                None
            }
        });
        if let Some((_, event)) = ready {
            event.finish();
        }
    }
    #[cfg(any(test, target_os = "none"))]
    #[cold]
    pub(super) fn wait(&self, mask: u64) -> Option<Arc<PageWait>> {
        // Allocate before taking the short gate, only on first contention.
        let mut candidate = None;
        loop {
            let registered = self.pending.with(|slot| {
                if slot.is_none() && candidate.is_none() {
                    return None;
                }
                self.waiting.store(true, Ordering::Relaxed);
                if self.bits.fetch_or(0, Ordering::Release) & mask == 0 {
                    self.waiting.store(slot.is_some(), Ordering::Relaxed);
                    return Some(None);
                }
                let (requested, event) = slot.get_or_insert_with(|| (0, candidate.take().unwrap()));
                *requested |= mask;
                Some(Some(event.clone()))
            });
            if let Some(wait) = registered {
                return wait;
            }
            candidate = Some(Arc::default());
        }
    }
}

// Infallible metadata operations and already-started copies cannot park
// halfway through a callback. Wait for the owner without issuing repeated
// contended RMWs. A task can switch vCPUs only at an explicit boundary.
#[cold]
#[inline(never)]
pub(super) fn synchronous<'a>(
    mut conflict: (&'a Word, u64),
    mut attempt: impl FnMut() -> Option<(&'a Word, u64)>,
) {
    let mut pauses = 1u32;
    loop {
        let (word, mask) = conflict;
        while word.bits.load(Ordering::Relaxed) & mask != 0 {
            #[cfg(not(target_os = "none"))]
            if pauses > 16 {
                std::thread::yield_now();
            }
            #[cfg(target_os = "none")]
            for _ in 1..pauses {
                core::hint::spin_loop();
            }
            core::hint::spin_loop();
            pauses = (pauses + 1).min(64);
        }
        let Some(next) = attempt() else { return };
        conflict = next;
    }
}
