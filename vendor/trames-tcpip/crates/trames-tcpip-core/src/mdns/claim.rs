//! One atomic publication per link. Probe all unique owner names together.
//! Each family must accept the current packet before its timer advances.
use super::*;
use reply::Reply;

#[derive(Clone, Debug, Eq, PartialEq, Default)]
pub enum Status {
    #[default]
    Idle,
    Probing,
    Announced,
    Withdrawing,
    Conflict(Name),
}

#[derive(Default)]
pub(super) struct Claim {
    pub records: Vec<Record>,
    pub replies: Vec<Reply>,
    pub last: Vec<[Option<Instant>; 2]>,
    pub status: Status,
    pub next: Option<Instant>,
    probes: u8,
    pending: u8,
    probed: [Option<Instant>; 2],
    probe: Vec<u8>,
    announce: Vec<u8>,
    goodbye: Vec<u8>,
}

fn packet(m: &Message) -> Result<Vec<u8>> {
    let bytes = m.encode().map_err(|_| Error::TooLarge)?;
    if bytes.len() > MAX_OUT {
        return Err(Error::TooLarge);
    }
    Ok(bytes)
}

impl Claim {
    pub fn start(&mut self, now: Instant, pubn: Publication, seed: &mut u64) -> Result<()> {
        if !matches!(self.status, Status::Idle | Status::Conflict(_)) {
            return Err(Error::Busy);
        }
        let mut records = pubn.records()?;
        let mut m = Message::default();
        for r in records
            .iter()
            .filter(|r| r.class & HIGH_BIT != 0 && r.kind() != rr::PTR)
        {
            if !m.questions.iter().any(|q| q.name == r.name) {
                m.questions.push(Question {
                    name: r.name.clone(),
                    kind: rr::ANY,
                    class: IN | HIGH_BIT,
                });
            }
            let mut proposed = r.clone();
            proposed.class = IN;
            m.authorities.push(proposed);
        }
        let probe = packet(&m)?;
        let mut answer = Message {
            flags: QR | AA,
            answers: records.clone(),
            ..Default::default()
        };
        // Only names claimed through ANY probes have an exhaustive type
        // list. Never make a negative assertion about shared service PTRs.
        for q in m.questions {
            let types: Vec<_> = records
                .iter()
                .filter(|r| r.name == q.name)
                .map(Record::kind)
                .collect();
            let nsec = Nsec::new(q.name.clone(), &types).map_err(|_| Error::InvalidRecord)?;
            let mut r = Record::new(q.name, 120, Data::Nsec(nsec));
            r.class |= HIGH_BIT;
            answer.additionals.push(r.clone());
            records.push(r);
        }
        let announce = packet(&answer)?;
        for r in answer.answers.iter_mut().chain(&mut answer.additionals) {
            r.ttl = 0
        }
        let goodbye = packet(&answer)?;
        *self = Self {
            last: vec![[None; 2]; records.len()],
            records,
            probe,
            announce,
            goodbye,
            status: Status::Probing,
            next: Some(now + jitter(seed, 250)),
            ..Default::default()
        };
        Ok(())
    }
    pub fn withdraw(&mut self, now: Instant) {
        match self.status {
            Status::Withdrawing => {}
            Status::Announced | Status::Probing
                if self.last.iter().flatten().any(Option::is_some) =>
            {
                self.replies.clear();
                self.status = Status::Withdrawing;
                self.next = Some(now);
                self.pending = 0;
            }
            _ => *self = Self::default(),
        }
    }
    pub fn dispatch(
        &mut self,
        now: Instant,
        families: Families,
        send: impl FnOnce(SocketAddr, &[u8]) -> bool,
    ) -> bool {
        let probing = self.status == Status::Probing && self.probes < 3;
        let bytes = if probing {
            &self.probe
        } else if self.status == Status::Withdrawing {
            &self.goodbye
        } else {
            &self.announce
        };
        if self.pending == 0 {
            self.pending = families.mask()
        }
        let family = self.pending.trailing_zeros() as usize;
        if !send_one(&mut self.pending, bytes, send) {
            return false;
        }
        if probing {
            self.probed[family] = Some(now)
        } else {
            for last in &mut self.last {
                last[family] = Some(now)
            }
        }
        if self.pending != 0 {
            return true;
        }
        if probing {
            self.probes += 1;
            self.next = Some(now + Duration::from_millis(250));
        } else if self.status == Status::Probing {
            self.status = Status::Announced;
            self.next = Some(now + Duration::from_secs(1));
        } else if self.status == Status::Withdrawing {
            *self = Self::default()
        } else {
            self.next = None
        }
        true
    }
    fn reprobe(&mut self, at: Instant) {
        self.status = Status::Probing;
        self.replies.clear();
        self.last.fill([None; 2]);
        self.probed = [None; 2];
        self.probes = 0;
        self.pending = 0;
        self.next = Some(at);
    }
    // The browser issues multicast-response questions. Only probes
    // request a unicast answer, and only for the names being proposed.
    pub fn expects(&self, now: Instant, peer: SocketAddr, m: &Message) -> bool {
        self.probed[usize::from(peer.is_ipv6())]
            .is_some_and(|at| now - at <= Duration::from_secs(2))
            && m.answers.iter().any(|a| {
                self.records
                    .iter()
                    .any(|r| r.class & HIGH_BIT != 0 && r.name == a.name)
            })
    }
    pub fn observe(&mut self, now: Instant, m: &Message, seed: &mut u64, families: Families) {
        match self.status {
            Status::Probing
                if self.probes == 0 && (self.pending == 0 || self.pending == families.mask()) =>
            {
                return;
            }
            Status::Probing | Status::Announced => {}
            _ => return,
        }
        let unsolicited = m.answers.iter().chain(&m.authorities).chain(&m.additionals);
        for other in
            unsolicited.filter(|r| r.ttl > 0 && r.class & !HIGH_BIT == IN && r.kind() != rr::NSEC)
        {
            if self.records.iter().any(|r| {
                r.class & HIGH_BIT != 0
                    && r.name == other.name
                    && (r.kind() == other.kind()
                        || (r.data.address().is_some() && other.data.address().is_some()))
            }) && !self
                .records
                .iter()
                .any(|r| r.name == other.name && r.data == other.data)
            {
                if self.status == Status::Probing {
                    *self = Self {
                        status: Status::Conflict(other.name.clone()),
                        ..Default::default()
                    };
                } else {
                    self.reprobe(now + jitter(seed, 250));
                }
                break;
            }
        }
    }
    pub fn simultaneous(&mut self, now: Instant, m: &Message) {
        // RFC 6762 section 8.2 compares sorted lists, not hashes or message
        // order. The class is always IN. Compare RDATA without pointers.
        if self.status != Status::Probing || m.authorities.is_empty() {
            return;
        }
        for q in &m.questions {
            if !matches!(q.class & !HIGH_BIT, IN | ANY_CLASS) {
                continue;
            }
            let list = |records: &[Record]| {
                let mut values: Vec<_> = records
                    .iter()
                    .filter(|r| {
                        r.name == q.name
                            && (q.kind == rr::ANY || r.kind() == q.kind)
                            && r.class & !HIGH_BIT == IN
                            && !matches!(r.kind(), rr::PTR | rr::NSEC)
                    })
                    .filter_map(|r| Some((r.kind(), r.data.uncompressed().ok()?)))
                    .collect();
                values.sort_unstable();
                values.dedup();
                values
            };
            let ours = list(&self.records);
            if !ours.is_empty() && ours < list(&m.authorities) {
                self.reprobe(now + Duration::from_secs(1));
                return;
            }
        }
    }
}
