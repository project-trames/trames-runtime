// SPDX-License-Identifier: GPL-3.0-or-later
//! Netlink for the isolated launch namespace. Port ownership follows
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

const UEVENT: u32 = 15;
pub(super) struct Endpoint {
    pub kind: u32,
    pub protocol: u32,
    opener_admin: bool,
    groups: Cell<Option<u64>>,
    peer: Cell<Option<(u32, u32)>>,
    options: Cell<u32>,
    pub filter: RefCell<Option<net::filter::Program>>,
    pub locked: Cell<bool>,
}
fn net_admin() -> bool {
    process::has_cap(trames_kernel::credentials::capabilities::NET_ADMIN)
}

impl Endpoint {
    pub fn new(kind: u32, protocol: u32) -> Self {
        Self {
            kind,
            protocol,
            opener_admin: process::sys_admin(),
            groups: Cell::new(None),
            peer: Cell::new(None),
            options: Cell::new(0),
            filter: RefCell::new(None),
            locked: Cell::new(false),
        }
    }
    pub fn enabled(&self, key: u32) -> bool {
        self.options.get() & (1 << key) != 0
    }
    pub fn peer_address(&self) -> Vec<u8> {
        let (pid, mask) = self.peer.get().unwrap_or_default();
        netlink::source(pid, mask).to_vec()
    }
    fn mask(&self) -> u32 {
        self.groups.get().unwrap_or_default() as u32
    }
    fn keep(&self, data: &[u8]) -> usize {
        self.filter
            .borrow()
            .as_ref()
            .map_or(data.len(), |f| f.run(data).min(data.len()))
    }
    pub fn get(&self, key: u32, at: u64, len: u64, max: usize) -> ResultCode {
        let size = match key {
            9 => {
                let n = if self.groups.get().is_none() {
                    0
                } else if self.protocol == UEVENT {
                    4
                } else {
                    8
                };
                let copy = n.min(max / 4 * 4);
                if copy != 0 {
                    memory::store(at, &self.groups.get().unwrap().to_le_bytes()[..copy])?
                }
                n
            }
            3..=5 | 10..=12 => {
                if max < 4 {
                    return Err(22);
                }
                memory::store(at, &u32::from(self.enabled(key)).to_le_bytes())?;
                4
            }
            _ => return Err(92),
        };
        memory::store(len, &(size as u32).to_le_bytes())?;
        Ok(0)
    }
}

impl Namespace {
    pub(in crate::files) fn emit_cpu(&mut self, input: &[u8]) -> Result<(), u32> {
        let event = netlink::uevent::synthetic(
            b"/devices/system/cpu/cpu0",
            b"cpu",
            input,
            &mut self.sequence,
        )
        .map_err(|e| e.0)?;
        broadcast(&self.ports, UEVENT, 0, 0, 1, [0; 3], &event);
        Ok(())
    }
}

// Only weak namespace entries. A blocked sender keeps a wake source,
// never the destination OFD or a borrow of its queue.
fn broadcast(
    ports: &[Weak<Socket>],
    protocol: u32,
    sender: u32,
    exclude: u32,
    group: u32,
    ids: [u32; 3],
    bytes: &[u8],
) {
    for target in ports.iter().filter_map(Weak::upgrade) {
        let ep = target.netlink();
        if ep.protocol != protocol
            || ep.mask() & group == 0
            || (sender != 0 && target.port() == sender)
            || target.port() == exclude
        {
            continue;
        }
        if target.deliver(sender, group, ids, bytes).is_err() && !ep.enabled(5) {
            target.with_data(|d, s| d.set_error(s, 105));
            target.notify.wake();
        }
    }
}

fn destination(name: &[u8]) -> Result<(u32, u32), u32> {
    let (pid, groups) = netlink::decode(name).map_err(|_| 22u32)?;
    if (pid != 0 || groups != 0) && !net_admin() {
        return Err(1);
    }
    Ok((pid, groups & groups.wrapping_neg()))
}

impl Socket {
    fn netlink(&self) -> &Endpoint {
        self.route.as_ref().unwrap()
    }
    fn port(&self) -> u32 {
        u32::from_le_bytes(self.name.borrow()[4..8].try_into().unwrap())
    }
    fn assign(&self, files: &Files, requested: u32) -> Result<u32, u32> {
        if self.port() != 0 {
            return Ok(self.port());
        }
        let ep = self.netlink();
        let ports = &files.unix.ports;
        let busy = |pid| {
            ports
                .iter()
                .filter_map(Weak::upgrade)
                .any(|s| s.netlink().protocol == ep.protocol && s.port() == pid)
        };
        let pid = if requested != 0 {
            if busy(requested) {
                return Err(98);
            }
            requested
        } else {
            let pid = schedule::current().tgid;
            if pid != 0 && !busy(pid) {
                pid
            } else {
                (0..=ports.len() as u32)
                    .map(|i| u32::MAX - 1024 - i)
                    .find(|p| !busy(*p))
                    .ok_or(98u32)?
            }
        };
        self.name.borrow_mut()[4..8].copy_from_slice(&pid.to_le_bytes());
        Ok(pid)
    }
    fn groups(&self, bits: u64) {
        self.netlink().groups.set(Some(bits));
        self.name.borrow_mut()[8..12].copy_from_slice(&(bits as u32).to_le_bytes());
    }
    pub(super) fn set_netlink(&self, key: u32, at: u64, len: u32) -> ResultCode {
        let ep = self.netlink();
        let mut raw = [0; 4];
        if (len as i32) >= 4 {
            memory::read(at, &mut raw)?
        }
        let value = u32::from_le_bytes(raw);
        match key {
            1 | 2 => {
                // The isolated routing ABI exposes RTNLGRP_LINK through RTNLGRP_STATS.
                if value == 0 || value > if ep.protocol == UEVENT { 32 } else { 36 } {
                    return Err(22);
                }
                let bit = 1u64 << (value - 1);
                let bits = ep.groups.get().unwrap_or_default();
                self.groups(if key == 1 { bits | bit } else { bits & !bit });
            }
            3..=5 | 8 | 10..=12 => {
                if key == 8 && !process::has_cap(11) {
                    return Err(1);
                }
                let bit = 1 << key;
                ep.options
                    .set((ep.options.get() & !bit) | if value != 0 { bit } else { 0 });
            }
            _ => return Err(92),
        }
        Ok(0)
    }
    pub(super) fn bind_route(&self, files: &Files, name: &[u8]) -> ResultCode {
        let (port, groups) = netlink::decode(name).map_err(|_| 22u32)?;
        if self.port() != 0 && self.port() != port {
            return Err(22);
        }
        self.assign(files, port)?;
        let old = self.netlink().groups.get();
        if groups != 0 || old.is_some() {
            self.groups((old.unwrap_or_default() & !u64::from(u32::MAX)) | u64::from(groups))
        }
        Ok(0)
    }
    pub(super) fn connect_route(&self, files: &Files, name: &[u8]) -> ResultCode {
        if name[..2] == [0, 0] {
            self.netlink().peer.set(None)
        } else {
            if name[..2] != [16, 0] {
                return Err(22);
            }
            let peer = destination(name)?;
            self.assign(files, 0)?;
            self.netlink().peer.set(Some(peer))
        }
        Ok(0)
    }
    fn deliver(&self, port: u32, group: u32, ids: [u32; 3], bytes: &[u8]) -> Result<usize, u32> {
        let n = self.netlink().keep(bytes);
        if n == 0 {
            return Ok(bytes.len());
        }
        let mut data = Vec::new();
        if n > crate::arena::metadata_room().saturating_sub(8192) / 2 {
            return Err(12);
        }
        data.try_reserve_exact(n).map_err(|_| 12u32)?;
        data.extend_from_slice(&bytes[..n]);
        let source = netlink::source(port, group);
        self.with_data(|d, s| {
            d.netlink_datagrams(s, vec![data], ids, || Some(Origin::Netlink(source)))
        })
        .map_err(|e| e.0)?;
        self.notify.wake();
        Ok(n)
    }
    pub(super) fn route_request(
        &self,
        files: &mut Files,
        to: Option<&[u8]>,
        bytes: Vec<u8>,
        wait: &mut Option<Rc<Notify>>,
        ids: [u32; 3],
    ) -> ResultCode {
        let ep = self.netlink();
        let (dest, group) = match to {
            Some(addr) => destination(addr)?,
            None => ep.peer.get().unwrap_or_default(),
        };
        let port = self.assign(files, 0)?;
        let ns = &mut files.unix;
        let mut sent = bytes.len();
        if dest != 0 {
            let target = ns.ports.iter().filter_map(Weak::upgrade).find(|s| {
                s.netlink().protocol == ep.protocol
                    && s.port() == dest
                    && s.netlink().peer.get().is_none_or(|(p, _)| p == port)
            });
            if let Some(target) = &target {
                match target.deliver(port, group, ids, &bytes) {
                    Err(105) => {
                        *wait = Some(target.notify.clone());
                        return Err(11);
                    }
                    result => sent = result?,
                }
            }
            if group != 0 {
                broadcast(&ns.ports, ep.protocol, port, dest, group, ids, &bytes)
            }
            if target.is_none() {
                return Err(111);
            }
        } else {
            if group != 0 {
                broadcast(&ns.ports, ep.protocol, port, 0, group, ids, &bytes)
            }
            let mut replies = if ep.protocol == UEVENT {
                netlink::uevent::requests(
                    &bytes,
                    port,
                    ep.opener_admin && process::sys_admin(),
                    ep.enabled(10),
                    ep.enabled(11),
                    &mut ns.sequence,
                    |event| broadcast(&ns.ports, UEVENT, 0, 0, 1, ids, &event),
                )
                .map_err(|e| e.0)?
            } else {
                let room = self
                    .with_data(|d, s| d.buffer_size(s, true))
                    .min(crate::arena::metadata_room() / 2);
                let mut replies = NETWORK.replies(&bytes, port, room).map_err(|e| e.0)?;
                for packet in &mut replies {
                    *packet = netlink::capped_ack(core::mem::take(packet), ep.enabled(10));
                }
                replies
            };
            replies.retain_mut(|packet| {
                packet.truncate(ep.keep(packet));
                !packet.is_empty()
            });
            if !replies.is_empty() {
                self.with_data(|d, s| {
                    d.netlink_datagrams(s, replies, [0; 3], || {
                        Some(Origin::Netlink(netlink::KERNEL_ADDRESS))
                    })
                })
                .map_err(|e| e.0)?;
                self.notify.wake()
            }
        }
        Ok(sent as u64)
    }
}
