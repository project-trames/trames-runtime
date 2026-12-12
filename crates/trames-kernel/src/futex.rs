// SPDX-License-Identifier: GPL-3.0-or-later
//! One terminal outcome per futex wait, shared by every waitv member.
//! Queue ownership and readiness publication stay with the executor.
use core::sync::atomic::{AtomicU32, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Waiting,
    Woken,
    Cancelled,
    TimedOut,
}

#[derive(Default)]
pub struct Decision(AtomicU32);
const CANCELLED: u32 = 1;
const TIMED_OUT: u32 = 2;
const WOKEN: u32 = 3;

impl Decision {
    #[inline]
    pub fn state(&self) -> State {
        match self.0.load(Ordering::Relaxed) {
            0 => State::Waiting,
            CANCELLED => State::Cancelled,
            TIMED_OUT => State::TimedOut,
            _ => State::Woken,
        }
    }
    #[inline]
    pub fn value(&self) -> u64 {
        self.0.load(Ordering::Relaxed).saturating_sub(WOKEN) as u64
    }
    // Only arbitrate the winner. The queue locks publish task state and
    // ordinary guest memory accesses keep their original ordering.
    #[inline]
    fn claim(&self, value: u32) -> bool {
        self.0
            .compare_exchange(0, value, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }
    #[inline]
    pub fn wake(&self, index: Option<u8>) -> bool {
        // The caller already bounded the waitv array.
        self.claim(WOKEN + u32::from(index.unwrap_or(0)))
    }
    #[inline]
    pub fn cancel(&self) -> bool {
        self.claim(CANCELLED)
    }
    #[inline]
    pub fn timeout(&self) -> bool {
        self.claim(TIMED_OUT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn first_result_and_index_are_final() {
        for result in [State::Woken, State::TimedOut, State::Cancelled] {
            let d = Decision::default();
            assert_eq!(d.state(), State::Waiting);
            assert!(match result {
                State::Woken => d.wake(Some(127)),
                State::TimedOut => d.timeout(),
                _ => d.cancel(),
            });
            assert!(!d.wake(None) && !d.cancel() && !d.timeout());
            assert_eq!(d.state(), result);
            assert_eq!(d.value(), if result == State::Woken { 127 } else { 0 });
        }
    }
}
