//! Cache individual RRsets and authoritative negatives. Never import
//! unsolicited additional records into the unicast answer cache.
use super::*;

const MAX_ALIASES: usize = 16;
#[derive(Clone)]
enum Value {
    Positive(Vec<Record>),
    Negative(Error),
}
impl Value {
    // NXDOMAIN and a positive CNAME apply across all query types.
    fn exclusive(&self, kind: u16) -> bool {
        kind == 0 || kind == rr::CNAME && matches!(self, Self::Positive(_))
    }
}
struct Entry {
    until: Instant,
    value: Value,
}
#[derive(Default)]
pub(super) struct Cache(BTreeMap<Question, Entry>);

fn remaining(until: Instant, now: Instant) -> u32 {
    (until - now).as_secs().min(u64::from(u32::MAX)) as u32
}

impl Job {
    fn follow(&mut self, target: Name, until: Instant) -> bool {
        if self.aliases.len() >= MAX_ALIASES
            || self.question.name == target
            || self.aliases.contains(&target)
        {
            self.phase = Phase::Done(Err(Error::AliasLoop));
            return false;
        }
        self.aliases
            .push(core::mem::replace(&mut self.question.name, target));
        self.alias_until = Some(self.alias_until.map_or(until, |t| t.min(until)));
        self.restart();
        true
    }
    fn negative(&mut self, err: Error) -> bool {
        if let Some(name) = self.candidates.pop_front() {
            self.question.name = name;
            self.aliases.clear();
            self.alias_until = None;
            self.restart();
            true
        } else {
            self.phase = Phase::Done(Err(err));
            false
        }
    }
    fn complete(&mut self, mut set: Vec<Record>, now: Instant, until: Instant) {
        let left = remaining(self.alias_until.map_or(until, |a| a.min(until)), now);
        for r in &mut set {
            r.ttl = left;
        }
        self.phase = Phase::Done(Ok(Answer {
            canonical: self.question.name.clone(),
            records: set,
        }));
    }
}

impl Cache {
    fn store(
        &mut self,
        now: Instant,
        cfg: &Config,
        q: Question,
        ttl: u32,
        value: Value,
    ) -> Instant {
        // Type zero is reserved internally for NXDOMAIN across all types.
        let ttl = if ttl >= 1 << 31 {
            0
        } else {
            ttl.min(cfg.max_ttl)
        };
        let until = now + Duration::from_secs(ttl.into());
        if cfg.cache_entries != 0 {
            self.0.retain(|key, e| {
                e.until > now
                    && (key.name != q.name
                        || (key.kind != q.kind
                            && !value.exclusive(q.kind)
                            && !e.value.exclusive(key.kind)))
            });
            if ttl != 0 {
                if self.0.len() >= cfg.cache_entries {
                    let first = self
                        .0
                        .iter()
                        .min_by_key(|(_, v)| v.until)
                        .unwrap()
                        .0
                        .clone();
                    self.0.remove(&first);
                }
                self.0.insert(q, Entry { until, value });
            }
        }
        until
    }
    fn follow(&mut self, job: &mut Job, target: Name, until: Instant) -> bool {
        if job.follow(target, until) {
            return true;
        }
        // Drop the implicated links, including links learned in a previous
        // response. A repaired alias must be discoverable immediately.
        for name in job.aliases.iter().chain([&job.question.name]) {
            self.0.remove(&Question::new(name.clone(), rr::CNAME));
        }
        false
    }
    pub(super) fn resume(&mut self, job: &mut Job, now: Instant) {
        loop {
            let name = &job.question.name;
            let entry = [0, job.question.kind, rr::CNAME]
                .into_iter()
                .find_map(|kind| {
                    let e = self.0.get(&Question::new(name.clone(), kind))?;
                    if e.until <= now
                        || (kind != job.question.kind
                            && kind == rr::CNAME
                            && matches!(e.value, Value::Negative(_)))
                    {
                        None
                    } else {
                        Some(e)
                    }
                });
            let Some(e) = entry else { return };
            match &e.value {
                Value::Negative(err) => {
                    if !job.negative(*err) {
                        return;
                    }
                }
                Value::Positive(records) => {
                    if let Data::Cname(target) = &records[0].data
                        && job.question.kind != rr::CNAME
                    {
                        if !self.follow(job, target.clone(), e.until) {
                            return;
                        }
                        continue;
                    }
                    job.complete(records.clone(), now, e.until);
                    return;
                }
            }
        }
    }

    pub(super) fn answer(
        &mut self,
        job: &mut Job,
        now: Instant,
        cfg: &Config,
        msg: Message,
        nx: bool,
    ) {
        let mut followed = false;
        loop {
            let owner = &job.question.name;
            let mut set = Vec::new();
            let mut alias: Option<&Record> = None;
            for r in msg
                .answers
                .iter()
                .filter(|r| r.class == IN && r.name == *owner)
            {
                if r.kind() == job.question.kind {
                    set.push(r.clone())
                } else if r.kind() == rr::CNAME {
                    if alias.is_some_and(|old| old.data != r.data) {
                        job.retry(cfg, Error::Transport);
                        return;
                    }
                    alias = Some(r);
                }
            }
            if !set.is_empty() {
                if nx
                    || alias.is_some()
                    || (job.question.kind == rr::CNAME && set.iter().any(|r| r.data != set[0].data))
                {
                    job.retry(cfg, Error::Transport);
                    return;
                }
                let ttl = set.iter().map(|r| r.ttl).min().unwrap();
                let cacheable = set
                    .iter()
                    .all(|r| !matches!(&r.data, Data::Cname(n) if !cfg.permits(n)));
                let until = if cacheable {
                    self.store(
                        now,
                        cfg,
                        job.question.clone(),
                        ttl,
                        Value::Positive(set.clone()),
                    )
                } else {
                    now
                };
                job.complete(set, now, until);
                return;
            }
            if let Some(r) = alias {
                let Data::Cname(target) = &r.data else {
                    unreachable!()
                };
                if !cfg.permits(target) {
                    job.phase = Phase::Done(Err(Error::InvalidQuestion));
                    return;
                }
                let until = self.store(
                    now,
                    cfg,
                    Question::new(owner.clone(), rr::CNAME),
                    r.ttl,
                    Value::Positive(vec![r.clone()]),
                );
                if !self.follow(job, target.clone(), until) {
                    return;
                }
                followed = true;
                continue;
            }
            // Only an SOA for this owner or an enclosing zone provides
            // negative cache lifetime. The most specific authority wins.
            let soa = msg
                .authorities
                .iter()
                .filter_map(|r| {
                    let Data::Soa(s) = &r.data else { return None };
                    (r.class == IN && owner.is_within(&r.name))
                        .then_some((r.name.encoded().len(), s.minimum.min(r.ttl)))
                })
                .max_by_key(|(len, _)| *len);
            if !nx && followed && soa.is_none() {
                self.resume(job, now);
                return;
            }
            let err = if nx { Error::NameError } else { Error::NoData };
            if let Some((_, ttl)) = soa {
                let kind = if nx { 0 } else { job.question.kind };
                self.store(
                    now,
                    cfg,
                    Question::new(owner.clone(), kind),
                    ttl,
                    Value::Negative(err),
                );
            }
            if job.negative(err) {
                self.resume(job, now)
            }
            return;
        }
    }
}
