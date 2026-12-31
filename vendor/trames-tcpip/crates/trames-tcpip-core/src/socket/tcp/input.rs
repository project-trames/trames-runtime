use super::*;

pub(super) fn after(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

impl Socket {
    pub(super) fn fail(&mut self, cx: &mut Context, reason: Failure) {
        self.fast_negative(cx);
        if matches!(self.state, State::SynSent | State::SynReceived) {
            cx.counters.attempt_fails += 1;
        } else {
            cx.counters.estab_resets += 1;
        }
        if self.state == State::SynReceived && self.binding.port != 0 {
            // A half-open passive slot can be reused. A completed child keeps
            // its addresses and error until the application's accept.
            self.reset_passive();
        } else {
            self.fast_open = None;
            self.failure = Some(reason);
            self.state = State::Closed;
            self.tx.data = VecDeque::new();
            self.tx.scoreboard = sack::Scoreboard::default();
            self.tx.flight = 0;
            self.tx.fin = false;
            self.handshake_until = None;
            self.accept_at = None;
        }
        self.notify(cx);
    }
    fn reset_passive(&mut self) {
        debug_assert!(self.passive_since().is_some());
        self.fast_reset();
        self.state = State::Listen;
        self.local = None;
        self.peer = None;
        self.syn_count = 0;
        self.challenges = Default::default();
        self.immediate = false;
        self.tx.rto = None;
        self.tx.resend = false;
        self.handshake_until = None;
        self.tx.last_window = None;
        self.ts_peer = None;
        self.learned_mtu = None;
        self.soft_error = None;
        self.ecn.enabled = false;
        self.rx.credit = 0;
        let mode = self.path.mode;
        self.path = Path::default();
        self.path.set_mode(mode);
    }
    fn recycle(&mut self, cx: &mut Context) {
        self.reset_passive();
        cx.counters.attempt_fails += 1;
        cx.protection.half_open_recycled += 1;
    }
    fn passive_open(
        &mut self,
        cx: &mut Context,
        local: SocketAddr,
        peer: SocketAddr,
        syn: Tcp<'_>,
        isn: u32,
    ) {
        self.local = Some(local);
        self.peer = Some(peer);
        self.sack = cx.sack;
        self.tx.una = isn.wrapping_add(1);
        self.handshake_options(cx, syn);
        self.state = State::SynReceived;
        self.last_rx = cx.now;
        self.passive_order = cx.counters.passive_opens;
        cx.counters.passive_opens += 1;
    }
    /// The final ACK has passed both cookie verification and the receive
    /// filter. Restore exactly the options in our SYN-ACK and process the
    /// original ACK once, including any first data, FIN and deferred accept.
    pub(crate) fn complete_cookie(
        &mut self,
        cx: &mut Context,
        flow: crate::iface::Flow,
        ack: Tcp<'_>,
        options: Options,
        class: u8,
    ) {
        let window = self.rx.initial_window();
        if window == 0 && ack.sequence_len() != 0 {
            return;
        }
        let was = self.readiness();
        if self.passive_since().is_some() {
            self.recycle(cx);
        } else if !self.is_listening() {
            return;
        }
        let syn = Tcp {
            flags: SYN,
            seq: ack.seq.wrapping_sub(1),
            window: ack.window,
            options,
            ..Default::default()
        };
        self.passive_open(
            cx,
            flow.destination,
            flow.source,
            syn,
            ack.ack.wrapping_sub(1),
        );
        // The accepting slot may have been added after the SYN-ACK.
        // Honor both directions of the authenticated negotiation.
        self.sack = options.sack_permitted;
        if let Some((_, stamp)) = options.timestamp {
            self.set_timestamps(true);
            self.ecn.enabled = stamp & 256 != 0;
            if self.scale_enabled {
                self.rx.shift = ((stamp >> 4) & 15) as u8;
            }
        }
        self.syn_count = 1;
        self.rx.advertised(window, true);
        // There is no recorded transmission instant to sample for RTT.
        self.process(cx, flow.destination, flow.source, ack, class);
        cx.protection.syn_cookies_accepted += 1;
        if was.0 == State::Listen && self.queued && self.backlog > 1 {
            cx.listener_filled(flow.destination);
        }
        self.check_ready(was, cx);
    }
    fn handshake_options(&mut self, cx: &Context, t: Tcp<'_>) {
        self.rx.start(t.seq);
        self.ecn.negotiate(t);
        self.sack &= t.options.sack_permitted;
        self.scale_enabled = t.options.scale.is_some();
        self.rx.shift = if self.scale_enabled {
            self.rx.scale()
        } else {
            0
        };
        self.tx.scale = t.options.scale.unwrap_or(0);
        self.tx.window = usize::from(t.window); // SYN windows are never scaled.
        self.tx.peer_mss = usize::from(t.options.mss.filter(|m| *m != 0).unwrap_or(
            if self.peer.unwrap().is_ipv4() {
                536
            } else {
                1220
            },
        ));
        self.ts_peer = t.options.timestamp.map(|(val, _)| val);
        self.ts_updated = cx.now;
        self.last_ack_sent = self.rx.ack();
        self.update_mtu(cx);
        self.path.floor_us = cx.config.tcp_min_rto.as_micros().clamp(1000, 60_000_000) as u64;
        self.path.start(self.send_mss());
    }
    fn establish(&mut self, cx: &Context) {
        self.state = State::Established;
        self.handshake_until = None;
        self.tx.rto = None;
        self.tx.resend = false;
        self.last_rx = cx.now;
        self.path.ack(self.tx.una, 0, cx.now);
        self.pacer.reset(&self.path);
        self.tx.tail.sampled = self.path.srtt_us != 0;
        self.start_search(cx);
        if self.queued {
            self.complete = true;
            if self.defer != 0 {
                self.accept_at = Some(cx.now + Duration::from_secs(self.defer.into()));
            }
        }
    }
    pub(super) fn time_wait(&mut self, now: Instant) {
        if self.state != State::TimeWait {
            // Only sequence, timestamp and close state remain active.
            // Preserve any unread application tail across the close.
            self.trim_buffers();
        }
        self.state = State::TimeWait;
        self.last_rx = now;
        self.close_at = Some(now + Duration::from_secs(60));
        self.tx.rto = None;
        self.tx.stall = None;
    }
    /// A delayed SYN from the previous connection must not consume a
    /// listener. Compare sequence numbers and negotiated timestamps modulo
    /// 2^32, and give the new sender a sequence beyond our previous FIN.
    pub(crate) fn reopen_sequence(&self, syn: Tcp<'_>) -> Option<u32> {
        if self.state != State::TimeWait {
            return None;
        }
        let mut fresh = after(syn.seq, self.rx.ack());
        if self.timestamp_enabled()
            && let (Some(last), Some((ts, _))) = (self.ts_peer, syn.options.timestamp)
        {
            if after(last, ts) {
                return None;
            }
            fresh |= after(ts, last);
        }
        fresh.then(|| self.tx.next().wrapping_add(65537))
    }
    pub(crate) fn retire_time_wait(&mut self, cx: &mut Context) {
        debug_assert_eq!(self.state, State::TimeWait);
        self.state = State::Closed;
        self.immediate = false;
        self.close_at = None;
        self.notify(cx);
    }
    fn acknowledge(&mut self, cx: &mut Context, t: Tcp<'_>) {
        let n = t.ack.wrapping_sub(self.tx.una) as usize;
        if n > self.tx.flight + usize::from(self.tx.fin) {
            return;
        }
        let old = self.tx.window;
        if self
            .tx
            .last_window
            .is_none_or(|(seq, ack)| after(t.seq, seq) || seq == t.seq && !after(ack, t.ack))
        {
            self.tx.window = usize::from(t.window) << self.tx.scale;
            self.tx.last_window = Some((t.seq, t.ack));
        } else {
            // A retransmission can carry a fresh ACK on an older SEG.SEQ.
            // Keep the accepted window's right edge fixed as SND.UNA moves.
            self.tx.window = old.saturating_sub(n);
        }
        if self.tx.window != 0 {
            self.tx.blocked = None;
            self.live.persist_backoff = 0;
        }
        // A reply to a keepalive is progress even at zero window. A
        // pending zero-window write, however, still has a delivery stall.
        if !self.tx.outstanding() && self.tx.blocked.is_none() {
            self.tx.stall = None;
        }
        let mut dsack = None;
        if let Some(&(left, right)) = t.options.sack.first()
            && left != right
            && self.sack
        {
            if !after(right, t.ack) {
                cx.counters.dsack_recv += 1;
                dsack = Some(right);
            } else if t.options.sack[1..]
                .iter()
                .any(|&(lo, hi)| lo != hi && !after(lo, left) && !after(right, hi))
            {
                cx.counters.dsack_ofo_recv += 1;
                dsack = Some(right);
            }
        }
        if n > 0 && self.search.confirm(t.ack, cx.now, self.path.srtt_us) {
            self.update_mtu(cx);
        }
        let restart = self.tx.restart_window != 0;
        let recovering = self.recovery_ack(cx.now, t, old, dsack);
        let marked = self.congestion_echo(t);
        if n == 0 {
            return;
        }
        self.soft_error = None;
        if self.tx.urgent.is_some_and(|mark| !after(mark, t.ack)) {
            self.tx.urgent = None;
        }
        if self.tx.push.is_some_and(|mark| !after(mark, t.ack)) {
            self.tx.push = None;
        }
        self.tx.una = t.ack;
        let bytes = n.min(self.tx.flight);
        self.tx.flight -= bytes;
        // Slow start on cumulative progress after a timeout. A large
        // cumulative ACK (including previously SACKed bytes) earns at
        // most one MSS. Keep PRR and MTU repair on their own rules.
        let growth = if marked {
            0
        } else if restart {
            bytes.min(self.send_mss())
        } else if recovering
            || self
                .pacing_window()
                .is_some_and(|limit| limit < self.path.cwnd)
        {
            0
        } else {
            bytes
        };
        self.path.ack(t.ack, growth, cx.now);
        if self.tx.restart_window != 0 && self.tx.flight != 0 {
            // Without SACK, an ACK covering more than the entire repair
            // window crossed data still buffered at the receiver. Probe
            // the next hole before replaying another run of duplicates.
            if !self.sack && bytes > self.tx.restart_window {
                self.tx.restart_window = self.send_mss();
            } else {
                self.tx.restart_window = self.tx.restart_window.saturating_add(growth);
            }
            self.queue_repair();
        }
        self.tune_send();
        self.tx.data.drain(..bytes);
        if self.tx.data.is_empty() {
            if self.tx.data.capacity() > self.tx.budget.saturating_mul(2) {
                self.tx.data = VecDeque::new();
            }
            self.pacer.drained();
        }
        if n > bytes {
            self.tx.fin = false;
            match self.state {
                State::FinWait1 => self.state = State::FinWait2,
                State::LastAck => self.state = State::Closed,
                State::Closing => self.time_wait(cx.now),
                _ => {}
            }
        }
        self.tx.stall = self.tx.outstanding().then_some(cx.now);
        self.tx.rto = self.tx.outstanding().then(|| cx.now + self.path.rto());
        self.schedule_tail(cx.now);
    }
    pub(crate) fn filtered<'a>(&self, mut t: Tcp<'a>, wire: &[u8]) -> Option<Tcp<'a>> {
        if let Some(filter) = &self.filter {
            let keep = filter.keep(wire);
            if keep == 0 {
                return None;
            }
            let n = keep.saturating_sub(wire.len() - t.payload.len());
            if n < t.payload.len() {
                t.payload = &t.payload[..n];
                // A packet filter can shorten the SYN. Never run a
                // responder on a silently truncated request.
                if !t.has(ACK) {
                    t.options.fast_open = None;
                }
                t.flags &= !FIN;
            }
        }
        Some(t)
    }
    pub(crate) fn input(
        &mut self,
        cx: &mut Context,
        local: SocketAddr,
        peer: SocketAddr,
        t: Tcp<'_>,
        wire: &[u8],
        class: u8,
    ) {
        let Some(t) = self.filtered(t, wire) else {
            return;
        };
        let was = self.readiness();
        // Listener selection may give a new SYN the oldest half-open
        // slot. Run the filter first and never replace a retransmission.
        if self.passive_since().is_some() && (self.local != Some(local) || self.peer != Some(peer))
        {
            if !t.has(SYN) || t.has(ACK | RST | FIN) {
                return;
            }
            self.recycle(cx);
        }
        self.process(cx, local, peer, t, class);
        // Recycling changes neither backlog occupancy nor accept readiness.
        if was.0 == State::Listen
            && self.state == State::SynReceived
            && self.queued
            && self.backlog > 1
        {
            cx.listener_filled(local);
        }
        self.check_ready(was, cx);
    }
    fn allow_challenge(&mut self, cx: &mut Context) -> bool {
        if self.challenges.allow(cx.now) {
            return true;
        }
        cx.protection.challenges_limited += 1;
        false
    }
    fn process(
        &mut self,
        cx: &mut Context,
        local: SocketAddr,
        peer: SocketAddr,
        mut t: Tcp<'_>,
        class: u8,
    ) {
        // RFC 7323, section 5. A missing negotiated timestamp is silently
        // discarded. An old segment needs an ACK, but cannot advance either
        // side of the stream, refresh liveness or complete a passive open.
        if !t.has(RST)
            && self.timestamp_enabled()
            && !matches!(self.state, State::TimeWait | State::Closed)
        {
            let Some((ts, _)) = t.options.timestamp else {
                return;
            };
            if after(self.ts_peer.unwrap(), ts)
                && cx.now - self.ts_updated < Duration::from_secs(24 * 86400)
            {
                if self.allow_challenge(cx) {
                    if self.state == State::SynReceived {
                        self.tx.resend = true;
                    } else {
                        self.immediate = true;
                    }
                }
                return;
            }
        }
        let active_syn = self.state == State::SynSent;
        match self.state {
            State::Closed => return,
            State::Listen => {
                if !t.has(SYN) || t.has(ACK | RST | FIN) {
                    return;
                }
                let isn = cx.initial_sequence(local, peer);
                self.passive_open(cx, local, peer, t, isn);
                self.fast_receive(cx, t);
                self.handshake_until = Some(cx.now + self.syn_timeout);
                return;
            }
            State::SynSent => {
                if t.has(ACK) && (self.syn_count == 0 || !self.handshake_ack(t.ack)) {
                    return;
                }
                if t.has(RST) {
                    if t.has(ACK) {
                        self.fail(cx, Failure::Refused);
                    }
                    return;
                }
                if !t.has(SYN) || t.has(FIN) {
                    return;
                }
                self.handshake_options(cx, t);
                if !t.has(ACK) {
                    self.fast_open = None;
                    self.state = State::SynReceived;
                    self.syn_count = 0;
                    self.tx.rto = None;
                    return;
                }
                self.fast_complete(cx, t);
                self.establish(cx);
                self.immediate = true;
                if t.payload.is_empty() && !t.has(FIN) {
                    return;
                }
                t.flags &= !SYN;
                t.seq = t.seq.wrapping_add(1);
            }
            State::SynReceived => {
                if t.has(RST) {
                    if t.seq == self.rx.ack() {
                        self.fail(cx, Failure::Reset);
                    }
                    return;
                }
                if t.has(SYN)
                    && t.seq.wrapping_add(1)
                        == self
                            .rx
                            .ack()
                            .wrapping_sub(self.fast_open_info().received as u32)
                {
                    if !t.has(ACK) {
                        if self.allow_challenge(cx) {
                            self.tx.resend = true;
                        }
                        return;
                    }
                    t.flags &= !SYN;
                    t.seq = t.seq.wrapping_add(1);
                    self.immediate = true;
                }
                if !t.has(ACK)
                    || self.syn_count == 0
                    || !self.handshake_ack(t.ack)
                    || !self.rx.in_window(t)
                {
                    return;
                }
                self.fast_complete(cx, t);
                self.establish(cx);
            }
            State::TimeWait => {
                if t.has(FIN) && !t.has(RST) {
                    self.time_wait(cx.now);
                    self.immediate = true;
                }
                return;
            }
            _ => {}
        }
        if t.has(RST) {
            if t.seq == self.rx.ack() {
                let failure = if self.state == State::CloseWait {
                    Failure::PeerAlreadyClosed
                } else {
                    Failure::Reset
                };
                self.fail(cx, failure);
            } else if self.rx.in_window(t) && self.allow_challenge(cx) {
                self.immediate = true;
            }
            return;
        }
        if t.has(SYN) || !self.rx.in_window(t) {
            if !self.allow_challenge(cx) {
                return;
            }
            if self.sack && !t.has(SYN) && t.has(ACK) {
                self.rx.old_duplicate(t);
            }
            self.immediate = true;
            return;
        }
        if !t.has(ACK) {
            return;
        }
        if after(t.ack, self.tx.next()) {
            if self.allow_challenge(cx) {
                self.immediate = true;
            }
            return;
        }
        if let Some((ts, _)) = t.options.timestamp
            && self.timestamp_enabled()
            && !after(t.seq, self.last_ack_sent)
        {
            self.ts_peer = Some(ts);
            self.ts_updated = cx.now;
        }
        self.last_rx = cx.now;
        self.live.clear_probes();
        self.receive_ecn(t, class);
        // SYN windows are unscaled, even if the SYN-ACK contains data.
        if !active_syn {
            self.acknowledge(cx, t);
        }
        if matches!(self.state, State::TimeWait | State::Closed) {
            return;
        }
        if t.payload.is_empty() && !t.has(FIN) {
            return;
        }
        if self.no_reader && !t.payload.is_empty() {
            self.abort();
            cx.counters.estab_resets += 1;
            return;
        }
        let stamp = if self.rx.timestamps {
            (cx.config.receive_clock)()
        } else {
            0
        };
        let was_finished = self.rx.finished();
        let queued = self.rx.data.len();
        let (ack_now, limited) = self.rx.accept(t, stamp);
        if limited {
            cx.protection.reassembly_limited += 1;
        }
        self.receive_progress(cx.now, self.rx.data.len() - queued);
        // QUICKACK covers a data arrival. Completing an active handshake
        // or sending an unrelated control segment does not spend it.
        let quick = core::mem::take(&mut self.quick);
        if !was_finished && self.rx.finished() {
            match self.state {
                State::Established => self.state = State::CloseWait,
                State::FinWait1 => self.state = State::Closing,
                State::FinWait2 => self.time_wait(cx.now),
                _ => {}
            }
        }
        if ack_now
            || quick
            || self.ack_due.is_some()
            || self.ack_delay.is_none()
            || self.rx.finished()
        {
            self.immediate = true;
        } else {
            self.ack_due = self.ack_delay.map(|delay| cx.now + delay);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_limits_are_per_connection_and_valid_resets_still_work() {
        let mut iface = crate::iface::Interface::new(Default::default(), Instant::ZERO);
        let cx = iface.context();
        let local = "192.0.2.1:80".parse().unwrap();
        let peer = "192.0.2.2:2000".parse().unwrap();
        let ready = || {
            let mut socket = Socket::new(1024, 1024);
            socket.state = State::Established;
            socket.rx.start(10);
            socket.rx.credit = 1024;
            socket
        };
        let mut first = ready();
        let mut second = ready();
        let reset = Tcp {
            seq: 12,
            flags: RST,
            ..Default::default()
        };
        let future = Tcp {
            seq: 11,
            ack: 1,
            flags: ACK,
            ..Default::default()
        };
        for incoming in [reset, future] {
            first.input(cx, local, peer, incoming, &[], 0);
            assert!(first.immediate);
            first.immediate = false;
        }
        first.input(cx, local, peer, reset, &[], 0);
        assert!(!first.immediate);
        assert_eq!(first.state, State::Established);
        second.input(cx, local, "192.0.2.2:2001".parse().unwrap(), reset, &[], 0);
        assert!(second.immediate);
        assert_eq!(cx.protection.challenges_limited, 1);
        first.input(cx, local, peer, Tcp { seq: 11, ..reset }, &[], 0);
        assert_eq!(first.state, State::Closed);
    }

    #[test]
    fn time_wait_reopen_compares_wrapped_sequences_and_timestamps() {
        let mut old = Socket::new(1024, 1024);
        old.rx.start(u32::MAX - 3);
        old.tx.una = u32::MAX - 7;
        let mut syn = Tcp {
            seq: 3,
            flags: SYN,
            ..Default::default()
        };
        assert_eq!(old.reopen_sequence(syn), None);
        old.time_wait(Instant::ZERO);
        let next = old.tx.next().wrapping_add(65537);
        assert_eq!(old.reopen_sequence(syn), Some(next));
        old.set_tsval_generator(Some(|| 10));
        old.ts_peer = Some(u32::MAX - 1);
        // A newer sequence with an older negotiated timestamp is stale.
        syn.options.timestamp = Some((u32::MAX - 2, 0));
        assert_eq!(old.reopen_sequence(syn), None);
        syn.options.timestamp = Some((u32::MAX - 1, 0));
        assert_eq!(old.reopen_sequence(syn), Some(next));
        syn.seq = old.rx.ack();
        assert_eq!(old.reopen_sequence(syn), None);
        syn.options.timestamp = Some((1, 0));
        assert_eq!(old.reopen_sequence(syn), Some(next));
    }
}
