use super::*;
type Output = (Vec<u8>, PacketMeta);

fn earlier(slot: &mut Option<Instant>, next: Option<Instant>) {
    if let Some(t) = next
        && slot.is_none_or(|old| old > t)
    {
        *slot = Some(t);
    }
}

impl Socket {
    fn fin_needed(&self) -> bool {
        !self.tx.fin
            && matches!(
                self.state,
                State::FinWait1 | State::Closing | State::LastAck
            )
    }
    fn send_room(&self) -> usize {
        self.tx
            .window
            .min(self.path.window())
            .saturating_sub(self.tx.flight)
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
        if self.immediate
            || self.tx.resend
            || self.window_to_update()
            || self.data_ready(now)
            || self.fin_needed() && self.tx.pending() == 0 && self.send_room() > 0
        {
            return Some(now);
        }
        if self.tx.window == 0
            && (self.tx.pending() != 0 || self.fin_needed())
            && !self.tx.outstanding()
        {
            self.tx.stall.get_or_insert(now);
            self.tx.blocked.get_or_insert(now + self.path.rto());
        }
        let mut at = self.ack_due;
        earlier(&mut at, self.tx.rto);
        earlier(&mut at, self.tx.blocked);
        earlier(&mut at, self.accept_at);
        if self.tx.pending() != 0 && self.send_room() > 0 {
            earlier(&mut at, self.tx.cork_until);
        }
        if let (Some(start), Some(d)) = (self.tx.stall, self.user_timeout) {
            earlier(&mut at, Some(start + d));
        }
        if let Some(interval) = self.keep_alive
            && !self.tx.outstanding()
            && self.tx.pending() == 0
        {
            earlier(&mut at, Some(self.probe.unwrap_or(self.last_rx) + interval));
        }
        at
    }
    fn options(&self, syn: bool) -> Options {
        let mut o = Options::default();
        if syn {
            o.mss = Some(self.local_mss() as u16);
            o.sack_permitted = self.sack;
            if self.state == State::SynSent || self.scale_enabled {
                o.scale = Some(self.rx.scale());
            }
        } else if self.sack {
            o.sack = self.rx.sacks(if self.timestamp_enabled() { 3 } else { 4 });
        }
        if let Some(clock) = self.ts_generator
            && (self.state == State::SynSent || self.ts_peer.is_some())
        {
            o.timestamp = Some((clock(), self.ts_peer.unwrap_or(0)));
        }
        o
    }
    pub(crate) fn output(&mut self, cx: &mut Context) -> Option<Output> {
        let old = self.readiness();
        let result = self.emit(cx);
        self.check_ready(old, cx);
        result
    }
    fn emit(&mut self, cx: &mut Context) -> Option<Output> {
        let local = self.local?;
        let peer = self.peer?;
        let now = cx.now;
        self.mtu = cx.mtu;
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
                || self
                    .tx
                    .stall
                    .zip(self.user_timeout)
                    .is_some_and(|(t, d)| t + d <= now))
        {
            self.fail(cx, Failure::TimedOut);
            return None;
        }
        let options = if self.reset {
            Options::default()
        } else {
            self.options(syn)
        };
        let mut flags = if self.state == State::SynSent { 0 } else { ACK };
        let mut seq = self.tx.next();
        let mut start = self.tx.flight;
        let mut count = 0;
        let mut urgent = 0;
        if self.reset {
            flags = RST | ACK;
            self.reset = false;
        } else if syn {
            flags |= SYN;
            seq = self.tx.una.wrapping_sub(1);
            if self.syn_count != 0 {
                if rto {
                    self.path.loss(0, true);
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
            let mss = self
                .local_mss()
                .min(self.tx.peer_mss.max(1))
                .saturating_sub(options.size())
                .max(1);
            if (rto || self.tx.resend) && self.tx.outstanding() {
                if rto {
                    self.path.loss(self.tx.flight, true);
                    self.tx.dup = 0;
                    self.tx.recovery = Some(self.tx.next());
                    // RTO invalidates selective evidence. The peer may have
                    // discarded out-of-order data since its last report.
                    self.tx.scoreboard.clear();
                }
                self.tx.resend = false;
                let (lo, hi, _) = self.tx.scoreboard.hole(self.tx.flight, self.send_mss());
                start = lo;
                seq = self.tx.una.wrapping_add(start as u32);
                count = mss
                    .min(hi - lo)
                    .min(self.tx.window.max(1).saturating_sub(start));
                if self.sack {
                    self.tx.scoreboard.repaired = start + count;
                }
                if start + count == self.tx.flight && self.tx.fin {
                    flags |= FIN;
                }
                self.tx.rto = Some(now + self.path.rto());
                cx.counters.retrans_segs += 1;
            } else if self.tx.blocked.is_some_and(|at| at <= now) {
                // A zero-window probe retransmits the previous sequence point.
                // The peer's current ACK supplies a fresh advertised window.
                seq = self.tx.una.wrapping_sub(1);
                self.tx.blocked = Some(now + self.path.rto());
            } else {
                if self.data_ready(now) {
                    count = self.tx.pending().min(self.send_room()).min(mss);
                    self.tx.flight += count;
                    self.tx.cork_until = None;
                    if self.tx.pending() == 0 {
                        flags |= PSH;
                    }
                    cx.counters.orig_data_sent += 1;
                }
                if self.fin_needed() && self.tx.pending() == 0 && self.send_room() > 0 {
                    flags |= FIN;
                    self.tx.fin = true;
                }
                if count != 0 || flags & FIN != 0 {
                    self.path.sent(self.tx.next(), now);
                    self.tx.rto.get_or_insert(now + self.path.rto());
                    self.tx.stall.get_or_insert(now);
                } else if !self.immediate
                    && self.ack_due.is_none_or(|at| at > now)
                    && !self.window_to_update()
                {
                    if let Some(interval) = self.keep_alive
                        && self.probe.unwrap_or(self.last_rx) + interval <= now
                        && !self.tx.outstanding()
                        && self.tx.pending() == 0
                    {
                        self.probe = Some(now);
                        self.tx.stall.get_or_insert(now);
                        seq = self.tx.una.wrapping_sub(1);
                    } else {
                        return None;
                    }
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
        let mut ip = ip::IpHeader::new(local.ip(), peer.ip(), ip::TCP);
        ip.hop_limit = self.hops;
        ip.traffic_class = self.class[usize::from(local.is_ipv6())];
        ip.dont_fragment = self.df && local.is_ipv4();
        let head = ip.size();
        let window = self.rx.window(syn);
        self.rx.advertised(window, syn);
        self.rx.duplicate = None;
        self.ack_due = None;
        self.immediate = false;
        // The unacknowledged queue can wrap between packets. Copy just
        // this segment into its final wire allocation, leaving the rest
        // in place for cumulative ACK or retransmission.
        let (a, b) = self.tx.data.as_slices();
        let end = start + count;
        let payload = &a[start.min(a.len())..end.min(a.len())];
        let tail = &b[start.saturating_sub(a.len())..end.saturating_sub(a.len())];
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
        let n = segment.header_len() + count;
        let mut packet = vec![0; head + n];
        ip.emit(&mut packet, n).ok()?;
        segment
            .emit_with_tail(local.ip(), peer.ip(), &mut packet[head..], tail)
            .ok()?;
        cx.counters.out_segs += 1;
        if flags & RST != 0 {
            cx.counters.out_rsts += 1;
        }
        Some((
            packet,
            PacketMeta {
                mark: self.mark,
                ..Default::default()
            },
        ))
    }
}
