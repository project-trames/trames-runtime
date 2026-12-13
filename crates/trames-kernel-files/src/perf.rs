// SPDX-License-Identifier: GPL-3.0-or-later
//! Software perf attributes. Retain only the known fields and the current
//! piece of a future extension, even for a full page of user input.
use crate::Errno;
pub const SIZE: usize = 136;
const SUPPORTED: u64 = 1 | 2 | 4 | 8 | 16 | (1 << 6) | (1 << 7) | (1 << 8) | (1 << 9) | (1 << 16);
#[derive(Clone, Debug)]
pub struct Attributes {
    pub config: u64,
    pub metadata: u64,
    pub format: u64,
    pub disabled: bool,
    pub pinned: bool,
    pub exclusive: bool,
    pub period: u64,
    pub sample_type: u64,
    pub wakeup: u32,
    pub watermark: bool,
    pub sample_id_all: bool,
    pub inherit: bool,
    pub inherit_thread: bool,
    pub enable_on_exec: bool,
    pub remove_on_exec: bool,
    pub frequency: Option<u64>,
    pub exclude_user: bool,
    pub exclude_kernel: bool,
}

/// Only a complete, validated import can become a published counter.
#[derive(Debug)]
pub struct Validated(Attributes);
impl Validated {
    pub fn into_fields(self) -> Attributes {
        self.0
    }
}

pub struct Import {
    bytes: [u8; SIZE],
    tail: [u8; 64],
    size: usize,
    offset: usize,
}
impl Default for Import {
    fn default() -> Self {
        Self {
            bytes: [0; SIZE],
            tail: [0; 64],
            size: 0,
            offset: 0,
        }
    }
}
impl Import {
    /// The caller owns the page cursor for each read. Resume with the same
    /// address and cursor only on a temporary fault. None requests E2BIG.
    pub fn read<E>(
        &mut self,
        address: u64,
        mut read: impl FnMut(u64, &mut [u8]) -> Result<(), E>,
        error: impl Fn(Errno) -> E,
    ) -> Result<Option<Validated>, E> {
        if self.size == 0 {
            let at = address.checked_add(4).ok_or_else(|| error(Errno(14)))?;
            read(at, &mut self.bytes[4..8])?;
            let supplied = u32::from_le_bytes(self.bytes[4..8].try_into().unwrap()) as usize;
            self.size = if supplied == 0 { 64 } else { supplied };
        }
        if !(64..=4096).contains(&self.size) {
            return Ok(None);
        }
        if self.offset == 0 {
            read(address, &mut self.bytes[..self.size.min(SIZE)])?;
            self.offset = SIZE;
        }
        while self.offset < self.size {
            let n = (self.size - self.offset).min(self.tail.len());
            let at = address
                .checked_add(self.offset as u64)
                .ok_or_else(|| error(Errno(14)))?;
            read(at, &mut self.tail[..n])?;
            if self.tail[..n].iter().any(|byte| *byte != 0) {
                return Ok(None);
            }
            self.offset += n;
        }
        Attributes::decode(&self.bytes)
            .map(Validated)
            .map(Some)
            .map_err(error)
    }
}
impl Attributes {
    fn decode(bytes: &[u8; SIZE]) -> Result<Self, Errno> {
        let word = |at| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        let kind = u32::from_le_bytes(bytes[..4].try_into().unwrap());
        let config = word(8);
        let flags = word(40);
        let format = word(32);
        if flags >> 38 != 0
            || format & !31 != 0
            || bytes[110..112]
                .iter()
                .chain(&bytes[116..120])
                .any(|&b| b != 0)
        {
            return Err(Errno(22));
        }
        if flags & (1 << 35) != 0 && flags & 2 == 0
            || flags & (1 << 36) != 0 && flags & (1 << 12) != 0
        {
            return Err(Errno(22));
        }
        if kind != 1 {
            return Err(Errno(2));
        }
        if !matches!(config, 0..=6 | 9) {
            return Err(Errno(2));
        }
        // Admit only sample fields with a real software producer. Inherited
        // contexts and user/kernel separation still have their own producers.
        const SUPPORTED_FLAGS: u64 = 1
            | 2
            | 4
            | 8
            | (1 << 4)
            | (1 << 5)
            | (1 << 6)
            | (1 << 7)
            | (1 << 10)
            | (1 << 12)
            | (1 << 14)
            | (1 << 18)
            | (1 << 20)
            | (1 << 35)
            | (1 << 36)
            | (1 << 8)
            | (1 << 9)
            | (1 << 11)
            | (1 << 13)
            | (1 << 17)
            | (1 << 23)
            | (1 << 24)
            | (1 << 25)
            // These subscribe to guest dynamic kernel symbols/BPF programs.
            // Neither resource can currently be created, so the streams are empty.
            | (1 << 29)
            | (1 << 30);
        let period = word(16);
        let sample_type = word(24);
        if period >> 63 != 0 || sample_type >> 25 != 0 {
            return Err(Errno(22));
        }
        if flags & !SUPPORTED_FLAGS != 0
            || sample_type & !SUPPORTED != 0
            || bytes[52..92]
                .iter()
                .chain(&bytes[96..SIZE])
                .any(|&b| b != 0)
            || if flags & (1 << 25) != 0 {
                i32::from_le_bytes(bytes[92..96].try_into().unwrap()) != 1
            } else {
                bytes[92..96] != [0; 4]
            }
        {
            return Err(Errno(95));
        }
        let frequency = flags & (1 << 10) != 0;
        let requested_frequency = frequency.then_some(period);
        let period = if frequency && period != 0 && matches!(config, 0 | 1) {
            (1_000_000_000 / period).max(1)
        } else if frequency && period != 0 {
            1
        } else {
            period
        };
        Ok(Self {
            config,
            metadata: flags & ((1 << 8) | (1 << 9) | (1 << 13) | (1 << 17) | (1 << 23) | (1 << 24)),
            format,
            disabled: flags & 1 != 0,
            pinned: flags & 4 != 0,
            exclusive: flags & 8 != 0,
            period,
            sample_type,
            wakeup: u32::from_le_bytes(bytes[48..52].try_into().unwrap()),
            watermark: flags & (1 << 14) != 0,
            sample_id_all: flags & (1 << 18) != 0,
            inherit: flags & 2 != 0,
            inherit_thread: flags & (1 << 35) != 0,
            enable_on_exec: flags & (1 << 12) != 0,
            remove_on_exec: flags & (1 << 36) != 0,
            frequency: requested_frequency,
            exclude_user: flags & (1 << 4) != 0,
            exclude_kernel: flags & (1 << 5) != 0,
        })
    }
}
