// SPDX-License-Identifier: GPL-3.0-or-later
//! Preemptible object locks. Hosted uses the existing poisoning and blocking
//! semantics. The resident scheduler reserves contended objects before any
//! effects. A task may carry a subscription, never a borrow, across a yield.
#[cfg(feature = "hosted")]
pub use std::sync::{LockResult, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
#[cfg(not(feature = "hosted"))]
mod guest;
#[cfg(not(feature = "hosted"))]
pub use guest::*;

// Hosted retains the standard lock and its poisoning semantics.
#[cfg(feature = "hosted")]
pub use std::sync::{Mutex as ControlMutex, RwLock as ControlRwLock};
