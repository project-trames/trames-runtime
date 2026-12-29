use super::{Driver, Link, Policy, Progress, Query, Router, table::View};
use crate::{
    device::{Device, Packet, PacketMeta},
    iface::{Context, Fragments},
    time::Instant,
    wire::ip::IpPacket,
};
use alloc::{boxed::Box, collections::VecDeque, vec::Vec};
use core::net::IpAddr;

#[derive(Clone, Copy)]
enum Origin {
    Local,
    Transit(u32),
    Diagnostic(u32),
}
pub(super) struct Pending {
    packet: Packet,
    origin: Origin,
    // At most one active fragment cursor per queue. Only the first
    // unwritten part needs its own buffer when the driver stalls.
    tail: Option<Box<Fragments>>,
}
impl Pending {
    fn new(packet: Packet, origin: Origin) -> Self {
        Self {
            packet,
            origin,
            tail: None,
        }
    }
    pub fn transit(packet: Packet, index: u32) -> Self {
        Self::new(packet, Origin::Transit(index))
    }
    pub fn diagnostic(packet: Packet, index: u32) -> Self {
        Self::new(packet, Origin::Diagnostic(index))
    }
    pub fn ingress(&self) -> Option<u32> {
        match self.origin {
            Origin::Local => None,
            Origin::Transit(i) | Origin::Diagnostic(i) => Some(i),
        }
    }
    fn next(&mut self) -> bool {
        let Some(tail) = &mut self.tail else {
            return false;
        };
        if tail.done() {
            return false;
        }
        let (bytes, meta, _) = tail.next();
        self.packet = (bytes, meta);
        true
    }
    fn split(&mut self, mtu: usize, id: u32) -> bool {
        // A route shrink in the middle of a split must never replay the
        // emitted prefix or discard an older cursor to start a nested one.
        if self.tail.is_some() || self.packet.1.dont_fragment {
            return false;
        }
        let bytes = core::mem::take(&mut self.packet.0);
        let meta = self.packet.1;
        self.tail = if bytes[0] >> 4 == 4 {
            Fragments::forward_v4(bytes, meta, mtu)
        } else if matches!(self.origin, Origin::Local) {
            Fragments::new(bytes, meta, mtu, id)
        } else {
            None
        }
        .map(Box::new);
        self.next()
    }
}

// Present only local input to the transport engine. The endpoint does not
// negotiate offloads, so transit and final output are ordinary IP packets.
struct Endpoint<'a, D> {
    id: u32,
    metric: u32,
    device: &'a D,
    rx: &'a mut VecDeque<Packet>,
    tx: &'a mut VecDeque<Pending>,
    capacity: usize,
    policy: &'a Policy,
}
impl<D: Driver> Device for Endpoint<'_, D> {
    fn mtu(&self) -> usize {
        self.device.mtu()
    }
    fn ipv6_mtu(&self) -> usize {
        self.device.ipv6_mtu()
    }
    fn local_route(
        &self,
        cx: &Context,
        src: Option<IpAddr>,
        dst: IpAddr,
        mark: u32,
    ) -> Option<super::Path> {
        let q = Query {
            source: src,
            ..Query::new(dst).on(self.id).marked(mark)
        };
        let view = View {
            index: self.id,
            metric: self.metric,
            cx,
            device: self.device,
        };
        self.policy.lookup(cx.now, q, core::iter::once(view)).ok()
    }
    fn receive(&mut self) -> Option<Packet> {
        self.rx.pop_front()
    }
    fn transmit(&mut self, bytes: Vec<u8>, meta: PacketMeta) -> Result<(), Vec<u8>> {
        if self.tx.len() >= self.capacity {
            return Err(bytes);
        }
        self.tx
            .push_back(Pending::new((bytes, meta), Origin::Local));
        Ok(())
    }
}

impl<D: Driver> Link<'_, D> {
    fn deadline(&mut self, now: Instant) -> Option<Instant> {
        if !self.up {
            return None;
        }
        if self.more || !self.blocked && self.pending() != 0 {
            return Some(now);
        }
        let driver = self.device.deadline();
        if self.stalled && self.blocked {
            return driver;
        }
        if !self.input.is_empty() {
            return Some(now);
        }
        self.interface
            .poll_at(now, &mut self.sockets)
            .into_iter()
            .chain(driver)
            .min()
    }
    fn work(
        &mut self,
        now: Instant,
        id: u32,
        policy: &Policy,
        capacity: usize,
        progress: &mut Progress,
    ) {
        let mut adapter = Endpoint {
            id,
            metric: self.metric,
            device: &self.device,
            rx: &mut self.input,
            tx: &mut self.local,
            capacity,
            policy,
        };
        let p = self.interface.poll(now, &mut adapter, &mut self.sockets);
        self.stalled = p.blocked;
        self.more |= p.budget_exhausted;
        progress.udp_pressure |= p.udp_pressure;
    }
    fn queue(&mut self, transit: bool) -> &mut VecDeque<Pending> {
        if transit {
            &mut self.transit
        } else {
            &mut self.local
        }
    }
}

impl<D: Driver> Router<'_, D> {
    /// Earliest driver, transport or route deadline. A blocked driver
    /// waits for writable readiness without concealing another link's timers.
    pub fn poll_at(&mut self, now: Instant) -> Option<Instant> {
        self.links
            .values_mut()
            .filter_map(|l| l.deadline(now))
            .chain(self.policy.deadline())
            .min()
    }

    /// Process bounded work per link, rotating ingress order so a busy
    /// sender cannot monopolize the last slot on a shared egress.
    pub fn poll(&mut self, now: Instant) -> Progress {
        self.advance(now);
        let mut progress = Progress::default();
        let n = self.indices.len();
        if n == 0 {
            return progress;
        }
        for i in 0..n {
            let id = self.indices[(self.cursor + i) % n];
            let link = self.links.get_mut(&id).unwrap();
            if !link.up {
                continue;
            }
            link.more = false;
            link.blocked = false;
            for k in 0..self.batch {
                let Some((p, group)) = self.links.get_mut(&id).unwrap().device.receive_ip() else {
                    break;
                };
                progress.received += 1;
                progress.forwarded += usize::from(self.ingest(now, id, p, group));
                if k + 1 == self.batch {
                    self.links.get_mut(&id).unwrap().more = true;
                }
            }
        }
        self.cursor = (self.cursor + 1) % n;
        for i in 0..n {
            let id = self.indices[i];
            let l = self.links.get_mut(&id).unwrap();
            if !l.up {
                continue;
            }
            l.work(now, id, &self.policy, self.capacity, &mut progress);
            for _ in 0..self.batch {
                let l = self.links.get_mut(&id).unwrap();
                let transit = l.local.is_empty() || l.prefer_transit && !l.transit.is_empty();
                let Some(mut pending) = l.queue(transit).pop_front() else {
                    break;
                };
                let Some((next, mtu)) = self.resolve(now, id, &pending) else {
                    let l = self.links.get_mut(&id).unwrap();
                    if transit {
                        l.stats.stale_drops += 1;
                    } else {
                        l.stats.no_route += 1;
                    }
                    continue;
                };
                let l = self.links.get_mut(&id).unwrap();
                if pending.packet.0.len() > mtu
                    && !pending.split(mtu, l.interface.next_fragment_id())
                {
                    l.stats.too_big += 1;
                    continue;
                }
                let bytes = core::mem::take(&mut pending.packet.0);
                let mut meta = pending.packet.1;
                if !transit && l.owns(next) {
                    meta.ingress_index = id;
                    if l.input.len() < self.capacity {
                        l.input.push_back((bytes, meta));
                        l.more = true;
                    } else {
                        l.stats.queue_drops += 1;
                    }
                } else if let Err(bytes) = l.device.transmit_via(bytes, meta, next) {
                    pending.packet.0 = bytes;
                    l.queue(transit).push_front(pending);
                    l.prefer_transit = transit;
                    l.blocked = true;
                    break;
                } else {
                    progress.transmitted += 1;
                    l.stats.transmitted += 1;
                }
                l.prefer_transit = !transit;
                if pending.next() {
                    l.queue(transit).push_front(pending);
                }
            }
            let l = &self.links[&id];
            progress.blocked |= l.blocked;
            progress.budget_exhausted |= l.more || !l.blocked && (l.pending() != 0 || l.stalled);
        }
        progress
    }

    // Revalidate a blocked packet against live policy. Never migrate a
    // prepared packet or a suffix of a fragment train across links.
    fn resolve(&self, now: Instant, id: u32, pending: &Pending) -> Option<(IpAddr, usize)> {
        let (bytes, meta) = &pending.packet;
        let p = IpPacket::parse(bytes).ok()?;
        let h = p.header;
        if bytes.len() != p.prefix.len() + p.payload.len() || !p.valid_checksum() {
            return None;
        }
        let dst = h.destination;
        let mut q = Query::new(dst).from(h.source).marked(meta.mark);
        match pending.origin {
            Origin::Transit(input) => {
                if !self.links.get(&input)?.forwarding.permits(dst)
                    || self.links[&id].broadcast(dst)
                    || self
                        .links
                        .values()
                        .any(|l| l.up && (l.owns(dst) || l.owns(h.source)))
                {
                    return None;
                }
                q.ingress = Some(input);
            }
            Origin::Local => {
                // Before DAD, MLD may use the unspecified address.
                #[cfg(feature = "multicast")]
                if dst.is_multicast()
                    && h.source.is_unspecified()
                    && crate::wire::multicast::parse(bytes).is_ok()
                {
                    let d = &self.links[&id].device;
                    return Some((dst, if dst.is_ipv6() { d.ipv6_mtu() } else { d.mtu() }));
                }
                q.output = Some(id);
            }
            Origin::Diagnostic(_) => {}
        }
        let path = self.lookup(now, q).ok()?;
        (path.index == id).then_some((path.next_hop, path.mtu))
    }
}
