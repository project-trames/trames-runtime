//! DHCPv4 initial acquisition, renewal, rebinding, and address probes
//! (RFC 2131 sections 4.4.1 and 4.4.5, RFC 5227 section 2).
use super::*;
use crate::wire::dhcpv4::{self as dhcp, Message, Request};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DhcpState {
    Selecting,
    Requesting,
    Probing,
    Bound,
    Renewing,
    Rebinding,
    Declining,
    Backoff,
}
use DhcpState::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub address: Ipv4Addr,
    pub prefix: u8,
    pub server: Ipv4Addr,
    pub router: Option<Ipv4Addr>,
    pub dns: Vec<Ipv4Addr>,
    pub renew_at: Instant,
    pub rebind_at: Instant,
    /// u64::MAX milliseconds for an infinite lease.
    pub expires_at: Instant,
}

pub(super) struct State {
    pub phase: DhcpState,
    jitter: Jitter,
    xid: u32,
    started: Instant,
    requested: Instant,
    selected: Option<(Ipv4Addr, Ipv4Addr)>,
    lease: Option<Lease>,
    attempts: u8,
    due: Instant,
    announcements: u8,
    announce_at: Instant,
}
impl State {
    pub fn new(now: Instant, seed: u64) -> Self {
        let mut jitter = Jitter(seed);
        let xid = jitter.next();
        Self {
            phase: Selecting,
            jitter,
            xid,
            started: now,
            requested: now,
            selected: None,
            lease: None,
            attempts: 0,
            due: now,
            announcements: 0,
            announce_at: NEVER,
        }
    }
    pub fn active(&self) -> Option<&Lease> {
        matches!(self.phase, Bound | Renewing | Rebinding)
            .then_some(self.lease.as_ref())
            .flatten()
    }
    fn reset(&mut self, now: Instant, wait: u64) {
        self.lease = None;
        self.selected = None;
        self.attempts = 0;
        self.announcements = 0;
        self.announce_at = NEVER;
        self.xid = self.jitter.next();
        self.phase = if wait == 0 { Selecting } else { Backoff };
        self.due = now + Duration::from_secs(wait);
        self.started = self.due;
    }
    fn boundary(&self) -> Instant {
        match &self.lease {
            Some(l) if self.phase == Bound => l.renew_at,
            Some(l) if self.phase == Renewing => l.rebind_at,
            Some(l) => l.expires_at,
            None => NEVER,
        }
    }
    pub fn deadline(&self, writable: bool) -> Instant {
        let send = if writable {
            self.due.min(self.announce_at)
        } else {
            NEVER
        };
        self.boundary().min(send)
    }
    pub fn conflict(&mut self, now: Instant, arp: Arp) -> bool {
        if self.phase == Probing
            && let Some(l) = &self.lease
            && (arp.sender_ip == l.address
                || !arp.reply && arp.sender_ip.is_unspecified() && arp.target_ip == l.address)
        {
            self.phase = Declining;
            self.due = now;
            self.lease = None;
            return true;
        }
        false
    }
    pub fn reply(
        &mut self,
        now: Instant,
        mac: Mac,
        destination: IpAddr,
        payload: &[u8],
    ) -> Result<bool> {
        let msg = Message::parse(payload)?;
        if !msg.reply || msg.mac != mac || msg.xid != self.xid || self.attempts == 0 {
            return Ok(false);
        }
        let Some(server) = msg.number(54).map(Ipv4Addr::from).filter(|ip| valid(*ip)) else {
            return Ok(false);
        };
        if destination != IpAddr::V4(Ipv4Addr::BROADCAST)
            && destination != IpAddr::V4(msg.offered)
            && !self
                .active()
                .is_some_and(|l| destination == IpAddr::V4(l.address))
        {
            return Ok(false);
        }
        if self.phase == Selecting && msg.kind == dhcp::OFFER && valid(msg.offered) {
            self.selected = Some((msg.offered, server));
            self.phase = Requesting;
            self.due = now;
            self.attempts = 0;
            return Ok(true);
        }
        if !matches!(self.phase, Requesting | Renewing | Rebinding) {
            return Ok(false);
        }
        let (address, selected) = self.selected.unwrap();
        if self.phase != Rebinding && server != selected {
            return Ok(false);
        }
        if msg.kind == dhcp::NAK {
            self.reset(now, 1);
            return Ok(true);
        }
        if msg.kind != dhcp::ACK
            || msg.offered != address && (self.phase == Requesting || !msg.offered.is_unspecified())
        {
            return Ok(false);
        }
        let old = self.active();
        let prefix = if let Some(mask) = msg.number(1) {
            let bits = mask.leading_ones();
            if bits == 0 || bits + mask.trailing_zeros() != 32 {
                return Err(Error::Invalid);
            }
            if bits < 31 && (address.to_bits() & !mask == 0 || address.to_bits() & !mask == !mask) {
                return Err(Error::Invalid);
            }
            bits as u8
        } else {
            old.map(|l| l.prefix).ok_or(Error::Invalid)?
        };
        let secs = msg.number(51).filter(|s| *s != 0).ok_or(Error::Invalid)?;
        let lifetime = u64::from(secs) * 1000;
        let (mut t1, mut t2) = (lifetime / 2, lifetime * 7 / 8);
        let first = msg.number(58).map_or(t1, |s| u64::from(s) * 1000);
        let second = msg.number(59).map_or(t2, |s| u64::from(s) * 1000);
        if first > 0 && first < second && second < lifetime {
            t1 = first;
            t2 = second;
        }
        let expires_at = until(self.requested, secs);
        if expires_at <= now {
            return Ok(false);
        }
        let at = |ms| {
            if secs == u32::MAX {
                NEVER
            } else {
                self.requested + Duration::from_millis(ms)
            }
        };
        let router = if msg.value(3).is_none() {
            old.and_then(|l| l.router)
        } else {
            msg.addresses(3).find(|ip| valid(*ip) && *ip != address)
        };
        let dns = if msg.value(6).is_none() {
            old.map(|l| l.dns.clone()).unwrap_or_default()
        } else {
            msg.addresses(6).filter(|ip| valid(*ip)).collect()
        };
        self.lease = Some(Lease {
            address,
            prefix,
            server,
            router,
            dns,
            renew_at: at(t1),
            rebind_at: at(t2),
            expires_at,
        });
        self.selected = Some((address, server));
        if self.phase == Requesting {
            self.phase = Probing;
            self.attempts = 0;
            self.due = now + self.jitter.delay(1001);
        } else {
            self.phase = Bound;
            self.due = NEVER;
        }
        Ok(true)
    }
    pub fn advance(&mut self, p: &mut Port) -> bool {
        let now = p.now;
        let mut changed = false;
        if self.lease.as_ref().is_some_and(|l| l.expires_at <= now) {
            self.reset(now, 0);
            changed = true;
        }
        if self.phase == Bound && self.boundary() <= now {
            self.phase = Renewing;
            self.started = now;
            self.xid = self.jitter.next();
            self.attempts = 0;
            self.due = now;
        }
        if self.phase == Renewing && self.boundary() <= now {
            self.phase = Rebinding;
            self.due = now;
        }
        if p.tx.len() == p.limit {
            return changed;
        }
        if self.phase == Probing && now >= self.due {
            let ip = self.lease.as_ref().unwrap().address;
            if self.attempts < 3 {
                p.send_arp(Ipv4Addr::UNSPECIFIED, ip, None, false);
                self.attempts += 1;
                self.due = now
                    + Duration::from_secs(1)
                    + if self.attempts == 3 {
                        Duration::from_secs(1)
                    } else {
                        self.jitter.delay(1001)
                    };
                return changed;
            }
            self.phase = Bound;
            self.due = NEVER;
            self.announcements = 2;
            self.announce_at = now;
            changed = true;
        }
        if self.announcements != 0 && self.announce_at <= now {
            let ip = self.lease.as_ref().unwrap().address;
            p.send_arp(ip, ip, None, false);
            self.announcements -= 1;
            self.announce_at = if self.announcements == 0 {
                NEVER
            } else {
                now + Duration::from_secs(2)
            };
        }
        if p.tx.len() == p.limit || self.due > now || matches!(self.phase, Bound | Probing) {
            return changed;
        }
        if self.phase == Backoff || self.phase == Requesting && self.attempts >= 4 {
            self.reset(now, 0);
        }
        if matches!(self.phase, Requesting | Renewing | Rebinding) {
            self.requested = now;
        }
        let (client, dst, kind) = match self.phase {
            Renewing => (
                self.selected.unwrap().0,
                self.selected.unwrap().1,
                dhcp::REQUEST,
            ),
            Rebinding => (self.selected.unwrap().0, Ipv4Addr::BROADCAST, dhcp::REQUEST),
            Declining => (Ipv4Addr::UNSPECIFIED, Ipv4Addr::BROADCAST, dhcp::DECLINE),
            Selecting => (Ipv4Addr::UNSPECIFIED, Ipv4Addr::BROADCAST, dhcp::DISCOVER),
            _ => (Ipv4Addr::UNSPECIFIED, Ipv4Addr::BROADCAST, dhcp::REQUEST),
        };
        let selected = self
            .selected
            .filter(|_| matches!(self.phase, Requesting | Declining));
        let request = Request {
            kind,
            client,
            xid: self.xid,
            seconds: (now - self.started).as_secs().min(65535) as u16,
            mac: p.mac,
            requested: selected.map(|v| v.0),
            server: selected.map(|v| v.1),
        };
        let mut packet = vec![0; 28 + Request::LEN];
        request.emit(&mut packet[28..]).unwrap();
        Udp::emit_header(68, 67, &mut packet[20..]).unwrap();
        let header = IpHeader::new(client.into(), dst.into(), UDP);
        transport::fill_checksum(header.source, header.destination, UDP, &mut packet[20..])
            .unwrap();
        header.emit(&mut packet, 8 + Request::LEN).unwrap();
        // A free egress slot was reserved by the capacity check above.
        p.transmit(packet, PacketMeta::default()).unwrap();
        if self.phase == Declining {
            self.reset(now, 10);
            return changed;
        }
        let retry = if matches!(self.phase, Renewing | Rebinding) {
            ((self.boundary() - now) / 2).max(Duration::from_secs(60))
        } else {
            Duration::from_secs((4u64 << self.attempts.min(4)) - 1) + self.jitter.delay(2001)
        };
        self.attempts = self.attempts.saturating_add(1);
        self.due = now + retry;
        changed
    }
}
