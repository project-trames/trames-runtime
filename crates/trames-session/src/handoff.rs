// SPDX-License-Identifier: GPL-3.0-or-later
//! Where the original futex waiter first observes a selected result.
//! Diagnostic images only. These are observations, not selection times.
//! The running and retiring checkpoints are cumulative subsets of Returned.
#[derive(Clone, Copy)]
#[repr(usize)]
pub enum Event {
    Mismatch,
    Inline,
    Running,
    Retiring,
    Returned,
    Locked,
    Selecting,
    Unlocking,
    Published,
}

impl Event {
    pub const COUNT: usize = Self::Published as usize + 1;

    #[inline]
    pub(crate) fn record(self) {
        unsafe extern "Rust" {
            fn trames_guest_handoff(event: Event);
        }
        // SAFETY: the instrumented image links the report page owner,
        // which accepts all Event variants and retains no references.
        unsafe { trames_guest_handoff(self) }
    }
}
