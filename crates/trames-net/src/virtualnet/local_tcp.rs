// SPDX-License-Identifier: GPL-3.0-or-later
//! A private TCP connection can run on the calling CPU. The control plane
//! owns the original slots and their generations. A data turn borrows the
//! actual transports under just the connection's custody. Before ordinary
//! traffic, configuration, timers or teardown inspect those slots, restore
//! both ends, including the retransmission queues and pending notifications.
//!
//! Lock order is fabric -> pair. No pair holder waits on a topology writer
//! or reacquires the fabric. Wake dispatch happens after releasing the pair.
use super::sockets::TcpRead;
use super::*;
use crate::netdev::TransportPath;
use trames_shared::{Custody, IoSignal, IoSubscription, Readiness};
use trames_tcpip_core::{iface::VirtualTcp, time::Instant as Tick};

#[derive(Clone, Copy, Default, Debug)]
pub struct OffloadStats {
    /// Includes pure ACKs. Each batch is a single typed transfer.
    pub tcp_batches: u64,
    /// Logical MSS-sized equivalents, including acknowledgements.
    pub tcp_segments: u64,
    pub tcp_payload_bytes: u64,
    pub tcp_aggregates: u64,
    /// Private UDP aggregates retained through Guest IP routing.
    pub udp_tx_aggregates: u64,
    pub udp_rx_aggregates: u64,
    pub udp_tx_datagrams: u64,
    pub udp_rx_datagrams: u64,
    /// Established individual datagrams using the same private route.
    pub udp_tx_single: u64,
    pub udp_rx_single: u64,
}

impl Fabric {
    pub fn offload_stats(&self) -> OffloadStats {
        self.0.borrow().offload_stats
    }
}

pub(super) struct Endpoint {
    pair: Arc<Pair>,
    side: usize,
}

struct Slot {
    owner: Weak<SocketMeta>,
    node: u64,
    handle: SocketHandle,
    address: SocketAddr,
}

pub(super) struct Pair {
    slots: [Slot; 2],
    // Reservation for a resumable syscall, distinct from a live borrow.
    // Only try it under the registry. Synchronous control never waits for
    // this permit, only for the short exchange borrow below.
    turn: Custody<()>,
    active: Custody<Option<Box<Exchange>>>,
}

struct Half {
    socket: tcp::Socket,
    link: VirtualTcp,
    read: TcpRead,
    path: Option<TransportPath>,
    ready: Option<Arc<Readiness>>,
    outgoing: OffloadStats,
    ip_bytes: u64,
}

struct Exchange {
    started: Instant,
    halves: [Half; 2],
    // Slot zero is the client. A gateway peer has no application
    // descriptor or route of its own and uses the client's reverse path.
    relay: Option<gateway::TcpFlow>,
    // Only a live protocol driver needs to be notified about new deadlines.
    drivers: Vec<Weak<Readiness>>,
    scheduled: Option<Tick>,
}

#[cfg(not(target_os = "none"))]
impl gateway::Gateway {
    pub(super) fn pair_open(
        &self,
        node: u64,
        owner: &Arc<SocketMeta>,
        handle: SocketHandle,
        local: SocketAddr,
        peer: SocketAddr,
    ) {
        let tuple = Tuple {
            source: local,
            destination: peer,
        };
        let Some(remote) = self.peer_handle(node, tuple, owner) else {
            return;
        };
        let pair = Arc::new(Pair {
            slots: [
                Slot {
                    owner: Arc::downgrade(owner),
                    node,
                    handle,
                    address: local,
                },
                Slot {
                    owner: Weak::new(),
                    node: 0,
                    handle: remote,
                    address: peer,
                },
            ],
            turn: Custody::new(()),
            active: Custody::new(None),
        });
        let _ = owner.local_tcp.set(Endpoint { pair, side: 0 });
    }
}

impl Inner {
    // Source zero is reserved for the gateway throughout the IP fabric.
    fn tcp_node(&self, key: u64) -> Option<&Node> {
        if key == 0 {
            Some(&self.gateway.node)
        } else {
            self.nodes.get(&key).map(Box::as_ref)
        }
    }

    fn tcp_node_mut(&mut self, key: u64) -> &mut Node {
        if key == 0 {
            &mut self.gateway.node
        } else {
            self.nodes.get_mut(&key).unwrap()
        }
    }

    pub(super) fn pair_tcp(
        &mut self,
        accepted: &Socket,
        local: SocketAddr,
        peer: SocketAddr,
        handle: SocketHandle,
    ) {
        let server = accepted.network.0.key;
        if self
            .wire_tcp
            .register(&self.external, server, &accepted.meta, handle, local, peer)
        {
            return;
        }
        let now = self.now();
        // Only match the original active open. A socket from a gateway,
        // another fabric or an ambiguous namespace must use the packet path.
        let mut candidate = None;
        for (&key, node) in &mut self.nodes {
            if key != server
                && (self.external.is_some()
                    || peer.ip().is_loopback()
                    || (peer.ip() != IpAddr::V4(v4(node.id))
                        && peer.ip() != IpAddr::V6(v6(node.id))))
            {
                continue;
            }
            let Some(other) =
                node.sockets
                    .tcp_flow(now, peer, local, if key == server { 1 } else { 2 })
            else {
                continue;
            };
            if key == server && other == handle {
                return;
            }
            let Some(client) = node
                .registry
                .iter()
                .rev()
                .filter_map(Weak::upgrade)
                .find(|owner| {
                    if owner.kind != 1 {
                        return false;
                    }
                    let state = owner.state.borrow();
                    state.connection == Connection::Connected && state.handles.as_slice() == [other]
                })
            else {
                continue;
            };
            if candidate.is_some() || client.local_tcp.get().is_some() {
                return;
            }
            candidate = Some((client, key, other));
        }
        let Some((client, key, other)) = candidate else {
            return;
        };
        let pair = Arc::new(Pair {
            slots: [
                Slot {
                    owner: Arc::downgrade(&client),
                    node: key,
                    handle: other,
                    address: peer,
                },
                Slot {
                    owner: Arc::downgrade(&accepted.meta),
                    node: server,
                    handle,
                    address: local,
                },
            ],
            turn: Custody::new(()),
            active: Custody::new(None),
        });
        let _ = client.local_tcp.set(Endpoint {
            pair: pair.clone(),
            side: 0,
        });
        let _ = accepted.local_tcp.set(Endpoint { pair, side: 1 });
    }

    // Called with the registry locked. Do not poll or reconcile any slots:
    // unrelated connections may be busy on other CPUs.
    fn prepare_half(&self, local: &Slot, peer: &Slot, time: Instant) -> Option<Half> {
        let node = self.nodes.get(&local.node)?;
        let owner = node.owner.upgrade()?;
        let meta = local.owner.upgrade()?;
        let state = meta.state.borrow();
        if node.packet_endpoint()
            || !node.raw.is_empty()
            || !node.port.rx.is_empty()
            || !node.port.tx.is_empty()
            || !node.sockets.contains(local.handle)
            || owner.mode == NetworkMode::Off
            || owner.finished.get()
            || state.handles.as_slice() != [local.handle]
            || state.connection != Connection::Connected
            || state.read_closed
            || state.write_closed
            || state.linger_closing
            || state.error.is_some()
            || state.receive_filter.is_some()
            || state.device.is_some()
            || state.keepalive
            || state.user_timeout_ms != 0
            || state.cork
            || meta.mark.get() != 0
        {
            return None;
        }
        #[cfg(test)]
        if !node.port.propagation.is_zero() {
            return None;
        }
        let ethernet = if local.node == peer.node {
            None
        } else {
            if !matches!(owner.mode, NetworkMode::Outbound | NetworkMode::Full)
                || self.external.is_some()
            {
                return None;
            }
            let dst = self.tcp_node(peer.node)?.id;
            if peer.node != 0
                && self
                    .ethernet_switch
                    .lookup(0, [2, 0x54, 0x72, 0x61, 0, dst], 30000)
                    .map(u64::from)
                    != Some(peer.node)
            {
                return None;
            }
            Some((node.id, dst))
        };
        let tuple = crate::conntrack::Key {
            protocol: 6,
            tuple: Tuple {
                source: local.address,
                destination: peer.address,
            },
        };
        let path = owner.routing.get()?.transport_path(tuple, ethernet, time)?;
        Some(Half {
            socket: tcp::Socket::new(0, 0),
            link: VirtualTcp::new(&node.iface),
            read: TcpRead::from(&*state),
            path: Some(path),
            ready: node.tcp_waiters.get(&local.handle).cloned(),
            outgoing: Default::default(),
            ip_bytes: 0,
        })
    }

    fn start_tcp(&mut self, pair: &Arc<Pair>, time: Instant) -> Option<Box<Exchange>> {
        if self.drop_every != 0
            || self.corrupt_every != 0
            || !self.transit.is_empty()
            || !self.ethernet.is_empty()
        {
            return None;
        }
        let [a, b] = &pair.slots;
        let client = self.prepare_half(a, b, time)?;
        let peer = self.tcp_node(b.node)?;
        if !VirtualTcp::eligible(
            self.nodes[&a.node]
                .sockets
                .try_get::<tcp::Socket>(a.handle)?,
            peer.sockets.try_get::<tcp::Socket>(b.handle)?,
        ) {
            return None;
        }
        let (remote, relay) = if b.node == 0 {
            let remote = Half {
                socket: tcp::Socket::new(0, 0),
                link: VirtualTcp::new(&peer.iface),
                read: client.read,
                path: None,
                ready: None,
                outgoing: Default::default(),
                ip_bytes: 0,
            };
            let tuple = Tuple {
                source: a.address,
                destination: b.address,
            };
            let flow = self.gateway.take_peer(a.node, tuple, &a.owner, b.handle)?;
            (remote, Some(flow))
        } else {
            (self.prepare_half(b, a, time)?, None)
        };
        let mut exchange = Box::new(Exchange {
            started: self.started,
            halves: [client, remote],
            relay,
            drivers: self.drivers.clone(),
            scheduled: None,
        });
        self.active_tcp.push(pair.clone());
        for (slot, half) in pair.slots.iter().zip(&mut exchange.halves) {
            let node = self.tcp_node_mut(slot.node);
            core::mem::swap(&mut half.socket, node.sockets.get_mut(slot.handle));
        }
        Some(exchange)
    }

    pub(super) fn restore_tcp(
        &mut self,
        signal: Option<&Arc<IoSignal>>,
    ) -> core::result::Result<(), IoSubscription> {
        while let Some(pair) = self.active_tcp.last() {
            let _turn = signal.map(|s| pair.turn.admit_on(s)).transpose()?;
            let mut held = match signal {
                Some(signal) => pair.active.borrow_mut_on(signal)?,
                None => pair.active.borrow_mut_control(),
            };
            let mut exchange = held.take().expect("registered TCP pair");
            drop(held);
            let pair = self.active_tcp.pop().unwrap();
            let ethernet = pair.slots[0].node != pair.slots[1].node;
            if let Some(relay) = exchange.relay.take() {
                let traffic = exchange.halves.iter().any(|h| h.outgoing.tcp_segments != 0);
                self.gateway.return_peer(relay, traffic);
            }
            for (side, half) in exchange.halves.iter_mut().enumerate() {
                let slot = &pair.slots[side];
                let node = self.tcp_node_mut(slot.node);
                core::mem::swap(&mut half.socket, node.sockets.get_mut(slot.handle));
                half.link.flush(&mut node.iface);
                node.dirty |= exchange.scheduled.is_some();
                let tx = half.outgoing;
                let index = usize::from(!slot.address.ip().is_loopback());
                if slot.node != 0 {
                    let link = &mut node.links[index];
                    link.tx_bytes += half.ip_bytes;
                    link.tx_packets += tx.tcp_segments;
                }
                self.offload_stats.tcp_batches += tx.tcp_batches;
                self.offload_stats.tcp_aggregates += tx.tcp_aggregates;
                self.offload_stats.tcp_segments += tx.tcp_segments;
                self.offload_stats.tcp_payload_bytes += tx.tcp_payload_bytes;
                // Ordinary Ethernet traverses output and injected input. Keep
                // the same fabric and /proc packet units across a handoff.
                self.stats.packets += tx.tcp_segments;
                let key = pair.slots[1 - side].node;
                if key == 0 {
                    continue;
                }
                let peer = self.nodes.get_mut(&key).unwrap();
                let link = &mut peer.links[index];
                link.rx_bytes += half.ip_bytes;
                link.rx_packets += tx.tcp_segments;
                if ethernet {
                    link.tx_bytes += half.ip_bytes;
                    link.tx_packets += tx.tcp_segments;
                    self.stats.packets += tx.tcp_segments;
                }
            }
        }
        Ok(())
    }
}

impl Exchange {
    fn transfer(from: &mut Half, to: &mut Half, now: Tick) -> bool {
        let Ok(Some(batch)) =
            from.link
                .transmit(now, &mut from.socket, &mut to.link, &mut to.socket)
        else {
            return false;
        };
        let segments = batch.segments as u64;
        let bytes = batch.bytes as u64;
        from.outgoing.tcp_batches += 1;
        from.outgoing.tcp_aggregates += u64::from(segments > 1);
        from.outgoing.tcp_segments += segments;
        from.outgoing.tcp_payload_bytes += batch.payload as u64;
        from.ip_bytes += bytes;
        if let Some(path) = &from.path {
            path.account(bytes, segments, true);
        }
        if let Some(path) = &to.path {
            path.account(bytes, segments, false);
        }
        true
    }

    fn valid(&self, time: Instant) -> bool {
        self.eligible()
            && self
                .halves
                .iter()
                .all(|h| h.path.as_ref().is_none_or(|p| p.valid(time)))
    }

    fn eligible(&self) -> bool {
        let [a, b] = &self.halves;
        VirtualTcp::eligible(&a.socket, &b.socket)
    }

    fn native_interests(&self) -> u16 {
        self.relay
            .as_ref()
            .map_or(0, |relay| relay.interests(&self.halves[1].socket))
    }

    fn service_relay(&mut self, now: Tick, time: Instant) {
        if let Some(relay) = &mut self.relay {
            relay.service_one(&mut self.halves[1].socket);
            self.progress(now, time);
        }
    }

    fn progress(&mut self, now: Tick, time: Instant) {
        let [a, b] = &mut self.halves;
        for round in 0..32 {
            let sent = Self::transfer(a, b, now);
            if !Self::transfer(b, a, now) && !sent {
                break;
            }
            if round == 0 {
                for path in [&a.path, &b.path].into_iter().flatten() {
                    path.record_traffic(time);
                }
            }
        }
    }
}

impl Socket {
    /// A standalone reader with one active relay can wait on its own
    /// native socket. Retain a reference across poll, never the pair or
    /// registry. A control operation may reclaim the stream at any point.
    #[cfg(not(target_os = "none"))]
    pub(crate) fn wait_relay_read(&self, timeout: Duration) -> Option<Result<()>> {
        let end = self.local_tcp.get()?;
        if end.pair.slots[1].node != 0 || timeout.is_zero() {
            return None;
        }
        let (source, delay) = {
            let held = end.pair.active.borrow_mut_control();
            let exchange = held.as_ref()?;
            let now = Instant::now();
            if !exchange.valid(now)
                || exchange
                    .drivers
                    .iter()
                    .filter_map(Weak::upgrade)
                    .any(|d| d.observed())
            {
                return None;
            }
            let half = &exchange.halves[end.side];
            if half.read.relay_read_ready(&half.socket)? {
                return Some(Ok(()));
            }
            let events = exchange.native_interests();
            if events & 1 == 0 {
                return None;
            }
            let tick = Tick::from_duration(now.saturating_duration_since(exchange.started));
            let mut delay = timeout.min(Duration::from_millis(20));
            if let Some(deadline) = exchange.scheduled {
                delay = delay.min(deadline - tick);
            }
            ((exchange.relay.as_ref()?.native(), events), delay)
        };
        if let Err(error) = native::wait_with_fds(&[source], &[], delay) {
            return Some(Err(error));
        }
        // Recheck after a wake or deadline. The ordinary driver handles a
        // handoff, EOF, errors and any timeout without sleeping twice.
        if !matches!(
            self.local_io(true, |s, read| Ok(read.relay_read_ready(s))),
            Some(Ok(Some(true)))
        ) {
            self.network.0.fabric.tick();
        }
        Some(Ok(()))
    }

    /// Reserve only the connection for a data syscall. There is no borrow
    /// across user copies, polling or callbacks. Activation and the driver
    /// both use nonblocking acquisition before the first observable effect.
    pub(crate) fn admit_local_tcp(
        &self,
        signal: &Arc<IoSignal>,
    ) -> core::result::Result<Option<trames_shared::Admission<()>>, IoSubscription> {
        let Some(end) = self.local_tcp.get() else {
            return self.admit_wire_tcp(signal);
        };
        let pair = &end.pair;
        let turn = pair.turn.admit_on(signal)?;
        let mut held = pair.active.borrow_mut_on(signal)?;
        if held.is_none() {
            drop(held);
            let mut registry = self.network.0.fabric.0.borrow_registry_on(signal)?;
            held = pair.active.borrow_mut_on(signal)?;
            if held.is_none() {
                *held = registry.start_tcp(pair, Instant::now());
            }
            drop(held);
            drop(registry);
            held = pair.active.borrow_mut_on(signal)?;
        }
        let time = Instant::now();
        Ok(held.as_ref().is_some_and(|x| x.valid(time)).then_some(turn))
    }

    /// Never hold the pair while acquiring fabric or publishing callbacks.
    pub(super) fn local_io<T>(
        &self,
        receive: bool,
        op: impl FnOnce(&mut tcp::Socket, TcpRead) -> Result<T>,
    ) -> Option<Result<T>> {
        let Some(end) = self.local_tcp.get() else {
            return self.wire_io(receive, op);
        };
        let fabric = &self.network.0.fabric.0;
        let pair = &end.pair;
        let mut held = pair.active.borrow_mut_control();
        let active = held.is_some();
        if !active {
            drop(held);
            let mut registry = fabric.borrow_registry();
            held = pair.active.borrow_mut_control();
            if held.is_none() {
                *held = Some(registry.start_tcp(pair, Instant::now())?);
            }
            // A registry release may dispatch previously deferred callbacks.
            // It must not reenter control with this connection borrowed.
            drop(held);
            drop(registry);
            held = pair.active.borrow_mut_control();
        }
        let exchange = held.as_mut()?;
        let time = Instant::now();
        if !exchange.valid(time) {
            return None;
        }
        let now = Tick::from_duration(time.saturating_duration_since(exchange.started));
        let interests = exchange.native_interests();
        let due = exchange.scheduled.is_some_and(|at| at <= now);
        if due {
            exchange.progress(now, time);
        }
        let pull =
            exchange.relay.is_some() && receive && !exchange.halves[end.side].socket.can_recv();
        if pull && (!due || exchange.eligible()) {
            exchange.service_relay(now, time);
        }
        if (due || pull) && !exchange.eligible() {
            // Timer progress or the only native reader may have consumed
            // an EOF, reset or urgent byte. A driven socket's fallback read
            // need not poll. Wake its driver to finish the handoff even
            // when there will be no further edge from the native socket.
            exchange.scheduled = Some(now);
            drop(held);
            fabric.borrow_registry().driver_dirty = true;
            return None;
        }
        let side = &mut exchange.halves[end.side];
        let result = op(&mut side.socket, side.read);
        // A local read consumes receive bytes only. The peer's deadline
        // cannot move before a transmission. Check the reader's actual
        // deadline (including autotuning and window reopening), keeping
        // the already published pair timer when no earlier work is due.
        // Activation and timed progress may also owe readiness edges.
        if receive && active && !due && !pull {
            let at = side.link.deadline(now, &mut side.socket);
            if at.is_none_or(|d| exchange.scheduled.is_some_and(|prior| prior <= d)) {
                return Some(result);
            }
        }
        if result.is_ok() {
            exchange.progress(now, time);
        }
        if !receive && exchange.eligible() {
            exchange.service_relay(now, time);
        }
        let handoff = !exchange.eligible();
        let mut deadline = handoff.then_some(now);
        let wakes = exchange.halves.each_mut().map(|half| {
            if let Some(time) = half.link.deadline(now, &mut half.socket) {
                deadline = Some(deadline.map_or(time, |old: Tick| old.min(time)));
            }
            let ready = half.link.drain_ready().next().is_some();
            if ready {
                half.ready.clone()
            } else {
                None
            }
        });
        let nudge = (handoff
            || interests != exchange.native_interests()
            || deadline.is_some_and(|time| exchange.scheduled.is_none_or(|old| time < old)))
            && exchange
                .drivers
                .iter()
                .filter_map(Weak::upgrade)
                .any(|d| d.observed());
        exchange.scheduled = deadline;
        drop(held);
        if nudge || wakes.iter().any(Option::is_some) {
            let mut registry = fabric.borrow_registry();
            registry.driver_dirty |= nudge;
            registry.notifications.extend(wakes.into_iter().flatten());
        }
        Some(result)
    }
}

#[cfg(test)]
#[path = "local_tcp_tests.rs"]
mod tests;
