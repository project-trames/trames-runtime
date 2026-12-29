//! The SYN path compares one representative per distinct binding and
//! reuse-port rank. A large backlog no longer requires visiting each slot.
use super::*;
use crate::socket::{affinity, tcp};
use core::{
    cmp::Reverse,
    net::{IpAddr, SocketAddr},
};

// Same matching and affinity parameters as the receive demultiplexer.
// Filters still run only after a slot is selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Class {
    address: Option<IpAddr>,
    specific: bool,
    device: u32,
    rank: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Occupied,
    Pending(Reverse<(Instant, u64)>),
    Idle,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Membership(Class, Status);
impl Membership {
    pub(super) fn new(s: &tcp::Socket) -> Self {
        let class = Class {
            address: s.listen_endpoint().addr,
            specific: s.specific,
            device: s.device,
            rank: s.rank,
        };
        let state = if s.is_listening() {
            Status::Idle
        } else if let Some(age) = s.passive_since() {
            Status::Pending(Reverse(age))
        } else {
            Status::Occupied
        };
        Self(class, state)
    }
}

#[derive(Default)]
pub(super) struct Port {
    slots: BTreeMap<SocketHandle, Membership>,
    classes: BTreeMap<Class, BTreeSet<(Status, SocketHandle)>>,
}
impl Port {
    fn unlink(&mut self, h: SocketHandle, Membership(class, status): Membership) {
        let group = self.classes.get_mut(&class).unwrap();
        group.remove(&(status, h));
        if group.is_empty() {
            self.classes.remove(&class);
        }
    }
    pub(super) fn update(&mut self, h: SocketHandle, member: Membership) {
        if let Some(old) = self.slots.insert(h, member) {
            if old == member {
                return;
            }
            self.unlink(h, old);
        }
        self.classes
            .entry(member.0)
            .or_default()
            .insert((member.1, h));
    }
    fn best(&self) -> impl Iterator<Item = SocketHandle> + '_ {
        self.classes
            .values()
            .filter_map(|g| g.last().map(|&(_, h)| h))
    }
}

impl SocketSet<'_> {
    pub(super) fn remove_listener(&mut self, port: u16, h: SocketHandle) {
        let slots = self.listeners.get_mut(&port).unwrap();
        let old = slots.slots.remove(&h).unwrap();
        slots.unlink(h, old);
        if slots.slots.is_empty() {
            self.listeners.remove(&port);
        }
    }
    pub(in crate::iface) fn listener_members(
        &self,
        port: u16,
    ) -> impl Iterator<Item = SocketHandle> + '_ {
        self.listeners
            .get(&port)
            .into_iter()
            .flat_map(|p| p.slots.keys().copied())
    }
    // Sharing the SYN cookie scope changes neither binding nor work.
    pub(in crate::iface) fn for_each_listener(
        &mut self,
        port: u16,
        mut visit: impl FnMut(&mut tcp::Socket),
    ) {
        if let Some(p) = self.listeners.get(&port) {
            for h in p.slots.keys() {
                if let Socket::Tcp(s) = &mut self.slots[h.0].0.as_mut().unwrap().socket {
                    visit(s);
                }
            }
        }
    }
    pub(in crate::iface) fn listener(
        &self,
        local: SocketAddr,
        peer: SocketAddr,
        device: u32,
        cookies: bool,
        cookie_ack: bool,
    ) -> Option<(bool, SocketHandle)> {
        let groups = self.listeners.get(&local.port())?;
        // Include occupied slots so a saturated specific listener still
        // takes priority over an available wildcard listener. A cookie
        // returns to the same member even when another gains an idle slot.
        self.rank_listener(groups.best(), local, peer, device, cookies, cookie_ack)
    }
    fn rank_listener(
        &self,
        candidates: impl Iterator<Item = SocketHandle>,
        local: SocketAddr,
        peer: SocketAddr,
        device: u32,
        cookies: bool,
        cookie_ack: bool,
    ) -> Option<(bool, SocketHandle)> {
        candidates
            .filter_map(|h| {
                let s = self.get::<tcp::Socket>(h);
                if !s.accepts_device(device) || !s.listens_on_address(local.ip()) {
                    return None;
                }
                let idle = s.is_listening();
                let passive = s.passive_since();
                let hash = affinity(peer, local, s.rank);
                // Slot order breaks ties exactly as a full scan in handle order.
                Some((
                    s.specific,
                    s.device != 0,
                    idle || passive.is_some(),
                    idle && !cookie_ack,
                    cookies.then_some(hash),
                    idle,
                    passive.map(Reverse),
                    hash,
                    h,
                ))
            })
            .max()
            .map(|(_, _, available, _, _, _, _, _, h)| (available, h))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        iface::{Config, Interface},
        wire::transport::{SYN, Tcp},
    };

    #[test]
    fn index_matches_full_scan_across_binding_changes_and_saturation() {
        let mut iface = Interface::new(Config::default(), Instant::ZERO);
        let mut table = SocketSet::new(Vec::new());
        let mut slots = Vec::new();
        let addresses = [
            "0.0.0.0:80",
            "127.0.0.1:80",
            "192.0.2.1:80",
            "[::]:80",
            "[2001:db8::1]:80",
        ];
        for addr in addresses {
            let local: SocketAddr = addr.parse().unwrap();
            for device in [0, 2] {
                for rank in [1, 9] {
                    for _ in 0..5 {
                        let mut s = tcp::Socket::new(4096, 4096);
                        s.set_bind_priority(device, rank, !local.ip().is_unspecified());
                        s.listen_queued(local, 5).unwrap();
                        slots.push(table.add(s));
                    }
                }
            }
        }
        let check = |set: &mut SocketSet<'_>| {
            set.reconcile(Instant::ZERO);
            for name in [
                "127.0.0.2:80",
                "192.0.2.1:80",
                "192.0.2.7:80",
                "[2001:db8::1]:80",
                "[2001:db8::7]:80",
            ] {
                let local: SocketAddr = name.parse().unwrap();
                for device in [0, 1, 2] {
                    for port in [3211, 3215, 3261] {
                        let peer = SocketAddr::new(local.ip(), port);
                        for (cookies, ack) in [(false, false), (true, false), (true, true)] {
                            let all = set.iter().filter_map(|(h, s)| match s {
                                Socket::Tcp(s)
                                    if s.is_listening()
                                        || s.queued
                                        || s.passive_since().is_some() =>
                                {
                                    Some(h)
                                }
                                _ => None,
                            });
                            let expected =
                                set.rank_listener(all, local, peer, device, cookies, ack);
                            assert_eq!(set.listener(local, peer, device, cookies, ack), expected);
                        }
                    }
                }
            }
        };
        check(&mut table);
        for (i, &h) in slots.iter().enumerate() {
            let s = table.get_mut::<tcp::Socket>(h);
            let local = SocketAddr::new(s.listen_endpoint().addr.unwrap(), 80);
            let peer = SocketAddr::new(local.ip(), 5000 + i as u16);
            let syn = Tcp {
                flags: SYN,
                seq: i as u32,
                ..Default::default()
            };
            s.input(iface.context(), local, peer, syn, &[], 0);
            if i % 2 == 0 {
                s.set_bind_priority(2, 9, true);
            }
            if i % 9 == 0 {
                check(&mut table);
            }
        }
        check(&mut table);
        for (i, &h) in slots.iter().enumerate() {
            if i % 3 == 0 {
                table.remove(h);
            } else {
                table.get_mut::<tcp::Socket>(h).abort();
            }
            if i % 11 == 0 {
                check(&mut table);
            }
        }
        check(&mut table);
        assert_eq!(table.listener_members(80).count(), table.len());
    }
}
