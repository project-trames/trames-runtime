// SPDX-License-Identifier: GPL-3.0-or-later
//! LP64 nanosleep and clock_nanosleep admission. The clock provider is
//! consulted only after the entire original timespec has been imported.
use crate::user_access::{Cursor, Failure};
use core::time::Duration;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Clock {
    Realtime,
    Monotonic,
    Process,
    Boot,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Request {
    pub clock: Clock,
    pub absolute: bool,
    pub value: Duration,
    pub remaining: u64,
}
impl Request {
    pub fn delay(&self, elapsed: impl FnOnce() -> Duration) -> Duration {
        if self.absolute {
            self.value.saturating_sub(elapsed())
        } else {
            self.value
        }
    }
}

pub struct Sleep {
    clock: Clock,
    absolute: bool,
    address: u64,
    remaining: u64,
    bytes: [u8; 16],
    cursor: Cursor,
}
impl Sleep {
    pub fn new(number: u32, args: [u64; 6]) -> Result<Self, u32> {
        let absolute = number == 115 && args[1] & 1 != 0;
        let (clock, address, remaining) = match number {
            101 => (Clock::Monotonic, args[0], args[1]),
            115 => {
                let id = match args[0] as u32 {
                    // Relative realtime sleeps use monotonic elapsed time.
                    0 if absolute => Clock::Realtime,
                    0 | 1 => Clock::Monotonic,
                    2 => Clock::Process,
                    7 => Clock::Boot,
                    _ => return Err(22),
                };
                (id, args[2], if absolute { 0 } else { args[3] })
            }
            _ => return Err(38),
        };
        Ok(Self {
            clock,
            absolute,
            address,
            remaining,
            bytes: [0; 16],
            cursor: Cursor::default(),
        })
    }
    pub fn progress<F>(
        &mut self,
        read: impl FnMut(u64, &mut [u8]) -> Result<(), Failure<F>>,
    ) -> Result<Request, Failure<F>> {
        self.cursor.load_with(self.address, &mut self.bytes, read)?;
        Ok(Request {
            clock: self.clock,
            absolute: self.absolute,
            value: super::timespec_duration(self.bytes).map_err(Failure::Error)?,
            remaining: self.remaining,
        })
    }
}

/// An interrupted relative sleep owns the sampled time until the signal
/// frame is delivered. A completed fragment must never be written twice.
pub struct Remainder {
    address: u64,
    bytes: [u8; 16],
    cursor: Cursor,
}
impl Remainder {
    pub fn new(address: u64, left: Duration) -> Option<Self> {
        if address == 0 {
            return None;
        }
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&left.as_secs().to_le_bytes());
        bytes[8..].copy_from_slice(&(left.subsec_nanos() as u64).to_le_bytes());
        Some(Self {
            address,
            bytes,
            cursor: Cursor::default(),
        })
    }

    /// The Linux terminal result is EINTR or EFAULT. Only a page wait
    /// suspends delivery and requires the same operation to be resumed.
    pub fn progress<F>(
        &mut self,
        write: impl FnMut(u64, &[u8]) -> Result<(), Failure<F>>,
    ) -> Result<u32, F> {
        match self.cursor.store_with(self.address, &self.bytes, write) {
            Ok(()) => Ok(4),
            Err(Failure::Error(_)) => Ok(14),
            Err(Failure::Page(fault)) => Err(fault),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn absolute_time_keeps_the_original_prefix_and_ignores_remaining() {
        let mut call = Sleep::new(115, [(1 << 32) | 1, 1, 0x1ff8, u64::MAX, 0, 0]).unwrap();
        assert_eq!(
            call.progress(|at, out| {
                if at == 0x2000 {
                    return Err(Failure::Page(at));
                }
                assert_eq!(at, 0x1ff8);
                out.copy_from_slice(&5u64.to_le_bytes());
                Ok(())
            }),
            Err(Failure::Page(0x2000))
        );
        let request = call
            .progress::<()>(|at, out| {
                assert_eq!(at, 0x2000);
                out.copy_from_slice(&11u64.to_le_bytes());
                Ok(())
            })
            .unwrap();
        assert_eq!(request.remaining, 0);
        assert_eq!(request.clock, Clock::Monotonic);
        assert_eq!(
            request.delay(|| Duration::from_secs(2)),
            Duration::new(3, 11)
        );
        assert_eq!(request.delay(|| Duration::from_secs(8)), Duration::ZERO);
    }
    #[test]
    fn relative_sleep_does_not_sample_a_clock_during_import() {
        for (id, clock) in [
            (0, Clock::Monotonic),
            (1, Clock::Monotonic),
            (2, Clock::Process),
            (7, Clock::Boot),
        ] {
            let mut call = Sleep::new(115, [id, 2, 0x1000, 0x2000, 0, 0]).unwrap();
            let request = call
                .progress::<()>(|_, out| {
                    out[0] = 3;
                    Ok(())
                })
                .unwrap();
            assert_eq!(request.clock, clock);
            assert_eq!(request.remaining, 0x2000);
            assert_eq!(request.delay(|| unreachable!()), Duration::from_secs(3));
        }
        assert!(matches!(Sleep::new(115, [3, 0, 0, 0, 0, 0]), Err(22)));
        let mut call = Sleep::new(101, [0x1000, 0x2000, 0, 0, 0, 0]).unwrap();
        assert_eq!(
            call.progress::<()>(|_, out| {
                out.fill(255);
                Ok(())
            }),
            Err(Failure::Error(22))
        );
    }

    #[test]
    fn interrupted_output_preserves_the_first_store_and_errno() {
        assert!(Remainder::new(0, Duration::ZERO).is_none());
        let mut left = Remainder::new(0x1ff8, Duration::new(11, 7)).unwrap();
        assert_eq!(
            left.progress(|at, part| {
                if at == 0x2000 {
                    return Err(Failure::Page(at));
                }
                assert_eq!(part, 11u64.to_le_bytes());
                Ok(())
            }),
            Err(0x2000)
        );
        assert_eq!(
            left.progress::<()>(|at, part| {
                assert_eq!(at, 0x2000);
                assert_eq!(part, 7u64.to_le_bytes());
                Ok(())
            }),
            Ok(4)
        );
        let mut bad = Remainder::new(u64::MAX - 7, Duration::ZERO).unwrap();
        assert_eq!(bad.progress::<()>(|_, _| Ok(())), Ok(14));
        assert_eq!(
            Remainder::new(0x1000, Duration::ZERO)
                .unwrap()
                .progress::<()>(|_, _| Err(Failure::Error(5))),
            Ok(14)
        );
    }
}
