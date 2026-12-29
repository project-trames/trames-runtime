//! Shared duplicate detection for SLAAC, temporary and IA_NA addresses.
use super::*;
use crate::iface::Ipv6Source;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dad {
    Unsent(Instant),
    Queued,
    Waiting(Instant),
    Usable,
    Duplicate,
}

pub(super) struct Address {
    dad: Dad,
    pub preferred: Instant,
    pub valid: Instant,
    pub deprecated: bool,
}
impl Address {
    pub fn new(now: Instant, preferred: Instant, valid: Instant) -> Self {
        Self {
            dad: Dad::Unsent(now),
            preferred,
            valid,
            deprecated: preferred <= now,
        }
    }
    pub fn usable(&self) -> bool {
        self.dad == Dad::Usable
    }
    pub fn duplicate(&self) -> bool {
        self.dad == Dad::Duplicate
    }
    #[cfg(feature = "multicast")]
    pub fn tentative(&self) -> bool {
        !self.usable() && !self.duplicate()
    }
    pub fn conflict(&mut self) -> bool {
        if matches!(self.dad, Dad::Waiting(_) | Dad::Queued | Dad::Unsent(_)) {
            self.dad = Dad::Duplicate;
            return true;
        }
        false
    }
    pub fn probe(&mut self, sent_until: Option<Instant>) -> bool {
        if self.dad != Dad::Queued {
            return false;
        }
        if let Some(at) = sent_until {
            self.dad = Dad::Waiting(at);
        }
        true
    }
    pub fn deadline(&self, writable: bool) -> Instant {
        let probe = match self.dad {
            Dad::Waiting(t) => t,
            Dad::Unsent(t) if writable => t,
            _ => NEVER,
        };
        let at = self.valid.min(probe);
        if self.deprecated {
            at
        } else {
            at.min(self.preferred)
        }
    }
    pub fn advance(&mut self, p: &mut Port, ip: Ipv6Addr) -> bool {
        let mut changed = false;
        if self.preferred <= p.now && !self.deprecated {
            self.deprecated = true;
            changed = true;
        }
        match self.dad {
            Dad::Unsent(t) if t <= p.now && p.tx.len() < p.limit => {
                let ns = ndp::Neighbor {
                    target: ip,
                    mac: None,
                    advertisement: None,
                };
                p.send_nd(Ipv6Addr::UNSPECIFIED, ndp::solicited_node(ip), None, ns);
                p.tx.back_mut().unwrap().completion = Completion::Probe(ip);
                self.dad = Dad::Queued;
            }
            Dad::Waiting(t) if t <= p.now => {
                self.dad = Dad::Usable;
                changed = true;
            }
            _ => {}
        }
        changed
    }
    pub fn publish(&self, out: &mut Published, ip: Ipv6Addr, prefix: u8, temporary: bool) {
        if !self.usable() || out.config.addresses.iter().any(|c| c.address() == ip) {
            return;
        }
        // The source prefix need not be an on-link route. DHCPv6 IA_NA
        // assignments in particular never imply a connected network.
        let connected = if ip.is_unicast_link_local()
            || out
                .config
                .on_link
                .iter()
                .any(|c| c.prefix_len() == prefix && c.contains(ip.into()))
        {
            prefix
        } else {
            128
        };
        out.config.addresses.push(IpCidr::new(ip.into(), connected));
        out.policy.sources.push(Ipv6Source {
            deprecated: self.deprecated,
            temporary,
            ..Ipv6Source::new(ip, prefix)
        });
    }
}
