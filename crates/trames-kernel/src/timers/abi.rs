// SPDX-License-Identifier: GPL-3.0-or-later
use core::time::Duration;

/// Internal operation selected by the AMD64 syscall frontend, not a wire ID.
pub const ALARM: u32 = u32::MAX - 2;
pub fn timer_call(number: u32) -> bool {
    matches!(number, 102 | 103 | 107..=111) || (cfg!(feature = "guest-amd64") && number == ALARM)
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Times {
    pub interval: Duration,
    pub value: Duration,
}
impl Times {
    pub fn decode(bytes: [u8; 32], micros: bool) -> Result<Self, u32> {
        let decode = |offset: usize| {
            let seconds = u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
            let sub = u64::from_le_bytes(bytes[offset + 8..offset + 16].try_into().unwrap());
            if seconds > i64::MAX as u64 || sub >= if micros { 1_000_000 } else { 1_000_000_000 } {
                return Err(22u32);
            }
            Ok(Duration::new(
                seconds,
                sub as u32 * if micros { 1000 } else { 1 },
            ))
        };
        Ok(Self {
            interval: decode(0)?,
            value: decode(16)?,
        })
    }
    pub fn encode(self, micros: bool) -> [u8; 32] {
        let mut bytes = [0; 32];
        for (chunk, d) in bytes.chunks_exact_mut(16).zip([self.interval, self.value]) {
            chunk[..8].copy_from_slice(&d.as_secs().to_le_bytes());
            let sub = if micros {
                d.subsec_micros()
            } else {
                d.subsec_nanos()
            };
            chunk[8..].copy_from_slice(&u64::from(sub).to_le_bytes());
        }
        bytes
    }
    pub fn bounded(self) -> Self {
        let max = Duration::from_nanos(i64::MAX as u64);
        Self {
            interval: self.interval.min(max),
            value: self.value.min(max),
        }
    }
    pub fn real(self) -> Self {
        if self.value.is_zero() {
            Self::default()
        } else {
            self.bounded()
        }
    }
}

pub enum Input {
    #[cfg(feature = "guest-amd64")]
    Alarm(u32),
    Interval(Option<Times>),
    Create(Option<[u8; 64]>),
    Posix(Option<Times>),
}
impl Input {
    pub fn parse(
        number: u32,
        args: [u64; 6],
        read_times: impl FnOnce(u64) -> Result<[u8; 32], u32>,
        read_event: impl FnOnce(u64) -> Result<[u8; 64], u32>,
    ) -> Result<Self, u32> {
        match number {
            #[cfg(feature = "guest-amd64")]
            ALARM => Ok(Self::Alarm(args[0] as u32)),
            102 => Ok(Self::Interval(None)),
            103 => Ok(Self::Interval(Some(if args[1] == 0 {
                Times::default()
            } else {
                Times::decode(read_times(args[1])?, true)?
            }))),
            107 => Ok(Self::Create(if args[1] == 0 {
                None
            } else {
                Some(read_event(args[1])?)
            })),
            110 if args[2] == 0 => Err(22),
            110 => Ok(Self::Posix(Some(Times::decode(
                read_times(args[2])?,
                false,
            )?))),
            108 | 109 | 111 => Ok(Self::Posix(None)),
            _ => Err(38),
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub struct Event {
    pub signal: u32,
    pub value: u64,
    pub thread: Option<u32>,
}
impl Event {
    pub fn parse(
        id: i32,
        event: Option<[u8; 64]>,
        global: impl FnOnce(u32) -> Option<u32>,
    ) -> Result<Self, u32> {
        let Some(event) = event else {
            return Ok(Self {
                signal: 14,
                value: id as u64,
                thread: None,
            });
        };
        let value = u64::from_le_bytes(event[..8].try_into().unwrap());
        let signal = u32::from_le_bytes(event[8..12].try_into().unwrap());
        let notify = u32::from_le_bytes(event[12..16].try_into().unwrap());
        if notify != 1 && !(1..=64).contains(&signal) {
            return Err(22);
        }
        let thread = match notify {
            0..=2 => None,
            4 => Some(global(u32::from_le_bytes(event[16..20].try_into().unwrap())).ok_or(22u32)?),
            _ => return Err(22),
        };
        Ok(Self {
            signal: if notify == 1 { 0 } else { signal },
            value,
            thread,
        })
    }
}
