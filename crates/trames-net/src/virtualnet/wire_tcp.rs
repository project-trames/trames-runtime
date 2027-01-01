// SPDX-License-Identifier: GPL-3.0-or-later
//! Established streams to a Trames peer or private gateway. A queue borrows
//! the original TCP sockets and both directions of its channel together.
//! Only a short registry transaction changes ownership. Data turns take one
//! queue and never wait for the fabric or a topology writer while holding it.
use super::{
    queue_link::{mac, Channel, QueueKey},
    sockets::TcpRead,
    *,
};
use crate::{
    ethernet::{Frame, Switch},
    netdev::TransportPath,
};
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use trames_shared::{Custody, IoSignal, IoSubscription, Readiness};
use trames_tcpip_core::{
    device::{Packet, PacketMeta},
    iface::{TcpIngress, TcpQueue},
    time::Instant as Tick,
};

#[derive(Clone, Copy, Debug, Default)]
pub struct WireQueueStats {
    /// Queue activations, including reactivation following a control operation.
    pub activations: u64,
    /// Maximum number of distinct queues owning sockets at the same time.
    pub peak_queues: usize,
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub dropped: u64,
    /// Completed WouldBlock-to-writable waits on negotiated streams.
    pub write_waits: u64,
    /// Sum across streams, including time until the caller resumed.
    pub write_wait_ns: u64,
}

impl Fabric {
    pub fn wire_queue_stats(&self) -> WireQueueStats {
        let inner = self.0.borrow();
        #[cfg(not(target_os = "none"))]
        if let Some(link::Uplink::Wire(wire)) = inner.external.as_ref().map(|e| &e.link) {
            let (write_waits, write_wait_ns) = wire.queue_waits();
            return WireQueueStats {
                write_waits,
                write_wait_ns,
                ..inner.wire_tcp.stats
            };
        }
        inner.wire_tcp.stats
    }
}

#[derive(Default)]
pub(super) struct Queues {
    owners: BTreeMap<(u64, QueueKey), Group>,
    active: Vec<Arc<Owner>>,
    stats: WireQueueStats,
}

struct Group {
    owner: Arc<Owner>,
    members: BTreeMap<SocketHandle, Weak<SocketMeta>>,
}

pub(super) struct Endpoint {
    handle: SocketHandle,
    tuple: Tuple,
    owner: Arc<Owner>,
}

struct Owner {
    key: QueueKey,
    signal: Option<Arc<LinkSignal>>,
    // A control retry that lost this particular queue to a bulk
    // writer gets a chance before that writer borrows it again.
    recall: AtomicBool,
    turn: Custody<()>,
    data: Custody<Option<Box<Exchange>>>,
}

struct Flow {
    handle: SocketHandle,
    path: TransportPath,
    read: TcpRead,
}

struct Exchange {
    node: u64,
    peer: u8,
    started: Instant,
    switch: Arc<Switch>,
    settings: Option<Arc<crate::IpSettings>>,
    queue: TcpQueue,
    channel: Channel,
    flows: BTreeMap<Tuple, Flow>,
    waiters: BTreeMap<SocketHandle, Arc<Readiness>>,
    rx: Vec<(u8, Frame)>,
    tx: VecDeque<Packet>,
    stats: LinkStats,
    drivers: Vec<Weak<Readiness>>,
    scheduled: Option<Tick>,
}

impl Queues {
    pub(super) fn register(
        &mut self,
        external: &Option<link::External>,
        node: u64,
        socket: &Arc<SocketMeta>,
        handle: SocketHandle,
        local: SocketAddr,
        remote: SocketAddr,
    ) -> bool {
        let Some(wire) = external.as_ref() else {
            return false;
        };
        let tuple = Tuple {
            source: local,
            destination: remote,
        };
        let Some(key) = wire.queue_key(tuple) else {
            return false;
        };
        let group = self.owners.entry((node, key)).or_insert_with(|| Group {
            owner: Arc::new(Owner {
                key,
                signal: wire.queue_signal(key),
                recall: AtomicBool::new(false),
                turn: Custody::new(()),
                data: Custody::new(None),
            }),
            members: BTreeMap::new(),
        });
        if socket
            .wire_tcp
            .set(Box::new(Endpoint {
                handle,
                tuple,
                owner: group.owner.clone(),
            }))
            .is_err()
        {
            return false;
        }
        group.members.insert(handle, Arc::downgrade(socket));
        true
    }

    pub(super) fn unregister(&mut self, node: u64, end: &Endpoint) {
        let key = (node, end.owner.key);
        if let Some(group) = self.owners.get_mut(&key) {
            group.members.remove(&end.handle);
            if group.members.is_empty() {
                self.owners.remove(&key);
            }
        }
    }
}

impl Flow {
    fn prepare(
        node: &Node,
        ns: &NamespaceData,
        socket: &SocketMeta,
        end: &Endpoint,
        now: Instant,
    ) -> Option<Self> {
        let state = socket.state.borrow();
        if state.handles.as_slice() != [end.handle]
            || state.connection != Connection::Connected
            || state.error.is_some()
            || state.read_closed
            || state.write_closed
            || state.cork
            || state.device.is_some()
            || state.linger_closing
            || state.receive_filter.is_some()
            || socket.mark.get() != 0
            || socket.route_device.get() != 0
        {
            return None;
        }
        let remote = end.owner.key.peer;
        let transport = node.sockets.try_get::<tcp::Socket>(end.handle)?;
        if !transport.can_aggregate()
            || transport.local_endpoint() != Some(end.tuple.source)
            || transport.remote_endpoint() != Some(end.tuple.destination)
        {
            return None;
        }
        let path = ns.routing.get()?.transport_path(
            crate::conntrack::Key {
                protocol: 6,
                tuple: end.tuple,
            },
            Some((node.id, remote)),
            now,
        )?;
        Some(Self {
            handle: end.handle,
            path,
            read: TcpRead::from(&*state),
        })
    }
}

impl Inner {
    fn start_wire(
        &mut self,
        socket: &Socket,
        end: &Endpoint,
        held: &mut Option<Box<Exchange>>,
    ) -> Option<()> {
        let key = socket.network.0.key;
        let ns = &socket.network.0;
        let remote = end.owner.key.peer;
        let now = Instant::now();
        let tick = self.now();
        let node = self.nodes.get_mut(&key)?;
        if self.drop_every != 0
            || self.corrupt_every != 0
            || !self.transit.is_empty()
            || !self.ethernet.is_empty()
            || !self.active_tcp.is_empty()
            || node.packet_endpoint()
            || !node.raw.is_empty()
            || !node.port.rx.is_empty()
            || !node.port.tx.is_empty()
            || !matches!(ns.mode, NetworkMode::Outbound | NetworkMode::Full)
            || ns.finished.get()
            || self.ethernet_switch.lookup(0, mac(remote), 30000) != Some(u32::from(remote))
        {
            return None;
        }
        #[cfg(test)]
        if !node.port.propagation.is_zero() {
            return None;
        }
        let wire = self.external.as_mut()?;
        if wire.local_id() != node.id || wire.queue_key(end.tuple) != Some(end.owner.key) {
            return None;
        }
        let flow = Flow::prepare(node, ns, socket, end, now)?;
        let first = held.is_none();
        if first {
            let channel = wire.take_channel(end.owner.key)?;
            let mut queue = TcpQueue::new(&mut node.iface, &mut node.sockets, packet::MTU, 256);
            queue.set_tcp_offload(channel.offload());
            *held = Some(Box::new(Exchange {
                node: key,
                peer: remote,
                started: self.started,
                switch: self.ethernet_switch.clone(),
                settings: node.port.ip_settings.clone(),
                queue,
                channel,
                flows: BTreeMap::new(),
                waiters: BTreeMap::new(),
                rx: Vec::new(),
                tx: VecDeque::new(),
                stats: LinkStats::default(),
                drivers: self.drivers.clone(),
                scheduled: None,
            }));
            self.wire_tcp.active.push(end.owner.clone());
            self.wire_tcp.stats.activations += 1;
            self.wire_tcp.stats.peak_queues = self
                .wire_tcp
                .stats
                .peak_queues
                .max(self.wire_tcp.active.len());
        }
        let active = held.as_mut()?;
        if active.node != key || !active.attach(node, end.tuple, flow) {
            return None;
        }
        // A single read may include another established stream on this
        // queue before its application has made its first data call. Move
        // eligible siblings once, without searching unrelated listeners.
        if first {
            let group = self.wire_tcp.owners.get(&(key, end.owner.key)).unwrap();
            for (&h, weak) in &group.members {
                if h == end.handle {
                    continue;
                }
                let Some(meta) = weak.upgrade() else { continue };
                let other = meta.wire_tcp.get().unwrap();
                if wire.queue_key(other.tuple) != Some(end.owner.key) {
                    continue;
                }
                let Some(flow) = Flow::prepare(node, ns, &meta, other, now) else {
                    continue;
                };
                active.attach(node, other.tuple, flow);
            }
        }
        active.scheduled = active.queue.poll_at(tick);
        node.next_poll = node.iface.poll_at(tick, &mut node.sockets);
        Some(())
    }

    // A readiness check must not migrate all connections back to the
    // registry. Drain the one shared event source, service only runnable
    // owners and combine their deadlines with the ordinary control timers.
    pub(super) fn wire_turn(
        &mut self,
        signal: &Arc<IoSignal>,
        mut clock: impl FnMut() -> Instant,
    ) -> core::result::Result<Option<ProtocolSnapshot>, IoSubscription> {
        if self.wire_tcp.active.is_empty()
            || !self.active_tcp.is_empty()
            || self.gateway.has_native_sources()
            || self.gateway.dns_active()
        {
            return Ok(None);
        }
        let external = self.external.as_ref().unwrap().waiter();
        #[cfg(not(target_os = "none"))]
        external.drain();
        let mut deadline = self.deadline();
        let time = clock();
        if deadline.is_some_and(|d| d <= time) {
            return Ok(None);
        }
        // This event source covers every channel. Publish edges for the
        // other queues even if one application still owns its admission.
        // Retry after the first busy owner releases to rebuild the deadline.
        let mut retry = None;
        for owner in &self.wire_tcp.active {
            let access = owner
                .turn
                .admit_on(signal)
                .and_then(|turn| owner.data.borrow_mut_on(signal).map(|data| (turn, data)));
            let (_turn, mut held) = match access {
                Ok(access) => access,
                Err(wait) => {
                    retry.get_or_insert(wait);
                    continue;
                }
            };
            let data = held.as_mut().expect("registered Wire owner");
            // An application can advance this queue between the shared
            // readiness snapshot and admission. Sample under custody so the
            // TCP timestamp and timer clock cannot move backwards.
            let time = clock();
            let now = data.tick(time);
            if !data.valid(time) {
                return Ok(None);
            }
            if data.channel.runnable() || data.scheduled.is_some_and(|d| d <= now) {
                data.ingress(now, time);
                data.progress(now, time);
                data.finish(now, &mut self.notifications);
                if data.handoff() {
                    return Ok(None);
                }
            }
            if let Some(at) = data.scheduled.and_then(|d| time.checked_add(d - now)) {
                deadline = Some(deadline.map_or(at, |old| old.min(at)));
            }
        }
        if let Some(wait) = retry {
            return Err(wait);
        }
        self.driver_dirty = false;
        self.armed_until = deadline;
        Ok(Some(ProtocolSnapshot {
            deadline,
            dns: None,
            external: Some(external),
            native: Vec::new(),
        }))
    }

    pub(super) fn restore_wire(
        &mut self,
        signal: Option<&Arc<IoSignal>>,
    ) -> core::result::Result<(), IoSubscription> {
        // Reserve the turns before moving any sockets. Otherwise a
        // retry can repeatedly detach and reattach the same prefix
        // while another owner keeps making progress. Never wait with
        // a permit held. Unrelated application queues can still run.
        let mut turns = Vec::new();
        if let Some(signal) = signal {
            for owner in &self.wire_tcp.active {
                match owner.turn.admit_on(signal) {
                    Ok(turn) => turns.push(turn),
                    Err(wait) => {
                        owner.recall.store(true, Relaxed);
                        return Err(wait);
                    }
                }
            }
        }
        while let Some(owner) = self.wire_tcp.active.last() {
            let mut held = match signal {
                Some(s) => owner
                    .data
                    .borrow_mut_on(s)
                    .inspect_err(|_| owner.recall.store(true, Relaxed))?,
                None => owner.data.borrow_mut_control(),
            };
            let mut data = held.take().expect("active Wire queue");
            owner.recall.store(false, Relaxed);
            drop(held);
            self.wire_tcp.active.pop();
            let node = self.nodes.get_mut(&data.node).unwrap();
            data.queue
                .try_restore(&mut node.iface, &mut node.sockets)
                .expect("restore drained Wire TCP queue to its original node");
            // A nonstandard peer MSS or a path-MTU reduction may have
            // produced an aggregate outside the NIC's fixed shape. Put
            // it and its suffix back through ordinary segmentation in
            // order, ahead of new output from the restored transports.
            for (mut bytes, meta) in data.tx {
                packet::auto_flow_label(&mut bytes, data.settings.as_deref());
                node.port.tx.push_back(packet::Outgoing {
                    bytes,
                    route: None,
                    mark: meta.mark,
                    segmentation: (meta.tcp_segment_size != 0)
                        .then_some(packet::Segmentation::Tcp(meta.tcp_segment_size)),
                });
            }
            node.dirty = true;
            let wire = self.external.as_mut().unwrap();
            wire.put_channel(data.channel, data.rx);
            self.driver_dirty = true;
            let stats = data.stats;
            self.wire_tcp.stats.tx_packets += stats.tx_packets;
            self.wire_tcp.stats.rx_packets += stats.rx_packets;
            self.wire_tcp.stats.dropped += stats.tx_dropped;
            // The regular graph counts injected Ethernet input once at
            // the IP route hook and once at the local receive queue.
            let link = &mut node.links[1];
            link.tx_packets += stats.tx_packets + stats.rx_packets;
            link.tx_bytes += stats.tx_bytes + stats.rx_bytes;
            link.rx_packets += stats.rx_packets;
            link.rx_bytes += stats.rx_bytes;
            self.stats.packets += stats.tx_packets + stats.rx_packets;
            self.stats.dropped += stats.tx_dropped;
        }
        Ok(())
    }
}

// Account a contiguous run of packets once. Connection tracking is
// per flow, so interleaving two flows ends the current run.
#[derive(Default)]
struct Traffic<'a> {
    flow: Option<&'a Flow>,
    bytes: u64,
    packets: u64,
}
impl<'a> Traffic<'a> {
    fn add(&mut self, flow: &'a Flow, len: u64, packets: u64, time: Instant, tx: bool) {
        if self.flow.is_none_or(|prev| prev.handle != flow.handle) {
            self.flush(tx);
            flow.path.record_traffic(time);
            self.flow = Some(flow);
        }
        self.bytes += len;
        self.packets += packets;
    }

    fn flush(&mut self, tx: bool) {
        if let Some(flow) = self.flow.take() {
            flow.path.account(self.bytes, self.packets, tx);
            self.bytes = 0;
            self.packets = 0;
        }
    }
}

impl Exchange {
    fn attach(&mut self, node: &mut Node, tuple: Tuple, flow: Flow) -> bool {
        let alloc::collections::btree_map::Entry::Vacant(entry) = self.flows.entry(tuple) else {
            return false;
        };
        if !self.queue.attach(&mut node.sockets, flow.handle) {
            return false;
        }
        if let Some(ready) = node.tcp_waiters.get(&flow.handle) {
            self.waiters.insert(flow.handle, ready.clone());
        }
        entry.insert(flow);
        true
    }

    fn member(&self, end: &Endpoint) -> Option<&Flow> {
        self.flows
            .get(&end.tuple)
            .filter(|f| f.handle == end.handle)
    }

    fn handoff(&self) -> bool {
        !self.rx.is_empty() || !self.tx.is_empty() || self.channel.broken()
    }

    fn valid(&self, time: Instant) -> bool {
        !self.handoff() && self.flows.values().all(|f| f.path.valid(time))
    }

    fn tick(&self, time: Instant) -> Tick {
        Tick::from_duration(time.saturating_duration_since(self.started))
    }

    fn ingress(&mut self, now: Tick, time: Instant) {
        let before = self.stats.rx_packets;
        let mut traffic = Traffic::default();
        let direct = self.channel.offload() != 0;
        self.channel
            .receive_ip(64, &mut self.rx, |protocol, bytes, mss| {
                let meta = PacketMeta {
                    ingress_index: 2,
                    tcp_segment_size: mss,
                    ..Default::default()
                };
                let Ok(record) = TcpIngress::parse(bytes, meta) else {
                    return false;
                };
                if protocol
                    != if record.source().is_ipv4() {
                        0x0800
                    } else {
                        0x86dd
                    }
                {
                    return false;
                }
                let Some(flow) = self.flows.get(&Tuple {
                    source: record.destination(),
                    destination: record.source(),
                }) else {
                    return false;
                };
                let len = record.ip_bytes() as u64;
                let packets = record.segments() as u64;
                let accepted = if direct {
                    self.queue.receive_direct(now, record)
                } else {
                    self.queue.receive_checked(now, record)
                };
                if !accepted {
                    return false;
                }
                self.stats.rx_packets += packets;
                self.stats.rx_bytes += len;
                traffic.add(flow, len, packets, time, false);
                true
            });
        traffic.flush(false);
        if self.stats.rx_packets != before {
            self.switch
                .learn(0, mac(self.peer), u32::from(self.peer), 30000);
        }
    }

    fn progress(&mut self, now: Tick, time: Instant) {
        // A turn reads at most 64 frames. With the normal batch of 256,
        // even interleaved output and retries can consume the entire prefix.
        self.queue.poll_with_credit(now, self.channel.tx_credit());
        self.queue.transmit_batch(&mut self.tx);
        let mut traffic = Traffic::default();
        let single = (self.flows.len() == 1).then(|| self.flows.values().next().unwrap());
        while let Some((mut bytes, meta)) = self.tx.pop_front() {
            packet::auto_flow_label(&mut bytes, self.settings.as_deref());
            let batch = if meta.tcp_segment_size == 0 {
                None
            } else {
                let Some(batch) = crate::virtio::TcpBatch::parse(&bytes)
                    .filter(|batch| batch.mss == meta.tcp_segment_size)
                else {
                    self.tx.push_front((bytes, meta));
                    break;
                };
                Some(batch)
            };
            let (len, packets) = batch.as_ref().map_or((bytes.len() as u64, 1), |b| {
                (b.ip_bytes(&bytes), b.segments())
            });
            let flow =
                single.or_else(|| packet::header(&bytes).and_then(|h| self.flows.get(&h.tuple)));
            if !self.channel.send_ip(bytes, batch.as_ref()) {
                self.stats.tx_dropped += packets;
            }
            self.stats.tx_packets += packets;
            self.stats.tx_bytes += len;
            traffic.add(
                flow.expect("output from assigned TCP socket"),
                len,
                packets,
                time,
                true,
            );
        }
        traffic.flush(true);
        self.channel.flush(|| {
            self.drivers
                .iter()
                .filter_map(Weak::upgrade)
                .any(|d| d.observed())
        });
    }

    fn finish(&mut self, now: Tick, notifications: &mut Vec<Arc<Readiness>>) -> bool {
        // Reclaiming a completed descriptor can move a queued frame to
        // the avail ring. Check for newly posted work after reclamation.
        let credit = self.channel.tx_credit();
        let next = if self.handoff() || self.channel.runnable() {
            Some(now)
        } else if credit == 0 {
            // The channel already watches writability. New ingress can
            // still make progress even if both peers have a full writer.
            None
        } else {
            self.queue.poll_at(now)
        };
        for handle in self.queue.drain_ready() {
            if let Some(ready) = self.waiters.get(&handle) {
                notifications.push(ready.clone());
            }
        }
        let earlier = next.is_some_and(|d| self.scheduled.is_none_or(|old| d < old));
        self.scheduled = next;
        (self.channel.sources_changed() || earlier)
            && self
                .drivers
                .iter()
                .filter_map(Weak::upgrade)
                .any(|d| d.observed())
    }
}

impl Socket {
    pub(crate) fn queue_signal(&self) -> Option<Arc<LinkSignal>> {
        self.wire_tcp.get()?.owner.signal.clone()
    }

    pub(super) fn admit_wire_tcp(
        &self,
        signal: &Arc<IoSignal>,
    ) -> core::result::Result<Option<trames_shared::Admission<()>>, IoSubscription> {
        let Some(end) = self.wire_tcp.get() else {
            return Ok(None);
        };
        let owner = &end.owner;
        if owner.recall.load(Relaxed) {
            return Ok(None);
        }
        let turn = owner.turn.admit_on(signal)?;
        let mut held = owner.data.borrow_mut_on(signal)?;
        if !held.as_ref().is_some_and(|x| x.member(end).is_some()) {
            drop(held);
            let mut registry = self.network.0.fabric.0.borrow_registry_on(signal)?;
            held = owner.data.borrow_mut_on(signal)?;
            if !held.as_ref().is_some_and(|x| x.member(end).is_some()) {
                registry.start_wire(self, end, &mut held);
            }
            drop(held);
            drop(registry);
            held = owner.data.borrow_mut_on(signal)?;
        }
        Ok(held
            .as_ref()
            .is_some_and(|x| x.member(end).is_some() && x.valid(Instant::now()))
            .then_some(turn))
    }

    pub(super) fn wire_io<T>(
        &self,
        receive: bool,
        op: impl FnOnce(&mut tcp::Socket, TcpRead) -> Result<T>,
    ) -> Option<Result<T>> {
        let end = self.wire_tcp.get()?;
        let owner = &end.owner;
        let fabric = &self.network.0.fabric.0;
        let mut held = owner.data.borrow_mut_control();
        if !held.as_ref().is_some_and(|x| x.member(end).is_some()) {
            drop(held);
            let mut registry = fabric.borrow_registry();
            held = owner.data.borrow_mut_control();
            if !held.as_ref().is_some_and(|x| x.member(end).is_some()) {
                registry.start_wire(self, end, &mut held)?;
            }
            drop(held);
            drop(registry);
            held = owner.data.borrow_mut_control();
        }
        let data = held.as_mut()?;
        let time = Instant::now();
        if !data.valid(time) {
            return None;
        }
        let now = data.tick(time);
        let read = data.member(end)?.read;
        let socket = data.queue.socket(end.handle)?;
        if !socket.can_aggregate() {
            return None;
        }
        let poll = if receive {
            !socket.can_recv()
        } else {
            !socket.can_send()
        };
        let progress = poll || data.scheduled.is_some_and(|d| d <= now);
        // A solitary sender with no pending or outstanding data has no
        // ACK credit to collect before its first write. Still service
        // shared owners, partial records, notifications and due timers.
        let idle =
            !receive && socket.send_queue() == 0 && data.flows.len() == 1 && data.channel.idle();
        if progress {
            data.ingress(now, time);
            data.progress(now, time);
        }
        let handoff = data.handoff();
        let socket = data.queue.socket(end.handle)?;
        // Even a prefix ending at a control packet may have made other
        // sockets readable. Publish those edges before falling back, and
        // never retry the application operation after it has run.
        let result = if handoff || !socket.can_aggregate() {
            None
        } else {
            let result = op(socket, read);
            if result.is_ok() && (!receive || socket.window_to_update()) {
                if !progress && !receive && !idle {
                    data.ingress(now, time);
                }
                data.progress(now, time);
            }
            Some(result)
        };
        let mut wakes = Vec::new();
        let nudge = data.finish(now, &mut wakes);
        drop(held);
        if nudge || !wakes.is_empty() {
            let mut registry = fabric.borrow_registry();
            registry.driver_dirty |= nudge;
            registry.notifications.extend(wakes);
        }
        result
    }
}

#[cfg(test)]
#[path = "wire_tcp_tests.rs"]
mod tests;
