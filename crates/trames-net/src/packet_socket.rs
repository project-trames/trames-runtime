// SPDX-License-Identifier: GPL-3.0-or-later
//! AF_PACKET on guest-owned IP-fabric links. Native host sockets are not taps.
use crate::*;
use alloc::{collections::VecDeque, sync::Weak};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use trames_shared::{collections::CatalogMap, state::Catalog, Custody, IoSignal, IoSubscription};

#[derive(Default)]
pub(crate) struct Hub {
    active: AtomicBool,
    block_rings: AtomicUsize,
    sockets: Catalog<CatalogMap<usize, Weak<Receiver>>>,
}
impl Hub {
    // Registration never owns a socket or a namespace. Pin the current
    // receivers, then retire blocks and run filters outside the catalog.
    fn listeners(&self) -> Vec<Arc<Receiver>> {
        self.sockets
            .inspect(|s| s.values().filter_map(Weak::upgrade).collect())
    }
    fn register(&self, receiver: &Arc<Receiver>) {
        let weak = Arc::downgrade(receiver);
        self.sockets.edit_and_publish(
            |s| {
                s.insert(weak.as_ptr().addr(), weak.clone());
            },
            |_| self.active.store(true, Relaxed),
        );
    }
    fn unregister(&self, receiver: &Arc<Receiver>) {
        let key = Arc::as_ptr(receiver).addr();
        self.sockets.edit_and_publish(
            |s| {
                s.remove(&key);
            },
            |s| self.active.store(!s.is_empty(), Relaxed),
        );
    }
    pub fn block_delay(&self) -> Option<Duration> {
        if self.block_rings.load(Relaxed) == 0 {
            return None;
        }
        self.listeners()
            .into_iter()
            .filter_map(|r| r.state_guard().ring.as_ref()?.block_deadline())
            .min()
            .map(|d| d.saturating_duration_since(trames_shared::time::Instant::now()))
    }
    pub fn retire_blocks(&self, wakes: &mut Vec<Arc<trames_shared::Readiness>>) {
        if self.block_rings.load(Relaxed) == 0 {
            return;
        }
        let now = trames_shared::time::Instant::now();
        for r in self.listeners() {
            let mut s = r.state_guard();
            let losing = s.dropped != 0;
            if s.ring
                .as_mut()
                .is_some_and(|ring| ring.retire_due(now, losing))
            {
                r.epoch.fetch_add(1, Relaxed);
                wakes.push(r.readiness.clone());
            }
        }
    }
    pub fn link_wakes(&self, wakes: &mut Vec<Arc<trames_shared::Readiness>>) {
        wakes.extend(self.listeners().into_iter().map(|r| r.readiness.clone()));
    }
    pub fn active(&self) -> bool {
        self.active.load(Relaxed)
    }
    pub fn observe(
        &self,
        device: &Device,
        macs: [[u8; 6]; 2],
        packet: &[u8],
        outgoing: bool,
        wakes: &mut Vec<Arc<trames_shared::Readiness>>,
    ) {
        if !self.active() {
            return;
        }
        let protocol = match packet.first().map(|b| b >> 4) {
            Some(4) => 0x0800,
            Some(6) => 0x86dd,
            _ => return,
        };
        self.observe_wire(
            device,
            &crate::ethernet::Frame::build(macs[0], macs[1], protocol, packet),
            outgoing,
            wakes,
        );
    }
    pub fn observe_wire(
        &self,
        device: &Device,
        frame: &crate::ethernet::Frame,
        outgoing: bool,
        wakes: &mut Vec<Arc<trames_shared::Readiness>>,
    ) {
        self.observe_wire_except(device, frame, outgoing, None, wakes);
    }
    pub(crate) fn observe_wire_except(
        &self,
        device: &Device,
        frame: &crate::ethernet::Frame,
        outgoing: bool,
        sender: Option<&Receiver>,
        wakes: &mut Vec<Arc<trames_shared::Readiness>>,
    ) {
        if !self.active() {
            return;
        }
        let protocol = frame.outer_protocol();
        let kind = if outgoing {
            4
        } else {
            frame.ingress_type(frame.destination() == device.mac) as u8
        };
        for socket in self.listeners() {
            if sender.is_some_and(|r| core::ptr::eq(r, Arc::as_ptr(&socket))) {
                continue;
            }
            let mut state = socket.state_guard();
            if state.protocol == 0
                || state.protocol != 3 && state.protocol != protocol
                || state.index != 0 && state.index != device.index
                || outgoing
                    && (state.ignore_outgoing
                        || device.kind == DeviceKind::Loopback && state.protocol != 3)
                || kind == 3
                    // A veth peer receives every frame transmitted to it, including
                    // OTHERHOST. Only local IP delivery filters on the destination.
                    && !matches!(device.kind, DeviceKind::Veth { .. })
                    && !state
                        .memberships
                        .keys()
                        .any(|(i, k, _)| *i == device.index && *k == 1)
            {
                continue;
            }
            let bytes = if device.kind == DeviceKind::Tun || socket.kind == 2 {
                &frame.0[14..]
            } else {
                &frame.0[..]
            };
            let length = state
                .filter
                .as_ref()
                .map_or(bytes.len(), |p| p.run(bytes).min(bytes.len()));
            if length == 0 {
                continue;
            }
            let mut source = address(device.index, protocol, kind, frame.source());
            if device.kind == DeviceKind::Tun {
                source[8..10].copy_from_slice(&65534u16.to_le_bytes());
                source[11] = 0;
            }
            if device.kind == DeviceKind::Loopback {
                source[8..10].copy_from_slice(&772u16.to_le_bytes());
            }
            // Charge the queue entry as well as the captured bytes. A short
            // snaplen must not create unaccounted metadata or hit a packet limit.
            let charge = size_of::<Queued>() + length;
            let queue_room = charge <= state.buffer.saturating_sub(state.bytes);
            let copy = state.copy_thresh != 0 && queue_room;
            let losing = state.dropped != 0;
            let mut readable = true;
            let enqueue = if let Some(ring) = &mut state.ring {
                let before = ring.published_blocks();
                let previous_deadline = ring.block_deadline();
                let delivery = ring.receive(
                    bytes,
                    length,
                    usize::from(device.kind != DeviceKind::Tun && socket.kind == 3) * 14,
                    &source,
                    copy,
                    losing,
                );
                if before.is_some() {
                    readable = before != ring.published_blocks();
                    if ring.block_deadline().is_some() && ring.block_deadline() != previous_deadline
                    {
                        wakes.push(socket.protocol_changed.clone());
                    }
                }
                match delivery {
                    crate::packet_ring::Delivery::Full => {
                        state.dropped = state.dropped.wrapping_add(1);
                        if before.is_some() && readable {
                            socket.epoch.fetch_add(1, Relaxed);
                            wakes.push(socket.readiness.clone());
                        }
                        continue;
                    }
                    crate::packet_ring::Delivery::Copied => true,
                    crate::packet_ring::Delivery::Captured => false,
                }
            } else if queue_room {
                true
            } else {
                state.dropped = state.dropped.wrapping_add(1);
                continue;
            };
            state.packets = state.packets.wrapping_add(1);
            if enqueue {
                state.bytes += charge;
                let stamp = trames_shared::time::unix_nanos();
                state
                    .queue
                    .push_back((bytes[..length].to_vec(), source, stamp));
            }
            if readable {
                socket.epoch.fetch_add(1, Relaxed);
                wakes.push(socket.readiness.clone());
            }
        }
    }
}
type Queued = (Vec<u8>, [u8; 20], u64);

pub(super) struct State {
    memberships: alloc::collections::BTreeMap<(u32, u16, [u8; 6]), u32>,
    index: u32,
    protocol: u16,
    queue: VecDeque<Queued>,
    last_packet_ns: Option<u64>,
    bytes: usize,
    buffer: usize,
    send_buffer: usize,
    linger: Option<Duration>,
    filter: Option<crate::socket_filter::Program>,
    locked: bool,
    ignore_outgoing: bool,
    ring: Option<crate::packet_ring::Ring>,
    version: u32,
    reserve: u32,
    copy_thresh: i32,
    packets: u32,
    dropped: u32,
}
pub(crate) struct Receiver {
    hub: Arc<Hub>,
    kind: u32,
    state: Custody<State>,
    epoch: AtomicU64,
    readiness: Arc<trames_shared::Readiness>,
    protocol_changed: Arc<trames_shared::Readiness>,
}
impl Receiver {
    // Packet taps, ring mappings and block retirement can reach the same
    // receiver outside the socket syscall. Reserve it after the fabric,
    // before any effect. A miss releases both earlier admissions on return.
    pub(super) fn admit_on(
        &self,
        signal: &Arc<IoSignal>,
    ) -> core::result::Result<trames_shared::Admission<State>, IoSubscription> {
        self.state.admit_on(signal)
    }

    // A task already owns admission. A synchronous observer holds only this
    // receiver's state, never across a graph lookup, callback or wait.
    fn state_guard(&self) -> trames_shared::CustodyWrite<'_, State> {
        self.state.borrow_mut_control()
    }
}
pub(super) struct Socket {
    namespace: Arc<netlink::Namespace>,
    kind: u32,
    receiver: Arc<Receiver>,
}
impl core::ops::Deref for Socket {
    type Target = Receiver;
    fn deref(&self) -> &Receiver {
        &self.receiver
    }
}
pub(crate) fn address(index: u32, protocol: u16, kind: u8, mac: [u8; 6]) -> [u8; 20] {
    let mut a = [0; 20];
    a[..2].copy_from_slice(&17u16.to_le_bytes());
    a[2..4].copy_from_slice(&protocol.to_be_bytes());
    a[4..8].copy_from_slice(&index.to_le_bytes());
    a[8..10].copy_from_slice(&1u16.to_le_bytes());
    a[10] = kind;
    a[11] = 6;
    a[12..18].copy_from_slice(&mac);
    a
}
fn decode(a: &[u8]) -> Result<(u32, u16)> {
    if a.len() < 20 {
        return Err(NetError(22));
    }
    if a[..2] != 17u16.to_le_bytes() {
        return Err(NetError(97));
    }
    let index = i32::from_le_bytes(a[4..8].try_into().unwrap());
    if index < 0 {
        return Err(NetError(22));
    }
    Ok((
        index as u32,
        u16::from_be_bytes(a[2..4].try_into().unwrap()),
    ))
}
impl Socket {
    pub fn new(namespace: Arc<netlink::Namespace>, kind: u32, protocol: u32) -> Result<Arc<Self>> {
        let protocol = crate::admission::packet(kind, protocol)?;
        namespace.root_stack()?;
        let hub = namespace.graph.read().unwrap().packet_hub(namespace.id());
        let protocol_changed = namespace.fabric.changed.clone();
        let socket = Arc::new(Self {
            namespace,
            kind,
            receiver: Arc::new(Receiver {
                hub: hub.clone(),
                kind,
                epoch: AtomicU64::new(0),
                state: Custody::new(State {
                    memberships: Default::default(),
                    index: 0,
                    protocol,
                    queue: VecDeque::new(),
                    last_packet_ns: None,
                    bytes: 0,
                    buffer: MAX_BUFFER,
                    send_buffer: MAX_BUFFER,
                    linger: None,
                    filter: None,
                    locked: false,
                    ignore_outgoing: false,
                    ring: None,
                    version: 0,
                    reserve: 0,
                    copy_thresh: 0,
                    packets: 0,
                    dropped: 0,
                }),
                readiness: Arc::default(),
                protocol_changed,
            }),
        });
        hub.register(&socket.receiver);
        Ok(socket)
    }
    pub fn bind_bytes(&self, a: &[u8]) -> Result<()> {
        let (index, protocol) = decode(a)?;
        if index != 0 {
            let d = self
                .namespace
                .graph
                .read()
                .unwrap()
                .device(self.namespace.id(), index)?;
            if d.kind == DeviceKind::Direct {
                return Err(NetError(95));
            }
        }
        let mut s = self.state_guard();
        s.index = index;
        if protocol != 0 {
            s.protocol = protocol;
        }
        Ok(())
    }
    pub fn local_bytes(&self) -> Result<Vec<u8>> {
        let (index, protocol) = {
            let s = self.state_guard();
            (s.index, s.protocol)
        };
        let d = self
            .namespace
            .graph
            .read()
            .unwrap()
            .device(self.namespace.id(), index)
            .ok();
        let mut a = address(index, protocol, 0, d.as_ref().map_or([0; 6], |d| d.mac));
        match d.map(|d| d.kind) {
            Some(DeviceKind::Loopback) => a[8..10].copy_from_slice(&772u16.to_le_bytes()),
            Some(DeviceKind::Tun) => {
                a[8..10].copy_from_slice(&65534u16.to_le_bytes());
                a[11] = 0;
            }
            None => {
                a[8..10].fill(0);
                a[11] = 0;
            }
            _ => {}
        }
        Ok(a.to_vec())
    }
    pub fn send_bytes(
        &self,
        bytes: &[u8],
        flags: u32,
        destination: Option<&[u8]>,
    ) -> Result<usize> {
        if flags & !(MSG_DONTWAIT | MSG_NOSIGNAL) != 0 {
            return Err(NetError(95));
        }
        let (index, protocol) = if let Some(a) = destination {
            decode(a)?
        } else {
            let s = self.state_guard();
            (s.index, s.protocol)
        };
        if index == 0 {
            return Err(NetError(6));
        }
        let graph = self.namespace.graph.read().unwrap();
        let ns = self.namespace.id();
        let device = graph.device(ns, index)?;
        if device.kind == DeviceKind::Tun {
            if bytes.len() > device.mtu as usize {
                return Err(NetError(90));
            }
            let mut wakes = Vec::new();
            if !device.up {
                return Err(NetError(100));
            }
            let hub = graph.packet_hub(ns);
            if hub.active() {
                let frame = crate::ethernet::Frame::build([0; 6], [0; 6], protocol, bytes);
                hub.observe_wire_except(&device, &frame, true, Some(&self.receiver), &mut wakes);
            }
            let queued = graph
                .tunnel(ns, index)
                .is_some_and(|port| port.enqueue(bytes.to_vec(), protocol, &mut wakes));
            graph.account(ns, index, bytes.len(), true, !queued);
            drop(graph);
            for source in wakes {
                source.notify_locked();
            }
            return Ok(bytes.len());
        }
        drop(graph);
        if device.kind == DeviceKind::Direct {
            return Err(NetError(95));
        }
        let frame = if self.kind == 3 {
            crate::ethernet::Frame::from_link(bytes, device.kind == DeviceKind::Loopback)?
        } else {
            let a = destination.ok_or(NetError(89))?;
            if a[11] != 6 {
                return Err(NetError(22));
            }
            crate::ethernet::Frame::build(
                device.mac,
                a[12..18].try_into().unwrap(),
                protocol,
                bytes,
            )
        };
        self.namespace
            .root_stack()?
            .inject_frame(index, frame, Some(&self.receiver))?;
        Ok(bytes.len())
    }
    pub fn last_packet_ns(&self) -> Result<u64> {
        self.state_guard().last_packet_ns.ok_or(NetError(2))
    }
    pub fn recv(&self, count: usize, flags: u32) -> Result<Received> {
        if flags & !(MSG_PEEK | MSG_TRUNC | MSG_DONTWAIT) != 0 {
            return Err(NetError(95));
        }
        self.namespace.root_stack()?.fabric().tick();
        let mut s = self.state_guard();
        let (packet, address, stamp) = s.queue.front().ok_or(NetError(11))?;
        let stamp = *stamp;
        let n = count.min(packet.len());
        let result = Received {
            netlink_address: None,
            stream_minimum: 0,
            packet_address: Some(*address),
            credentials: None,
            ip: Default::default(),
            packet_info: None,
            data: packet[..n].to_vec(),
            address: None,
            length: if flags & MSG_TRUNC != 0 {
                packet.len()
            } else {
                n
            },
            truncated: n < packet.len(),
        };
        s.last_packet_ns = Some(stamp);
        if flags & MSG_PEEK == 0 {
            s.bytes -= size_of::<Queued>() + s.queue.pop_front().unwrap().0.len();
        }
        Ok(result)
    }
    pub fn poll(&self, events: u16) -> Result<u16> {
        self.namespace.root_stack()?.fabric().tick();
        let (index, ready) = {
            let s = self.state_guard();
            (
                s.index,
                4 | if !s.queue.is_empty() || s.ring.as_ref().is_some_and(|r| r.readable()) {
                    1 | 0x40
                } else {
                    0
                },
            )
        };
        if index != 0
            && self
                .namespace
                .graph
                .read()
                .unwrap()
                .device(self.namespace.id(), index)
                .is_err()
        {
            return Ok(8);
        }
        Ok(events & ready)
    }
    pub fn wait_delay(&self) -> Option<Duration> {
        self.namespace
            .root_stack()
            .ok()
            .map(|s| s.fabric().next_wait())
    }
    pub fn poll_epoch(&self) -> [u64; 2] {
        [self.epoch.load(Relaxed), 0]
    }
    pub fn subscribe(&self, s: &Arc<trames_shared::IoSignal>) -> trames_shared::IoSubscription {
        self.readiness.subscribe(s)
    }
    pub fn set_filter(&self, bytes: Option<&[u8]>) -> Result<()> {
        let mut s = self.state_guard();
        if s.locked {
            return Err(NetError(1));
        }
        let filter = bytes.map(crate::socket_filter::Program::new).transpose()?;
        if filter.is_none() && s.filter.is_none() {
            return Err(NetError(2));
        }
        s.filter = filter;
        Ok(())
    }
    pub fn statistics(&self, capacity: usize, writable: usize) -> Result<([u8; 12], usize)> {
        let mut s = self.state_guard();
        let size = capacity.min(if s.version == 2 { 12 } else { 8 });
        if writable < size {
            return Err(NetError(14));
        }
        let mut out = [0; 12];
        out[..4].copy_from_slice(&s.packets.wrapping_add(s.dropped).to_le_bytes());
        out[4..8].copy_from_slice(&s.dropped.to_le_bytes());
        let freezes = s.ring.as_mut().map_or(0, |r| r.take_freezes());
        out[8..].copy_from_slice(&freezes.to_le_bytes());
        s.packets = 0;
        s.dropped = 0;
        Ok((out, size))
    }
    pub fn ring_source(
        &self,
        owner: Arc<dyn Send + Sync>,
        offset: u64,
        len: u64,
        shared: bool,
    ) -> Result<Arc<dyn trames_memory::PageBacking>> {
        if offset != 0 || !shared {
            return Err(NetError(22));
        }
        self.state_guard()
            .ring
            .as_ref()
            .ok_or(NetError(22))?
            .source(owner, len)
    }
    pub fn set_option_bytes(&self, level: u32, name: u32, bytes: &[u8]) -> Result<()> {
        if (level, name) == (1, 13) {
            self.state_guard().linger = crate::parse_linger(bytes)?;
            return Ok(());
        }
        if (level, name) == (263, 5) {
            let mut s = self.state_guard();
            if s.ring.as_ref().is_some_and(|r| r.mapped()) {
                return Err(NetError(16));
            }
            if s.ring.is_some() && bytes.get(4..8).is_some_and(|n| n != [0; 4]) {
                return Err(NetError(16));
            }
            let ring = crate::packet_ring::Ring::configure(bytes, s.version, s.reserve)?;
            if s.version == 2 {
                match (s.ring.is_some(), ring.is_some()) {
                    (false, true) => {
                        self.hub.block_rings.fetch_add(1, Relaxed);
                    }
                    (true, false) => {
                        self.hub.block_rings.fetch_sub(1, Relaxed);
                    }
                    _ => {}
                }
            }
            s.ring = ring;
            return Ok(());
        }
        if level == 263 && matches!(name, 1 | 2) {
            if bytes.len() < 16 {
                return Err(NetError(22));
            }
            let index = u32::from_le_bytes(bytes[..4].try_into().unwrap());
            let kind = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
            let len = u16::from_le_bytes(bytes[6..8].try_into().unwrap());
            self.namespace
                .graph
                .read()
                .unwrap()
                .device(self.namespace.id(), index)?;
            if !matches!(kind, 0..=2) || kind == 0 && len != 6 {
                return Err(NetError(22));
            }
            let key = (index, kind, bytes[8..14].try_into().unwrap());
            let mut s = self.state_guard();
            if name == 1 {
                *s.memberships.entry(key).or_default() += 1;
            } else {
                let n = s.memberships.get_mut(&key).ok_or(NetError(99))?;
                *n -= 1;
                if *n == 0 {
                    s.memberships.remove(&key);
                }
            }
            return Ok(());
        }

        if level == 1 && name == 27 {
            return self.set_filter(None);
        }
        if bytes.len() < 4 {
            return Err(NetError(22));
        }
        self.set_option(
            level,
            name,
            i32::from_le_bytes(bytes[..4].try_into().unwrap()),
        )
    }
    pub fn set_option(&self, level: u32, name: u32, value: i32) -> Result<()> {
        let mut s = self.state_guard();
        match (level, name) {
            (1, 8) => s.buffer = crate::socket_buffer_size(name, value),
            (1, 7) => s.send_buffer = crate::socket_buffer_size(name, value),
            (1, 44) if !s.locked || value != 0 => s.locked = value != 0,
            (1, 44) => return Err(NetError(1)),
            (263, 7) => s.copy_thresh = value,
            (263, 10 | 12) if s.ring.is_some() => return Err(NetError(16)),
            (263, 10) if (0..=2).contains(&value) => s.version = value as u32,
            (263, 12) if value >= 0 => s.reserve = value as u32,
            (263, 10 | 12) => return Err(NetError(22)),
            (263, 23) => s.ignore_outgoing = value != 0,
            _ => return Err(NetError(92)),
        }
        Ok(())
    }
    pub fn get_option(&self, level: u32, name: u32) -> Result<i32> {
        let s = self.state_guard();
        match (level, name) {
            (1, 3) => Ok(self.kind as i32),
            (1, 4) => Ok(0),
            (1, 8) => Ok(s.buffer as i32),
            (1, 7) => Ok(s.send_buffer as i32),
            (1, 30) => Ok(0),
            (1, 39) => Ok(17),
            (1, 44) => Ok(i32::from(s.locked)),
            (263, 7) => Ok(s.copy_thresh),
            (263, 10) => Ok(s.version as i32),
            (263, 12) => Ok(s.reserve as i32),
            (263, 23) => Ok(i32::from(s.ignore_outgoing)),
            _ => Err(NetError(92)),
        }
    }
    pub fn linger(&self) -> [u8; 8] {
        crate::linger_bytes(self.state_guard().linger)
    }
    pub fn address_size(&self) -> usize {
        20
    }
    pub fn bind(&self, _: SocketAddr) -> Result<()> {
        Err(NetError(97))
    }
    pub fn listen(&self, _: u32) -> Result<()> {
        Err(NetError(95))
    }
    pub fn connect(&self, _: SocketAddr) -> Result<()> {
        Err(NetError(95))
    }
    pub fn connect_complete(&self) -> Result<bool> {
        Err(NetError(95))
    }
    pub fn resume_connect(&self) -> Result<bool> {
        Err(NetError(95))
    }
    pub fn local_addr(&self) -> Result<SocketAddr> {
        Err(NetError(97))
    }
    pub fn peer_addr(&self) -> Result<SocketAddr> {
        Err(NetError(95))
    }
    pub fn shutdown(&self, _: u32) -> Result<()> {
        Err(NetError(95))
    }
}
impl Drop for Socket {
    fn drop(&mut self) {
        // A packet observer may still own the receiver and its current
        // loan. Retire membership immediately, without taking that loan.
        self.hub.unregister(&self.receiver);
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        let state = self.state.borrow();
        if state.version == 2 && state.ring.is_some() {
            self.hub.block_rings.fetch_sub(1, Relaxed);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_busy_packet_observer_defers_both_socket_turns_until_release() {
        struct Wake;
        impl trames_shared::IoWake for Wake {
            fn wake_io(&self, _: &Arc<IoSignal>) {}
        }
        let network = Network::managed_uplink(NetworkMode::Loopback).unwrap();
        let socket = network.socket(17, 2, 0x0800u16.to_be() as u32).unwrap();
        let SocketBackend::Packet(packet) = &socket.backend else {
            unreachable!()
        };
        let target: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
        let data = IoSignal::new(1, Arc::downgrade(&target));
        let control = IoSignal::new(2, Arc::downgrade(&target));
        let held = packet.state_guard();
        let subscriptions = std::thread::scope(|tasks| {
            tasks
                .spawn(|| {
                    let receive = socket
                        .with_data(&data, |_| panic!("receive ran"))
                        .unwrap_err();
                    let edit = socket
                        .with_control(&control, |_| panic!("edit ran"))
                        .unwrap_err();
                    assert_eq!(packet.poll_epoch(), [0, 0]);
                    (receive, edit)
                })
                .join()
                .unwrap()
        });
        assert!(!data.ready() && !control.ready());
        drop(held);
        assert!(data.ready() && control.ready());
        drop(subscriptions);
        assert!(matches!(
            socket.with_control(&IoSignal::new(3, Arc::downgrade(&target)), |_| {
                packet.set_option(263, 10, 2)
            }),
            Ok(Ok(()))
        ));
        assert_eq!(packet.get_option(263, 10).unwrap(), 2);
    }

    #[test]
    fn receive_budget_tracks_bytes_and_entries_through_peek_and_dequeue() {
        let network = Network::managed_uplink(NetworkMode::Loopback).unwrap();
        let socket = Socket::new(network.1.clone(), 2, 3u16.to_be() as u32).unwrap();
        let link = network
            .1
            .graph
            .read()
            .unwrap()
            .device(network.namespace_id(), 1)
            .unwrap();
        let frame = crate::ethernet::Frame::build([0; 6], [0; 6], 0x0800, b"test");
        let mut wakes = Vec::new();
        let charge = size_of::<Queued>() + frame.0.len() - 14;
        socket.state_guard().buffer = charge * 1025;
        for _ in 0..1026 {
            socket.hub.observe_wire(&link, &frame, false, &mut wakes);
        }
        assert_eq!(socket.state_guard().queue.len(), 1025);
        assert_eq!(socket.state_guard().dropped, 1);
        socket.recv(2, MSG_PEEK).unwrap();
        assert_eq!(socket.state_guard().bytes, 1025 * charge);
        socket.recv(2, 0).unwrap();
        assert_eq!(socket.state_guard().bytes, 1024 * charge);
        socket.hub.observe_wire(&link, &frame, false, &mut wakes);
        assert_eq!(socket.state_guard().queue.len(), 1025);
    }
    #[test]
    fn final_packet_close_retires_membership_before_a_pinned_observer_finishes() {
        let network = Network::managed_uplink(NetworkMode::Loopback).unwrap();
        let socket = Socket::new(network.1.clone(), 2, 0x0800u16.to_be() as u32).unwrap();
        let hub = socket.hub.clone();
        socket
            .set_option_bytes(263, 10, &2u32.to_le_bytes())
            .unwrap();
        let request: Vec<_> = [4096u32, 1, 256, 16, 20, 0, 0]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        socket.set_option_bytes(263, 5, &request).unwrap();
        let live = hub.listeners();
        assert_eq!(live.len(), 1);
        let state = live[0].state_guard();
        drop(socket);
        assert!(!hub.active());
        assert!(hub.listeners().is_empty());
        assert!(state.ring.is_some());
        drop(state);
        drop(live);
        assert_eq!(hub.block_rings.load(Relaxed), 0);
    }
    #[test]
    fn packet_registrations_are_independent_under_parallel_install_and_close() {
        let network = Network::managed_uplink(NetworkMode::Loopback).unwrap();
        let hub = network
            .1
            .graph
            .read()
            .unwrap()
            .packet_hub(network.namespace_id());
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|threads| {
            for _ in 0..8 {
                threads.spawn(|| {
                    let sockets: Vec<_> = (0..32)
                        .map(|_| Socket::new(network.1.clone(), 2, 0).unwrap())
                        .collect();
                    barrier.wait();
                    let count = hub.listeners().len();
                    barrier.wait();
                    drop(sockets);
                    assert_eq!(count, 256);
                });
            }
        });
        assert!(!hub.active());
        assert!(hub.listeners().is_empty());
    }
}
