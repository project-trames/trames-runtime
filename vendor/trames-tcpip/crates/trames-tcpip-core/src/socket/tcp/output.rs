use super::*;
type Output = (Vec<u8>, PacketMeta);

/// A borrow of the retransmission queue. Only the wire sink serializes IP
/// and TCP headers. A private link consumes the typed segment synchronously.
struct Segment<'a> {
    ip: ip::IpHeader,
    tcp: Tcp<'a>,
    tail: &'a [u8],
    mark: u32,
    segments: usize,
    tcp_segment_size: u16,
}
impl Segment<'_> {
    // Segment directly from the two slices of the send queue. Only a
    // private TCP queue with room for the complete run uses this path.
    // Keep ordinary wire packets, including per-segment checksums, in
    // the interface's existing ordered segmentation queue.
    fn encode_run(self, pending: &mut Option<crate::iface::Segments>) -> Option<Output> {
        debug_assert!(self.segments > 1 && pending.is_none());
        let mss = usize::from(self.tcp_segment_size);
        let mut frames = Vec::with_capacity(self.segments);
        let a = self.tcp.payload;
        let b = self.tail;
        for i in 0..self.segments {
            let start = i * mss;
            let end = (start + mss).min(a.len() + b.len());
            let mut tcp = self.tcp;
            tcp.seq = tcp.seq.wrapping_add(start as u32);
            if i + 1 != self.segments {
                tcp.flags &= !PSH;
            }
            tcp.payload = &a[start.min(a.len())..end.min(a.len())];
            let tail = &b[start.saturating_sub(a.len())..end.saturating_sub(a.len())];
            let mut ip = self.ip;
            ip.id = ip.id.wrapping_add(i as u16);
            let part = Self {
                ip,
                tcp,
                tail,
                mark: self.mark,
                segments: 1,
                tcp_segment_size: 0,
            };
            frames.push(part.encode()?.0);
        }
        let meta = PacketMeta {
            mark: self.mark,
            ..Default::default()
        };
        let mut frames = frames.into_iter();
        let first = frames.next()?;
        *pending = Some((frames, meta));
        Some((first, meta))
    }

    fn encode(self) -> Option<Output> {
        let head = self.ip.size();
        let header = self.tcp.header_len();
        let n = header + self.tcp.payload.len() + self.tail.len();
        // Initialize only the headers. Each run segment gets its payload
        // directly from the two ring slices, including a wrapped MSS.
        let mut packet = Vec::with_capacity(head + n);
        packet.resize(head + header, 0);
        packet.extend_from_slice(self.tcp.payload);
        packet.extend_from_slice(self.tail);
        self.ip.emit(&mut packet, n).ok()?;
        self.tcp
            .emit_in_place(self.ip.source, self.ip.destination, &mut packet[head..])
            .ok()?;
        Some((
            packet,
            PacketMeta {
                mark: self.mark,
                tcp_segment_size: self.tcp_segment_size,
                ..Default::default()
            },
        ))
    }
}

fn earlier(slot: &mut Option<Instant>, next: Option<Instant>) {
    if let Some(t) = next
        && slot.is_none_or(|old| old > t)
    {
        *slot = Some(t);
    }
}

impl Socket {
    pub(super) fn fin_needed(&self) -> bool {
        !self.tx.fin
            && matches!(
                self.state,
                State::FinWait1 | State::Closing | State::LastAck
            )
    }
    fn congestion_room(&self) -> usize {
        let window = self.path.window();
        let room = window.saturating_sub(self.tx.flight);
        if self.sack || self.tx.recovery.is_some() || self.tx.urgent.is_some() {
            return room;
        }
        let mss = self.send_mss();
        if self.tx.pending() < mss {
            return room;
        }
        // Limited Transmit (RFC 3042) for non-SACK flows at risk of
        // running out of duplicate ACKs. Lend up to one full segment
        // per ACK. Count bytes already sent above cwnd against the loan.
        if (1..=2).contains(&self.tx.dup) && window <= 4 * mss {
            let bound = window + usize::from(self.tx.dup) * mss;
            let full = bound.saturating_sub(self.tx.flight) / mss;
            if full != 0 {
                return room.max(full * mss);
            }
        }
        // With no SACK ranges the repair clock counts duplicate ACKs as
        // whole segments. Avoid fragmenting a bulk write on tiny credits.
        if self.tx.flight >= mss && room < mss / 2 {
            return 0;
        }
        room
    }
    fn send_room(&self) -> usize {
        let credit = self.tx.prr.as_ref().map_or_else(
            || {
                self.congestion_room().min(
                    self.pacing_window()
                        .unwrap_or(usize::MAX)
                        .saturating_sub(self.tx.flight),
                )
            },
            |r| r.credit,
        );
        self.tx
            .window
            .saturating_sub(self.tx.flight)
            .min(credit)
            .min(self.restart_room(self.tx.flight))
    }
    fn data_ready(&mut self, now: Instant) -> bool {
        let n = self.tx.pending().min(self.send_room());
        if n == 0 {
            return false;
        }
        let forced = self
            .tx
            .push
            .is_some_and(|end| (end.wrapping_sub(self.tx.next()) as i32) > 0);
        if n >= self.send_mss() || self.fin_needed() || forced || self.tx.urgent.is_some() {
            return true;
        }
        if self.cork {
            return *self
                .tx
                .cork_until
                .get_or_insert(now + Duration::from_millis(200))
                <= now;
        }
        !self.nagle || self.tx.flight == 0 || self.tx.pending() >= self.send_mss()
    }
    /// Recompute only for a touched socket. There is no timer for an ordinary
    /// idle stream, including a stream with USER_TIMEOUT and no outstanding IO.
    pub(crate) fn deadline(&mut self, now: Instant) -> Option<Instant> {
        if self.reset {
            return Some(now);
        }
        match self.state {
            State::Closed | State::Listen => return None,
            State::SynSent | State::SynReceived => {
                if self.syn_count == 0 || self.tx.resend {
                    return Some(now);
                }
                let mut at = self.handshake_until;
                earlier(&mut at, self.tx.rto);
                return at;
            }
            State::TimeWait => {
                return if self.immediate {
                    Some(now)
                } else {
                    self.close_at
                };
            }
            _ => {}
        }
        self.rx.tune(now, self.path.srtt_us);
        if self.immediate
            || self.window_to_update()
            || self.fin_needed() && self.tx.pending() == 0 && self.send_room() > 0
        {
            return Some(now);
        }
        if self.tx.window == 0
            && (self.tx.pending() != 0 || self.fin_needed())
            && !self.tx.outstanding()
        {
            self.tx.stall.get_or_insert(now);
            self.tx.blocked.get_or_insert(now + self.persist_interval());
        }
        let mut at = self.ack_due;
        let ready = self.tx.resend || self.data_ready(now);
        if ready {
            earlier(&mut at, Some(self.pacer.at(now)));
        } else if self.tx.window == 0 || self.tx.recovery.is_none() {
            // A repair waiting for delivery credit still has a backlog.
            self.pacer.idle();
        }
        earlier(&mut at, self.tx.rto);
        earlier(&mut at, self.tx.scoreboard.timer);
        earlier(&mut at, self.tx.tail.at);
        earlier(&mut at, self.tx.blocked);
        earlier(&mut at, self.accept_at);
        if !ready && self.tx.pending() != 0 && self.send_room() > 0 {
            earlier(&mut at, self.tx.cork_until);
        }
        if let (Some(start), Some(d)) = (self.tx.stall, self.user_timeout) {
            earlier(&mut at, Some(start + d));
        }
        earlier(&mut at, self.probe_at());
        at
    }
    fn ip_header(&self, local: SocketAddr, peer: SocketAddr) -> ip::IpHeader {
        let mut ip = ip::IpHeader::new(local.ip(), peer.ip(), ip::TCP);
        ip.hop_limit = self.hops;
        ip.traffic_class = self.class[usize::from(local.is_ipv6())] & !3;
        ip.dont_fragment = self.df && local.is_ipv4();
        ip
    }
    pub(crate) fn cookie_settings(&self, syn: Tcp<'_>) -> Option<(u8, bool)> {
        (self.ts_clock && self.ts_generator.is_none() && syn.options.timestamp.is_some())
            .then(|| (self.rx.scale(), self.ecn.accepts(syn)))
    }
    pub(crate) fn cookie_reply(
        &self,
        cx: &mut Context,
        flow: crate::iface::Flow,
        mut tcp: Tcp<'_>,
    ) -> Option<Output> {
        let (local, peer) = (flow.destination, flow.source);
        let mut ip = self.ip_header(local, peer);
        let mtu = if local.is_ipv4() {
            ip.id = cx.ipv4_id(1);
            cx.mtu
        } else {
            cx.ipv6_mtu
        };
        tcp.src_port = local.port();
        tcp.dst_port = peer.port();
        tcp.window = self.rx.initial_window();
        tcp.options.mss = Some(self.mss_for(mtu, local.is_ipv6()) as u16);
        Segment {
            ip,
            tcp,
            tail: &[],
            mark: self.mark,
            segments: 1,
            tcp_segment_size: 0,
        }
        .encode()
    }
    fn options(&self, syn: bool, now: Instant) -> Options {
        let mut o = Options::default();
        if syn {
            o.mss = Some(self.local_mss() as u16);
            o.sack_permitted = self.sack;
            if self.state == State::SynSent || self.scale_enabled {
                o.scale = Some(self.rx.scale());
            }
        } else if self.sack {
            // Even the smallest learned IPv4 MTU must leave payload room
            // after timestamp and padded SACK options.
            let options = self
                .mtu
                .saturating_sub(if self.local.unwrap().is_ipv6() {
                    61
                } else {
                    41
                })
                .min(40)
                & !3;
            let head = if self.timestamp_enabled() { 12 } else { 2 };
            o.sack = self.rx.sacks((options.saturating_sub(head) / 8).min(4));
        }
        if self.ts_clock && (self.state == State::SynSent || self.ts_peer.is_some()) {
            let sent = self
                .ts_generator
                .map_or_else(|| now.total_millis() as u32, |clock| clock());
            o.timestamp = Some((sent, self.ts_peer.unwrap_or(0)));
        }
        o
    }
    pub(crate) fn output(
        &mut self,
        cx: &mut Context,
        device: &impl crate::device::Device,
        burst: usize,
        pending: &mut Option<crate::iface::Segments>,
    ) -> Option<Output> {
        let old = self.readiness();
        let size =
            if self.can_aggregate() && self.tx.pending() > self.send_mss() && !self.fin_needed() {
                if burst > 1 {
                    65535
                } else {
                    self.local
                        .zip(self.peer)
                        .map_or(0, |(a, b)| device.tcp_gso_max_size(a, b))
                }
            } else {
                0
            };
        let limit = if burst > 1 { burst.min(64) } else { 64 };
        // Scope a more specific path limit to this sender. Other peers on
        // the same link retain the driver's full MTU.
        #[cfg(feature = "routing")]
        let original = (cx.mtu, cx.ipv6_mtu);
        #[cfg(feature = "routing")]
        if let Some((local, peer)) = self.local.zip(self.peer)
            && let Some(path) = device.local_route(cx, Some(local.ip()), peer.ip(), self.mark)
        {
            cx.mtu = cx.mtu.min(path.mtu);
            cx.ipv6_mtu = cx.ipv6_mtu.min(path.mtu);
        }
        let result = self.emit::<false>(cx, size, limit).and_then(|segment| {
            if burst > 1 && segment.segments > 1 {
                segment.encode_run(pending)
            } else {
                segment.encode()
            }
        });
        #[cfg(feature = "routing")]
        {
            (cx.mtu, cx.ipv6_mtu) = original;
        }
        self.check_ready(old, cx);
        result
    }
    /// The transport is established, has been accepted, and has no
    /// per-segment filter or out-of-band state. The link owner is still
    /// responsible for checking routing, capture and endpoint ownership.
    pub fn can_aggregate(&self) -> bool {
        self.state == State::Established
            && !self.queued
            && self.filter.is_none()
            && !self.no_reader
            && !self.reset
            && self.tx.urgent.is_none()
            && self.mark == 0
            && self.local.is_some()
    }
    pub(crate) fn virtual_peer(&self, other: &Self) -> bool {
        self.can_aggregate() && self.local == other.peer && self.tx.next() == other.rx.ack()
    }

    pub(crate) fn received_segments(&mut self, segments: usize) {
        if segments > 1 && self.ack_due.is_some() {
            self.immediate = true;
        }
    }

    // Called only after both endpoints and the link have admitted offload.
    pub(crate) fn deliver_virtual(
        &mut self,
        cx: &mut Context,
        receiver: &mut Self,
        rx: &mut Context,
    ) -> Option<crate::iface::VirtualTransfer> {
        let old = self.readiness();
        let result = self.emit::<true>(cx, 65535, 64).map(|output| {
            let t = output.tcp;
            debug_assert!(output.tail.is_empty());
            let segments = output.segments;
            let bytes = t.payload.len() + (output.ip.size() + t.header_len()) * segments;
            rx.counters.in_segs += segments as u64;
            let local = SocketAddr::new(output.ip.destination, t.dst_port);
            let peer = SocketAddr::new(output.ip.source, t.src_port);
            receiver.input(rx, local, peer, t, &[], output.ip.traffic_class);
            // A coalesced receive represents more than one ACK opportunity.
            receiver.received_segments(segments);
            crate::iface::VirtualTransfer {
                segments,
                bytes,
                payload: t.payload.len(),
            }
        });
        self.check_ready(old, cx);
        result
    }
    fn emit<const TYPED: bool>(
        &mut self,
        cx: &mut Context,
        gso_max_size: usize,
        max_segments: usize,
    ) -> Option<Segment<'_>> {
        let local = self.local?;
        let peer = self.peer?;
        let now = cx.now;
        self.update_mtu(cx);
        if self.close_at.is_some_and(|at| at <= now) {
            self.state = State::Closed;
            self.close_at = None;
            return None;
        }
        if self.accept_at.is_some_and(|at| at <= now) {
            self.accept_at = None;
        }
        let syn = matches!(self.state, State::SynSent | State::SynReceived);
        let rto = self.tx.rto.is_some_and(|d| d <= now);
        if !self.reset
            && (self.handshake_until.is_some_and(|d| d <= now)
                || syn && rto && self.syn_count > u16::from(self.syn_retries)
                || self.stalled(now, rto))
        {
            self.fail(cx, self.soft_error.unwrap_or(Failure::TimedOut));
            return None;
        }
        if !self.reset && self.probe_expired(now) {
            self.fail(cx, Failure::TimedOut);
            self.reset = true;
        }
        let mut options = if self.reset {
            Options::default()
        } else {
            self.options(syn, now)
        };
        let mut flags = if self.state == State::SynSent { 0 } else { ACK };
        let mut seq = self.tx.next();
        let mut start = self.tx.flight;
        let mut count = 0;
        let mut segments = 1;
        let mut tcp_segment_size = 0;
        let mut urgent = 0;
        let mut new_data = false;
        if self.reset {
            flags = RST | ACK;
            self.reset = false;
        } else if syn {
            flags |= SYN
                | self
                    .ecn
                    .syn(self.state == State::SynSent, self.syn_count != 0);
            seq = self.tx.una.wrapping_sub(1);
            count = self.fast_syn(cx, &mut options);
            if self.syn_count != 0 {
                if rto {
                    self.path.reduce(0, CongestionEvent::Timeout);
                }
                cx.counters.syn_retrans += 1;
                cx.counters.retrans_segs += 1;
            } else {
                self.handshake_until.get_or_insert(now + self.syn_timeout);
                self.path.sent(self.tx.una, now);
            }
            self.syn_count = self.syn_count.saturating_add(1);
            self.tx.resend = false;
            self.tx.rto = Some(now + self.path.rto());
        } else {
            if rto && self.tx.outstanding() {
                self.mtu_timeout(cx);
            }
            let mss = self
                .local_mss()
                .min(self.tx.peer_mss.max(1))
                .saturating_sub(options.size())
                .max(1);
            if rto && self.tx.outstanding() {
                self.congestion_event(self.tx.flight, CongestionEvent::Timeout);
                self.tx.dup = 0;
                self.restart_repairs(now);
            } else {
                self.rack_expired(now);
            }
            self.pacer.prepare(now, &self.tx, mss);
            let paced = self.pacer.at(now) <= now;
            let probe = self.tx.tail.at.is_some_and(|at| at <= now);
            let new_probe =
                probe && paced && self.tx.pending() != 0 && self.tx.window > self.tx.flight;
            let repair =
                (self.tx.resend && (rto || paced) || probe && !new_probe) && self.tx.outstanding();
            let persist = self.tx.blocked.is_some_and(|at| at <= now);
            let ready = !repair && !persist && paced && (new_probe || self.data_ready(now));
            if ready
                && self.tx.flight == 0
                && let Some(model) = &mut self.path.bbr
            {
                model.restart(now, self.tx.una, &mut self.path.cwnd);
            }
            let rate = self.pacing_rate();
            if repair {
                let tail = probe && !self.tx.resend;
                self.tx.resend = false;
                let (lo, len) = if tail {
                    let n = self.tx.tail.last_size.min(self.tx.flight).min(mss);
                    (self.tx.flight - n, n)
                } else {
                    self.tx
                        .scoreboard
                        .repair(self.tx.una)
                        .unwrap_or((self.tx.flight, 0))
                };
                start = lo;
                seq = self.tx.una.wrapping_add(start as u32);
                count = mss
                    .min(len)
                    .min(self.restart_room(self.tx.flight))
                    .min(self.tx.window.max(1).saturating_sub(start));
                if let Some(prr) = &mut self.tx.prr {
                    count = count.min(prr.credit);
                    prr.spend(count);
                }
                self.search.retransmit(seq, count, now);
                self.tx.scoreboard.retransmit(seq, count, now);
                self.path.cancel_sample();
                if start + count == self.tx.flight {
                    if self.tx.fin {
                        flags |= FIN;
                    }
                    if count != 0 && self.tx.pending() == 0 {
                        flags |= PSH;
                    }
                }
                if tail {
                    self.tx.tail.sent(self.tx.next(), true);
                } else if self.tx.prr.is_some() || self.tx.resegment || self.tx.restart_window != 0
                {
                    self.queue_repair();
                }
                self.tx.rto = Some(now + self.path.rto());
                cx.counters.retrans_segs += 1;
            } else if persist {
                // A zero-window probe retransmits the previous sequence point.
                // The peer's current ACK supplies a fresh advertised window.
                seq = self.tx.una.wrapping_sub(1);
                self.live.persist_backoff = (self.live.persist_backoff + 1).min(17);
                self.tx.blocked = Some(now + self.persist_interval());
            } else {
                if ready {
                    new_data = true;
                    // Only new, in-order payload may be batched. Keep the real
                    // MSS for SYN, congestion control, SACK and retransmission.
                    let available = self.tx.pending().min(if new_probe {
                        self.tx.window.saturating_sub(self.tx.flight).min(mss)
                    } else {
                        self.send_room()
                    });
                    let budget = available.min(self.pacer.budget(now, mss, rate));
                    count = budget.min(mss);
                    // A single larger MTU probe needs window space and a
                    // queued witness. Charge its actual length and let the
                    // witness wait for its own pacing deadline.
                    if !TYPED
                        && !new_probe
                        && let Some(payload) = self.probe_payload(now, options.size(), available)
                    {
                        count = payload;
                    } else if gso_max_size != 0 && budget > mss && self.ecn.aggregate() {
                        let headers = if local.is_ipv4() { 40 } else { 60 } + options.size();
                        let cap = gso_max_size.min(65535).saturating_sub(headers) / mss;
                        count = budget.min(mss * cap.clamp(1, max_segments));
                        if self.cork && !self.fin_needed() && self.tx.push.is_none() {
                            count -= count % mss;
                        }
                        segments = count.div_ceil(mss);
                        if segments > 1 {
                            tcp_segment_size = mss as u16;
                        }
                    }
                    self.tx.scoreboard.sent(seq, count, now);
                    if let Some(model) = &mut self.path.bbr {
                        let pipe = self
                            .tx
                            .flight
                            .saturating_sub(self.tx.scoreboard.sacked + self.tx.scoreboard.lost);
                        // A receiver-limited flight can raise the estimate.
                        // It cannot prove that the bottleneck is full.
                        let limited = pipe + count < self.path.cwnd
                            && (self.tx.pending() == count
                                || self.tx.flight + count == self.tx.window);
                        model.transmitting(rate);
                        model.send(now, seq, count, pipe, limited);
                    }
                    self.tx.tail.last_size = if segments > 1 {
                        (count - 1) % mss + 1
                    } else {
                        count
                    };
                    if let Some(prr) = &mut self.tx.prr {
                        prr.spend(count);
                    }
                    self.tx.flight += count;
                    self.tx.cork_until = None;
                    if self.tx.pending() == 0 {
                        flags |= PSH;
                    }
                    cx.counters.orig_data_sent += segments as u64;
                }
                if self.fin_needed() && self.tx.pending() == 0 && self.send_room() > 0 {
                    flags |= FIN;
                    self.tx.fin = true;
                }
                if count != 0 || flags & FIN != 0 {
                    self.live.clear_probes();
                    self.path.sent(self.tx.next(), now);
                    if new_probe {
                        self.tx.tail.sent(self.tx.next(), false);
                        self.tx.rto = Some(now + self.path.rto());
                    } else {
                        self.tx.rto.get_or_insert(now + self.path.rto());
                        if !TYPED {
                            self.schedule_tail(now);
                        }
                    }
                    self.tx.stall.get_or_insert(now);
                } else if !self.immediate
                    && self.ack_due.is_none_or(|at| at > now)
                    && !self.window_to_update()
                {
                    if self.probe_at().is_some_and(|at| at <= now) {
                        self.live.probe(now);
                        seq = self.tx.una.wrapping_sub(1);
                    } else {
                        return None;
                    }
                }
            }
            if count > 0 {
                self.pacer.charge(now, count, rate);
                if self.tx.pending() == 0 && self.tx.recovery.is_none() {
                    self.pacer.idle();
                }
            }
            if let Some(pos) = self.tx.urgent {
                let mark = pos.wrapping_sub(seq) as usize;
                if mark != 0 && mark <= count {
                    urgent = mark as u16;
                    flags |= URG;
                }
            }
        }
        // With a retracted window, SND.NXT may be beyond the only
        // sequence the peer accepts. Acknowledge reverse data at its
        // advertised receive point without rewinding the send queue.
        if count == 0 && flags == ACK && self.tx.window == 0 && self.tx.outstanding() {
            seq = self.tx.una;
        }
        let mut ip = self.ip_header(local, peer);
        if !TYPED && local.is_ipv4() {
            ip.id = cx.ipv4_id(segments);
        }
        self.ecn.output(&mut flags, &mut ip.traffic_class, new_data);
        let window = self.rx.window(syn);
        self.rx.advertised(window, syn);
        self.rx.duplicate = None;
        self.ack_due = None;
        self.immediate = false;
        // The unacknowledged queue can wrap between packets. Copy just
        // this segment into its final wire allocation, leaving the rest
        // in place for cumulative ACK or retransmission.
        let end = start + count;
        if TYPED && count != 0 && end > self.tx.data.as_slices().0.len() {
            self.tx.data.make_contiguous();
        }
        let (a, b) = self.tx.data.as_slices();
        let payload = &a[start.min(a.len())..end.min(a.len())];
        let tail = &b[start.saturating_sub(a.len())..end.saturating_sub(a.len())];
        if flags & ACK != 0 {
            self.last_ack_sent = self.rx.ack();
        }
        let segment = Tcp {
            src_port: local.port(),
            dst_port: peer.port(),
            seq,
            ack: if flags & ACK != 0 { self.rx.ack() } else { 0 },
            window,
            flags,
            options,
            urgent,
            payload,
        };
        cx.counters.out_segs += segments as u64;
        if flags & RST != 0 {
            cx.counters.out_rsts += 1;
        }
        Some(Segment {
            ip,
            tcp: segment,
            tail,
            mark: self.mark,
            segments,
            tcp_segment_size,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limited_transmit_borrows_once_per_duplicate_and_obeys_receive_credit() {
        let mut s = Socket::new(65536, 65536);
        let mss = s.send_mss();
        s.tx.data.resize(10 * mss, 0);
        s.tx.window = 8 * mss;
        s.tx.flight = 3 * mss;
        s.path.cwnd = s.tx.flight;
        assert_eq!(s.send_room(), 0);
        s.tx.dup = 1;
        s.sack = true;
        assert_eq!(s.send_room(), 0);
        s.sack = false;
        assert_eq!(s.send_room(), mss);
        s.tx.flight += mss;
        assert_eq!(s.send_room(), 0);
        s.tx.dup = 2;
        s.tx.window = s.tx.flight;
        assert_eq!(s.send_room(), 0);
        s.tx.window += 4 * mss;
        assert_eq!(s.send_room(), mss);
        s.tx.flight += mss;
        assert_eq!(s.send_room(), 0);
        assert_eq!(s.path.cwnd, 3 * mss);
        s.tx.dup = 3;
        assert_eq!(s.send_room(), 0);
    }

    #[test]
    fn non_sack_bulk_waits_for_credit_but_short_writes_keep_their_room() {
        let mut s = Socket::new(65536, 65536);
        let mss = s.send_mss();
        s.tx.window = 8 * mss;
        s.tx.flight = 2 * mss;
        s.path.cwnd = s.tx.flight + 100;
        s.tx.data.resize(4 * mss, 0);
        assert_eq!(s.send_room(), 0);
        s.sack = true;
        assert_eq!(s.send_room(), 100);
        s.sack = false;
        s.tx.data.truncate(s.tx.flight + 80);
        assert_eq!(s.send_room(), 100);
    }

    #[test]
    fn direct_segmentation_matches_gso_across_payload_and_sequence_wrap() {
        let mss = 1439;
        let data: Vec<u8> = (0..3 * mss + 17).map(|n| (n % 239) as u8).collect();
        for (src, dst) in [("10.0.0.1", "10.0.0.2"), ("fd00::1", "fd00::2")] {
            for split in [0, 1, mss, 2 * mss + 3, data.len() - 1, data.len()] {
                let segment = || {
                    let mut ip =
                        ip::IpHeader::new(src.parse().unwrap(), dst.parse().unwrap(), ip::TCP);
                    ip.id = u16::MAX - 1;
                    let tcp = Tcp {
                        src_port: 4000,
                        dst_port: 5000,
                        seq: u32::MAX - 1000,
                        ack: 937,
                        flags: ACK | PSH,
                        options: Options {
                            timestamp: Some((101, 102)),
                            ..Default::default()
                        },
                        payload: &data[..split],
                        ..Default::default()
                    };
                    Segment {
                        ip,
                        tcp,
                        tail: &data[split..],
                        mark: 0,
                        segments: 4,
                        tcp_segment_size: mss as u16,
                    }
                };
                let (gso, meta) = segment().encode().unwrap();
                let expected = crate::device::segment_tcp(&gso, meta.tcp_segment_size).unwrap();
                let mut pending = None;
                let (first, meta) = segment().encode_run(&mut pending).unwrap();
                let (rest, more) = pending.unwrap();
                assert_eq!(meta, PacketMeta::default());
                assert_eq!(meta, more);
                assert!(core::iter::once(first).chain(rest).eq(expected));
            }
        }
    }
}
