// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux IPv4 ip_mreq_source/ip_msfilter and the protocol-independent
//! group_req, group_source_req and group_filter layouts on 64-bit guests.
use super::*;

const STORAGE: usize = 128;
const GROUP: usize = 8 + STORAGE;
const IP_GROUP: usize = 8;
const MAX_MEMBERSHIPS: usize = 20;
fn source_limit(group: IpAddr) -> usize {
    if group.is_ipv4() {
        10
    } else {
        64
    }
}

pub(super) struct Membership {
    pub(super) filter: Filter,
    // getsockopt returns the input order. The link consumes set semantics.
    order: Vec<IpAddr>,
}
pub(super) enum Action {
    Join,
    Leave,
    Source {
        mode: Mode,
        add: bool,
        address: IpAddr,
    },
    Replace(Mode, Vec<IpAddr>),
}
impl Action {
    fn apply(self, old: Option<&Membership>, group: IpAddr) -> Result<Option<Membership>> {
        use Mode::{Exclude, Include};
        let (mode, order) = match self {
            Self::Join if old.is_some() => return Err(NetError(98)),
            Self::Join => (Exclude, Vec::new()),
            Self::Leave if old.is_none() => return Err(NetError(99)),
            Self::Leave => return Ok(None),
            Self::Replace(Include, order) if order.is_empty() => {
                old.ok_or(NetError(99))?;
                return Ok(None);
            }
            Self::Replace(mode, order) => {
                old.ok_or(NetError(22))?;
                (mode, order)
            }
            Self::Source { mode, add, address } => {
                let mut order = match old {
                    Some(m) if m.filter.mode != mode && !m.order.is_empty() => {
                        return Err(NetError(22))
                    }
                    Some(m) => m.order.clone(),
                    None if add && mode == Include => Vec::new(),
                    None => return Err(NetError(22)),
                };
                let at = order.iter().position(|a| *a == address);
                if add {
                    if at.is_some() {
                        return Err(NetError(99));
                    }
                    if order.len() >= source_limit(group) {
                        return Err(NetError(105));
                    }
                    order.push(address);
                } else {
                    order.remove(at.ok_or(NetError(99))?);
                    if mode == Include && order.is_empty() {
                        return Ok(None);
                    }
                }
                (mode, order)
            }
        };
        let filter = Filter {
            mode,
            sources: order.iter().copied().collect(),
        };
        filter
            .validate_with_policy(group, SsmPolicy::AllowAnySource)
            .map_err(|_| NetError(22))?;
        Ok(Some(Membership { filter, order }))
    }
}

fn word(data: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        data.get(offset..offset + 4)
            .ok_or(NetError(22))?
            .try_into()
            .unwrap(),
    ))
}
fn ipv4(data: &[u8]) -> IpAddr {
    Ipv4Addr::from(<[u8; 4]>::try_from(&data[..4]).unwrap()).into()
}
fn sockaddr(data: &[u8], v6: bool) -> Result<IpAddr> {
    let af = u16::from_le_bytes([data[0], data[1]]);
    match (af, v6) {
        (2, false) => Ok(ipv4(&data[4..])),
        (10, true) => Ok(Ipv6Addr::from(<[u8; 16]>::try_from(&data[8..24]).unwrap()).into()),
        _ => Err(NetError(99)),
    }
}
fn write_address(slot: &mut [u8], ip: IpAddr) {
    match ip {
        IpAddr::V4(a) if slot.len() == 4 => slot.copy_from_slice(&a.octets()),
        IpAddr::V4(a) => {
            slot[..2].copy_from_slice(&2u16.to_le_bytes());
            slot[4..8].copy_from_slice(&a.octets());
        }
        IpAddr::V6(a) => {
            slot[..2].copy_from_slice(&10u16.to_le_bytes());
            slot[8..24].copy_from_slice(&a.octets());
        }
    }
}
struct Request {
    group: IpAddr,
    index: u32,
    offset: usize,
    width: usize,
}
impl Request {
    fn parse(socket: &Socket, level: u32, name: u32, data: &[u8]) -> Result<Self> {
        let v6 = level == 41;
        let (group, index, local, offset, width) = if name >= 42 {
            let head = data.get(..GROUP).ok_or(NetError(22))?;
            let ip = sockaddr(&head[8..], v6).map_err(|e| {
                if !v6 && matches!(name, 42 | 45) {
                    NetError(22)
                } else {
                    e
                }
            })?;
            let unspecified = if v6 {
                Ipv6Addr::UNSPECIFIED.into()
            } else {
                IpAddr::V4(Ipv4Addr::UNSPECIFIED)
            };
            (ip, word(head, 0)?, unspecified, GROUP, STORAGE)
        } else {
            let head = data.get(..IP_GROUP).ok_or(NetError(22))?;
            (ipv4(head), 0, ipv4(&head[4..]), IP_GROUP, 4)
        };
        if !group.is_multicast() {
            return Err(NetError(22));
        }
        let index = if index != 0 {
            let view = socket.network.0.routing.get().ok_or(NetError(95))?;
            view.graph.read().unwrap().device(view.namespace, index)?;
            index
        } else if v6 && name == 45 {
            0
        } else {
            socket
                .group_link(0, local, group)
                .map_err(|e| {
                    if matches!(e.0, 99 | 101) {
                        NetError(19)
                    } else {
                        e
                    }
                })?
                .0
                .index
        };
        Ok(Self {
            group,
            index,
            offset,
            width,
        })
    }
    fn source(&self, bytes: &[u8]) -> Result<IpAddr> {
        let b = bytes.get(..self.width).ok_or(NetError(22))?;
        if self.width == 4 {
            Ok(ipv4(b))
        } else {
            sockaddr(b, self.group.is_ipv6())
        }
    }
    fn action(&self, name: u32, data: &[u8]) -> Result<Action> {
        if matches!(name, 42 | 45) {
            return Ok(if name == 42 {
                Action::Join
            } else {
                Action::Leave
            });
        }
        let tail = &data[self.offset..];
        if matches!(name, 41 | 48) {
            let mode = match word(tail, 0)? {
                0 => Mode::Exclude,
                1 => Mode::Include,
                _ => return Err(NetError(22)),
            };
            let n = word(tail, 4)? as usize;
            if n > source_limit(self.group) {
                return Err(NetError(105));
            }
            let list = tail.get(8..8 + n * self.width).ok_or(NetError(22))?;
            let order = list
                .chunks_exact(self.width)
                .map(|v| self.source(v))
                .collect::<Result<Vec<_>>>()?;
            return Ok(Action::Replace(mode, order));
        }
        let (mode, add) = match name {
            37 | 44 => (Mode::Exclude, false),
            38 | 43 => (Mode::Exclude, true),
            39 | 46 => (Mode::Include, true),
            40 | 47 => (Mode::Include, false),
            _ => return Err(NetError(92)),
        };
        Ok(Action::Source {
            mode,
            add,
            address: self.source(tail)?,
        })
    }
}

impl Socket {
    pub(super) fn update_group(&self, group: IpAddr, index: u32, action: Action) -> Result<()> {
        let mut fabric = self.network.0.fabric.0.borrow_mut();
        let node = fabric
            .nodes
            .get_mut(&self.network.0.key)
            .ok_or(NetError(100))?;
        {
            let mut state = self.state.borrow_mut();
            let o = state.multicast.get_or_insert_with(Default::default);
            let key = if index == 0 {
                *o.groups
                    .keys()
                    .find(|(g, _)| *g == group)
                    .ok_or(NetError(99))?
            } else {
                (group, index)
            };
            let old = o.groups.get(&key);
            let replacement = action.apply(old, group)?;
            if let Some(m) = replacement {
                if old.is_none()
                    && group.is_ipv4()
                    && o.groups.keys().filter(|(ip, _)| ip.is_ipv4()).count() >= MAX_MEMBERSHIPS
                {
                    return Err(NetError(105));
                }
                o.groups.insert(key, m);
            } else {
                o.groups.remove(&key);
            }
        }
        node.multicast.dirty = true;
        fabric.tick();
        Ok(())
    }
    pub(in crate::virtualnet) fn source_membership(
        &self,
        level: u32,
        name: u32,
        data: &[u8],
    ) -> Result<()> {
        let req = Request::parse(self, level, name, data)?;
        self.update_group(req.group, req.index, req.action(name, data)?)
    }
    pub(crate) fn multicast_filter(&self, level: u32, name: u32, query: &[u8]) -> Result<Vec<u8>> {
        if !(self.kind == 2 || self.raw_udp())
            || !matches!((level, name), (0, 41 | 48) | (41, 48))
            || level == 41 && self.family != 10
        {
            return Err(NetError(92));
        }
        let req = Request::parse(self, level, name, query)?;
        let cap = word(query, req.offset + 4)? as usize;
        let state = self.state.borrow();
        let sub = state
            .multicast
            .as_ref()
            .and_then(|o| o.groups.get(&(req.group, req.index)))
            .ok_or(NetError(99))?;
        let n = sub.order.len();
        let mut out = query[..req.offset].to_vec();
        out.extend(u32::from(sub.filter.mode == Mode::Include).to_le_bytes());
        out.extend((n as u32).to_le_bytes());
        let header = out.len();
        out.resize(header + req.width * n.min(cap), 0);
        for (slot, &a) in out[header..].chunks_exact_mut(req.width).zip(&sub.order) {
            write_address(slot, a);
        }
        Ok(out)
    }
}
