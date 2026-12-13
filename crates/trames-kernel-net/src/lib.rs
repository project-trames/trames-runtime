// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux socket values, address encoding and namespace reservations.
//! The caller supplies the backend limit and owns every platform handle.
#![no_std]
extern crate alloc;
use alloc::{sync::Arc, vec, vec::Vec};
use core::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

type Result<T> = core::result::Result<T, NetError>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetError(pub u32);
impl core::fmt::Display for NetError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "guest network errno {}", self.0)
    }
}
impl core::error::Error for NetError {}

pub fn decode_address(bytes: &[u8]) -> Result<SocketAddr> {
    if bytes.len() < 2 {
        return Err(NetError(22));
    }
    let family = u16::from_le_bytes(bytes[..2].try_into().expect("family"));
    let port = || u16::from_be_bytes(bytes[2..4].try_into().expect("port"));
    match family {
        2 if bytes.len() >= 16 => Ok(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(bytes[4], bytes[5], bytes[6], bytes[7])),
            port(),
        )),
        10 if bytes.len() >= 28 => Ok(SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::from(<[u8; 16]>::try_from(&bytes[8..24]).expect("IPv6")),
            port(),
            u32::from_be_bytes(bytes[4..8].try_into().expect("flow")),
            u32::from_le_bytes(bytes[24..28].try_into().expect("scope")),
        ))),
        2 | 10 => Err(NetError(22)),
        _ => Err(NetError(97)),
    }
}
pub fn encode_address(address: SocketAddr) -> Vec<u8> {
    match address {
        SocketAddr::V4(v) => {
            let mut bytes = vec![0; 16];
            bytes[..2].copy_from_slice(&2u16.to_le_bytes());
            bytes[2..4].copy_from_slice(&v.port().to_be_bytes());
            bytes[4..8].copy_from_slice(&v.ip().octets());
            bytes
        }
        SocketAddr::V6(v) => {
            let mut bytes = vec![0; 28];
            bytes[..2].copy_from_slice(&10u16.to_le_bytes());
            bytes[2..4].copy_from_slice(&v.port().to_be_bytes());
            bytes[4..8].copy_from_slice(&v.flowinfo().to_be_bytes());
            bytes[8..24].copy_from_slice(&v.ip().octets());
            bytes[24..28].copy_from_slice(&v.scope_id().to_le_bytes());
            bytes
        }
    }
}

pub fn parse_linger(value: &[u8]) -> Result<Option<Duration>> {
    let bytes = value.get(..8).ok_or(NetError(22))?;
    let on = i32::from_le_bytes(bytes[..4].try_into().unwrap()) != 0;
    let seconds = u32::from_le_bytes(bytes[4..].try_into().unwrap());
    Ok(on.then(|| Duration::from_secs(seconds.into())))
}
pub fn linger_bytes(value: Option<Duration>) -> [u8; 8] {
    let mut out = [0; 8];
    out[..4].copy_from_slice(&i32::from(value.is_some()).to_le_bytes());
    out[4..].copy_from_slice(&(value.unwrap_or_default().as_secs() as u32).to_le_bytes());
    out
}

/// Packet-stack endpoints are allocated on demand and do not reserve BSD descriptors.
// Guest packet endpoints consume guest resource state, not scarce host BSD
// descriptors. Keep the namespace ceiling aligned with the default guest FD
// budget so protocol exhaustion can occur before an unrelated 1,024 cap.
pub const GUEST_SOCKET_LIMIT: usize = 1 << 20;
pub struct Quota<const LIMIT: usize> {
    live: AtomicUsize,
    limit: usize,
}
impl<const LIMIT: usize> Default for Quota<LIMIT> {
    fn default() -> Self {
        Self::with_limit(LIMIT)
    }
}
impl<const LIMIT: usize> Quota<LIMIT> {
    pub fn with_limit(limit: usize) -> Self {
        Self {
            live: AtomicUsize::new(0),
            limit,
        }
    }
    pub fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }
    pub fn reserve(self: &Arc<Self>) -> Result<Reservation<LIMIT>> {
        // Accounting does not publish socket data. Reserve before host creation
        // or accept, and return the slot on every failure and final close.
        self.live
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < self.limit).then(|| n + 1)
            })
            .map_err(|_| NetError(24))?;
        Ok(Reservation(self.clone()))
    }
}
pub struct Reservation<const LIMIT: usize>(Arc<Quota<LIMIT>>);
impl<const LIMIT: usize> Drop for Reservation<LIMIT> {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests;
