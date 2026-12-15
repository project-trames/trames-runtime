// SPDX-License-Identifier: GPL-3.0-or-later
//! GETEVENTS readiness and the two-stage EXT_ARG timer, independent of
//! the embedding's signal leases, scheduler and clock coordinate.
use super::{Errno, Result};

const EXT_ARG: u32 = 8;
const ABS_TIMER: u32 = 32;
const EXT_ARG_REG: u32 = 64;
const NO_IOWAIT: u32 = 128;
const FLAGS: u32 =
    1 | 2 | 4 | EXT_ARG | super::registered::ENTER_REGISTERED | ABS_TIMER | EXT_ARG_REG | NO_IOWAIT;
use crate::iovec::Input;
use core::time::Duration;

pub fn normalize(mut args: [u64; 6]) -> Result<[u64; 6]> {
    for arg in &mut args[..4] {
        *arg = *arg as u32 as u64;
    }
    if args[3] as u32 & !FLAGS != 0 {
        return Err(Errno(22));
    }
    Ok(args)
}

/// A short submit ends the call, even when GETEVENTS was requested.
pub fn getevents(args: &[u64; 6], submitted: u32) -> bool {
    args[3] & 1 != 0 && args[1] as u32 == submitted
}

/// Import the header and timespec before testing the CQ. Read the
/// signal mask only when waiting. Keep the three cursors separate even
/// if the caller uses overlapping addresses.
#[derive(Default)]
pub struct Arguments {
    header: Input<24>,
    timer: Input<16>,
    mask: Input<8>,
}

#[derive(Clone, Copy)]
pub struct Descriptor {
    mask: u64,
    size: u64,
    timeout: Option<i64>,
    minimum_us: u32,
    absolute: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Parameters {
    pub delay: Option<Duration>,
    pub minimum: Option<Duration>,
    pub mask: Option<u64>,
}

/// Linux converts a raw timespec to signed ktime without a strict
/// timespec_valid check on this path.
pub fn raw_ktime(bytes: [u8; 16]) -> i64 {
    let seconds = i64::from_le_bytes(bytes[..8].try_into().unwrap());
    let nanos = i64::from_le_bytes(bytes[8..].try_into().unwrap());
    if seconds >= i64::MAX / 1_000_000_000 {
        i64::MAX
    } else {
        seconds.wrapping_mul(1_000_000_000).wrapping_add(nanos)
    }
}

impl Arguments {
    pub fn descriptor(
        &mut self,
        args: &[u64; 6],
        mut copy: impl FnMut(u64, &mut [u8]) -> Result<()>,
    ) -> Result<Descriptor> {
        let flags = args[3] as u32;
        if flags & EXT_ARG == 0 {
            return Ok(Descriptor {
                mask: args[4],
                size: args[5],
                timeout: None,
                minimum_us: 0,
                absolute: false,
            });
        }
        // No wait region can be installed on the currently supported ring
        // layouts. A registered offset must never be taken as a user pointer.
        if flags & EXT_ARG_REG != 0 {
            return Err(Errno(if args[5] == 64 { 14 } else { 22 }));
        }
        if args[5] != 24 {
            return Err(Errno(22));
        }
        let bytes = self.header.read(args[4], &mut copy)?;
        let at = u64::from_le_bytes(bytes[16..].try_into().unwrap());
        let timeout = if at == 0 {
            None
        } else {
            Some(raw_ktime(self.timer.read(at, copy)?))
        };
        Ok(Descriptor {
            mask: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            size: u32::from_le_bytes(bytes[8..12].try_into().unwrap()).into(),
            minimum_us: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
            timeout,
            absolute: flags & ABS_TIMER != 0,
        })
    }

    /// The origin is the monotonic time at the first unsuccessful CQ test,
    /// in the caller's clock domain. Never restart timers after a page wait.
    pub fn timers(d: Descriptor, origin: Duration) -> Parameters {
        let delay = d.timeout.map(|value| {
            let origin = origin.as_nanos().min(i64::MAX as u128) as i64;
            let at = if d.absolute {
                value
            } else {
                origin.wrapping_add(value)
            };
            Duration::from_nanos((at as i128 - origin as i128).max(0) as u64)
        });
        Parameters {
            delay,
            minimum: (d.minimum_us != 0).then(|| Duration::from_micros(d.minimum_us.into())),
            mask: None,
        }
    }

    pub fn parameters(
        &mut self,
        d: Descriptor,
        origin: Duration,
        copy: impl FnMut(u64, &mut [u8]) -> Result<()>,
    ) -> Result<Parameters> {
        let mut params = Self::timers(d, origin);
        if d.mask != 0 {
            if d.size != 8 {
                return Err(Errno(22));
            }
            let mask = u64::from_le_bytes(self.mask.read(d.mask, copy)?);
            params.mask = Some(mask & !((1 << 8) | (1 << 18)));
        }
        Ok(params)
    }
}

impl Parameters {
    pub fn timing<I>(
        &self,
        timeouts: u32,
        mut after: impl FnMut(Duration) -> Option<I>,
    ) -> Result<Wait<I>> {
        Ok(Wait {
            deadline: self.delay.map(|d| after(d).ok_or(Errno(22))).transpose()?,
            minimum: self.minimum.and_then(after),
            timeouts,
        })
    }
}

pub struct Wait<I> {
    pub deadline: Option<I>,
    pub minimum: Option<I>,
    pub timeouts: u32,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Decision<I> {
    Ready(Result<()>),
    Pending(Option<I>),
}
impl<I: Copy + Ord> Wait<I> {
    pub fn next(&self) -> Option<I> {
        self.minimum.or(self.deadline)
    }
    pub fn poll(
        &mut self,
        count: u32,
        minimum: u32,
        timeouts: u32,
        now: I,
        interrupted: bool,
    ) -> Decision<I> {
        if interrupted {
            return Decision::Ready(if count != 0 { Ok(()) } else { Err(Errno(4)) });
        }
        if count >= minimum || timeouts != self.timeouts {
            return Decision::Ready(Ok(()));
        }
        if let Some(at) = self.minimum.filter(|at| *at <= now) {
            // At the minimum timer, native Linux returns for existing CQEs or
            // a shorter/absent normal timer; otherwise it arms the latter.
            if count != 0 || self.deadline.is_none_or(|deadline| deadline <= at) {
                return Decision::Ready(if count != 0 { Ok(()) } else { Err(Errno(62)) });
            }
            self.minimum = None;
        }
        if self.minimum.is_none() && self.deadline.is_some_and(|at| at <= now) {
            return Decision::Ready(if count != 0 { Ok(()) } else { Err(Errno(62)) });
        }
        Decision::Pending(self.minimum.or(self.deadline))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_inputs_retain_each_fragment_and_the_original_clock() {
        let args = [0, 1, 2, 9 | 32, 4092, 24];
        let mut input = Arguments::default();
        let mut bytes = [0; 24];
        bytes[..8].copy_from_slice(&20476u64.to_le_bytes());
        bytes[8..12].copy_from_slice(&8u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&77u32.to_le_bytes());
        bytes[16..].copy_from_slice(&12280u64.to_le_bytes());
        let ts = [2u64.to_le_bytes(), 300u64.to_le_bytes()].concat();
        let mut fragments = [
            (4092, &bytes[..4]),
            (4096, &bytes[4..]),
            (12280, &ts[..8]),
            (12288, &ts[8..]),
            (20476, &[255; 4][..]),
            (20480, &[255; 4][..]),
        ]
        .into_iter();
        let origin = Duration::from_secs(1);
        for index in 0..6 {
            let mut fragment = fragments.next();
            let mut copy = |at, out: &mut [u8]| {
                let (expected, data) = fragment.take().ok_or(Errno(11))?;
                assert_eq!(at, expected);
                out.copy_from_slice(data);
                Ok(())
            };
            let result = input
                .descriptor(&args, &mut copy)
                .and_then(|d| input.parameters(d, origin, copy));
            if index != 5 {
                assert_eq!(result, Err(Errno(11)));
                continue;
            }
            let p = result.unwrap();
            assert_eq!(p.mask, Some(!((1 << 8) | (1 << 18))));
            let mut t = p.timing(4, |d| origin.checked_add(d)).unwrap();
            assert_eq!(t.next(), Some(origin + Duration::from_micros(77)));
            let deadline = Duration::new(2, 300);
            assert_eq!(
                t.poll(0, 2, 4, t.next().unwrap(), false),
                Decision::Pending(Some(deadline))
            );
            assert_eq!(
                t.poll(0, 2, 4, deadline, false),
                Decision::Ready(Err(Errno(62)))
            );
        }
    }

    #[test]
    fn enter_validates_flags_before_lookup_and_pointers_only_after_submit() {
        assert_eq!(normalize([0, 0, 0, 256, 0, 0]), Err(Errno(22)));
        let args = normalize([1 << 32, (1 << 32) + 2, 1, 1 | 8 | 64 | 128, 1, 24]).unwrap();
        assert_eq!(args[0], 0);
        assert!(!getevents(&args, 1));
        assert!(getevents(&args, 2));
        let mut input = Arguments::default();
        assert!(matches!(
            input.descriptor(&args, |_, _| panic!()),
            Err(Errno(22))
        ));
        let d = input
            .descriptor(&[0, 0, 1, 1, 32, 4], |_, _| panic!())
            .unwrap();
        assert_eq!(
            input.parameters(d, Duration::ZERO, |_, _| panic!()),
            Err(Errno(22))
        );
        assert_eq!(raw_ktime([255; 16]), -1_000_000_001);
    }
}
