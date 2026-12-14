// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux address presentation at the boundary of an IP socket. Routing
//! and port ownership use canonical addresses, including for mapped IPv4.
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub fn presented(family: u32, address: SocketAddr) -> SocketAddr {
    if let (10, SocketAddr::V4(v4)) = (family, address) {
        return SocketAddr::new(v4.ip().to_ipv6_mapped().into(), v4.port());
    }
    address
}

pub fn wildcard(family: u32) -> SocketAddr {
    SocketAddr::new(
        if family == 2 {
            Ipv4Addr::UNSPECIFIED.into()
        } else {
            Ipv6Addr::UNSPECIFIED.into()
        },
        0,
    )
}

// Linux connects to the local loopback for an unspecified destination.
pub fn destination(mut address: SocketAddr) -> SocketAddr {
    if address.ip().is_unspecified() {
        address.set_ip(if address.is_ipv4() {
            Ipv4Addr::LOCALHOST.into()
        } else {
            Ipv6Addr::LOCALHOST.into()
        });
    }
    address
}

#[derive(Clone, Copy)]
pub struct Binding {
    pub local: SocketAddr,
    pub v6_only: bool,
}

impl Binding {
    pub fn covers(self, ip: IpAddr) -> bool {
        let local = self.local.ip();
        local == ip
            || (local.is_unspecified()
                && (local.is_ipv4() == ip.is_ipv4() || (local.is_ipv6() && !self.v6_only)))
    }
    pub fn overlaps(self, other: Self) -> bool {
        self.local.port() == other.local.port()
            && (self.covers(other.local.ip()) || other.covers(self.local.ip()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dual_stack_wildcards_and_specific_ports() {
        let v4 = Binding {
            local: "127.0.0.2:1234".parse().unwrap(),
            v6_only: false,
        };
        let dual = Binding {
            local: "[::]:1234".parse().unwrap(),
            v6_only: false,
        };
        let v6 = Binding {
            v6_only: true,
            ..dual
        };
        assert!(dual.overlaps(v4) && v4.overlaps(dual));
        assert!(!v4.overlaps(v6) && !v6.overlaps(v4));
        assert!(!v4.overlaps(Binding {
            local: "127.0.0.1:1234".parse().unwrap(),
            ..v4
        }));
        assert!(!dual.overlaps(Binding {
            local: "127.0.0.2:1235".parse().unwrap(),
            ..v4
        }));
        assert_eq!(presented(10, v4.local).ip().to_canonical(), v4.local.ip());
        assert_eq!(destination(wildcard(2)), "127.0.0.1:0".parse().unwrap());
        assert_eq!(destination(wildcard(10)), "[::1]:0".parse().unwrap());
    }
}
