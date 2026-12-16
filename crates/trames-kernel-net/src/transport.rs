// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared Internet endpoint state, product network grants and accounting.
//! The transport adapter supplies concrete I/O and samples native errors.
use crate::{NetError, Result};
use core::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::atomic::{AtomicBool, AtomicU64, Ordering, Ordering::Relaxed},
};
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkMode {
    #[default]
    Off,
    Loopback,
    Outbound,
    Full,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetworkInfo {
    pub id: u8,
    pub ipv4: Ipv4Addr,
    pub ipv6: Ipv6Addr,
    pub gateway4: Ipv4Addr,
    pub gateway6: Ipv6Addr,
    pub mtu: u32,
    pub prefix4: u8,
    pub prefix6: u8,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct NetworkStats {
    pub packets: u64,
    pub dropped: u64,
    pub corrupted: u64,
    pub native_flows: usize,
    /// Flow/route/peer admissions rejected by the gateway resource bounds.
    pub gateway_rejected: u64,
    pub stack_sockets: usize,
    pub environments: usize,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct LinkStats {
    pub rx_bytes: u64,
    pub rx_packets: u64,
    pub rx_dropped: u64,
    pub tx_bytes: u64,
    pub tx_packets: u64,
    pub tx_dropped: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connection {
    Idle,
    Connecting,
    Connected,
    Listening,
    Failed(u32),
}

// The failure cause and its consumable SO_ERROR bit change in one word. These
// are resource metadata; they do not publish guest bytes or require barriers.
const PENDING: u64 = 8;
pub struct ConnectionState {
    value: AtomicU64,
    blocking_failed: AtomicBool,
}
impl ConnectionState {
    pub fn new(connection: Connection) -> Self {
        Self {
            value: AtomicU64::new(Self::encode(connection)),
            blocking_failed: AtomicBool::new(false),
        }
    }
    fn encode(connection: Connection) -> u64 {
        match connection {
            Connection::Idle => 0,
            Connection::Connecting => 1,
            Connection::Connected => 2,
            Connection::Listening => 3,
            Connection::Failed(error) => 4 | PENDING | ((error as u64) << 32),
        }
    }
    pub fn connection(&self) -> Connection {
        let value = self.value.load(Relaxed);
        match value & 7 {
            0 => Connection::Idle,
            1 => Connection::Connecting,
            2 => Connection::Connected,
            3 => Connection::Listening,
            _ => Connection::Failed((value >> 32) as u32),
        }
    }
    pub fn set_connection(&self, connection: Connection) {
        self.value.store(Self::encode(connection), Relaxed);
    }
    pub fn pending_error(&self) -> Option<u32> {
        let value = self.value.load(Relaxed);
        (value & PENDING != 0).then_some((value >> 32) as u32)
    }
    pub fn take_error(&self) -> Option<u32> {
        let value = self.value.fetch_and(!PENDING, Relaxed);
        (value & PENDING != 0).then_some((value >> 32) as u32)
    }
}

impl ConnectionState {
    pub fn completion(&self) -> Result<bool> {
        match self.connection() {
            Connection::Connecting => Ok(false),
            Connection::Connected => Ok(true),
            Connection::Failed(error) => Err(NetError(error)),
            _ => Err(NetError(107)),
        }
    }
    /// The blocking operation consumes SO_ERROR. Subsequent reads still
    /// distinguish this case from a completed nonblocking failure.
    pub fn consume_blocking_error(&self) {
        if matches!(self.connection(), Connection::Failed(_)) {
            self.take_error();
            self.blocking_failed.store(true, Relaxed);
        }
    }
    pub fn blocking_failed(&self) -> bool {
        self.blocking_failed.load(Relaxed)
    }
}
pub fn unmapped(a: SocketAddr) -> SocketAddr {
    match a.ip() {
        IpAddr::V6(v) => v
            .to_ipv4_mapped()
            .map_or(a, |v| SocketAddr::new(v.into(), a.port())),
        _ => a,
    }
}
// Policy sees normalized addresses. Only a local pair may enter on lo:
// a remote peer targeting a loopback address must still face uplink rules.
pub fn native_ingress(peer: IpAddr, local: IpAddr) -> u32 {
    if peer.is_loopback() && local.is_loopback() {
        1
    } else {
        2
    }
}
impl NetworkMode {
    pub fn destination(self, address: SocketAddr) -> Result<()> {
        let ip = address.ip();
        if self == NetworkMode::Off
            || self == NetworkMode::Loopback && !loopback(ip)
            || ip.is_unspecified()
            || ip.is_multicast()
            || matches!(ip, IpAddr::V4(v) if v.is_broadcast())
        {
            Err(NetError(13))
        } else {
            Ok(())
        }
    }
    pub fn binding(self, address: SocketAddr, kind: u32) -> Result<()> {
        if self != NetworkMode::Full && address.port() != 0 && address.port() < 1024 {
            return Err(NetError(13));
        }
        if self == NetworkMode::Full || loopback(address.ip()) {
            return Ok(());
        }
        // DNS clients commonly explicitly bind INADDR_ANY:0. This allows an
        // ephemeral UDP endpoint, not a guest-selected public service port.
        if self == NetworkMode::Outbound
            && matches!(kind, 2 | 3)
            && address.ip().is_unspecified()
            && address.port() == 0
        {
            Ok(())
        } else {
            Err(NetError(13))
        }
    }
}
pub fn loopback(ip: IpAddr) -> bool {
    ip.is_loopback()
        || matches!(ip, IpAddr::V6(v) if v.to_ipv4_mapped().is_some_and(|v| v.is_loopback()))
}
#[derive(Default)]
struct Link {
    rx_bytes: AtomicU64,
    rx_packets: AtomicU64,
    tx_bytes: AtomicU64,
    tx_packets: AtomicU64,
}
#[derive(Default)]
pub struct Links([Link; 2]);
fn add(value: &AtomicU64, n: u64) {
    // Counters do not publish packet or guest bytes. Keep the original
    // saturation rule while allowing independent sockets to account in parallel.
    let _ = value.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
        Some(v.saturating_add(n))
    });
}
impl Links {
    pub fn snapshot(&self) -> [LinkStats; 2] {
        self.0.each_ref().map(|s| LinkStats {
            rx_bytes: s.rx_bytes.load(Ordering::Relaxed),
            rx_packets: s.rx_packets.load(Ordering::Relaxed),
            tx_bytes: s.tx_bytes.load(Ordering::Relaxed),
            tx_packets: s.tx_packets.load(Ordering::Relaxed),
            ..Default::default()
        })
    }
    pub fn account(&self, ip: Option<IpAddr>, count: usize, transmit: bool) {
        let link = &self.0[usize::from(!ip.is_some_and(loopback))];
        if transmit {
            add(&link.tx_packets, 1);
            add(&link.tx_bytes, count as u64);
        } else {
            add(&link.rx_packets, 1);
            add(&link.rx_bytes, count as u64);
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    #[test]
    fn connect_error_is_consumable_once_across_observers() {
        let state = ConnectionState::new(Connection::Connecting);
        assert_eq!(state.completion(), Ok(false));
        state.set_connection(Connection::Failed(111));
        let taken = std::thread::scope(|scope| {
            let observers: alloc::vec::Vec<_> = (0..16)
                .map(|_| scope.spawn(|| state.take_error()))
                .collect();
            observers
                .into_iter()
                .filter_map(|h| h.join().unwrap())
                .collect::<alloc::vec::Vec<_>>()
        });
        assert_eq!(taken, [111]);
        assert_eq!(state.completion(), Err(NetError(111)));
        assert!(state.pending_error().is_none());
        assert!(!state.blocking_failed());
        state.set_connection(Connection::Failed(101));
        state.consume_blocking_error();
        assert_eq!(state.completion(), Err(NetError(101)));
        assert!(state.blocking_failed());
        assert!(state.take_error().is_none());
    }
    #[test]
    fn link_counters_saturate_and_mapped_local_addresses_stay_local() {
        let links = Links::default();
        links.0[0].tx_bytes.store(u64::MAX - 1, Relaxed);
        links.account(Some("::ffff:127.0.0.1".parse().unwrap()), 3, true);
        links.account(Some("192.0.2.4".parse().unwrap()), 257, false);
        let [lo, eth] = links.snapshot();
        assert_eq!((lo.tx_bytes, lo.tx_packets), (u64::MAX, 1));
        assert_eq!((eth.rx_bytes, eth.rx_packets), (257, 1));
    }
}
