//! Continuous questions. A browse automatically tracks the SRV/TXT records
//! of discovered instances and the address records of their targets.
use super::*;
use alloc::collections::{BTreeMap, BTreeSet};
use cache::Cache;

struct Watch {
    manual: bool,
    next: Instant,
    interval: Duration,
    pending: u8,
}

impl Watch {
    fn new(now: Instant, seed: &mut u64, manual: bool) -> Self {
        Self {
            manual,
            next: now + delay(seed),
            interval: Duration::from_secs(1),
            pending: 0,
        }
    }
    fn deadline(&self, q: &Question, cache: &Cache) -> Option<Instant> {
        if self.pending != 0 {
            return Some(self.next);
        }
        let mut seen = false;
        let refresh = cache
            .entries
            .iter()
            .filter(|r| r.matches(q) || r.denies(q))
            .filter_map(|e| {
                seen = true;
                e.refresh_at()
            })
            .min();
        if seen && !matches!(q.kind, rr::PTR | rr::ANY) {
            refresh
        } else {
            Some(refresh.map_or(self.next, |t| t.min(self.next)))
        }
    }
}

#[derive(Default)]
pub(super) struct Browser {
    pub cache: Cache,
    watches: BTreeMap<Question, Watch>,
    next: Option<Instant>,
}
impl Browser {
    pub fn start(&mut self, now: Instant, q: Question, limit: usize, seed: &mut u64) -> Result<()> {
        if !permitted(&q.name, q.kind) || q.class != IN {
            return Err(Error::InvalidName);
        }
        if let Some(w) = self.watches.get_mut(&q) {
            w.manual = true;
            return Ok(());
        }
        if self.watches.len() >= limit {
            let Some(key) = self
                .watches
                .iter()
                .find(|(_, w)| !w.manual)
                .map(|(q, _)| q.clone())
            else {
                return Err(Error::Full);
            };
            self.watches.remove(&key);
        }
        self.watches.insert(q, Watch::new(now, seed, true));
        self.sync(now, limit, seed);
        Ok(())
    }
    pub fn stop(&mut self, now: Instant, q: &Question, limit: usize, seed: &mut u64) -> bool {
        let Some(w) = self.watches.get_mut(q).filter(|w| w.manual) else {
            return false;
        };
        w.manual = false;
        self.sync(now, limit, seed);
        true
    }
    /// Derive dependencies only from the active subscription tree. An
    /// unsolicited PTR, or a name outside its service, never starts a query.
    pub fn sync(&mut self, now: Instant, limit: usize, seed: &mut u64) {
        if self.watches.is_empty() {
            return;
        }
        let mut needed = BTreeSet::new();
        for (q, w) in &self.watches {
            if !w.manual || q.kind != rr::PTR || !service::service_type(&q.name) {
                continue;
            }
            for e in self
                .cache
                .entries
                .iter()
                .filter(|e| e.matches(q) && e.until > now)
            {
                let Data::Ptr(n) = &e.record.data else {
                    continue;
                };
                if n.parent().as_ref() == Some(&q.name) {
                    needed.insert(Question::new(n.clone(), rr::SRV));
                    needed.insert(Question::new(n.clone(), rr::TXT));
                }
            }
        }
        for e in self.cache.entries.iter().filter(|e| e.until > now) {
            let Data::Srv { target, port, .. } = &e.record.data else {
                continue;
            };
            let q = Question::new(e.record.name.clone(), rr::SRV);
            if *port != 0
                && local(target)
                && (needed.contains(&q) || self.watches.get(&q).is_some_and(|w| w.manual))
            {
                needed.insert(Question::new(target.clone(), rr::A));
                needed.insert(Question::new(target.clone(), rr::AAAA));
            }
        }
        self.watches.retain(|q, w| w.manual || needed.contains(q));
        for q in needed {
            if self.watches.len() == limit {
                break;
            }
            self.watches
                .entry(q)
                .or_insert_with(|| Watch::new(now, seed, false));
        }
        self.reschedule();
    }
    fn reschedule(&mut self) {
        if self.watches.is_empty() {
            self.next = None;
            return;
        }
        self.next = self
            .watches
            .iter()
            .filter_map(|(q, w)| w.deadline(q, &self.cache))
            .chain(self.cache.expires)
            .min();
    }
    pub fn poll_at(&self) -> Option<Instant> {
        self.next
    }
    pub fn dispatch(
        &mut self,
        now: Instant,
        families: Families,
        send: impl FnOnce(SocketAddr, &[u8]) -> bool,
    ) -> bool {
        if self.next.is_none_or(|at| at > now) {
            return false;
        }
        let Some((q, w)) = self
            .watches
            .iter_mut()
            .find(|(q, w)| w.deadline(q, &self.cache).is_some_and(|t| t <= now))
        else {
            return false;
        };
        let mut m = Message {
            questions: vec![q.clone()],
            ..Default::default()
        };
        // Keep one query below the IPv6 minimum MTU. A missing known
        // answer merely permits the responder to repeat that record.
        let mut budget = MAX_OUT - 12 - q.name.encoded().len() - 4;
        for e in self.cache.entries.iter().filter(|e| e.matches(q)) {
            let r = e.remaining(now);
            if r.ttl < e.record.ttl.div_ceil(2) {
                continue;
            }
            let size = r.name.encoded().len() + 10 + r.data.uncompressed().unwrap().len();
            if size <= budget {
                m.answers.push(r);
                budget -= size
            }
        }
        let bytes = m.encode().unwrap();
        let mut pending = if w.pending == 0 {
            families.mask()
        } else {
            w.pending
        };
        if !send_one(&mut pending, &bytes, send) {
            return false;
        }
        w.pending = pending;
        if pending == 0 {
            for e in self
                .cache
                .entries
                .iter_mut()
                .filter(|e| e.matches(q) || e.denies(q))
            {
                e.refreshed(now)
            }
            w.next = now + w.interval;
            w.interval = w.interval.saturating_mul(2).min(Duration::from_secs(3600));
        } else {
            w.next = now
        }
        self.reschedule();
        true
    }
}
