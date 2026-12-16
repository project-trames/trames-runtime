// SPDX-License-Identifier: GPL-3.0-or-later
//! Object-local exclusion and resumable waits. The caller owns scheduling.
//! No worker, host event, clock or hardware exit is required by this module.
pub mod batch;
pub mod binding;
pub mod guest;
pub mod mutex;
pub mod operation;
pub(crate) use trames_shared::queue;
pub mod receipt;

pub use trames_shared::Lock;

pub use trames_shared::queue::ShortLocks;

#[cfg(any(feature = "hosted", test))]
mod hosted {
    extern crate std;
    use super::*;
    pub struct Hosted;
    impl ShortLocks for Hosted {
        type Gate<T> = std::sync::Mutex<T>;
    }
}
#[cfg(any(feature = "hosted", test))]
pub use hosted::Hosted;

#[cfg(not(feature = "hosted"))]
pub use trames_shared::queue::Resident as TaskLocks;
#[cfg(feature = "hosted")]
pub use Hosted as TaskLocks;

pub use trames_shared::{try_or_wait, Custody};

#[cfg(test)]
mod tests;
