// SPDX-License-Identifier: GPL-3.0-or-later
//! Namespace-local connection tracking and reversible packet NAT.
use trames_shared::prelude::*;
#[path = "conntrack_icmp.rs"]
mod icmp;
use crate::virtualnet::packet::{self, Tuple};
use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};
use core::{net::IpAddr, net::SocketAddr, time::Duration};
use trames_shared::time::Instant;
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Key {
    pub protocol: u8,
    pub tuple: Tuple,
}
impl Key {
    pub fn reverse(self) -> Self {
        Self {
            protocol: self.protocol,
            tuple: Tuple {
                source: self.tuple.destination,
                destination: self.tuple.source,
            },
        }
    }
}
pub(crate) fn key(p: &[u8]) -> Option<Key> {
    flow_key(p).map(|(key, _)| key)
}

// IP routing still needs the addresses of ICMP messages without a tracked
// request/reply tuple. Only echo messages use the identifier as a port.
fn flow_key(p: &[u8]) -> Option<(Key, bool)> {
    let h = packet::header(p)?;
    if !h.first {
        return None;
    }
    let mut tuple = h.tuple;
    // IGMP carries link-local membership reports, never a tracked flow.
    let mut trackable = h.protocol != 2;
    if matches!(h.protocol, 1 | 58) {
        let b = p.get(h.offset..)?;
        match (h.protocol, *b.first()?) {
            (1, 8) | (58, 128) if b.len() >= 8 => {
                tuple.source.set_port(u16::from_be_bytes([b[4], b[5]]))
            }
            (1, 0) | (58, 129) if b.len() >= 8 => {
                tuple.destination.set_port(u16::from_be_bytes([b[4], b[5]]))
            }
            _ => trackable = false,
        }
    }
    Some((
        Key {
            protocol: h.protocol,
            tuple,
        },
        trackable,
    ))
}
pub(crate) fn rewrite(p: &mut [u8], k: Key) -> bool {
    let Some(h) = packet::header(p) else {
        return false;
    };
    let (src, dst) = (k.tuple.source.ip(), k.tuple.destination.ip());
    match (src, dst) {
        (IpAddr::V4(s), IpAddr::V4(d)) if p[0] >> 4 == 4 => {
            p[12..16].copy_from_slice(&s.octets());
            p[16..20].copy_from_slice(&d.octets());
        }
        (IpAddr::V6(s), IpAddr::V6(d)) if p[0] >> 4 == 6 => {
            p[8..24].copy_from_slice(&s.octets());
            p[24..40].copy_from_slice(&d.octets());
        }
        _ => return false,
    }
    if matches!(h.protocol, 6 | 17) {
        let b = &mut p[h.offset..];
        if b.len() < if h.protocol == 6 { 20 } else { 8 } {
            return false;
        }
        b[..2].copy_from_slice(&k.tuple.source.port().to_be_bytes());
        b[2..4].copy_from_slice(&k.tuple.destination.port().to_be_bytes());
        // NAT needs the complete UDP payload even for raw IP traffic.
        if trames_tcpip_core::wire::transport::fill_checksum(src, dst, h.protocol, b).is_err() {
            return false;
        }
    } else if matches!(h.protocol, 1 | 58) {
        let b = &mut p[h.offset..];
        if b.len() < 8 {
            return false;
        }
        let id = if matches!(b[0], 8 | 128) {
            k.tuple.source.port()
        } else {
            k.tuple.destination.port()
        };
        if matches!(b[0], 0 | 8 | 128 | 129) {
            b[4..6].copy_from_slice(&id.to_be_bytes());
        }
        if trames_tcpip_core::wire::icmp::fill_checksum(src, dst, b).is_err() {
            return false;
        }
    }
    if p[0] >> 4 == 4 {
        trames_tcpip_core::wire::ip::fill_v4_checksum(p).expect("IPv4 header");
    }
    true
}
#[derive(Clone, Copy, Debug)]
pub(crate) struct Track {
    pub id: u64,
    pub zone: u16,
    pub reply: bool,
    pub state: u32,
    pub status: u32,
    pub mark: u32,
    pub original: Key,
    pub translated: Key,
    pub fresh: bool,
    pub dnat_done: bool,
    pub snat_done: bool,
    pub closing: bool,
    pub related: bool,
}
impl Track {
    pub fn untracked(k: Key, zone: u16) -> Self {
        Self {
            id: 0,
            zone,
            reply: false,
            state: 64,
            status: 0,
            mark: 0,
            original: k,
            translated: k,
            fresh: false,
            dnat_done: false,
            snat_done: false,
            closing: false,
            related: false,
        }
    }
    pub fn load(&self, key: u32, direction: u8) -> Option<Vec<u8>> {
        let k = if direction == 0 {
            self.original
        } else {
            self.translated.reverse()
        };
        Some(match key {
            0 => self.state.to_le_bytes().to_vec(),
            1 => vec![u8::from(self.reply)],
            2 => self.status.to_le_bytes().to_vec(),
            3 => self.mark.to_le_bytes().to_vec(),
            7 => vec![if k.tuple.source.is_ipv4() { 2 } else { 10 }],
            10 => vec![k.protocol],
            11 => k.tuple.source.port().to_be_bytes().to_vec(),
            12 => k.tuple.destination.port().to_be_bytes().to_vec(),
            17 => self.zone.to_le_bytes().to_vec(),
            8 | 9 | 19..=22 => {
                let ip = if matches!(key, 8 | 19 | 21) {
                    k.tuple.source.ip()
                } else {
                    k.tuple.destination.ip()
                };
                match ip {
                    IpAddr::V4(v) if !matches!(key, 21 | 22) => v.octets().to_vec(),
                    IpAddr::V6(v) if !matches!(key, 19 | 20) => v.octets().to_vec(),
                    _ => return None,
                }
            }
            23 => (self.id as u32).to_le_bytes().to_vec(),
            _ => return None,
        })
    }
}
// Established private TCP and bidirectional UDP flows use an independent last-use clock.
// The table owns it. Removal, NAT or a packet-path state transition retires
// the old clock; a reused tuple never refreshes a different connection.
pub(crate) struct TransportActivity {
    origin: Instant,
    until: crate::shared_state::Cell<u64>,
}

impl TransportActivity {
    fn new(now: Instant, expires: Instant) -> Self {
        Self {
            origin: now,
            until: crate::shared_state::Cell::new(
                expires.saturating_duration_since(now).as_nanos() as u64,
            ),
        }
    }
    pub(crate) fn expires(&self) -> Instant {
        self.origin + Duration::from_nanos(self.until.get())
    }
    pub(crate) fn record(&self, now: Instant) {
        // A single paired transport owns this field. Both halves of a
        // loopback connection use the same time for one data turn.
        let until = now.saturating_duration_since(self.origin) + Duration::from_secs(300);
        self.until
            .set(until.as_nanos().min(u64::MAX as u128) as u64);
    }
}
struct Entry {
    track: Track,
    expires: Instant,
    activity: Option<Arc<TransportActivity>>,
    seen_reply: bool,
}
impl Entry {
    fn expires(&self) -> Instant {
        self.activity.as_ref().map_or(self.expires, |a| a.expires())
    }
}
impl Clone for Entry {
    fn clone(&self) -> Self {
        // A route preview owns a snapshot, never a live connection clock.
        Self {
            track: self.track,
            expires: self.expires(),
            activity: None,
            seen_reply: self.seen_reply,
        }
    }
}
#[derive(Clone, Default)]
pub(crate) struct State {
    next: u64,
    next_sweep: Option<Instant>,
    entries: BTreeMap<u64, Entry>,
    index: BTreeMap<(u16, Key), (u64, bool)>,
}
impl State {
    // NAT survives rule deletion, so an empty ruleset alone is insufficient.
    pub(crate) fn local_transport(
        &mut self,
        key: Key,
        now: Instant,
    ) -> Option<Weak<TransportActivity>> {
        let &(id, _) = self.index.get(&(0, key))?;
        let entry = self.entries.get_mut(&id)?;
        let t = &entry.track;
        if !matches!(key.protocol, 6 | 17)
            || !entry.seen_reply
            || entry.expires() <= now
            || t.closing
            || t.status & (8 | 16 | 32) != 8
            || t.original != t.translated
        {
            return None;
        }
        Some(Arc::downgrade(entry.activity.get_or_insert_with(|| {
            Arc::new(TransportActivity::new(now, entry.expires))
        })))
    }
    pub fn original_destination(&self, key: Key) -> Option<SocketAddr> {
        let (id, _) = self.index.get(&(0, key))?;
        let entry = self.entries.get(id)?;
        (entry.expires() > Instant::now() && entry.track.status & 8 != 0)
            .then_some(entry.track.original.tuple.destination)
    }

    fn remove(&mut self, id: u64) {
        self.entries.remove(&id);
        self.index.retain(|_, v| v.0 != id);
    }
    pub fn begin(&mut self, p: &[u8], zone: u16) -> Option<Track> {
        let (k, trackable) = flow_key(p)?;
        let now = Instant::now();
        if self.next_sweep.is_none_or(|deadline| now >= deadline) {
            let expired: Vec<_> = self
                .entries
                .iter()
                .filter(|(_, e)| e.expires() <= now)
                .map(|(&id, _)| id)
                .collect();
            for id in expired {
                self.remove(id);
            }
            self.next_sweep = Some(now + Duration::from_secs(1));
        }
        if let Some((_, quoted)) = icmp::error(p) {
            let matched = self
                .index
                .get(&(zone, quoted))
                .map(|&(id, reply)| (id, !reply))
                .or_else(|| self.index.get(&(zone, quoted.reverse())).copied());
            if let Some((id, reply)) = matched {
                let mut t = self.entries.get(&id)?.track;
                t.reply = reply;
                t.related = true;
                t.state = 4;
                t.fresh = false;
                return Some(t);
            }
        }
        if !trackable {
            let mut invalid = Track::untracked(k, zone);
            invalid.state = 1;
            return Some(invalid);
        }
        let closing = packet::header(p)
            .is_some_and(|h| h.protocol == 6 && p.get(h.offset + 13).is_some_and(|f| f & 5 != 0));
        if let Some(&(id, reply)) = self.index.get(&(zone, k)) {
            let entry = self.entries.get_mut(&id)?;
            let mut t = entry.track;
            t.reply = reply;
            t.fresh = false;
            t.closing |= closing;
            t.state = if reply || entry.seen_reply { 2 } else { 8 };
            if reply {
                t.status |= 2;
            }
            return Some(t);
        }
        if !matches!(k.protocol, 1 | 6 | 17 | 58) {
            return Some(Track::untracked(k, zone));
        }
        self.next = self.next.wrapping_add(1).max(1);
        let mut t = Track::untracked(k, zone);
        t.id = self.next;
        t.fresh = true;
        t.state = 8;
        t.closing = closing;
        self.entries.insert(
            t.id,
            Entry {
                track: t,
                expires: now + Duration::from_secs(10),
                activity: None,
                seen_reply: false,
            },
        );
        self.index.insert((zone, k), (t.id, false));
        Some(t)
    }
    pub fn existing_nat(&self, t: &mut Track, p: &mut [u8], source: bool) -> bool {
        if t.related {
            return icmp::translate(p, t, source);
        }
        // A tracking hit does not imply translation. Preserve the original
        // bytes/checksum when this connection has no NAT attachment.
        if t.status & (16 | 32) == 0 {
            return true;
        }
        let Some(mut k) = key(p) else {
            return true;
        };
        let original = k;
        if source {
            if t.reply && t.status & 32 != 0 {
                k.tuple.source = t.original.tuple.destination;
            } else if !t.reply && t.status & 16 != 0 {
                k.tuple.source = t.translated.tuple.source;
            }
        } else if t.reply && t.status & 16 != 0 {
            k.tuple.destination = t.original.tuple.source;
        } else if !t.reply && t.status & 32 != 0 {
            k.tuple.destination = t.translated.tuple.destination;
        }
        k == original || rewrite(p, k)
    }
    pub fn nat(
        &mut self,
        t: &mut Track,
        p: &mut [u8],
        source: bool,
        ip: Option<IpAddr>,
        ports: Option<(u16, u16)>,
    ) -> bool {
        if t.id == 0 || t.reply || t.related {
            return false;
        }
        let Some(mut k) = key(p) else {
            return false;
        };
        let original = if source {
            k.tuple.source
        } else {
            k.tuple.destination
        };
        let mut endpoint = SocketAddr::new(ip.unwrap_or(original.ip()), original.port());
        if endpoint.is_ipv4() != original.is_ipv4() {
            return false;
        }
        if let Some((low, high)) = ports {
            if low > high {
                return false;
            }
            if !(low..=high).contains(&endpoint.port()) {
                endpoint.set_port(low);
            }
        }
        let available = |candidate: Key| {
            self.index
                .get(&(t.zone, candidate.reverse()))
                .is_none_or(|v| v.0 == t.id)
        };
        let mut translated = t.translated;
        if source {
            translated.tuple.source = endpoint;
        } else {
            translated.tuple.destination = endpoint;
        }
        if !available(translated) {
            let (low, high) = match ports {
                Some(range) => range,
                None if source => (32768, 60999),
                None => return false,
            };
            let mut found = false;
            for port in low..=high {
                endpoint.set_port(port);
                if source {
                    translated.tuple.source = endpoint;
                } else {
                    translated.tuple.destination = endpoint;
                }
                if available(translated) {
                    found = true;
                    break;
                }
            }
            if !found {
                return false;
            }
        }
        if source {
            k.tuple.source = endpoint;
        } else {
            k.tuple.destination = endpoint;
        }
        if !rewrite(p, k) {
            return false;
        }
        let old = (t.zone, t.translated.reverse());
        if self.index.get(&old) == Some(&(t.id, true)) {
            self.index.remove(&old);
        }
        t.translated = translated;
        t.status |= if source { 16 } else { 32 };
        self.index
            .insert((t.zone, translated.reverse()), (t.id, true));
        true
    }
    pub fn finish(&mut self, t: Track, accepted: bool) {
        if t.id == 0 || t.related {
            return;
        }
        if !accepted {
            if t.fresh {
                self.remove(t.id);
            }
            return;
        }
        let Some(e) = self.entries.get_mut(&t.id) else {
            return;
        };
        let mut saved = t;
        saved.reply = false;
        saved.fresh = false;
        if accepted {
            saved.status |= 8;
            e.seen_reply |= t.reply;
        }
        e.track = saved;
        e.activity = None;
        e.expires = Instant::now()
            + Duration::from_secs(if t.closing {
                10
            } else if e.seen_reply {
                300
            } else {
                60
            });
        self.index.insert((t.zone, t.original), (t.id, false));
        self.index
            .insert((t.zone, t.translated.reverse()), (t.id, true));
    }
    pub fn seconds_remaining(&self, id: u64) -> Option<u32> {
        Some(
            self.entries
                .get(&id)?
                .expires()
                .saturating_duration_since(Instant::now())
                .as_secs()
                .min(u64::from(u32::MAX)) as u32,
        )
    }
    pub fn records(&self) -> Vec<(Track, u32)> {
        let now = Instant::now();
        self.entries
            .values()
            .filter(|e| e.expires() > now)
            .map(|e| {
                (
                    e.track,
                    e.expires()
                        .saturating_duration_since(now)
                        .as_secs()
                        .min(u32::MAX as u64) as u32,
                )
            })
            .collect()
    }
    pub fn delete(&mut self, id: u64) {
        self.remove(id);
    }
    pub fn remove_addresses(&mut self, ips: &[IpAddr]) {
        let ids: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, e)| {
                [
                    e.track.original.tuple.source.ip(),
                    e.track.original.tuple.destination.ip(),
                    e.track.translated.tuple.source.ip(),
                    e.track.translated.tuple.destination.ip(),
                ]
                .iter()
                .any(|a| ips.contains(a))
            })
            .map(|(&id, _)| id)
            .collect();
        for id in ids {
            self.remove(id);
        }
    }
}
/// Logical IP message for native socket policy checks and route selection.
/// BSD owns actual TCP sequencing; payload/tuple/state filtering stays guest-owned.
pub(crate) fn message(
    source: SocketAddr,
    destination: SocketAddr,
    protocol: u8,
    flags: u8,
    body: &[u8],
) -> Vec<u8> {
    let n = if protocol == 6 {
        20
    } else if protocol == 17 {
        8
    } else {
        0
    };
    let offset = if source.is_ipv4() { 20 } else { 40 };
    let size = (offset + n + body.len()).min(if source.is_ipv4() { 65535 } else { 65575 });
    let mut p = vec![0; size];
    if source.is_ipv4() {
        p[0] = 0x45;
        p[2..4].copy_from_slice(&(size as u16).to_be_bytes());
        p[8] = 64;
        p[9] = protocol;
    } else {
        p[0] = 0x60;
        p[4..6].copy_from_slice(&((size - 40) as u16).to_be_bytes());
        p[6] = protocol;
        p[7] = 64;
    }
    if protocol == 6 {
        p[offset + 12] = 0x50;
        p[offset + 13] = flags;
        p[offset + 14..offset + 16].copy_from_slice(&65535u16.to_be_bytes());
    } else if protocol == 17 {
        p[offset + 4..offset + 6].copy_from_slice(&((size - offset) as u16).to_be_bytes());
    }
    p[offset + n..].copy_from_slice(&body[..size - offset - n]);
    if source.is_ipv4() {
        trames_tcpip_core::wire::ip::fill_v4_checksum(&mut p).expect("IPv4 header");
    }
    let mut k = Key {
        protocol,
        tuple: Tuple {
            source,
            destination,
        },
    };
    if matches!(protocol, 1 | 58) {
        if let Some(icmp) = key(&p) {
            k.tuple.source.set_port(icmp.tuple.source.port());
            k.tuple.destination.set_port(icmp.tuple.destination.port());
        }
    }
    rewrite(&mut p, k);
    p
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_tcp_activity_expires_on_idle_and_does_not_follow_a_reused_tuple() {
        let (a, b, _, _) = endpoints(false);
        let mut state = State::default();
        let syn = message(a, b, 6, 2, b"");
        let k = key(&syn).unwrap();
        let open = state.begin(&syn, 0).unwrap();
        state.finish(open, true);
        assert!(state.local_transport(k, Instant::now()).is_none());
        let reply = state.begin(&message(b, a, 6, 18, b""), 0).unwrap();
        state.finish(reply, true);
        let time = Instant::now();
        let first = state.local_transport(k, time).unwrap();
        let before = first.upgrade().unwrap().expires();
        let active = time + Duration::from_secs(20);
        let peer = state.local_transport(k.reverse(), active).unwrap();
        assert_eq!(peer.upgrade().unwrap().expires(), before);
        first.upgrade().unwrap().record(active);
        assert_eq!(
            peer.upgrade().unwrap().expires(),
            active + Duration::from_secs(300)
        );
        assert!(state
            .local_transport(k, active + Duration::from_secs(301))
            .is_none());
        let preview = state.clone();
        assert!(preview.entries[&open.id].activity.is_none());
        state.delete(open.id);
        let next = state.begin(&syn, 0).unwrap();
        state.finish(next, true);
        assert_ne!(next.id, open.id);
        assert!(first.upgrade().is_none() && peer.upgrade().is_none());
    }
    fn endpoints(v6: bool) -> (SocketAddr, SocketAddr, IpAddr, IpAddr) {
        if v6 {
            (
                "[fd01::2]:40000".parse().unwrap(),
                "[2001:db8::1]:53".parse().unwrap(),
                "2001:db8::2".parse().unwrap(),
                "fd01::3".parse().unwrap(),
            )
        } else {
            (
                "172.28.0.2:40000".parse().unwrap(),
                "198.18.0.1:53".parse().unwrap(),
                "192.0.2.1".parse().unwrap(),
                "172.28.0.3".parse().unwrap(),
            )
        }
    }
    #[test]
    fn both_families_preserve_reversible_bindings_and_zone_isolation() {
        for v6 in [false, true] {
            for protocol in [6, 17, if v6 { 58 } else { 1 }] {
                let (s, d, public, backend) = endpoints(v6);
                let mut body = vec![0; 12];
                body[0] = if v6 { 128 } else { 8 };
                body[4..6].copy_from_slice(&40000u16.to_be_bytes());
                let mut p = message(
                    s,
                    d,
                    protocol,
                    2,
                    if matches!(protocol, 1 | 58) {
                        &body
                    } else {
                        b"data"
                    },
                );
                let original = key(&p).unwrap();
                let mut state = State::default();
                let mut t = state.begin(&p, 7).unwrap();
                assert_eq!(t.state, 8);
                assert!(state.nat(
                    &mut t,
                    &mut p,
                    false,
                    Some(backend),
                    if matches!(protocol, 1 | 58) {
                        None
                    } else {
                        Some((1234, 1234))
                    }
                ));
                assert!(state.nat(&mut t, &mut p, true, Some(public), Some((45000, 45000))));
                assert!(packet::valid_transport(&p));
                state.finish(t, true);
                let translated = key(&p).unwrap();
                let mut reply_body = body.clone();
                reply_body[0] = if v6 { 129 } else { 0 };
                reply_body[4..6].copy_from_slice(&45000u16.to_be_bytes());
                let mut reply = message(
                    translated.tuple.destination,
                    translated.tuple.source,
                    protocol,
                    18,
                    if matches!(protocol, 1 | 58) {
                        &reply_body
                    } else {
                        b"response"
                    },
                );
                let mut reverse = state.begin(&reply, 7).unwrap();
                assert!(reverse.reply);
                assert_eq!(reverse.state, 2);
                assert_eq!(reverse.id, t.id);
                assert!(state.existing_nat(&mut reverse, &mut reply, false));
                assert!(state.existing_nat(&mut reverse, &mut reply, true));
                assert_eq!(key(&reply), Some(original.reverse()));
                assert!(packet::valid_transport(&reply));
                state.finish(reverse, true);
                let isolated = state.begin(&reply, 8).unwrap();
                assert_ne!(isolated.id, t.id);
                assert!(!isolated.reply);
                state.finish(isolated, false);
                assert_eq!(state.records().len(), 1);
            }
        }
    }
    #[test]
    fn snat_collision_reallocates_and_failed_flow_rolls_back() {
        let (s, d, public, _) = endpoints(false);
        let mut state = State::default();
        let mut a = message(s, d, 17, 0, b"a");
        let mut ta = state.begin(&a, 0).unwrap();
        assert!(state.nat(&mut ta, &mut a, true, Some(public), None));
        state.finish(ta, true);
        let mut other = s;
        other.set_ip("172.28.0.4".parse().unwrap());
        let mut b = message(other, d, 17, 0, b"b");
        let mut tb = state.begin(&b, 0).unwrap();
        assert!(state.nat(&mut tb, &mut b, true, Some(public), None));
        assert_ne!(
            key(&a).unwrap().tuple.source.port(),
            key(&b).unwrap().tuple.source.port()
        );
        state.finish(tb, false);
        assert_eq!(state.records().len(), 1);
        state.remove_addresses(&[s.ip()]);
        assert!(state.records().is_empty());
        assert!(state.index.is_empty());
    }
    #[test]
    fn destination_port_range_preserves_ports_and_rolls_back_exhaustion() {
        for v6 in [false, true] {
            let (client, mut public, _, backend) = endpoints(v6);
            let mut state = State::default();
            for (original, selected) in [(1, Some(1)), (2000, Some(0)), (3000, None)] {
                public.set_port(original);
                let mut p = message(client, public, 17, 0, b"request");
                let mut t = state.begin(&p, 0).unwrap();
                let ok = state.nat(&mut t, &mut p, false, Some(backend), Some((0, 1)));
                assert_eq!(ok, selected.is_some());
                if let Some(port) = selected {
                    let endpoint = SocketAddr::new(backend, port);
                    assert_eq!(key(&p).unwrap().tuple.destination, endpoint);
                    assert!(packet::valid_transport(&p));
                    state.finish(t, true);
                    let mut reply = message(endpoint, client, 17, 0, b"response");
                    let mut reverse = state.begin(&reply, 0).unwrap();
                    assert!(reverse.reply);
                    assert!(state.existing_nat(&mut reverse, &mut reply, true));
                    assert_eq!(key(&reply).unwrap().tuple.source, public);
                    assert!(packet::valid_transport(&reply));
                    state.finish(reverse, true);
                } else {
                    assert_eq!(key(&p), Some(t.original));
                    assert_eq!(t.original, t.translated);
                    assert_eq!(t.status & 32, 0);
                    state.finish(t, false);
                }
            }
            assert_eq!(state.records().len(), 2);
        }
    }
    #[test]
    fn related_icmp_restores_truncated_udp_quote_and_checksums() {
        for v6 in [false, true] {
            let (s, d, public, _) = endpoints(v6);
            let mut state = State::default();
            let mut outgoing = message(s, d, 17, 0, b"a payload longer than the ICMP quote");
            let original = key(&outgoing).unwrap();
            let mut t = state.begin(&outgoing, 0).unwrap();
            assert!(state.nat(
                &mut t,
                &mut outgoing,
                true,
                Some(public),
                Some((45000, 45000))
            ));
            state.finish(t, true);
            let h = if v6 { 40 } else { 20 };
            let mut body = vec![0; 8];
            body[0] = if v6 { 1 } else { 3 };
            body.extend_from_slice(&outgoing[..h + 8]);
            let mut error = message(
                d,
                SocketAddr::new(public, 0),
                if v6 { 58 } else { 1 },
                0,
                &body,
            );
            assert!(packet::valid_transport(&error));
            let mut related = state.begin(&error, 0).unwrap();
            assert_eq!(related.state, 4);
            assert!(related.reply);
            assert!(state.existing_nat(&mut related, &mut error, false));
            assert!(state.existing_nat(&mut related, &mut error, true));
            assert_eq!(key(&error).unwrap().tuple.destination.ip(), s.ip());
            assert_eq!(icmp::error(&error).unwrap().1, original);
            assert!(packet::valid_transport(&error));
            // Reattach the omitted bytes: incremental checksum must match the
            // original datagram even though they were absent during NAT.
            let mut quote = error[h + 8..].to_vec();
            quote.extend_from_slice(&outgoing[h + 8..]);
            assert!(packet::valid_transport(&quote));
            state.finish(related, true);
            assert_eq!(state.records().len(), 1);
        }
    }
    #[test]
    fn flows_grow_on_demand_preserving_nat_expiry_close_and_teardown() {
        for v6 in [false, true] {
            let (s, d, public, _) = endpoints(v6);
            let mut state = State::default();
            for i in 0..1024 {
                let mut a = s;
                a.set_port(i + 1000);
                let mut p = message(a, d, 6, 2, b"");
                let original = key(&p).unwrap();
                let t = state.begin(&p, 0).unwrap();
                let mut translated = t;
                assert!(state.nat(&mut translated, &mut p, true, Some(public), None));
                state.finish(translated, true);
                let wire = key(&p).unwrap();
                let mut reply = message(wire.tuple.destination, wire.tuple.source, 6, 18, b"");
                let reverse = state.begin(&reply, 0).unwrap();
                assert_eq!(reverse.id, t.id);
                assert!(reverse.reply);
                let mut reverse = reverse;
                assert!(state.existing_nat(&mut reverse, &mut reply, false));
                assert_eq!(key(&reply), Some(original.reverse()));
                assert!(packet::valid_transport(&reply));
                state.finish(reverse, true);
            }
            assert_eq!(state.records().len(), 1024);
            for e in state.entries.values_mut() {
                e.expires = Instant::now() - Duration::from_secs(1);
            }
            state.next_sweep = None;
            let fin = message(s, d, 6, 1, b"");
            let t = state.begin(&fin, 0).unwrap();
            state.finish(t, true);
            assert_eq!(state.records().len(), 1);
            assert!(state.records()[0].1 <= 10);
            state.delete(t.id);
            assert!(state.index.is_empty());
        }
    }
}
