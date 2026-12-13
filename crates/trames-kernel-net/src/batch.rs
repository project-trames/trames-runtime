// SPDX-License-Identifier: GPL-3.0-or-later
//! LP64 mmsghdr sequencing. The adapter owns packet data, copy replay,
//! the original timeout clock and any live descriptor references.
use crate::{NetError, Result, MSG_DONTWAIT};

const WAIT_FOR_ONE: u32 = 0x10000;
const MAX_IOV: u64 = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    Send,
    Receive,
}

pub fn check_flags(flags: u32) -> Result<()> {
    if flags & 0x8000_0000 != 0 {
        Err(NetError(22))
    } else {
        Ok(())
    }
}

impl Direction {
    pub fn count(self, requested: u64) -> u64 {
        let count = u64::from(requested as u32);
        match self {
            Self::Send => count.min(MAX_IOV),
            Self::Receive => count,
        }
    }

    pub fn flags(self, original: u32, completed: u64) -> u32 {
        match self {
            Self::Send => original,
            Self::Receive => {
                (original & !WAIT_FOR_ONE)
                    | if completed != 0 && original & WAIT_FOR_ONE != 0 {
                        MSG_DONTWAIT
                    } else {
                        0
                    }
            }
        }
    }
}

/// Preserve the requested length even if the actual transfer is capped.
/// Only the length words are read, before importing individual iovecs.
pub fn requested(header: u64, mut word: impl FnMut(u64) -> Result<u64>) -> Result<u64> {
    let vectors = word(header.checked_add(16).ok_or(NetError(14))?)?;
    let count = word(header.checked_add(24).ok_or(NetError(14))?)?;
    if count > MAX_IOV {
        return Err(NetError(90));
    }
    let mut total = 0u64;
    for index in 0..count {
        let length = word(vectors.checked_add(index * 16 + 8).ok_or(NetError(14))?)?;
        total = total
            .checked_add(length)
            .filter(|&n| n <= i64::MAX as u64)
            .ok_or(NetError(22))?;
    }
    Ok(total)
}

/// A transport effect and its msg_len publication are separate steps.
/// A pending length (including zero) forbids repeating the transport.
#[derive(Default)]
pub struct BatchProgress {
    completed: u64,
    requested: u64,
    pending: Option<u64>,
}

impl BatchProgress {
    pub fn completed(&self) -> u64 {
        self.completed
    }
    pub fn header(&self, base: u64) -> Option<u64> {
        base.checked_add(self.completed.checked_mul(64)?)
    }
    pub fn set_requested(&mut self, n: u64) {
        self.requested = n;
    }
    pub fn pending(&self) -> Option<u64> {
        self.pending
    }
    pub fn transferred(&mut self, n: u64) {
        debug_assert!(self.pending.is_none_or(|old| old == n));
        self.pending = Some(n);
    }
    /// Call once, after successful copyout. Timeouts are sampled between
    /// received records. A short send counts as one complete record.
    pub fn published(&mut self, direction: Direction, expired: impl FnOnce() -> bool) -> bool {
        let sent = self.pending.take().expect("transport before msg_len");
        self.completed += 1;
        match direction {
            Direction::Receive => expired(),
            Direction::Send => sent < self.requested,
        }
    }
    pub fn fail<E>(&self, error: E) -> core::result::Result<u64, E> {
        if self.completed == 0 {
            Err(error)
        } else {
            Ok(self.completed)
        }
    }
    /// EAGAIN before any progress goes to the normal admission path.
    /// With a prefix only a still-blocking receive can wait for more.
    pub fn retry(
        &self,
        direction: Direction,
        flags: u32,
        nonblocking: impl FnOnce() -> bool,
    ) -> bool {
        self.completed == 0
            || direction == Direction::Receive && flags & MSG_DONTWAIT == 0 && !nonblocking()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Direction::*;
    #[test]
    fn zero_length_is_a_real_pending_publication() {
        let mut progress = BatchProgress::default();
        progress.set_requested(7);
        progress.transferred(0);
        assert_eq!(progress.pending(), Some(0));
        assert_eq!(progress.completed(), 0);
        assert_eq!(progress.fail(14), Err(14));
        progress.transferred(0);
        assert!(progress.published(Send, || panic!()));
        assert_eq!(progress.pending(), None);
        assert_eq!(progress.completed(), 1);
        assert_eq!(progress.fail(14), Ok(1));
        assert_eq!(progress.header(u64::MAX - 63), None);
    }
    #[test]
    fn after_prefix_only_blocking_receive_retries() {
        let mut progress = BatchProgress::default();
        assert!(progress.retry(Send, MSG_DONTWAIT, || panic!()));
        assert_eq!(Receive.flags(WAIT_FOR_ONE, 0), 0);
        progress.transferred(1);
        assert!(!progress.published(Receive, || false));
        let flags = Receive.flags(WAIT_FOR_ONE, progress.completed());
        assert_eq!(flags, MSG_DONTWAIT);
        assert!(!progress.retry(Receive, flags, || panic!()));
        assert!(!progress.retry(Send, 0, || panic!()));
        assert!(!progress.retry(Receive, 0, || true));
        assert!(progress.retry(Receive, 0, || false));
        progress.transferred(0);
        assert!(progress.published(Receive, || true));
        assert_eq!(progress.completed(), 2);
    }
    #[test]
    fn iovec_limits_and_overflow_precede_payload_import() {
        assert_eq!(check_flags(0x80000000), Err(NetError(22)));
        assert_eq!(Send.count(1 << 32 | 1025), 1024);
        assert_eq!(Receive.count(1 << 32 | 1025), 1025);
        assert_eq!(requested(u64::MAX - 15, |_| panic!()), Err(NetError(14)));
        assert_eq!(
            requested(0, |at| Ok(match at {
                16 => 8,
                24 => 1025,
                _ => panic!(),
            })),
            Err(NetError(90))
        );
        assert_eq!(
            requested(0, |at| Ok(match at {
                16 => u64::MAX - 7,
                24 => 1,
                _ => panic!(),
            })),
            Err(NetError(14))
        );
        for (last, expected) in [(0, Ok(i64::MAX as u64)), (1, Err(NetError(22)))] {
            assert_eq!(
                requested(0, |at| Ok(match at {
                    16 => 128,
                    24 => 2,
                    136 => i64::MAX as u64,
                    152 => last,
                    _ => panic!(),
                })),
                expected
            );
        }
    }
}
