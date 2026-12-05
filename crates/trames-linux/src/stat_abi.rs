// SPDX-License-Identifier: GPL-3.0-or-later
//! One retained task/resource graph uses one stat wire layout at compile time.
//! VFS metadata stays in its canonical 128-byte record; it is captured once.
#[cfg(not(feature = "guest-amd64"))]
pub(crate) type Bytes = [u8; 128];
#[cfg(feature = "guest-amd64")]
pub(crate) type Bytes = [u8; 144];

#[inline(always)]
pub(crate) fn encode(source: [u8; 128]) -> Bytes {
    #[cfg(not(feature = "guest-amd64"))]
    {
        source
    }
    #[cfg(feature = "guest-amd64")]
    {
        crate::abi::x86_stat(&source)
    }
}
