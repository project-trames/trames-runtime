// SPDX-License-Identifier: GPL-3.0-or-later
//! A wait retains a value, never a pointer to a task, file slot or observer.
use core::{
    num::NonZeroU64,
    sync::atomic::{AtomicU64, AtomicU8, Ordering::Relaxed},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WaitKey(NonZeroU64);

impl WaitKey {
    /// pidfs inode identity is stable across separate opens and PID reuse.
    pub fn inode(self) -> u64 {
        self.0.get()
    }

    /// Allocate once on first descriptor or observation. Only uniqueness is
    /// required. Child publication is ordered by the family transaction.
    pub fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let key = NEXT
            .try_update(Relaxed, Relaxed, |n| n.checked_add(1))
            .expect("pidfd identity exhausted");
        Self(NonZeroU64::new(key).unwrap())
    }
}

/// The numeric PID and the wait identity survive both terminal transitions.
pub struct Descriptor {
    pub pid: u32,
    pub key: WaitKey,
    state: AtomicU8,
}

impl Descriptor {
    pub fn new(pid: u32, key: WaitKey, exited: bool, reaped: bool) -> Self {
        Self {
            pid,
            key,
            state: AtomicU8::new(if reaped { 2 } else { u8::from(exited) }),
        }
    }
    pub fn exited(&self) -> bool {
        self.state.load(Relaxed) != 0
    }
    pub fn reaped(&self) -> bool {
        self.state.load(Relaxed) == 2
    }
    /// Notify subscribers only on a new transition, outside object guards.
    pub fn publish(&self, reaped: bool) -> bool {
        let state = if reaped { 2 } else { 1 };
        self.state.fetch_max(state, Relaxed) < state
    }
    pub fn poll(&self, events: u16) -> (u16, [u64; 2]) {
        let state = self.state.load(Relaxed);
        let mask = match state {
            0 => 0,
            1 => events & 0x41,
            _ => events & 0x41 | 0x10,
        };
        (mask, [u64::from(state), 0])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pidfd_transitions_never_regress_or_wake_twice() {
        let key = WaitKey::fresh();
        let original = Descriptor::new(42, key, false, false);
        let new = Descriptor::new(42, WaitKey::fresh(), false, false);
        assert_ne!(key, new.key);
        assert!(original.publish(false));
        assert!(!original.publish(false));
        assert_eq!(original.poll(!0), (0x41, [1, 0]));
        assert!(original.publish(true));
        assert!(!original.publish(false));
        assert!(!original.publish(true));
        assert_eq!(original.poll(0), (0x10, [2, 0]));
        assert_eq!(new.poll(!0), (0, [0, 0]));
        assert!(new.publish(true));
        assert_eq!(new.poll(!0), (0x51, [2, 0]));
    }
}
