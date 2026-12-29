//! Link-scoped mDNS cache. Flush is an RRset operation, goodbye affects
//! only the named record, and both allow a one-second rescue interval.
use super::*;

pub(super) struct Entry {
    pub record: Record,
    pub until: Instant,
    received: Instant,
    refresh: u8,
    jitter: Duration,
}
impl Entry {
    pub fn remaining(&self, now: Instant) -> Record {
        let mut r = self.record.clone();
        r.ttl = (self.until - now).as_secs() as u32;
        r
    }
    pub fn refresh_at(&self) -> Option<Instant> {
        if self.refresh >= 4 {
            return None;
        }
        let ms = u64::from(self.record.ttl) * (800 + u64::from(self.refresh) * 50);
        let at = self.received + Duration::from_millis(ms) + self.jitter;
        (at < self.until).then_some(at)
    }
    pub fn matches(&self, q: &Question) -> bool {
        self.record.name == q.name && (q.kind == rr::ANY || self.record.kind() == q.kind)
    }
    pub fn denies(&self, q: &Question) -> bool {
        q.kind != rr::ANY
            && q.kind != rr::NSEC
            && self.record.name == q.name
            && matches!(&self.record.data,Data::Nsec(n) if !n.contains(q.kind))
    }
    pub fn refreshed(&mut self, now: Instant) {
        while self.refresh_at().is_some_and(|t| t <= now) {
            self.refresh += 1
        }
    }
}

#[derive(Default)]
pub(super) struct Cache {
    pub entries: Vec<Entry>,
    pub expires: Option<Instant>,
}

impl Cache {
    pub fn expire(&mut self, now: Instant) -> bool {
        if self.expires.is_none_or(|t| now < t) {
            return false;
        }
        self.entries.retain(|e| e.until > now);
        self.expires = self.entries.iter().map(|e| e.until).min();
        true
    }
    pub fn update(
        &mut self,
        now: Instant,
        records: impl Iterator<Item = Record>,
        limit: usize,
        seed: &mut u64,
    ) {
        self.expire(now);
        let grace = now + Duration::from_secs(1);
        for mut r in records {
            if matches!(&r.data, Data::Other(..))
                || matches!(&r.data,Data::Nsec(n) if n.contains(rr::NSEC))
            {
                continue;
            }
            if !permitted(&r.name, r.kind()) || r.class & !HIGH_BIT != IN || r.ttl >= 1 << 31 {
                continue;
            }
            if r.ttl != 0 && r.kind() != rr::NSEC {
                self.entries.retain(|e| {
                    e.record.name != r.name
                        || !matches!(&e.record.data,Data::Nsec(n) if !n.contains(r.kind()))
                });
            }
            if r.class & HIGH_BIT != 0 && r.ttl != 0 {
                for e in &mut self.entries {
                    if e.record.name == r.name
                        && (e.record.kind() == r.kind()
                            || matches!(&r.data,Data::Nsec(n) if !n.contains(e.record.kind())))
                        && now - e.received > Duration::from_secs(1)
                    {
                        e.until = e.until.min(grace);
                    }
                }
            }
            r.class = IN;
            let same = self
                .entries
                .iter()
                .position(|e| e.record.name == r.name && e.record.data == r.data);
            if r.ttl == 0 {
                if let Some(i) = same {
                    self.entries[i].until = self.entries[i].until.min(grace)
                }
                continue;
            }
            if let Some(i) = same {
                self.entries.remove(i);
            } else if self.entries.len() >= limit {
                let i = self
                    .entries
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, e)| e.until)
                    .unwrap()
                    .0;
                self.entries.remove(i);
            }
            self.entries.push(Entry {
                received: now,
                until: now + Duration::from_secs(r.ttl.into()),
                refresh: 0,
                jitter: jitter(seed, u64::from(r.ttl) * 20),
                record: r,
            });
        }
        self.expires = self.entries.iter().map(|e| e.until).min();
    }
    pub fn services(&self, now: Instant, kind: &Name) -> Vec<Resolved> {
        let mut out = Vec::new();
        let entries = || self.entries.iter().filter(|e| e.until > now);
        for ptr in entries().filter(|e| e.record.name == *kind) {
            let Data::Ptr(instance) = &ptr.record.data else {
                continue;
            };
            if instance.parent().as_ref() != Some(kind) {
                continue;
            }
            let Some(srv) = entries()
                .rev()
                .find(|e| e.record.name == *instance && e.record.kind() == rr::SRV)
            else {
                continue;
            };
            let Data::Srv {
                priority,
                weight,
                port,
                target,
            } = &srv.record.data
            else {
                continue;
            };
            if *port == 0 || !local(target) {
                continue;
            }
            let mut expires = ptr.until.min(srv.until);
            let addresses: Vec<_> = entries()
                .filter(|e| e.record.name == *target)
                .filter_map(|e| {
                    let a = e
                        .record
                        .data
                        .address()
                        .filter(|ip| valid_source(*ip) && !ip.is_loopback())?;
                    expires = expires.min(e.until);
                    Some(a)
                })
                .collect();
            if addresses.is_empty() {
                continue;
            }
            let txt = entries()
                .rev()
                .find_map(|e| {
                    let Data::Txt(txt) = &e.record.data else {
                        return None;
                    };
                    if e.record.name != *instance {
                        return None;
                    }
                    expires = expires.min(e.until);
                    Some(txt.clone())
                })
                .unwrap_or_default();
            out.push(Resolved {
                service: Service {
                    instance: instance.clone(),
                    priority: *priority,
                    weight: *weight,
                    port: *port,
                    txt,
                },
                host: target.clone(),
                addresses,
                expires,
            });
        }
        out
    }
}
