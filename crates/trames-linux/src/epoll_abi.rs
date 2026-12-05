// SPDX-License-Identifier: GPL-3.0-or-later
//! One wire layout for the compiled task/resource graph. Linux x86-64 packs
//! epoll_event; AArch64 leaves four padding bytes before its u64 data field.
#[cfg(feature = "guest-amd64")]
pub(crate) const SIZE: u64 = 12;
#[cfg(not(feature = "guest-amd64"))]
pub(crate) const SIZE: u64 = 16;
#[cfg(feature = "guest-amd64")]
pub(crate) const DATA: u64 = 4;
#[cfg(not(feature = "guest-amd64"))]
pub(crate) const DATA: u64 = 8;
