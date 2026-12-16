// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux socket values, address encoding and namespace reservations.
//! The caller supplies the backend limit and owns every platform handle.
#![no_std]
extern crate alloc;
use alloc::{sync::Arc, vec::Vec};
use core::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

pub mod admission;
pub mod batch;
pub mod channel;
mod control;
pub mod dns;
pub mod filter;
pub mod inet;
pub mod netlink;
mod progress;
mod send;
mod settings;
pub mod transport;
mod wait;
pub use control::*;
pub use progress::*;
pub use send::{local_input, packet_control, MAX_RIGHTS};
pub use settings::*;
pub use wait::SocketCall;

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
    address_bytes(address, &mut [0; 28]).to_vec()
}

pub fn address_bytes(address: SocketAddr, storage: &mut [u8; 28]) -> &[u8] {
    match address {
        SocketAddr::V4(v) => {
            let bytes = &mut storage[..16];
            bytes[8..].fill(0);
            bytes[..2].copy_from_slice(&2u16.to_le_bytes());
            bytes[2..4].copy_from_slice(&v.port().to_be_bytes());
            bytes[4..8].copy_from_slice(&v.ip().octets());
            bytes
        }
        SocketAddr::V6(v) => {
            let bytes = storage;
            bytes[..2].copy_from_slice(&10u16.to_le_bytes());
            bytes[2..4].copy_from_slice(&v.port().to_be_bytes());
            bytes[4..8].copy_from_slice(&v.flowinfo().to_be_bytes());
            bytes[8..24].copy_from_slice(&v.ip().octets());
            bytes[24..28].copy_from_slice(&v.scope_id().to_le_bytes());
            bytes
        }
    }
}

pub fn parse_timeout(bytes: [u8; 16]) -> Result<Option<Duration>> {
    let seconds = i64::from_le_bytes(bytes[..8].try_into().unwrap());
    let micros = i64::from_le_bytes(bytes[8..].try_into().unwrap());
    if !(0..1_000_000).contains(&micros) {
        return Err(NetError(33));
    }
    Ok(if seconds < 0 {
        Some(Duration::ZERO)
    } else if seconds == 0 && micros == 0 {
        None
    } else {
        Some(Duration::new(seconds as u64, micros as u32 * 1000))
    })
}
pub fn timeout_bytes(timeout: Option<Duration>) -> [u8; 16] {
    let duration = timeout.unwrap_or_default();
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&duration.as_secs().to_le_bytes());
    bytes[8..].copy_from_slice(&(duration.subsec_micros() as u64).to_le_bytes());
    bytes
}

pub fn socket_timestamp(ns: u64, nanos: bool) -> [u8; 16] {
    let mut out = [0; 16];
    out[..8].copy_from_slice(&(ns / 1_000_000_000).to_le_bytes());
    let fraction = ns % 1_000_000_000;
    out[8..].copy_from_slice(&(if nanos { fraction } else { fraction / 1000 }).to_le_bytes());
    out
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

/// The open file table enforces RLIMIT_NOFILE for each caller. Namespace
/// accounting tracks original sockets across fork, dup, rights and workers.
/// Only a backend with an explicit resource budget may bound reservations.
pub struct Quota<const LIMIT: usize = { usize::MAX }> {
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
        if self.limit == usize::MAX {
            // Every reservation owns an Arc, so the Arc strong count bounds
            // live leases far below usize overflow. Avoid CAS retries here.
            self.live.fetch_add(1, Ordering::Relaxed);
            return Ok(Reservation(self.clone()));
        }
        self.live
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < self.limit).then(|| n + 1)
            })
            .map_err(|_| NetError(24))?;
        Ok(Reservation(self.clone()))
    }
}
pub struct Reservation<const LIMIT: usize = { usize::MAX }>(Arc<Quota<LIMIT>>);
impl<const LIMIT: usize> Drop for Reservation<LIMIT> {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests;
