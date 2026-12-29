use super::{table::Key, *};
use crate::socket::{affinity, udp};
use crate::wire::{icmp, transport};

pub(super) fn valid_source(ip: IpAddr) -> bool {
    !ip.is_multicast() && !ip.is_unspecified() && !matches!(ip, IpAddr::V4(a) if a.is_broadcast())
}

impl Interface {
    /// Coalesce only traffic that the current receiver can consume as a
    /// batch. Use this after packet-level routing and observation. A changed
    /// socket binding or filter is checked again during poll.
    pub fn coalesce(
        &self,
        now: Instant,
        sockets: &mut SocketSet<'_>,
        packets: &mut alloc::collections::VecDeque<crate::device::Packet>,
    ) -> usize {
        if packets.len() < 2 {
            return 0;
        }
        sockets.reconcile(now);
        crate::device::gro::coalesce_if(packets, |h, src, dst, index| {
            self.can_coalesce(sockets, h, src, dst, index)
        })
    }
    fn can_coalesce(
        &self,
        sockets: &SocketSet<'_>,
        h: IpHeader,
        src: u16,
        dst: u16,
        index: u32,
    ) -> bool {
        #[cfg(feature = "multicast")]
        if h.destination.is_multicast() && self.multicast.is_some() {
            return false;
        }
        let local = SocketAddr::new(h.destination, dst);
        let peer = SocketAddr::new(h.source, src);
        if sockets
            .candidates(Key::Raw(h.source.is_ipv6(), h.protocol))
            .next()
            .is_some()
        {
            return false;
        }
        match h.protocol {
            ip::UDP => self
                .udp_owner(sockets, local, peer, index)
                .is_some_and(|id| sockets.get::<udp::Socket>(id).accepts_gro()),
            ip::TCP => sockets.stream(local, peer, index).is_some_and(|id| {
                sockets
                    .get::<crate::socket::tcp::Socket>(id)
                    .can_aggregate()
            }),
            _ => false,
        }
    }
    // Re-evaluate eligibility at the receiver. A raw socket, a per-packet
    // filter, an unbound port or a regular UDP socket sees individual
    // packets even if the transmitting device supported offload.
    pub(super) fn unpack(
        &mut self,
        sockets: &SocketSet<'_>,
        bytes: &[u8],
        p: IpPacket<'_>,
        mut meta: PacketMeta,
    ) -> Option<bool> {
        use crate::device;
        let h = p.header;
        if p.fragment.is_some()
            || p.prefix.len() != h.size()
            || p.prefix.len() + p.payload.len() != bytes.len()
            || meta.udp_segment_size != 0 && meta.tcp_segment_size != 0
        {
            return None;
        }
        let parts = match h.protocol {
            ip::UDP if device::udp::valid_shape(p, bytes.len(), meta.udp_segment_size) => {
                let u = transport::Udp::parse(p.payload).ok()?;
                if self.can_coalesce(sockets, h, u.src_port, u.dst_port, meta.ingress_index) {
                    return Some(false);
                }
                device::segment_udp(bytes, core::mem::take(&mut meta.udp_segment_size)).ok()?
            }
            ip::TCP if meta.tcp_segment_size != 0 => {
                let t = transport::Tcp::parse(p.payload).ok()?;
                if !device::valid_tcp_shape(&t, meta.tcp_segment_size) {
                    return None;
                }
                if self.can_coalesce(sockets, h, t.src_port, t.dst_port, meta.ingress_index) {
                    return Some(false);
                }
                device::segment_tcp(bytes, core::mem::take(&mut meta.tcp_segment_size)).ok()?
            }
            _ => return None,
        };
        self.ingress = Some((parts.into_iter(), meta));
        Some(true)
    }
    pub(super) fn raw_input(
        &mut self,
        sockets: &mut SocketSet<'_>,
        bytes: &[u8],
        h: IpHeader,
        meta: PacketMeta,
    ) -> bool {
        let mut handled = false;
        sockets.deliver(Key::Raw(h.source.is_ipv6(), h.protocol), |socket| {
            if let Socket::Raw(s) = socket {
                handled |= s.enqueue_ip_packet(
                    bytes,
                    meta.ingress_index,
                    (self.cx.config.receive_clock)(),
                );
            }
        });
        handled
    }
    // First rank matching binds. Select a specific reuse group by the
    // winning bind, then use the same rendezvous hash for data and ICMP.
    fn udp_owner(
        &self,
        sockets: &SocketSet<'_>,
        local: SocketAddr,
        peer: SocketAddr,
        interface: u32,
    ) -> Option<SocketHandle> {
        let matches = || {
            sockets
                .candidates(Key::Datagram(local.port()))
                .filter_map(|h| {
                    let (rank, order, group) =
                        sockets.get::<udp::Socket>(h).rank(local, peer, interface)?;
                    Some((rank, order, group, h))
                })
        };
        let (best, _, group, first) = matches().max_by_key(|m| (m.0, m.1))?;
        if group.is_none() {
            return Some(first);
        }
        matches()
            .filter(|m| m.0 == best && m.2 == group)
            .max_by_key(|m| affinity(peer, local, m.1))
            .map(|m| m.3)
    }
    pub(super) fn udp_input(
        &mut self,
        sockets: &mut SocketSet<'_>,
        packet: (IpHeader, core::ops::Range<usize>, Vec<u8>),
        meta: PacketMeta,
        raw: bool,
        forwarder: &mut Option<&mut dyn Forwarder>,
    ) -> Option<Output> {
        let (h, range, packet) = packet;
        let payload = &packet[range.clone()];
        let v4 = h.source.is_ipv4();
        if !transport::valid_checksum(h.source, h.destination, ip::UDP, payload) {
            if v4 {
                self.cx.counters.udp_invalid += 1;
            }
            return None;
        }
        let message = transport::Udp::parse(payload).ok()?;
        if message.dst_port == 0 {
            return None;
        }
        let peer = SocketAddr::new(h.source, message.src_port);
        let local = SocketAddr::new(h.destination, message.dst_port);
        #[cfg(feature = "multicast")]
        if h.destination.is_multicast() && self.multicast.is_some() {
            self.receive_multicast(sockets, peer, local, meta, payload);
            return None;
        }
        if let Some(handle) = self.udp_owner(sockets, local, peer, meta.ingress_index) {
            let socket = sockets.udp_receiver(handle);
            let empty = !socket.can_recv();
            let n = message.payload.len();
            let data = range.start + 8..range.start + 8 + n;
            let metadata = udp::UdpMetadata {
                endpoint: peer,
                local_address: Some(local.ip()),
                local_port: local.port(),
                meta,
                received_ns: (self.cx.config.receive_clock)(),
            };
            match socket.deliver_packet(metadata, packet, data) {
                Ok(true) => {
                    if empty && let Some(token) = socket.reader {
                        self.cx.udp_ready.push(token);
                    }
                    self.cx.udp_pressure |= socket.receive_pressure(n);
                }
                Err(_) if v4 => self.cx.counters.udp_rcvbuf_errors += 1,
                _ => {}
            }
            return None;
        }
        if h.destination.is_multicast() || matches!(h.destination,IpAddr::V4(a) if a.is_broadcast())
        {
            return None;
        }
        if let Some(handler) = forwarder {
            if !sockets.has_room() || !valid_source(h.source) {
                return None;
            }
            let flow = Flow {
                source: peer,
                destination: local,
                meta,
            };
            match handler.udp(flow, message) {
                Decision::Drop => return None,
                Decision::Reject => {}
                Decision::Accept(mut socket) => {
                    socket.bind(local).ok()?;
                    socket.set_ingress_device(meta.ingress_index);
                    socket.set_receive_peer(Some(peer));
                    match socket.deliver(
                        peer,
                        local,
                        meta,
                        payload,
                        (self.cx.config.receive_clock)(),
                    ) {
                        Ok(true) => {
                            if let Some(token) = socket.reader {
                                self.cx.udp_ready.push(token);
                            }
                            let h = sockets.add(Socket::Udp(socket));
                            handler.opened(flow, ip::UDP, h);
                        }
                        Err(_) if v4 => self.cx.counters.udp_rcvbuf_errors += 1,
                        _ => {}
                    }
                    return None;
                }
            }
        }
        if v4 {
            self.cx.counters.udp_no_ports += 1;
        }
        if raw {
            return None;
        }
        let n = if v4 { 548 } else { 1232 };
        self.icmp_reply(
            h,
            icmp::Message {
                kind: if v4 { 3 } else { 1 },
                code: if v4 { 3 } else { 4 },
                parameter: [0; 4],
                data: &packet[..n.min(range.end)],
            },
        )
    }
    fn reply_endpoints(&self, h: IpHeader) -> bool {
        valid_source(h.source)
            && valid_source(h.destination)
            && !self
                .cx
                .addresses
                .iter()
                .any(|a| a.is_broadcast(h.source) || a.is_broadcast(h.destination))
    }
    fn icmp_reply(&mut self, h: IpHeader, m: icmp::Message<'_>) -> Option<Output> {
        if !self.reply_endpoints(h) {
            return None;
        }
        if matches!((h.source.is_ipv4(), m.kind), (true, 0) | (false, 129)) {
            if !self.cx.echoes.allow(self.cx.now) {
                self.cx.protection.echo_replies_limited += 1;
                return None;
            }
        } else if !self.cx.errors.allow(self.cx.now) {
            self.cx.protection.icmp_errors_limited += 1;
            return None;
        }
        let mut reply = IpHeader::new(
            h.destination,
            h.source,
            if h.source.is_ipv4() {
                ip::ICMP
            } else {
                ip::ICMPV6
            },
        );
        reply.traffic_class = h.traffic_class;
        let n = reply.size();
        let mut bytes = vec![0; n + 8 + m.data.len()];
        reply.emit(&mut bytes, 8 + m.data.len()).ok()?;
        m.emit(reply.source, reply.destination, &mut bytes[n..])
            .ok()?;
        Some((bytes, PacketMeta::default()))
    }
    pub(super) fn icmp_input(
        &mut self,
        sockets: &mut SocketSet<'_>,
        p: IpPacket<'_>,
        meta: PacketMeta,
    ) -> Option<Output> {
        let h = p.header;
        if !icmp::valid_checksum(h.source, h.destination, p.payload) {
            return None;
        }
        let msg = icmp::Message::parse(p.payload).ok()?;
        let v4 = h.source.is_ipv4();
        match (v4, msg.kind) {
            (true, 8) | (false, 128) if msg.code == 0 => {
                return self.icmp_reply(
                    h,
                    icmp::Message {
                        kind: if v4 { 0 } else { 129 },
                        ..msg
                    },
                );
            }
            (true, 0) | (false, 129) => {
                sockets.deliver(Key::Echo(msg.identifier()), |socket| {
                    if let Socket::Icmp(s) = socket {
                        s.deliver(h, meta, p.payload, (self.cx.config.receive_clock)());
                    }
                });
            }
            (true, 3 | 11 | 12) | (false, 1..=4) => {
                if !valid_source(h.source) {
                    return None;
                }
                let (error, quote) = msg.report(!v4).ok()?;
                let q = quote.header;
                let data = quote.payload;
                if q.source != h.destination || data.len() < 8 || !valid_source(q.destination) {
                    return None;
                }
                let report = |socket: &Socket| {
                    let observer = match socket {
                        Socket::Raw(s) => s.errors.as_ref(),
                        Socket::Icmp(s) => s.errors.as_ref(),
                        _ => None,
                    };
                    if let Some(observer) = observer {
                        observer.report(&h, &q, error, data, meta.ingress_index);
                    }
                };
                sockets.deliver(Key::Raw(q.source.is_ipv6(), q.protocol), |s| report(s));
                if matches!(q.protocol, ip::ICMP | ip::ICMPV6) {
                    sockets.deliver(Key::Echo(u16::from_be_bytes([data[4], data[5]])), |s| {
                        report(s)
                    });
                }
                if matches!(q.protocol, ip::TCP | ip::UDP) {
                    let local = SocketAddr::new(q.source, u16::from_be_bytes([data[0], data[1]]));
                    let peer =
                        SocketAddr::new(q.destination, u16::from_be_bytes([data[2], data[3]]));
                    if q.protocol == ip::TCP {
                        if let Some(handle) = sockets.stream(local, peer, meta.ingress_index) {
                            let seq = u32::from_be_bytes(data[4..8].try_into().unwrap());
                            sockets
                                .get_mut::<crate::socket::tcp::Socket>(handle)
                                .control(&mut self.cx, seq, error);
                        }
                        return None;
                    }
                    let n = usize::from(u16::from_be_bytes([data[4], data[5]]));
                    if n >= 8
                        && let Some(handle) =
                            self.udp_owner(sockets, local, peer, meta.ingress_index)
                    {
                        let socket = sockets.get_mut::<udp::Socket>(handle);
                        let notify = socket.report(
                            self.cx.now,
                            h.source,
                            peer,
                            error,
                            &data[8..n.min(data.len())],
                        );
                        if notify && let Some(id) = socket.reader {
                            self.cx.udp_ready.push(id);
                        }
                    }
                }
            }
            _ => {}
        }
        None
    }
}

impl Interface {
    pub(super) fn tcp_input(
        &mut self,
        sockets: &mut SocketSet<'_>,
        p: IpPacket<'_>,
        meta: PacketMeta,
        forwarder: &mut Option<&mut dyn Forwarder>,
    ) -> Option<Output> {
        use crate::socket::tcp;
        use transport::{ACK, RST, SYN, Tcp};
        let h = p.header;
        if crate::wire::checksum::transport(h.source, h.destination, ip::TCP, p.payload) != Ok(0) {
            return None;
        }
        let seg = Tcp::parse(p.payload).ok()?;
        // A connect to port zero follows the normal closed-port path.
        // Its reply has source port zero and must reach the active opener.
        if (seg.src_port == 0 && !seg.has(RST))
            || !valid_source(h.destination)
            || !valid_source(h.source)
        {
            return None;
        }
        let local = SocketAddr::new(h.destination, seg.dst_port);
        let peer = SocketAddr::new(h.source, seg.src_port);
        let segments = if meta.tcp_segment_size == 0 {
            1
        } else {
            seg.payload
                .len()
                .div_ceil(usize::from(meta.tcp_segment_size))
                .clamp(1, 64)
        };
        self.cx.counters.in_segs += segments as u64;
        let mut owner = sockets.stream(local, peer, meta.ingress_index);
        let opening = seg.dst_port != 0 && seg.has(SYN) && !seg.has(ACK | RST);
        // Keep the old timer and tuple until the new SYN has passed
        // listener selection, backlog, admission and the receive filter.
        let mut reopening = None;
        if opening
            && !seg.has(transport::FIN)
            && let Some(old) = owner
            && let Some(sequence) = sockets.get::<tcp::Socket>(old).reopen_sequence(seg)
        {
            reopening = Some((old, sequence));
            owner = None;
        }
        let cookie_ack = owner.is_none()
            && seg.dst_port != 0
            && seg.has(ACK)
            && !seg.has(SYN | RST)
            && self.cookies.as_ref().is_some_and(|c| c.recent(self.cx.now));
        if owner.is_none() && (opening || cookie_ack) {
            // Include occupied backlog slots in ranking so a saturated
            // device-specific listener never leaks SYNs to a wildcard bind.
            let best = sockets
                .candidates(Key::Listener(local.port()))
                .filter_map(|handle| {
                    let s = sockets.get::<tcp::Socket>(handle);
                    if !s.accepts_device(meta.ingress_index) || !s.listens_on_address(local.ip()) {
                        return None;
                    }
                    let idle = s.is_listening();
                    let passive = s.passive_since();
                    let affinity = affinity(peer, local, s.rank);
                    // A cookie must return to the same reuse-port listener
                    // even when an unrelated member gains an idle slot.
                    let rank = (
                        s.specific,
                        s.device != 0,
                        idle || passive.is_some(),
                        idle && !cookie_ack,
                        self.cookies.is_some().then_some(affinity),
                        idle,
                        passive.map(core::cmp::Reverse),
                        affinity,
                    );
                    Some((rank, handle))
                })
                .max_by_key(|(rank, _)| *rank);
            // Traffic for other listeners retains ordinary closed-port
            // handling even when this interface recently sent a cookie.
            if let Some(((_, _, available, ..), handle)) = best
                && (!cookie_ack || sockets.cookie_scope(handle) != 0)
            {
                if !available {
                    return None;
                }
                let flow = Flow {
                    source: peer,
                    destination: local,
                    meta,
                };
                if cookie_ack {
                    if self.reply_endpoints(h) {
                        self.accept_cookie(sockets, handle, flow, seg, p.payload, h.traffic_class);
                    }
                    return None;
                }
                if !sockets.get::<tcp::Socket>(handle).is_listening() {
                    if seg.has(transport::FIN) {
                        return None;
                    }
                    if self.cookies.is_some() {
                        // A TIME_WAIT replacement must inherit its old sequence.
                        // Leave it and the occupied listener intact until a retry.
                        if reopening.is_some() || !self.reply_endpoints(h) {
                            return None;
                        }
                        return self.issue_cookie(sockets, handle, flow, seg, p.payload);
                    }
                }
                owner = Some(handle);
            }
        }
        if let Some(handle) = owner {
            let socket = sockets.get_mut::<tcp::Socket>(handle);
            socket.input(&mut self.cx, local, peer, seg, p.payload, h.traffic_class);
            socket.received_segments(segments);
            if let Some((old, sequence)) = reopening
                && socket.state() == tcp::State::SynReceived
                && socket.local_endpoint() == Some(local)
                && socket.remote_endpoint() == Some(peer)
            {
                socket.inherit_time_wait_sequence(sequence);
                sockets
                    .get_mut::<tcp::Socket>(old)
                    .retire_time_wait(&mut self.cx);
            }
            return None;
        }
        if let Some(handler) = forwarder
            && opening
            && !seg.has(transport::FIN)
        {
            if !sockets.has_room() {
                return None;
            }
            let flow = Flow {
                source: peer,
                destination: local,
                meta,
            };
            match handler.tcp(flow, seg) {
                Decision::Drop => return None,
                Decision::Reject => {}
                Decision::Accept(mut socket) => {
                    socket.listen(local).ok()?;
                    socket.set_bind_priority(meta.ingress_index, 0, true);
                    socket.input(&mut self.cx, local, peer, seg, p.payload, h.traffic_class);
                    if socket.state() != tcp::State::SynReceived {
                        return None;
                    }
                    if let Some((old, sequence)) = reopening {
                        socket.inherit_time_wait_sequence(sequence);
                        sockets
                            .get_mut::<tcp::Socket>(old)
                            .retire_time_wait(&mut self.cx);
                    }
                    socket.detach_listener();
                    let handle = sockets.add(Socket::Tcp(socket));
                    sockets
                        .get_mut::<tcp::Socket>(handle)
                        .observe_io(Some(handle));
                    handler.opened(flow, ip::TCP, handle);
                    return None;
                }
            }
        }
        if reopening.is_some() && forwarder.is_none() {
            return None;
        }
        let reply = seg.reset()?;
        if !self.reply_endpoints(h) {
            return None;
        }
        if !self.cx.resets.allow(self.cx.now) {
            self.cx.protection.resets_limited += 1;
            return None;
        }
        let envelope = IpHeader::new(h.destination, h.source, ip::TCP);
        let n = envelope.size();
        let mut bytes = vec![0; n + 20];
        envelope.emit(&mut bytes, 20).ok()?;
        reply.emit(h.destination, h.source, &mut bytes[n..]).ok()?;
        self.cx.counters.out_segs += 1;
        self.cx.counters.out_rsts += 1;
        Some((bytes, PacketMeta::default()))
    }
}
