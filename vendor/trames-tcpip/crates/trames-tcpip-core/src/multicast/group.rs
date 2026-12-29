//! One report scheduler per address. Keep changes and query responses
//! independent. A blocked output never consumes a retransmission.
use super::*;
use alloc::collections::VecDeque;

#[derive(Default)]
struct Changes {
    at: Option<Instant>,
    mode: u8,
    sources: BTreeMap<IpAddr, u8>,
}
struct Answer {
    at: Instant,
    // None is the complete listener state. A nonempty set is a union
    // of pending source-specific queries for this group.
    sources: Option<BTreeSet<IpAddr>>,
}

#[derive(Default)]
pub(super) struct Group {
    pub(super) explicit: Filter,
    pub(super) implicit: bool,
    change: Changes,
    answer: Option<Answer>,
    last: bool,
    sending: Option<Series>,
}

struct Part {
    kind: Kind,
    sources: Vec<IpAddr>,
    offset: usize,
}

struct Series {
    change: bool,
    parts: VecDeque<Part>,
}

impl Group {
    pub(super) fn active(&self) -> bool {
        self.implicit || !self.explicit.inactive()
    }
    pub(super) fn filter(&self) -> Filter {
        if self.implicit {
            Filter::any()
        } else {
            self.explicit.clone()
        }
    }
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.change
            .at
            .into_iter()
            .chain(self.answer.as_ref().map(|a| a.at))
            .min()
    }
    pub(super) fn clear(&mut self) {
        self.answer = None;
        self.change = Changes::default();
        self.sending = None;
        self.last = false;
    }
    pub(super) fn transition(&mut self, now: Instant, old: &Filter, new: &Filter, family: &Family) {
        if old == new {
            return;
        }
        let version = family.mode;
        if new.inactive() {
            self.answer = None;
        }
        self.sending = None;
        let change = &mut self.change;
        if version.modern() {
            if new.mode != old.mode {
                change.mode = family.robustness;
                change.sources.clear();
            } else {
                for &ip in old.sources.symmetric_difference(&new.sources) {
                    change.sources.insert(ip, family.robustness);
                }
            }
            change.at = Some(now);
        } else if new.inactive() {
            let leave = self.last && version != Version::IgmpV1;
            self.clear();
            if leave {
                self.change.at = Some(now);
                self.change.mode = 1;
            }
        } else if old.inactive() {
            change.mode = 2;
            change.at = Some(now);
        }
    }
    pub(super) fn suppress(&mut self) {
        if self.active() {
            self.clear()
        }
    }
    pub(super) fn query(&mut self, at: Instant, sources: Option<Sources<'_>>) {
        if !self.active() {
            return;
        }
        let answer = self.answer.get_or_insert_with(|| Answer {
            at,
            sources: Some(BTreeSet::new()),
        });
        answer.at = answer.at.min(at);
        // Bound remote state by one maximum IP datagram per listener.
        // A full response is also valid when more sources are requested.
        if let (Some(saved), Some(new)) = (&mut answer.sources, sources) {
            let limit = if new.into_iter().next().is_some_and(|a| a.is_ipv4()) {
                16384
            } else {
                4096
            };
            for source in new {
                saved.insert(source);
                if saved.len() > limit {
                    answer.sources = None;
                    break;
                }
            }
        } else {
            answer.sources = None;
        }
        if self.sending.as_ref().is_some_and(|s| !s.change) {
            self.sending = None
        }
    }
    fn series(&self, now: Instant) -> Series {
        let change = self.change.at.is_some_and(|t| t <= now);
        let mut parts = VecDeque::new();
        let mut add = |kind, sources| {
            parts.push_back(Part {
                kind,
                sources,
                offset: 0,
            })
        };
        let current = if self.implicit {
            &Filter::any()
        } else {
            &self.explicit
        };
        let include = current.mode == Mode::Include;
        if change && self.change.mode == 0 {
            let (allow, block): (Vec<_>, Vec<_>) = self
                .change
                .sources
                .keys()
                .copied()
                .partition(|&ip| current.accepts(ip));
            if !allow.is_empty() {
                add(Kind::Allow, allow)
            }
            if !block.is_empty() {
                add(Kind::Block, block)
            }
        } else if !change
            && let Some(requested) = self.answer.as_ref().and_then(|a| a.sources.as_ref())
        {
            let matched: Vec<_> = requested
                .iter()
                .copied()
                .filter(|&ip| current.accepts(ip))
                .collect();
            if !matched.is_empty() {
                add(Kind::IsInclude, matched)
            }
        } else {
            let kind = match (change, include) {
                (true, true) => Kind::ToInclude,
                (true, false) => Kind::ToExclude,
                (false, true) => Kind::IsInclude,
                (false, false) => Kind::IsExclude,
            };
            add(kind, current.sources.iter().copied().collect());
        }
        Series { change, parts }
    }

    pub(super) fn send(
        &mut self,
        tx: &mut Transmission,
        submit: impl FnOnce(Vec<u8>) -> bool,
    ) -> Dispatch {
        let Transmission {
            now,
            group,
            source,
            mode,
            mtu,
            ..
        } = *tx;
        let change = self.change.at.is_some_and(|t| t <= now);
        if mode.modern() {
            if self.sending.as_ref().is_none_or(|s| s.change != change) {
                self.sending = Some(self.series(now));
            }
            let series = self.sending.as_mut().unwrap();
            let Some(part) = series.parts.front_mut() else {
                self.sending = None;
                self.answer = None;
                return Dispatch::Skipped;
            };
            let (base, width) = if group.is_ipv4() { (40, 4) } else { (76, 16) };
            let room = mtu.saturating_sub(base) / width;
            let list = &part.sources[part.offset..];
            if mtu < base || room == 0 && !list.is_empty() {
                return Dispatch::SmallMtu;
            }
            let count = list.len().min(room);
            let packet = wire::report(source, group, part.kind, &list[..count]).unwrap();
            if !submit(packet) {
                return Dispatch::Blocked;
            }
            part.offset += count;
            // EXCLUDE records must not be split: a shorter exclusion list
            // forwards a superset. The full local filter still applies.
            if part.offset == part.sources.len()
                || matches!(part.kind, Kind::IsExclude | Kind::ToExclude)
            {
                series.parts.pop_front();
            }
            if !series.parts.is_empty() {
                return Dispatch::Sent;
            }
            self.sending = None;
        } else {
            let packet = wire::legacy(source, group, mode, !self.active()).unwrap();
            if packet.len() > mtu {
                return Dispatch::SmallMtu;
            }
            if !submit(packet) {
                return Dispatch::Blocked;
            }
            self.last = self.active();
            self.answer = None;
        }
        if change {
            let pending = &mut self.change;
            pending.mode = pending.mode.saturating_sub(1);
            pending.sources.retain(|_, n| {
                *n -= 1;
                *n != 0
            });
            pending.at = (pending.mode != 0 || !pending.sources.is_empty())
                .then(|| now + tx.delay(if mode.modern() { 1000 } else { 10_000 }));
        } else {
            self.answer = None;
        }
        Dispatch::Sent
    }
}
