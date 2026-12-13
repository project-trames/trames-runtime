// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-instance delivery admission and Linux epoll interest state. The
//! executor owns the operation across copy faults, never a borrowed guard.
use crate::{poll_mask, Errno};
use core::sync::atomic::{AtomicU8, Ordering};

const OWNED: u8 = 1;
const BLOCKING: u8 = 2;

/// A delivery, control operation or nested observation can own the instance.
/// Actual watch storage stays under its own object locks.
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
pub const EXCLUSIVE: u32 = 0x10000000;
pub fn validate(op: u32, events: u32, old: Option<u32>, nested: bool) -> Result<(), Errno> {
    if !matches!(op, 1..=3) {
        return Err(Errno(22));
    }
    if op == 2 {
        return Ok(());
    }
    if events & EXCLUSIVE != 0 && (op != 1 || nested || events & !0xb000001d != 0)
        || op == 3 && old.is_some_and(|old| old & EXCLUSIVE != 0)
    {
        return Err(Errno(22));
    }
    if events & !(0xf0000000 | poll_mask::SUPPORTED) != 0 {
        return Err(Errno(95));
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub enum Scan {
    /// Nested poll cannot consume or change the child.
    Peek,
    /// A faultable delivery acknowledges a positive observation on copyout.
    Prepare,
    /// An immediate delivery can acknowledge in place.
    Consume,
}
pub struct WatchState {
    pub events: u32,
    pub data: u64,
    pub armed: bool,
    proc_change_error: bool,
    last_ready: u16,
    last_epoch: [u64; 2],
}
impl WatchState {
    pub fn new(events: u32, data: u64, proc_change_error: bool) -> Self {
        Self {
            events,
            data,
            armed: true,
            proc_change_error,
            last_ready: 0,
            last_epoch: [0; 2],
        }
    }
    pub fn ready(&self, ready: u16, epoch: [u64; 2]) -> bool {
        self.events & 0x80000000 == 0
            || poll_mask::new_edges(ready, self.last_ready, epoch, self.last_epoch) != 0
            || ready & 8 != 0 && self.proc_change_error && epoch[0] != self.last_epoch[0]
    }

    pub fn observe(&mut self, ready: u16, epoch: [u64; 2]) -> Option<(u32, u64)> {
        self.scan(Scan::Consume, ready, epoch)
    }
    pub fn scan(&mut self, scan: Scan, ready: u16, epoch: [u64; 2]) -> Option<(u32, u64)> {
        if !self.armed {
            return None;
        }
        let deliver = ready != 0 && self.ready(ready, epoch);
        if matches!(scan, Scan::Consume) || !deliver && matches!(scan, Scan::Prepare) {
            // A direction can fall while another stays asserted. Remember
            // the lower mask so a later reassertion without an epoch is new.
            self.last_ready = ready;
            self.last_epoch = epoch;
        }
        if !deliver {
            return None;
        }
        if matches!(scan, Scan::Consume) && self.events & 0x40000000 != 0 {
            self.armed = false;
        }
        Some((ready as u32, self.data))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn persistent_output_does_not_mask_a_second_input_edge() {
        for mode in [Scan::Prepare, Scan::Consume] {
            let mut state = WatchState::new(0x80000005, 42, false);
            assert_eq!(state.observe(5, [0; 2]), Some((5, 42)));
            assert_eq!(state.scan(Scan::Peek, 4, [0; 2]), None);
            assert_eq!(state.scan(Scan::Peek, 5, [0; 2]), None);
            assert_eq!(state.scan(mode, 4, [0; 2]), None);
            assert_eq!(state.scan(Scan::Peek, 5, [0; 2]), Some((5, 42)));
            assert_eq!(state.observe(5, [0; 2]), Some((5, 42)));
            assert_eq!(state.observe(5, [0; 2]), None);
        }
    }
    #[test]
    fn positive_prepare_never_acknowledges_before_copy_or_disarms_oneshot() {
        let mut state = WatchState::new(0xc0000001, 23, false);
        for mode in [Scan::Peek, Scan::Prepare, Scan::Prepare, Scan::Consume] {
            assert_eq!(state.scan(mode, 1, [1, 0]), Some((1, 23)));
        }
        assert!(!state.armed);
        assert_eq!(state.observe(1, [2, 0]), None);
        let mut state = WatchState::new(0x80000001, 2, true);
        assert_eq!(state.observe(8, [1, 0]), Some((8, 2)));
        assert_eq!(state.observe(8, [1, 0]), None);
        assert_eq!(state.observe(8, [2, 0]), Some((8, 2)));
    }
    #[test]
    fn only_a_blocking_competitor_needs_a_host_notification() {
        let state = Admission::default();
        assert!(state.enter());
        assert!(!state.enter());
        assert!(!state.release());
        assert!(state.enter());
        assert!(!state.enter_or_park());
        assert!(state.release());
        assert!(state.enter_or_park());
        assert!(!state.enter());
        assert!(state.release());
        assert!(state.available());
    }
}
