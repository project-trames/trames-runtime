//! Deferred multicast answers, unicast-response questions and legacy
//! DNS clients using a source port other than 5353.
use super::*;
use claim::Claim;

pub(super) struct Reply {
    pub at: Instant,
    destination: SocketAddr,
    peer: SocketAddr,
    response: Message,
    probe: bool,
}

fn same(a: &Record, b: &Record) -> bool {
    b.class & !HIGH_BIT == IN && a.name == b.name && a.data == b.data
}
fn known(r: &Record, answers: &[Record]) -> bool {
    answers
        .iter()
        .any(|old| same(r, old) && old.ttl >= r.ttl.div_ceil(2))
}
fn additional(answer: &Record, r: &Record) -> bool {
    match &answer.data {
        Data::Ptr(n) => *n == r.name && matches!(r.kind(), rr::SRV | rr::TXT | rr::A | rr::AAAA),
        Data::Srv { target, .. } => {
            (*target == r.name && matches!(r.kind(), rr::A | rr::AAAA))
                || (answer.name == r.name && r.kind() == rr::TXT)
        }
        Data::A(_) | Data::Aaaa(_) => answer.name == r.name && matches!(r.kind(), rr::A | rr::AAAA),
        _ => false,
    }
}

impl Claim {
    pub fn question(
        &mut self,
        now: Instant,
        peer: SocketAddr,
        dst: IpAddr,
        m: &Message,
        limit: usize,
        seed: &mut u64,
    ) {
        if self.status == Status::Probing {
            if peer.port() == PORT {
                self.simultaneous(now, m)
            }
            return;
        }
        if self.status != Status::Announced {
            return;
        }
        let legacy = peer.port() != PORT;
        let probe = !m.authorities.is_empty() && !legacy;
        if m.questions.is_empty() {
            // Continuation of a truncated known-answer list from this peer.
            self.suppress(peer, &m.answers, true);
            return;
        }
        let family = usize::from(peer.is_ipv6());
        for multicast in [false, true] {
            if multicast && (legacy || !dst.is_multicast()) {
                continue;
            }
            let dest = if multicast {
                SocketAddr::new(dst, PORT)
            } else {
                peer
            };
            let mut reply = Message {
                flags: QR | AA,
                ..Default::default()
            };
            if legacy {
                if m.questions.len() != 1 {
                    return;
                }
                reply.id = m.id;
                reply.questions = m.questions.clone();
            }
            for (i, r) in self.records.iter().enumerate() {
                let stale = self.last[i][family]
                    .is_none_or(|at| now - at >= Duration::from_secs(r.ttl.into()) / 4);
                let matched = m.questions.iter().any(|q| {
                    let qm = !legacy
                        && dst.is_multicast()
                        && (q.class & HIGH_BIT == 0 || (!probe && stale));
                    let answers = if let Data::Nsec(n) = &r.data {
                        !legacy && q.kind != rr::ANY && !n.contains(q.kind)
                    } else {
                        q.kind == rr::ANY || q.kind == r.kind()
                    };
                    qm == multicast
                        && q.name == r.name
                        && answers
                        && matches!(q.class & !HIGH_BIT, IN | ANY_CLASS)
                });
                if !matched || (!legacy && !probe && known(r, &m.answers)) {
                    continue;
                }
                if multicast
                    && !probe
                    && self.last[i][family].is_some_and(|t| now - t < Duration::from_secs(1))
                {
                    continue;
                }
                reply.answers.push(r.clone());
            }
            if reply.answers.is_empty() {
                continue;
            }
            // Send every member of a unique RRset together. A cache-flush
            // flag on a partial set would expire the omitted siblings.
            for r in &self.records {
                if r.class & HIGH_BIT != 0
                    && !reply.answers.contains(r)
                    && reply
                        .answers
                        .iter()
                        .any(|a| a.name == r.name && a.kind() == r.kind())
                {
                    reply.answers.push(r.clone())
                }
            }
            // A PTR can need two hops of related records (SRV, then address).
            for _ in 0..2 {
                for r in &self.records {
                    if !reply.answers.contains(r)
                        && !reply.additionals.contains(r)
                        && reply
                            .answers
                            .iter()
                            .chain(&reply.additionals)
                            .any(|a| additional(a, r))
                    {
                        reply.additionals.push(r.clone())
                    }
                }
            }
            let delayed =
                reply.answers.iter().any(|a| a.class & HIGH_BIT == 0) || m.questions.len() > 1;
            let wait = if legacy || probe {
                Duration::ZERO
            } else if m.flags & TC != 0 {
                Duration::from_millis(399) + jitter(seed, 101)
            } else if multicast && delayed {
                delay(seed)
            } else {
                Duration::ZERO
            };
            if legacy {
                for r in reply.answers.iter_mut().chain(&mut reply.additionals) {
                    r.class = IN;
                    r.ttl = r.ttl.min(10)
                }
            }
            if self.replies.len() < limit
                && !self
                    .replies
                    .iter()
                    .any(|r| r.destination == dest && r.peer == peer && r.response == reply)
            {
                self.replies.push(Reply {
                    at: now + wait,
                    destination: dest,
                    peer,
                    response: reply,
                    probe,
                })
            }
        }
    }
    pub fn suppress(&mut self, peer: SocketAddr, records: &[Record], continuation: bool) {
        self.replies.retain_mut(|r| {
            if r.destination.ip().is_multicast()
                && r.destination.is_ipv4() == peer.is_ipv4()
                && (!continuation || r.peer == peer)
                && !r.probe
            {
                r.response.answers.retain(|a| !known(a, records))
            }
            !r.response.answers.is_empty()
        })
    }
    pub fn reply(
        &mut self,
        now: Instant,
        idx: usize,
        send: impl FnOnce(SocketAddr, &[u8]) -> bool,
    ) -> bool {
        let r = &self.replies[idx];
        let legacy = r.destination.port() != PORT;
        let max = if legacy { 512 } else { MAX_OUT };
        let bytes = r
            .response
            .encode_response(max)
            .expect("one bounded question");
        if !send(r.destination, &bytes) {
            return false;
        }
        let sent = self.replies.swap_remove(idx);
        if sent.destination.ip().is_multicast() {
            let family = usize::from(sent.destination.is_ipv6());
            for (i, r) in self.records.iter().enumerate() {
                if sent.response.answers.contains(r) || sent.response.additionals.contains(r) {
                    self.last[i][family] = Some(now)
                }
            }
            self.suppress(sent.destination, &sent.response.answers, false)
        }
        true
    }
}
