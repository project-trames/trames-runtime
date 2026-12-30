// SPDX-License-Identifier: GPL-3.0-or-later
//! Extra streams are created lazily on the existing private listener. The
//! ordinary link, ARP/NDP, broadcasts and older peers keep the TL2 v1 stream.
//! A queue retains the same partial records and write offsets across handoffs.
use super::*;
use crate::virtualnet::{discovery, packet, v4, v6, Tuple};
use alloc::collections::BTreeSet;
use core::{net::IpAddr, num::NonZeroUsize};
use trames_tcpip_core::iface::QueueMap;

use crate::virtualnet::queue_link::QueueKey;
fn address(id: u8, ip: IpAddr) -> bool {
    ip == IpAddr::V4(v4(id)) || ip == IpAddr::V6(v6(id))
}

struct Sender {
    tx: Outbound,
    scratch: Vec<u8>,
}
struct Peer {
    map: QueueMap,
    // A failed stream open can leave an ordered prefix on the regular
    // link. Keep that queue on the same link until the peer is replaced.
    legacy: BTreeSet<u16>,
}
pub(super) struct Queues {
    _lease: std::fs::File,
    pub(super) width: u16,
    peers: BTreeMap<u8, Option<Peer>>,
    tx: BTreeMap<QueueKey, Sender>,
    retired: Stalls,
}

impl Queues {
    pub(super) fn forget(&mut self, peer: u8) {
        self.peers.remove(&peer);
    }
    pub(super) fn disconnected(&mut self, peer: u8) -> usize {
        self.forget(peer);
        let key = |index| QueueKey { peer, index };
        let mut dropped = 0;
        for (_, sender) in self
            .tx
            .extract_if(key(0)..=key(u16::MAX), |_, s| s.tx.peer_closed())
        {
            self.retired.merge(sender.tx.stalls);
            dropped += sender.tx.queue.len();
        }
        dropped
    }
    pub(super) fn advertise(directory: &Path, id: u8, width: u16) -> Option<Self> {
        Some(Self {
            _lease: discovery::advertise_queues(directory, id, width).ok()?,
            width,
            peers: BTreeMap::new(),
            tx: BTreeMap::new(),
            retired: Stalls::default(),
        })
    }

    fn key(&self, peer: u8, tuple: Tuple) -> Option<QueueKey> {
        let endpoint = self.peers.get(&peer)?.as_ref()?;
        let index = endpoint.map.flow(6, tuple.source, tuple.destination) as u16;
        (!endpoint.legacy.contains(&index)).then_some(QueueKey { peer, index })
    }

    pub(super) fn transmitter(
        &mut self,
        path: &Path,
        id: u8,
        peer: u8,
        frame: &Frame,
    ) -> Option<&mut Outbound> {
        if frame.source() != mac(id)
            || frame.destination() != mac(peer)
            || !matches!(frame.outer_protocol(), 0x0800 | 0x86dd)
        {
            return None;
        }
        let header = packet::header(frame.payload())?;
        if header.protocol != 6
            || header.fragmented
            || !address(id, header.tuple.source.ip())
            || !address(peer, header.tuple.destination.ip())
        {
            return None;
        }
        let directory = path.parent()?;
        // Both processes choose the smaller advertised width and the same
        // seed. Each direction uses its own ordered unidirectional stream.
        self.peers.entry(peer).or_insert_with(|| {
            let width = self.width.min(discovery::peer_queues(directory, peer)?);
            Some(Peer {
                map: QueueMap::new(NonZeroUsize::new(usize::from(width))?, 0),
                legacy: BTreeSet::new(),
            })
        });
        let key = self.key(peer, header.tuple)?;
        let sender = match self.tx.entry(key) {
            alloc::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
            alloc::collections::btree_map::Entry::Vacant(e) => {
                let Ok(mut tx) = Outbound::connect(&directory.join(format!("p{peer}")), id) else {
                    self.peers
                        .get_mut(&peer)?
                        .as_mut()?
                        .legacy
                        .insert(key.index);
                    return None;
                };
                tx.hello[..4].copy_from_slice(&QUEUE_HELLO);
                tx.hello[5..7].copy_from_slice(&key.index.to_le_bytes());
                e.insert(Sender {
                    tx,
                    scratch: Vec::new(),
                })
            }
        };
        Some(&mut sender.tx)
    }

    pub(super) fn flush(&mut self, wait: &WireWait) -> usize {
        // The control path can run several port batches between receives.
        // Collect write edges here too, while the fabric owns all channels.
        if self.tx.values().any(|s| !s.tx.writable()) {
            wait.drain();
        }
        let mut dropped = 0;
        self.tx.retain(|key, sender| {
            if sender.tx.flush(wait).is_ok() {
                return true;
            }
            dropped += sender.tx.queue.len();
            self.retired.merge(sender.tx.stalls);
            self.peers.remove(&key.peer);
            false
        });
        dropped
    }
}

pub(in crate::virtualnet) struct Channel {
    key: QueueKey,
    local: u8,
    wait: Arc<WireWait>,
    rx: Inbound,
    sender: Sender,
    broken: bool,
    sources_changed: bool,
}

impl Wire {
    pub(in crate::virtualnet) fn queue_waits(&self) -> (u64, u64) {
        let Some(q) = &self.queues else { return (0, 0) };
        let mut total = q.retired;
        for sender in q.tx.values() {
            total.merge(sender.tx.stalls);
        }
        (total.count, total.nanos)
    }
    pub(super) fn transmitters(&self) -> impl Iterator<Item = &Outbound> {
        self.outgoing.values().chain(
            self.queues
                .iter()
                .flat_map(|q| q.tx.values().map(|sender| &sender.tx)),
        )
    }

    pub(in crate::virtualnet) fn queue_key(&self, tuple: Tuple) -> Option<QueueKey> {
        if !address(self.id, tuple.source.ip()) {
            return None;
        }
        let remote = tuple.destination.ip();
        let peer = match remote {
            IpAddr::V4(v) => v.octets()[3],
            IpAddr::V6(v) => v.octets()[15],
        };
        if !address(peer, remote) || peer == self.id {
            return None;
        }
        self.queues.as_ref()?.key(peer, tuple)
    }

    pub(in crate::virtualnet) fn take_channel(&mut self, key: QueueKey) -> Option<Channel> {
        if !self.returned.is_empty() {
            return None;
        }
        let index = self
            .incoming
            .iter()
            .position(|rx| rx.peer == Some(key.peer) && rx.queue == Some(key.index))?;
        let mut sender = self.queues.as_mut()?.tx.remove(&key)?;
        if sender.scratch.is_empty() {
            sender.scratch.resize(65536, 0);
        }
        Some(Channel {
            key,
            local: self.id,
            wait: self.wait.clone(),
            rx: self.incoming.remove(index).unwrap(),
            sender,
            broken: false,
            sources_changed: false,
        })
    }

    pub(in crate::virtualnet) fn put_channel(
        &mut self,
        channel: Channel,
        returned: impl IntoIterator<Item = (u8, Frame)>,
    ) {
        let queues = self.queues.as_mut().expect("negotiated TCP queues");
        let old = queues.tx.insert(channel.key, channel.sender);
        debug_assert!(old.is_none());
        self.returned.extend(returned);
        self.incoming.push_back(channel.rx);
    }
}

impl Channel {
    pub(in crate::virtualnet) fn tx_credit(&self) -> usize {
        // Reserve one ordinary port batch for a control handoff before
        // the next writer wake.
        self.sender.tx.packet_slots().saturating_sub(packet::QUEUE)
    }

    pub(in crate::virtualnet) fn send_ip(&mut self, packet: Vec<u8>) -> bool {
        self.sender
            .tx
            .push(Message::ip(self.local, self.key.peer, packet))
    }

    pub(in crate::virtualnet) fn flush(&mut self, driven: impl FnOnce() -> bool) {
        if !self.sender.tx.writable() && !driven() {
            // A live driver owns the aggregate wait descriptor. Consuming
            // its event here could strand an unrelated parked reader.
            self.wait.drain();
        }
        // Windows flattens the current subscriptions into the executor
        // wait set. Rearm if flush installed, replaced or retired a source.
        #[cfg(windows)]
        let prior = (
            self.sender.tx.blocked.is_some(),
            self.sender.tx.stalls.count,
        );
        self.broken |= self.sender.tx.flush(&self.wait).is_err();
        #[cfg(windows)]
        {
            self.sources_changed |= prior
                != (
                    self.sender.tx.blocked.is_some(),
                    self.sender.tx.stalls.count,
                );
        }
    }

    pub(in crate::virtualnet) fn sources_changed(&mut self) -> bool {
        core::mem::take(&mut self.sources_changed)
    }

    pub(in crate::virtualnet) fn receive_ip(
        &mut self,
        limit: usize,
        out: &mut Vec<(u8, Frame)>,
        mut accept: impl FnMut(u16, &[u8]) -> bool,
    ) {
        let peer = self.key.peer;
        let local = self.local;
        self.broken |= self
            .rx
            .receive(
                local,
                0,
                limit,
                out,
                &mut self.sender.scratch,
                |source, bytes| {
                    // Inbound has checked the record length, including the
                    // 14-byte Ethernet header. Only the exact negotiated
                    // unicast pair and untagged IP may bypass Frame::new.
                    let protocol = u16::from_be_bytes([bytes[12], bytes[13]]);
                    source == peer
                        && bytes.len() <= packet::MTU + 14
                        && bytes[..6] == mac(local)
                        && bytes[6..12] == mac(peer)
                        && matches!(protocol, 0x0800 | 0x86dd)
                        && accept(protocol, &bytes[14..])
                },
            )
            .is_err();
    }

    pub(in crate::virtualnet) fn broken(&self) -> bool {
        self.broken
    }
    pub(in crate::virtualnet) fn idle(&self) -> bool {
        self.rx.buffer.is_empty() && !self.rx.read.signal.ready() && !self.sender.tx.pending()
    }
    pub(in crate::virtualnet) fn runnable(&self) -> bool {
        let tx = &self.sender.tx;
        self.rx.buffered() || self.rx.read.signal.ready() || tx.pending() && tx.writable()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::time::Duration;
    use trames_tcpip_core::wire::{ip, transport};

    fn wire(dir: &Path, id: u8, width: u16) -> Wire {
        let mut w = Wire::bind(dir.join(format!("p{id}")), id).unwrap();
        if width != 0 {
            w.queues = Some(Queues::advertise(dir, id, width).unwrap());
        }
        w
    }

    fn frame(a: u8, b: u8, n: u32) -> Frame {
        let h = ip::IpHeader::new(v4(a).into(), v4(b).into(), 6);
        let mut bytes = vec![0; 1440];
        h.emit(&mut bytes, 1420).unwrap();
        let tcp = &mut bytes[20..];
        tcp[..2].copy_from_slice(&(30000 + u16::from(a)).to_be_bytes());
        tcp[2..4].copy_from_slice(&(30000 + u16::from(b)).to_be_bytes());
        tcp[12] = 0x50;
        tcp[13] = transport::ACK;
        tcp[20..24].copy_from_slice(&n.to_le_bytes());
        transport::fill_checksum(h.source, h.destination, 6, tcp).unwrap();
        Frame::build(mac(a), mac(b), 0x0800, &bytes)
    }

    fn connected(dir: &Path) -> (Wire, Wire, Channel) {
        std::fs::create_dir(dir).unwrap();
        let mut a = wire(dir, 2, 4);
        let mut b = wire(dir, 3, 2);
        for (w, peer) in [(&mut a, 3), (&mut b, 2)] {
            assert!(w.enqueue(peer, frame(w.id, peer, 0)));
            assert_eq!(w.flush(), 0);
        }
        let until = Instant::now() + Duration::from_secs(5);
        for w in [&mut a, &mut b] {
            while w.receive(1).is_empty() {
                assert!(Instant::now() < until);
            }
        }
        let tuple = packet::header(frame(2, 3, 0).payload()).unwrap().tuple;
        let key = a.queue_key(tuple).unwrap();
        let channel = a.take_channel(key).unwrap();
        (a, b, channel)
    }

    #[test]
    fn short_reads_preserve_split_headers_payloads_and_control_handoffs() {
        use trames_shared::io::Write;
        let dir = std::env::temp_dir().join(format!("tnq-split-{}", std::process::id()));
        let (a, b, mut channel) = connected(&dir);
        let mut peer = &*b
            .queues
            .as_ref()
            .unwrap()
            .tx
            .values()
            .next()
            .unwrap()
            .tx
            .stream;
        let record = |f: &Frame| {
            let mut bytes = (f.0.len() as u32).to_le_bytes().to_vec();
            bytes.extend_from_slice(&f.0);
            bytes
        };
        let first = frame(3, 2, 1);
        let second = frame(3, 2, 2);
        let control = Frame::build(mac(3), mac(2), 0x0806, &[0; 28]);
        let last = frame(3, 2, 3);
        let mut bytes = record(&first);
        let split = record(&second);
        bytes.extend_from_slice(&split[..2]);
        peer.write_all(&bytes).unwrap();
        let mut returned = Vec::new();
        let mut got = Vec::new();
        let until = Instant::now() + Duration::from_secs(3);
        for end in [2, 19] {
            if end > 2 {
                peer.write_all(&split[2..end]).unwrap();
            }
            while channel.rx.buffer.len() < end {
                assert!(Instant::now() < until && !channel.broken());
                channel.receive_ip(8, &mut returned, |_, packet| {
                    got.push(packet.to_vec());
                    true
                });
            }
            assert_eq!(channel.rx.buffer, &split[..end]);
            assert!(!channel.idle());
            assert_eq!(got.len(), 1);
            assert_eq!(got[0], first.payload());
            assert!(returned.is_empty());
            channel.sender.scratch.fill(0xff);
        }
        let mut tail = split[19..].to_vec();
        tail.extend(record(&control));
        tail.extend(record(&last));
        peer.write_all(&tail).unwrap();
        while returned.len() < 2 {
            assert!(Instant::now() < until && !channel.broken());
            channel.receive_ip(8, &mut returned, |_, packet| {
                got.push(packet.to_vec());
                true
            });
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[1], second.payload());
        assert_eq!(returned[0].1 .0, control.0);
        assert_eq!(returned[1].1 .0, last.0);
        assert!(channel.rx.buffer.is_empty());
        drop((channel, a, b));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn borrowed_prefix_counts_against_the_limit_and_stops_at_first_exception() {
        let dir = std::env::temp_dir().join(format!("tnq-prefix-{}", std::process::id()));
        let (a, b, mut channel) = connected(&dir);
        for (exception, offered) in [
            (frame(3, 2, 3), true),
            (frame(4, 2, 3), false),
            (frame(3, 4, 3), false),
            (Frame::build(mac(3), mac(2), 0x0806, &[0; 28]), false),
            (
                Frame::build(mac(3), mac(2), 0x0800, &vec![0; packet::MTU + 1]),
                false,
            ),
        ] {
            let frames = [frame(3, 2, 1), frame(3, 2, 2), exception, frame(3, 2, 4)];
            assert!(channel.rx.buffer.is_empty());
            for f in &frames {
                channel
                    .rx
                    .buffer
                    .extend_from_slice(&(f.0.len() as u32).to_le_bytes());
                channel.rx.buffer.extend_from_slice(&f.0);
            }
            let mut out = Vec::new();
            let mut calls = 0;
            let mut accept = |proto, bytes: &[u8]| {
                assert_eq!(proto, 0x0800);
                assert_eq!(bytes, frames[calls].payload());
                calls += 1;
                calls <= 2
            };
            channel.receive_ip(1, &mut out, &mut accept);
            assert!(out.is_empty() && channel.runnable());
            channel.receive_ip(3, &mut out, accept);
            assert_eq!(calls, 2 + usize::from(offered));
            assert_eq!(out.len(), 2);
            assert_eq!(out[0].1 .0, frames[2].0);
            assert_eq!(out[1].1 .0, frames[3].0);
            assert!(!channel.broken());
        }
        drop((channel, a, b));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn active_channel_hands_back_partial_writes_without_reordering_the_suffix() {
        let dir = std::env::temp_dir().join(format!("tnq-bp-{}", std::process::id()));
        let (mut a, mut b, mut channel) = connected(&dir);
        let key = channel.key;
        let until = Instant::now() + Duration::from_secs(5);
        let initial = channel.tx_credit();
        let mut sent = 0;
        while channel.tx_credit() != 0 {
            sent += 1;
            assert!(channel.send_ip(frame(2, 3, sent).payload().to_vec()));
        }
        assert!(initial > 0 && sent as usize >= initial);
        let left = QUEUE_BYTES - channel.sender.tx.bytes;
        assert_eq!(left / (packet::MTU + 18), packet::QUEUE);
        channel.flush(|| false);
        assert!(channel.sender.tx.blocked.is_some());
        assert!(a.queues.as_ref().unwrap().tx.is_empty());
        a.put_channel(channel, []);
        for _ in 0..packet::QUEUE {
            sent += 1;
            assert!(a.enqueue(3, frame(2, 3, sent)));
        }
        let mut seen = 0;
        while seen < sent {
            for (_, f) in b.receive(64) {
                seen += 1;
                assert_eq!(f.0, frame(2, 3, seen).0);
            }
            assert_eq!(a.flush(), 0);
            assert!(Instant::now() < until);
        }
        assert!(a.queue_waits().0 > 0);
        assert!(a.queues.as_ref().unwrap().tx[&key].tx.queue.is_empty());
        let channel = a.take_channel(key).unwrap();
        assert_eq!(channel.tx_credit(), initial);
        a.put_channel(channel, []);
        drop((a, b));
        assert_eq!(discovery::peer_queues(&dir, 3), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_extra_stream_keeps_its_ordered_prefix_on_the_regular_link() {
        let dir = std::env::temp_dir().join(format!("tnq-open-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut a = wire(&dir, 2, 1);
        let mut b = wire(&dir, 3, 1);
        let first = frame(2, 3, 1);
        let tuple = packet::header(first.payload()).unwrap().tuple;
        let q = a.queues.as_mut().unwrap();
        q.peers.insert(
            3,
            Some(Peer {
                map: QueueMap::new(NonZeroUsize::MIN, 0),
                legacy: BTreeSet::new(),
            }),
        );
        assert!(q.key(3, tuple).is_some());
        assert!(q
            .transmitter(&dir.join("missing/p2"), 2, 3, &first)
            .is_none());
        assert!(a.enqueue(3, first));
        assert!(a.enqueue(3, frame(2, 3, 2)));
        assert!(a.queue_key(tuple).is_none());
        assert_eq!(a.flush(), 0);
        let until = Instant::now() + Duration::from_secs(5);
        for n in 1..=2 {
            loop {
                if let Some((_, f)) = b.receive(1).pop() {
                    assert_eq!(f.0, frame(2, 3, n).0);
                    break;
                }
                assert!(Instant::now() < until);
            }
        }
        a.queues.as_mut().unwrap().forget(3);
        assert!(a.enqueue(3, frame(2, 3, 3)));
        assert!(a.queue_key(tuple).is_some());
        drop((a, b));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn one_inbound_eof_preserves_a_live_reverse_stream_and_queued_frame() {
        let dir = std::env::temp_dir().join(format!("tnq-half-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        for width in [0, 3] {
            let mut a = wire(&dir, 2, width);
            let mut b = wire(&dir, 3, width);
            let until = Instant::now() + Duration::from_secs(5);
            assert!(a.enqueue(3, frame(2, 3, 0)));
            assert!(b.enqueue(2, frame(3, 2, 0)));
            assert_eq!(a.flush() + b.flush(), 0);
            for side in [&mut a, &mut b] {
                while side.receive(1).is_empty() {
                    assert!(Instant::now() < until);
                }
            }
            let tx = a.transmitters().next().unwrap().stream.clone();
            assert!(a.enqueue(3, frame(2, 3, 1)));
            b.outgoing.clear();
            if let Some(q) = &mut b.queues {
                q.tx.clear();
            }
            while !a.incoming.is_empty() {
                assert!(a.receive(1).is_empty());
                assert!(Instant::now() < until);
            }
            assert!(Arc::ptr_eq(&tx, &a.transmitters().next().unwrap().stream));
            assert_eq!(a.flush(), 0);
            loop {
                if let Some((_, f)) = b.receive(1).pop() {
                    assert_eq!(f.0, frame(2, 3, 1).0);
                    break;
                }
                assert!(Instant::now() < until);
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn peer_replacement_rechecks_queue_lease_in_both_directions() {
        let dir = std::env::temp_dir().join(format!("tnq-reopen-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut a = wire(&dir, 2, 4);
        let until = Instant::now() + Duration::from_secs(5);
        for width in [0, 3, 0, 1, 1, 0, 0] {
            let mut b = wire(&dir, 3, width);
            let f = frame(2, 3, 0);
            let t = packet::header(f.payload()).unwrap().tuple;
            assert!(b.enqueue(2, frame(3, 2, 0)));
            assert_eq!(b.flush(), 0);
            while a.receive(1).is_empty() {
                assert!(Instant::now() < until);
            }
            assert!(a.enqueue(3, f));
            assert_eq!(a.flush(), 0);
            while b.receive(1).is_empty() {
                assert!(Instant::now() < until);
            }
            assert_eq!(a.queue_key(t).is_some(), width != 0);
            // An unflushed frame belongs to this incarnation of peer 3.
            assert!(a.enqueue(3, frame(2, 3, 1)));
            drop(b);
            while !a.incoming.is_empty() {
                assert!(a.receive(2).is_empty());
                assert!(Instant::now() < until);
            }
            assert_eq!(discovery::peer_queues(&dir, 3), None);
            assert_eq!(a.transmitters().count(), 0);
            assert_eq!(a.flush(), 1);
            assert_eq!(a.flush(), 0);
        }
        drop(a);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
