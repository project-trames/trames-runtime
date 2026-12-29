//! Optional RFC 8981 temporary addresses. Randomness comes from the
//! embedding environment, never the protocol timer generator.
use super::*;
const RETRIES: u8 = 3;
const VALID: Duration = Duration::from_secs(2 * 86400);
const PREFERRED: u32 = 86400;

#[derive(Clone, Copy)]
pub struct TemporaryAddresses {
    /// Return a freshly generated, unpredictable IID for each call, or
    /// None if secure randomness is unavailable. Never reuse a fixed IID.
    pub random_iid: fn() -> Option<[u8; 8]>,
    /// Prefer temporary addresses over stable ones for new connections.
    pub prefer_temporary: bool,
}

struct Temporary {
    address: Address,
    max_preferred: Instant,
    max_valid: Instant,
}

#[derive(Default)]
struct Generation {
    current: Option<Ipv6Addr>,
    failures: u8,
}

pub(super) struct Privacy {
    generations: BTreeMap<u64, Generation>,
    addresses: BTreeMap<Ipv6Addr, Temporary>,
    regenerate: Instant,
    jitter: Jitter,
}

fn network(ip: Ipv6Addr) -> u64 {
    (ip.to_bits() >> 64) as u64
}
fn reserved(id: u64) -> bool {
    matches!(id, 0 | 0x0200_5eff_fe00_0000..=0x0200_5eff_feff_ffff
        | 0xfdff_ffff_ffff_ff80..=0xfdff_ffff_ffff_ffff)
}

impl Privacy {
    pub fn new(seed: u64) -> Self {
        Self {
            generations: BTreeMap::new(),
            addresses: BTreeMap::new(),
            regenerate: NEVER,
            jitter: Jitter(seed),
        }
    }
    pub fn owns(&self, ip: Ipv6Addr) -> bool {
        self.addresses.get(&ip).is_some_and(|t| t.address.usable())
    }
    #[cfg(feature = "multicast")]
    pub fn tentative(&self) -> impl Iterator<Item = Ipv6Addr> + '_ {
        self.addresses
            .iter()
            .filter_map(|(&ip, t)| t.address.tentative().then_some(ip))
    }
    pub fn probe(&mut self, ip: Ipv6Addr, sent_until: Option<Instant>) -> bool {
        self.addresses
            .get_mut(&ip)
            .is_some_and(|t| t.address.probe(sent_until))
    }
    pub fn failures(&self) -> usize {
        self.generations
            .values()
            .filter(|g| g.failures >= RETRIES)
            .count()
    }
    pub fn deadline(&self, writable: bool) -> Instant {
        self.addresses
            .values()
            .map(|t| t.address.deadline(writable))
            .fold(self.regenerate, Instant::min)
    }
    pub fn conflict(&mut self, ip: Ipv6Addr) -> bool {
        if self
            .addresses
            .get_mut(&ip)
            .is_some_and(|t| t.address.conflict())
        {
            let g = self.generations.get_mut(&network(ip)).unwrap();
            g.failures += 1;
            g.current = None;
            self.addresses.remove(&ip);
            return true;
        }
        false
    }
    pub fn advance(
        &mut self,
        p: &mut Port,
        stable: &BTreeMap<Ipv6Addr, Address>,
        settings: TemporaryAddresses,
    ) -> bool {
        let now = p.now;
        let advance = Duration::from_secs(2) + p.link.retransmit * u32::from(RETRIES);
        self.regenerate = NEVER;
        let mut changed = false;
        // Every stable /64 has a separate rotation and failure budget.
        self.generations
            .retain(|net, _| stable.keys().any(|&ip| network(ip) == *net));
        let old = self.addresses.len();
        self.addresses
            .retain(|ip, t| t.address.valid > now && self.generations.contains_key(&network(*ip)));
        changed |= old != self.addresses.len();
        for (&public, prefix) in stable {
            if public.is_unicast_link_local() {
                continue;
            }
            let net = network(public);
            let g = self.generations.entry(net).or_default();
            // A refreshed prefix cannot reset the age of an old IID.
            for (&ip, tmp) in self
                .addresses
                .iter_mut()
                .filter(|(ip, _)| network(**ip) == net)
            {
                let a = &mut tmp.address;
                a.valid = prefix.valid.min(tmp.max_valid);
                let preferred = prefix.preferred.min(tmp.max_preferred);
                if Some(ip) == g.current && preferred > now && a.deprecated {
                    a.deprecated = false;
                    changed = true;
                }
                a.preferred = preferred;
            }
            if prefix.preferred <= now + advance || g.failures >= RETRIES {
                continue;
            }
            let rotation = |time: Instant| {
                Instant::from_micros(
                    time.total_micros()
                        .saturating_sub(advance.as_micros() as u64),
                )
            };
            if let Some(active) = g.current.and_then(|ip| self.addresses.get(&ip)) {
                if active.address.preferred > now + advance {
                    self.regenerate = self.regenerate.min(rotation(active.address.preferred));
                    continue;
                }
                if !active.address.usable() {
                    continue;
                }
            }
            if self.addresses.len() >= p.limit {
                continue;
            }
            let max_desync =
                (PREFERRED * 2 / 5).min(PREFERRED.saturating_sub(advance.as_secs() as u32 + 1));
            while g.failures < RETRIES {
                let Some(iid) = (settings.random_iid)() else {
                    g.failures = RETRIES;
                    break;
                };
                let id = u64::from_be_bytes(iid);
                let ip = Ipv6Addr::from_bits((u128::from(net) << 64) | u128::from(id));
                if reserved(id)
                    || ip == public
                    || self.addresses.contains_key(&ip)
                    || p.local(ip.into())
                {
                    g.failures += 1;
                    continue;
                }
                let preferred = PREFERRED - self.jitter.next() % (max_desync + 1);
                let max_preferred = now + Duration::from_secs(u64::from(preferred));
                let max_valid = now + VALID;
                let expires = prefix.preferred.min(max_preferred);
                if expires <= now + advance {
                    break;
                }
                g.current = Some(ip);
                self.addresses.insert(
                    ip,
                    Temporary {
                        address: Address::new(now, expires, prefix.valid.min(max_valid)),
                        max_preferred,
                        max_valid,
                    },
                );
                self.regenerate = self.regenerate.min(rotation(expires));
                break;
            }
        }
        for (&ip, t) in &mut self.addresses {
            if t.address.advance(p, ip) {
                let g = self.generations.get_mut(&network(ip)).unwrap();
                if g.current == Some(ip) && t.address.usable() {
                    g.failures = 0;
                }
                changed = true;
            }
        }
        if changed {
            // Keep a predecessor valid for bound sockets, but retire it
            // for new connections only after the replacement clears DAD.
            for (&net, generation) in &self.generations {
                if let Some(current) = generation.current
                    && self.owns(current)
                {
                    for (&old, t) in &mut self.addresses {
                        if network(old) == net && old != current {
                            t.address.deprecated = true;
                        }
                    }
                }
            }
        }
        changed
    }
    pub fn publish(&self, out: &mut Published, settings: TemporaryAddresses) {
        out.policy.prefer_stable = !settings.prefer_temporary;
        for (&ip, t) in &self.addresses {
            t.address.publish(out, ip, 64, true);
        }
    }
}
