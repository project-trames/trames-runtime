// SPDX-License-Identifier: GPL-3.0-or-later
//! Admission for an operation which may resume on another executor.
use core::sync::atomic::{AtomicU8, Ordering};

const OWNED: u8 = 1;
const BLOCKING: u8 = 2;

/// One operation at a time can own the resource.
/// Actual data stays under its own object locks.
#[derive(Default)]
pub struct Admission(AtomicU8);
impl Admission {
    pub fn enter(&self) -> bool {
        self.0
            .compare_exchange(0, OWNED, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }
    /// Called under the embedding wait mutex. Leave the blocking bit on
    /// acquisition so a woken caller hands off to the next sleeper at release.
    pub fn enter_or_park(&self) -> bool {
        self.0.fetch_or(OWNED | BLOCKING, Ordering::Acquire) == 0
    }
    /// Readiness hint after registering. Only enter grants ownership.
    pub fn available(&self) -> bool {
        self.0.load(Ordering::Relaxed) == 0
    }
    #[must_use]
    pub fn release(&self) -> bool {
        self.0.swap(0, Ordering::Release) & BLOCKING != 0
    }
}
