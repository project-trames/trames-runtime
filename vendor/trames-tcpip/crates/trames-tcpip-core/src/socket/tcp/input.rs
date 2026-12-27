use super::*;

fn after(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

impl Socket {
    pub(super) fn fail(&mut self, cx: &mut Context, reason: Failure) {
        if matches!(self.state, State::SynSent | State::SynReceived) {
            cx.counters.attempt_fails += 1;
        } else {
            cx.counters.estab_resets += 1;
        }
        if self.state == State::SynReceived && self.binding.port != 0 {
            // A half-open passive slot can be reused. A completed child keeps
            // its addresses and error until the application's accept.
            self.state = State::Listen;
            self.local = None;
            self.peer = None;
            self.syn_count = 0;
            self.tx.rto = None;
            self.tx.resend = false;
            self.handshake_until = None;
            self.tx.last_window = None;
            self.ts_peer = None;
            self.learned_mtu = None;
            self.soft_error = None;
            self.rx.credit = 0;
            let mode = self.path.mode;
            self.path = Path::default();
            self.path.mode = mode;
        } else {
            self.failure = Some(reason);
            self.state = State::Closed;
            self.tx.data = VecDeque::new();
            self.tx.flight = 0;
            self.tx.fin = false;
            self.handshake_until = None;
            self.accept_at = None;
        }
        self.notify(cx);
    }
    fn handshake_options(&mut self, cx: &Context, t: Tcp<'_>) {
        self.rx.start(t.seq);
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
        self.path.floor_ms = cx.config.tcp_min_rto.as_millis().clamp(1, 60_000) as u64;
        self.path.start(self.send_mss());
    }
    fn establish(&mut self, cx: &Context) {
        self.state = State::Established;
        self.handshake_until = None;
        self.tx.rto = None;
        self.tx.resend = false;
        self.last_rx = cx.now;
        self.path.ack(self.tx.una, 0, cx.now);
        if self.queued {
            self.complete = true;
            if self.defer != 0 {
                self.accept_at = Some(cx.now + Duration::from_secs(self.defer.into()));
            }
        }
    }
    pub(super) fn time_wait(&mut self, now: Instant) {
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
        if let Some(&(left, right)) = t.options.sack.first()
            && left != right
            && self.sack
        {
            if !after(right, t.ack) {
                cx.counters.dsack_recv += 1;
            } else if t.options.sack[1..]
                .iter()
                .any(|&(lo, hi)| lo != hi && !after(lo, left) && !after(right, hi))
            {
                cx.counters.dsack_ofo_recv += 1;
            }
        }
        let flight = self.tx.flight.saturating_sub(n);
        if self.sack && flight > 0 {
            self.tx.scoreboard.update(n, t.ack, flight, &t.options.sack);
        }
        let (hole, _, proven) = self.tx.scoreboard.hole(flight, self.send_mss());
        let evidence = self.sack && proven && hole < self.tx.window;
        if n == 0 {
            if t.payload.is_empty() && !t.has(SYN | FIN) && flight != 0 && self.tx.window == old {
                self.tx.dup = self.tx.dup.saturating_add(1);
            }
            if self.tx.recovery.is_none() && (self.tx.dup == 3 || evidence) {
                self.tx.recovery = Some(self.tx.next());
                self.path.loss(flight, false);
                self.tx.resend = true;
            } else if self.tx.recovery.is_some() && evidence {
                self.tx.resend = true;
            }
            return;
        }
        self.soft_error = None;
        self.tx.dup = 0;
        if let Some(end) = self.tx.recovery {
            // A partial ACK advances the oldest missing range. A selective
            // repair already in flight must not be sent again here.
            self.tx.resend = after(end, t.ack) && (self.tx.scoreboard.repaired == 0 || evidence);
            if !after(end, t.ack) {
                self.tx.recovery = None;
                self.tx.scoreboard.clear();
            }
        } else if evidence {
            self.tx.recovery = Some(self.tx.next());
            self.path.loss(flight, false);
            self.tx.resend = true;
        }
        if flight == 0 {
            self.tx.scoreboard.clear();
        }
        if self.tx.urgent.is_some_and(|mark| !after(mark, t.ack)) {
            self.tx.urgent = None;
        }
        if self.tx.push.is_some_and(|mark| !after(mark, t.ack)) {
            self.tx.push = None;
        }
        self.tx.una = t.ack;
        let bytes = n.min(self.tx.flight);
        self.tx.flight -= bytes;
        self.tx.data.drain(..bytes);
        self.path.ack(t.ack, bytes, cx.now);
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
    }
    pub(crate) fn input(
        &mut self,
        cx: &mut Context,
        local: SocketAddr,
        peer: SocketAddr,
        mut t: Tcp<'_>,
        wire: &[u8],
    ) {
        if let Some(filter) = &self.filter {
            let keep = filter.keep(wire);
            if keep == 0 {
                return;
            }
            let n = keep.saturating_sub(wire.len() - t.payload.len());
            if n < t.payload.len() {
                t.payload = &t.payload[..n];
                t.flags &= !FIN;
            }
        }
        let was = self.readiness();
        self.process(cx, local, peer, t);
        self.check_ready(was, cx);
    }
    fn process(&mut self, cx: &mut Context, local: SocketAddr, peer: SocketAddr, mut t: Tcp<'_>) {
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
                if self.state == State::SynReceived {
                    self.tx.resend = true;
                } else {
                    self.immediate = true;
                }
                return;
            }
        }
        match self.state {
            State::Closed => return,
            State::Listen => {
                if !t.has(SYN) || t.has(ACK | RST | FIN) {
                    return;
                }
                self.local = Some(local);
                self.peer = Some(peer);
                self.sack = cx.sack;
                self.tx.una = cx.initial_sequence(local, peer).wrapping_add(1);
                self.handshake_options(cx, t);
                self.handshake_until = Some(cx.now + self.syn_timeout);
                self.state = State::SynReceived;
                self.last_rx = cx.now;
                if self.queued && self.backlog > 1 {
                    cx.listener_filled(local);
                }
                cx.counters.passive_opens += 1;
                return;
            }
            State::SynSent => {
                if t.has(ACK) && (t.ack != self.tx.una || self.syn_count == 0) {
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
                    self.state = State::SynReceived;
                    self.syn_count = 0;
                    self.tx.rto = None;
                    return;
                }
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
                if t.has(SYN) && t.seq.wrapping_add(1) == self.rx.ack() {
                    if !t.has(ACK) {
                        self.tx.resend = true;
                        return;
                    }
                    t.flags &= !SYN;
                    t.seq = t.seq.wrapping_add(1);
                    self.immediate = true;
                }
                if !t.has(ACK)
                    || self.syn_count == 0
                    || t.ack != self.tx.una
                    || !self.rx.in_window(t)
                {
                    return;
                }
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
            } else if self.rx.in_window(t) {
                self.immediate = true;
            }
            return;
        }
        if t.has(SYN) || !self.rx.in_window(t) {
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
            self.immediate = true;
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
        self.acknowledge(cx, t);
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
        let ack_now = self.rx.accept(t, stamp);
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
