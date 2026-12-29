use super::*;
pub(super) const ALL_NODES: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
use ndp::{Flags, Neighbor, solicited_node};
impl Port {
    pub(super) fn solicit(&mut self, ip: IpAddr, mac: Option<Mac>) -> bool {
        let src = match ip {
            IpAddr::V4(_) => self
                .config
                .addresses
                .iter()
                .filter(|a| a.address().is_ipv4())
                .max_by_key(|a| (a.contains(ip), a.prefix_len()))
                .map(IpCidr::address),
            IpAddr::V6(dst) => {
                #[cfg(feature = "autoconf")]
                let source = self.link.policy.source(&self.config.addresses, dst);
                #[cfg(not(feature = "autoconf"))]
                let source = crate::iface::select_ipv6_source(
                    dst,
                    self.config
                        .addresses
                        .iter()
                        .filter_map(|c| match c.address() {
                            IpAddr::V6(ip) => {
                                Some(crate::iface::Ipv6Source::new(ip, c.prefix_len()))
                            }
                            _ => None,
                        }),
                    true,
                );
                source.map(IpAddr::V6)
            }
        };
        let Some(src) = src else {
            return false;
        };
        match (src, ip) {
            (IpAddr::V4(src), IpAddr::V4(dst)) => self.send_arp(src, dst, mac, false),
            (IpAddr::V6(src), IpAddr::V6(target)) => {
                let dst = if mac.is_some() {
                    target
                } else {
                    solicited_node(target)
                };
                self.send_nd(
                    src,
                    dst,
                    mac,
                    Neighbor {
                        target,
                        mac: Some(self.mac),
                        advertisement: None,
                    },
                );
            }
            _ => return false,
        }
        true
    }
    pub(super) fn send_arp(&mut self, src: Ipv4Addr, dst: Ipv4Addr, to: Option<Mac>, reply: bool) {
        if self.tx.len() == self.limit {
            self.stats.control_drops += 1;
            return;
        }
        let mut bytes = [0u8; Arp::LEN];
        Arp {
            reply,
            sender_mac: self.mac,
            sender_ip: src,
            target_mac: to.unwrap_or_default(),
            target_ip: dst,
        }
        .emit(&mut bytes)
        .unwrap();
        self.frame(to.unwrap_or(BROADCAST), ARP, &bytes);
    }
    pub(super) fn arp_input(&mut self, f: Ethernet<'_>) -> Result<bool> {
        if f.destination != BROADCAST && f.destination != self.mac {
            return Ok(false);
        }
        let arp = Arp::parse(f.payload)?;
        if f.source != arp.sender_mac
            || arp.sender_ip.is_multicast()
            || arp.sender_ip.is_broadcast()
        {
            return Err(Error::Invalid);
        }
        if !self.local(arp.target_ip.into()) {
            return Ok(false);
        }
        if arp.reply
            && (arp.target_mac != self.mac || !self.cache.contains_key(&arp.sender_ip.into()))
        {
            return Ok(false);
        }
        if !arp.reply {
            self.send_arp(arp.target_ip, arp.sender_ip, Some(f.source), true);
        }
        self.learn(arp.sender_ip.into(), arp.sender_mac, arp.reply, true);
        Ok(true)
    }
    pub(super) fn send_nd(&mut self, src: Ipv6Addr, dst: Ipv6Addr, to: Option<Mac>, nd: Neighbor) {
        if self.tx.len() == self.limit {
            self.stats.control_drops += 1;
            return;
        }
        let mut p = [0u8; 72];
        let n = nd.emit(src, dst, &mut p[40..]).unwrap();
        let mut h = IpHeader::new(src.into(), dst.into(), ICMPV6);
        h.hop_limit = 255;
        h.emit(&mut p, n).unwrap();
        self.frame(
            to.or_else(|| multicast(dst.into())).unwrap(),
            V6,
            &p[..40 + n],
        );
    }
    pub(super) fn neighbor_input(&mut self, f: Ethernet<'_>, ip: &IpPacket<'_>) -> Result<bool> {
        let nd = Neighbor::parse(ip)?;
        let (IpAddr::V6(src), IpAddr::V6(dst)) = (ip.header.source, ip.header.destination) else {
            return Err(Error::Invalid);
        };
        if !dst.is_multicast() && !self.local(dst.into()) {
            return Ok(false);
        }
        if let Some(flags) = nd.advertisement {
            if dst.is_multicast() && dst != ALL_NODES {
                return Ok(false);
            }
            let target = nd.target.into();
            let Some((_, old)) = self.neighbor(target) else {
                return Ok(false);
            };
            let Some(mac) = nd.mac.or(old) else {
                return Ok(false);
            };
            self.learn(target, mac, flags.solicited, flags.override_mac);
        } else {
            if !self.local(nd.target.into()) {
                return Ok(false);
            }
            if nd.mac.is_some_and(|mac| mac != f.source) {
                return Err(Error::Invalid);
            }
            let dad = src.is_unspecified();
            let response = Neighbor {
                target: nd.target,
                mac: Some(self.mac),
                advertisement: Some(Flags {
                    #[cfg(feature = "routing")]
                    router: self.router_v6,
                    #[cfg(not(feature = "routing"))]
                    router: false,
                    solicited: !dad,
                    override_mac: true,
                }),
            };
            if dad {
                self.send_nd(nd.target, ALL_NODES, None, response);
            } else {
                self.send_nd(nd.target, src, Some(f.source), response);
                if let Some(mac) = nd.mac {
                    self.learn(src.into(), mac, false, true);
                }
            }
        }
        Ok(true)
    }
}
