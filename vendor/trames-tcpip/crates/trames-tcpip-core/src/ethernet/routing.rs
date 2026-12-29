use super::*;
use crate::routing::{Driver, Forwarding};

impl Driver for Port {
    fn route_hint(&self, _source: Option<IpAddr>, dst: IpAddr) -> Option<(IpCidr, IpAddr)> {
        if let Some(p) = self
            .config
            .on_link
            .iter()
            .filter(|p| p.contains(dst))
            .max_by_key(|p| p.prefix_len())
        {
            return Some((p.network(), dst));
        }
        #[cfg(feature = "autoconf")]
        if let IpAddr::V6(addr) = dst {
            let src = match _source {
                Some(IpAddr::V6(src)) => Some(src),
                _ => None,
            };
            if let Some((prefix, hop)) = self.link.policy.route(&self.config.addresses, src, addr) {
                return Some((prefix, hop.into()));
            }
        }
        let hop = match dst {
            IpAddr::V4(_) => IpAddr::V4(self.config.gateway_v4?),
            IpAddr::V6(_) => IpAddr::V6(self.config.gateway_v6?),
        };
        Some((IpCidr::new(dst, 0).network(), hop))
    }
    fn receive_ip(&mut self) -> Option<(Packet, bool)> {
        self.rx.pop_front().map(|r| (r.packet, r.group))
    }
    fn transmit_via(
        &mut self,
        bytes: Vec<u8>,
        meta: PacketMeta,
        next: IpAddr,
    ) -> core::result::Result<(), Vec<u8>> {
        self.send_ip(bytes, meta, false, Some(next))
    }
    fn prepare(&mut self, now: Instant, _: &mut Interface, forwarding: Forwarding) {
        self.router_v6 = forwarding.ipv6;
        self.advance(now);
    }
    fn deadline(&self) -> Option<Instant> {
        self.poll_at()
    }
    fn flush_link(&mut self) {
        self.router_v6 = false;
        self.flush();
    }
}

#[cfg(feature = "autoconf")]
impl Driver for autoconf::Client {
    fn route_hint(&self, source: Option<IpAddr>, dst: IpAddr) -> Option<(IpCidr, IpAddr)> {
        self.port.route_hint(source, dst)
    }
    fn receive_ip(&mut self) -> Option<(Packet, bool)> {
        self.port.receive_ip()
    }
    fn transmit_via(
        &mut self,
        bytes: Vec<u8>,
        meta: PacketMeta,
        next: IpAddr,
    ) -> core::result::Result<(), Vec<u8>> {
        // Router validates local sources before dispatch. A transit packet
        // retains its original source even on a managed IPv6 interface.
        self.port.transmit_via(bytes, meta, next)
    }
    fn prepare(&mut self, now: Instant, iface: &mut Interface, forwarding: Forwarding) {
        self.port.router_v6 = forwarding.ipv6;
        self.advance(now, iface);
    }
    fn deadline(&self) -> Option<Instant> {
        self.poll_at()
    }
    fn flush_link(&mut self) {
        self.port.flush_link();
    }
    fn restart_link(&mut self, now: Instant, iface: &mut Interface, seed: u64) {
        self.restart(now, iface, seed);
    }
}
