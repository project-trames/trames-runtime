// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux filesystem errors. No platform errno or host I/O error is involved.
use crate::{open, permission as dac};
use core::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Errno(pub u32);
impl fmt::Display for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "virtual filesystem errno {}", self.0)
    }
}
impl core::error::Error for Errno {}
impl Errno {
    /// Decode the 64-bit Linux syscall result register. Negative values
    /// outside the reserved errno range are successful return values.
    #[inline]
    pub const fn decode_return(raw: u64) -> Result<u64, Self> {
        if raw >= (-4095i64) as u64 {
            Err(Self(raw.wrapping_neg() as u32))
        } else {
            Ok(raw)
        }
    }

    pub fn open(error: open::Error) -> Self {
        Self(match error {
            open::Error::NotFound => 2,
            open::Error::Again => 11,
            open::Error::CrossDevice => 18,
            open::Error::Invalid => 22,
            open::Error::TooLong => 36,
            open::Error::Loop => 40,
        })
    }
}
impl Errno {
    pub fn chown(error: dac::ChownError) -> Self {
        match error {
            dac::ChownError::Denied => Errno(1),
            dac::ChownError::Overflow => Errno(75),
        }
    }
}
