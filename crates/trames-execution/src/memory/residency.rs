// SPDX-License-Identifier: GPL-3.0-or-later
//! Page admission shared by software translations and physical exports.
//! The owner serializes cold transitions with its page lease. These bits do
//! not publish bytes, mapping lifetimes or the underlying charge objects.
use core::sync::atomic::{AtomicU8, Ordering::Relaxed};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Residency(u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    Ready,
    FirstTouch,
    CopyCache,
    CheckForkOwner,
}

impl Residency {
    pub const ABSENT: Self = Self(0);
    pub const ZERO: Self = Self(1);
    /// The file cache has evicted its bytes. The original mm may still
    /// have an old translation. A successful refault supersedes this notice.
    pub const EVICTED: Self = Self(4);
    pub const RESIDENT: Self = Self(2);
    /// Native extent accounts its own pages until materialization.
    pub const NATIVE: Self = Self(3);
    /// A read-only link from MAP_PRIVATE to the cache, pending first store.
    pub const PRIVATE_CACHE: Self = Self(5);
    pub const FORK_SHARED: Self = Self(6);
    /// A native provider can retain bytes outside resident RAM. After
    /// splitting the extent they need a first-touch ticket, not zero fill.
    pub const STORED: Self = Self(7);
    /// Old pins after truncate retain their lease, with no remaining RSS.
    pub const RETIRED: Self = Self(8);

    #[inline]
    pub const fn owns_rss(self) -> bool {
        matches!(
            self,
            Self::RESIDENT | Self::PRIVATE_CACHE | Self::FORK_SHARED
        )
    }
    #[inline]
    pub const fn resident(self) -> bool {
        self.owns_rss() || matches!(self, Self::NATIVE)
    }
    #[inline]
    pub const fn present(self) -> bool {
        self.resident() || matches!(self, Self::ZERO)
    }
    #[inline]
    pub const fn retains_contents(self) -> bool {
        self.resident() || matches!(self, Self::STORED)
    }
    #[inline]
    pub const fn needs_quota(self) -> bool {
        matches!(
            self,
            Self::ABSENT | Self::ZERO | Self::EVICTED | Self::STORED
        )
    }
    #[inline]
    pub const fn read_ready(self) -> bool {
        self.resident() || matches!(self, Self::RETIRED)
    }
    #[inline]
    pub const fn write_ready(self) -> bool {
        matches!(self, Self::RESIDENT | Self::NATIVE | Self::RETIRED)
    }
    /// Test again under the existing object lock before allocating a lease.
    pub const fn admission(self, write: bool) -> Admission {
        match self {
            Self::FORK_SHARED if write => Admission::CheckForkOwner,
            Self::PRIVATE_CACHE if write => Admission::CopyCache,
            _ if self.needs_quota() => Admission::FirstTouch,
            _ => Admission::Ready,
        }
    }
    /// After materializing native owners. A private cache link must still
    /// copy the cache even if only one mapping survives the fork.
    pub const fn child(self, cow: bool) -> Self {
        match self {
            Self::ZERO | Self::STORED | Self::PRIVATE_CACHE => self,
            _ if !self.resident() => Self::ABSENT,
            _ if cow => Self::FORK_SHARED,
            _ => Self::RESIDENT,
        }
    }
}

pub struct AtomicResidency(AtomicU8);
impl AtomicResidency {
    pub const fn new(state: Residency) -> Self {
        Self(AtomicU8::new(state.0))
    }
    #[inline]
    pub fn load(&self) -> Residency {
        Residency(self.0.load(Relaxed))
    }
    #[inline]
    pub fn store(&self, state: Residency) {
        self.0.store(state.0, Relaxed);
    }
    /// A concurrent first writer may already have installed real storage.
    #[inline]
    pub fn note_zero_read(&self) -> bool {
        self.load() == Residency::ABSENT
            && self
                .0
                .compare_exchange(Residency::ABSENT.0, Residency::ZERO.0, Relaxed, Relaxed)
                .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::{Admission::*, AtomicResidency, Residency as R};
    #[test]
    fn fast_paths_agree_with_locked_admission() {
        for (state, read, write, child) in [
            (R::ABSENT, FirstTouch, FirstTouch, R::ABSENT),
            (R::ZERO, FirstTouch, FirstTouch, R::ZERO),
            (R::EVICTED, FirstTouch, FirstTouch, R::ABSENT),
            (R::STORED, FirstTouch, FirstTouch, R::STORED),
            (R::RESIDENT, Ready, Ready, R::FORK_SHARED),
            (R::NATIVE, Ready, Ready, R::FORK_SHARED),
            (R::PRIVATE_CACHE, Ready, CopyCache, R::PRIVATE_CACHE),
            (R::FORK_SHARED, Ready, CheckForkOwner, R::FORK_SHARED),
            (R::RETIRED, Ready, Ready, R::ABSENT),
        ] {
            assert_eq!(state.admission(false), read);
            assert_eq!(state.admission(true), write);
            assert_eq!(state.read_ready(), read == Ready);
            assert_eq!(state.write_ready(), write == Ready);
            assert_eq!(state.child(true), child);
            assert_eq!(
                state.child(false).write_ready(),
                state.resident() && state != R::PRIVATE_CACHE
            );
            assert_eq!(state.owns_rss(), state.resident() && state != R::NATIVE);
            assert_eq!(state.present(), state.resident() || state == R::ZERO);
            assert_eq!(
                state.retains_contents(),
                state.resident() || state == R::STORED
            );
            let slot = AtomicResidency::new(state);
            assert_eq!(slot.note_zero_read(), state == R::ABSENT);
            assert!(!slot.note_zero_read());
            assert_eq!(
                slot.load(),
                if state == R::ABSENT { R::ZERO } else { state }
            );
        }
    }
}
