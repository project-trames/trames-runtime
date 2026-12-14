// SPDX-License-Identifier: GPL-3.0-or-later
//! NETLINK_ROUTE for the isolated launch namespace. Port ownership follows
//! the open socket across dup, fork and SCM_RIGHTS. No host interfaces.
use super::*;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use net::netlink::{
    self,
    route::{Interface, View},
    Link, Prefix, RouteInfo,
};

const V4: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const V6: IpAddr = IpAddr::V6(Ipv6Addr::LOCALHOST);
const fn local(ip: IpAddr, prefix: u8, kind: u8) -> RouteInfo {
    RouteInfo {
        destination: Prefix { ip, prefix },
        device: 1,
        gateway: None,
        metric: 0,
        protocol: 2,
        onlink: false,
        table: 255,
        scope: 254,
        kind,
    }
}
// This profile has no external NIC. A future NIC must contribute its own
// addresses and routes to this same snapshot, never the host's defaults.
const NETWORK: View<'static> = View {
    interfaces: &[Interface {
        link: Link {
            hardware: 772,
            index: 1,
            flags: 0x10049,
            name: b"lo",
            mtu: 65536,
            mac: [0; 6],
            broadcast: [0; 6],
            state: 0,
            carrier: true,
            tx_queue_len: 1000,
        },
        addresses: &[
            Prefix { ip: V4, prefix: 8 },
            Prefix {
                ip: V6,
                prefix: 128,
            },
        ],
    }],
    routes: &[
        local(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 0)), 8, 2),
        local(V4, 32, 2),
        local(IpAddr::V4(Ipv4Addr::new(127, 255, 255, 255)), 32, 3),
        local(V6, 128, 2),
    ],
};

fn kernel(bytes: &[u8]) -> Result<(), u32> {
    match netlink::decode(bytes).map_err(|e| e.0)? {
        (0, 0) => Ok(()),
        (_, 0) => Err(111),
        _ => Err(95),
    }
}

impl Socket {
    fn port(&self) -> u32 {
        u32::from_le_bytes(self.name.borrow()[4..8].try_into().unwrap())
    }
    fn assign(self: &Rc<Self>, files: &mut Files, requested: u32) -> Result<u32, u32> {
        let port = self.port();
        if port != 0 {
            return if requested == port || requested == 0 {
                Ok(port)
            } else {
                Err(22)
            };
        }
        let ports = &mut files.unix.ports;
        ports.retain(|s| s.strong_count() != 0);
        let busy = |port| {
            ports
                .iter()
                .filter_map(Weak::upgrade)
                .any(|s| s.port() == port)
        };
        let port = if requested != 0 {
            if busy(requested) {
                return Err(98);
            }
            requested
        } else {
            let pid = schedule::current().tgid;
            if pid != 0 && !busy(pid) {
                pid
            } else {
                // The endpoint quota bounds the number of collisions.
                (0..=SOCKETS as u32)
                    .map(|i| u32::MAX - 1024 - i)
                    .find(|p| !busy(*p))
                    .ok_or(98u32)?
            }
        };
        *self.name.borrow_mut() = netlink::address(port);
        ports.push(Rc::downgrade(self));
        Ok(port)
    }
    pub(super) fn bind_route(self: &Rc<Self>, files: &mut Files, name: &[u8]) -> ResultCode {
        let (port, groups) = netlink::decode(name).map_err(|e| e.0)?;
        if groups != 0 {
            return Err(95);
        }
        self.assign(files, port)?;
        Ok(0)
    }
    pub(super) fn connect_route(self: &Rc<Self>, files: &mut Files, name: &[u8]) -> ResultCode {
        if name[..2] != [0, 0] {
            kernel(name)?;
            self.assign(files, 0)?;
        }
        Ok(0)
    }
    pub(super) fn route_request(
        self: &Rc<Self>,
        files: &mut Files,
        to: Option<&[u8]>,
        bytes: &[u8],
    ) -> ResultCode {
        if let Some(addr) = to {
            kernel(addr)?
        }
        let port = self.assign(files, 0)?;
        let replies = NETWORK
            .replies(bytes, port, self.with_data(|d, s| d.buffer_size(s, true)))
            .map_err(|e| e.0)?;
        if !replies.is_empty() {
            self.with_data(|d, s| d.kernel_reply(s, replies))
                .map_err(|e| e.0)?;
            self.notify.wake()
        }
        Ok(bytes.len() as u64)
    }
}
