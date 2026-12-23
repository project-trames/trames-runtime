// SPDX-License-Identifier: GPL-3.0-or-later
//! One terminal outcome per futex wait, shared by every waitv member.
//! The kernel selects waiters. Executors deliver the selected tickets.
pub mod entry;
pub mod queue;
pub mod ready;
use crate::GuestAbi;
use core::sync::atomic::{AtomicU32, Ordering};
use trames_execution::GuestAbi as _;

use core::time::Duration;

/// The caller performs the syscall-specific alignment and access checks
/// before resolving a key. A retained copy fault must survive resolution.
pub fn resolve_key<E>(
    vm: u64,
    address: u64,
    private: bool,
    shared: impl FnOnce(u64) -> Result<Option<queue::Key>, E>,
    fault: impl FnOnce() -> E,
) -> Result<queue::Key, E> {
    let address = address & GuestAbi::FAULT_ADDRESS_MASK;
    if address > GuestAbi::ADDRESS_LIMIT - 4 {
        return Err(fault());
    }
    if !private {
        if let Some(key) = shared(address)? {
            return Ok(key);
        }
    }
    Ok((if private { 0 } else { 2 }, vm, address))
}

/// Futex2 supports U32 private/shared words. Other sizes and NUMA
/// policies are not advertised.
pub fn validate_word(flags: u32, value: u64) -> Result<(), u32> {
    if flags & !0x83 != 0 || flags & 3 != 2 || value > u32::MAX as u64 {
        return Err(22);
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub struct WaitWord {
    pub address: u64,
    pub value: u32,
    pub flags: u32,
}
impl WaitWord {
    pub fn decode(bytes: [u8; 24]) -> Result<Self, u32> {
        let value = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        let flags = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
        if bytes[20..] != [0; 4] {
            return Err(22);
        }
        validate_word(flags, value)?;
        Ok(Self {
            address: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            value: value as u32,
            flags,
        })
    }
}

pub use crate::clock::timespec_duration;

/// Preserve the user's clock and absolute value until the embedding
/// anchors the deadline. A preemption must not extend an absolute wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timeout {
    Relative(Duration),
    Monotonic(Duration),
    Realtime(Duration),
}
impl Timeout {
    pub fn resolve<T>(
        self,
        epoch: impl FnOnce() -> T,
        now: impl FnOnce() -> T,
        realtime: impl FnOnce() -> Result<Duration, u32>,
        add: impl FnOnce(T, Duration) -> Option<T>,
    ) -> Result<T, u32> {
        let (origin, offset) = match self {
            Self::Relative(delay) => (now(), delay),
            Self::Monotonic(at) => (epoch(), at),
            Self::Realtime(at) => (now(), at.saturating_sub(realtime()?)),
        };
        add(origin, offset).ok_or(22)
    }
}

/// The shared WAIT/WAIT_BITSET policy after address and key validation.
/// Only the clock owner knows the task's monotonic epoch. Fetch a timespec
/// before consulting that clock, and never touch either for an untimed wait.
#[derive(Debug, PartialEq, Eq)]
pub struct WaitRequest {
    pub bits: u32,
    pub timeout: Option<Timeout>,
    expected: u32,
}
impl WaitRequest {
    pub fn parse(
        args: [u64; 6],
        timespec: impl FnOnce(u64) -> Result<[u8; 16], u32>,
    ) -> Result<Self, u32> {
        Self::parse_with(args, timespec, |n| n)
    }
    fn parse_with<E>(
        args: [u64; 6],
        timespec: impl FnOnce(u64) -> Result<[u8; 16], E>,
        error: impl Fn(u32) -> E,
    ) -> Result<Self, E> {
        let bitset = match args[1] & 127 {
            0 => false,
            9 => true,
            _ => return Err(error(22)),
        };
        let bits = if bitset { args[5] as u32 } else { u32::MAX };
        if bits == 0 {
            return Err(error(22));
        }
        let timeout = if args[3] == 0 {
            None
        } else {
            let time = timespec_duration(timespec(args[3])?).map_err(&error)?;
            let realtime = args[1] & 256 != 0;
            Some(if bitset {
                if realtime {
                    Timeout::Realtime(time)
                } else {
                    Timeout::Monotonic(time)
                }
            } else if realtime {
                return Err(error(38));
            } else {
                Timeout::Relative(time)
            })
        };
        Ok(Self {
            bits,
            timeout,
            expected: args[2] as u32,
        })
    }

    /// Called under the same queue lock as registration, never at parse time.
    pub fn compare(&self, bytes: [u8; 4]) -> Result<(), u32> {
        if u32::from_le_bytes(bytes) == self.expected {
            Ok(())
        } else {
            Err(11)
        }
    }
}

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
// A scheduler that still owns the task may receive selection itself.
// Keep this bit in the decision word: an unrelated task, a later wait by
// the same thread and another member of a vector cannot steal delivery.
const RETURNING: u32 = 1 << 31;

impl Decision {
    #[inline]
    pub fn state(&self) -> State {
        match self.0.load(Ordering::Relaxed) & !RETURNING {
            0 => State::Waiting,
            CANCELLED => State::Cancelled,
            TIMED_OUT => State::TimedOut,
            _ => State::Woken,
        }
    }
    #[inline]
    pub fn value(&self) -> u64 {
        (self.0.load(Ordering::Relaxed) & !RETURNING).saturating_sub(WOKEN) as u64
    }
    /// Read the immutable winner after selection, expiry or interruption.
    /// A wake can win before its scheduler callback reaches the task.
    #[inline]
    fn settled(&self) -> Result<u64, u32> {
        // A running waiter can finish before the scheduler is notified.
        // Pair with the winning claim, including the PI word transfer.
        match self.0.load(Ordering::Acquire) & !RETURNING {
            0 => unreachable!("unsettled futex registration"),
            CANCELLED => Err(4),
            TIMED_OUT => Err(110),
            value => Ok((value - WOKEN) as u64),
        }
    }
    // Publish the immutable result even when no scheduler lock is taken.
    #[inline]
    fn claim(&self, value: u32) -> bool {
        // Only the owner can open/close a single return. A competing
        // wake/timeout/cancel only ever commits one immutable terminal value.
        self.0
            .try_update(Ordering::Release, Ordering::Relaxed, |state| {
                (state & !RETURNING == 0).then_some(state | value)
            })
            .is_ok()
    }

    fn begin_return(&self) -> bool {
        self.0
            .compare_exchange(0, RETURNING, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    fn selected_locally(&self) -> bool {
        self.0.load(Ordering::Relaxed) & RETURNING != 0
    }

    fn end_return(&self) -> bool {
        // A successful CAS arms normal scheduler delivery. A winner that
        // beat it keeps the bit and never also notifies the scheduler.
        match self
            .0
            .compare_exchange(RETURNING, 0, Ordering::Release, Ordering::Acquire)
        {
            Ok(_) => false,
            Err(value) => {
                debug_assert_ne!(value & RETURNING, 0);
                value & !RETURNING >= WOKEN
            }
        }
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
    fn wait_decodes_clocks_and_compares_only_the_low_word() {
        let args = [0x1000, 137, (1 << 32) + 7, 0x2000, 0, 4];
        let time = |addr| {
            assert_eq!(addr, 0x2000);
            Ok(5u128.to_le_bytes())
        };
        let req = WaitRequest::parse(args, time).unwrap();
        assert_eq!(
            (req.bits, req.timeout),
            (4, Some(Timeout::Monotonic(Duration::from_secs(5))))
        );
        assert_eq!(req.compare(7u32.to_le_bytes()), Ok(()));
        assert_eq!(req.compare(8u32.to_le_bytes()), Err(11));
        let mut a = args;
        a[1] |= 256;
        let realtime = WaitRequest::parse(a, time).unwrap().timeout.unwrap();
        assert_eq!(realtime, Timeout::Realtime(Duration::from_secs(5)));
        let now = || Duration::from_secs(42);
        assert_eq!(
            realtime.resolve(
                || panic!(),
                now,
                || Ok(Duration::MAX),
                Duration::checked_add
            ),
            Ok(now())
        );
        a[5] = 0;
        assert_eq!(WaitRequest::parse(a, |_| panic!()), Err(22));
        a[1] = 128;
        let relative = WaitRequest::parse(a, time).unwrap().timeout.unwrap();
        assert_eq!(relative, Timeout::Relative(Duration::from_secs(5)));
        assert_eq!(
            relative.resolve(|| panic!(), now, || panic!(), Duration::checked_add),
            Ok(Duration::from_secs(47))
        );
        a[3] = 0;
        assert_eq!(WaitRequest::parse(a, |_| panic!()).unwrap().timeout, None);
    }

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
