// SPDX-License-Identifier: GPL-3.0-or-later
//! Object-local exclusion and resumable waits. The caller owns scheduling.
//! No worker, host event, clock or hardware exit is required by this module.
use core::ops::DerefMut;
pub mod batch;
pub mod binding;
pub mod guest;
pub mod mutex;
pub mod operation;
pub(crate) mod queue;
pub mod receipt;

/// Static interface for an existing critical section. This does not promise
/// that its body is safe to run with local preemption disabled.
pub trait Lock<T>: From<T> {
    fn guard(&self) -> impl DerefMut<Target = T>;
}

/// Only queue links and handoff state use these nested, non-sleeping gates.
/// A Guest implementation disables local preemption through the last drop.
pub trait ShortLocks: 'static {
    type Gate<T>: Lock<T>;
}

#[cfg(any(feature = "hosted", test))]
mod hosted {
    extern crate std;
    use super::*;
    pub struct Hosted;
    impl<T> Lock<T> for std::sync::Mutex<T> {
        fn guard(&self) -> impl DerefMut<Target = T> {
            self.lock().unwrap()
        }
    }
    impl ShortLocks for Hosted {
        type Gate<T> = std::sync::Mutex<T>;
    }
}
#[cfg(any(feature = "hosted", test))]
pub use hosted::Hosted;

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

#[cfg(test)]
mod tests;
