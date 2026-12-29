// SPDX-License-Identifier: GPL-3.0-or-later
//! Optional scheduling of frames waiting for TX ring credit. Owned by
//! the same pair as the split-ring cursors, including during a TCP loan.
use super::*;
use crate::NetError;
use trames_shared::time::Instant;
use trames_tcpip_core::{
    device::{
        fq_codel::{mark_ce, FqCodel, QueuePacket},
        PacketMeta,
    },
    time::Instant as Tick,
    wire::Error,
};

struct Record {
    frame: EthernetFrame,
    tag: [u8; HEADER],
}
impl Record {
    fn ip_offset(&self) -> Option<usize> {
        if self.frame.outer_protocol() == 0x8100 && self.frame.0.len() < 18 {
            return None;
        }
        let p = self.frame.payload();
        let version = p.first()? >> 4;
        matches!((self.frame.protocol(), version), (0x0800, 4) | (0x86dd, 6))
            .then_some(self.frame.0.len() - p.len())
    }
}
impl QueuePacket for Record {
    fn network_packet(&self) -> (&[u8], PacketMeta, usize) {
        let mut meta = PacketMeta::default();
        let Some(offset) = self.ip_offset() else {
            // ARP and other controls are opaque. Charge their full frame.
            return (&[], meta, self.frame.0.len());
        };
        let size = u16::from_le_bytes([self.tag[4], self.tag[5]]);
        match self.tag[1] {
            udp::USO => meta.udp_segment_size = size,
            1 | 4 => meta.tcp_segment_size = size,
            _ => {}
        }
        (&self.frame.0[offset..], meta, offset)
    }
    fn mark_ce(&mut self) -> bool {
        let Some(offset) = self.ip_offset() else {
            return false;
        };
        // Keep an observer's previous snapshot immutable.
        mark_ce(&mut Arc::make_mut(&mut self.frame.0)[offset..])
    }
}

pub(super) struct Backlog {
    start: Instant,
    queue: FqCodel<Record>,
    reported: u64,
}

impl Backlog {
    pub(super) fn push(&mut self, frame: EthernetFrame, tag: [u8; HEADER]) {
        let now = Tick::from_duration(self.start.elapsed());
        self.queue.enqueue(now, Record { frame, tag });
    }
    pub(super) fn pop(&mut self) -> Option<(EthernetFrame, [u8; HEADER])> {
        if self.queue.is_empty() {
            return None;
        }
        let now = Tick::from_duration(self.start.elapsed());
        self.queue
            .dequeue(now)
            .map(|Record { frame, tag }| (frame, tag))
    }
    pub(super) fn drops(&mut self) -> usize {
        let n = self.queue.stats().dropped();
        let previous = core::mem::replace(&mut self.reported, n);
        (n - previous).min(usize::MAX as u64) as usize
    }
}

impl Nic {
    /// Change the optional software TX backlog on all pairs as one operation.
    /// The default is FIFO. A frame with immediate ring credit bypasses
    /// either policy. The configured record bound is capped at one TX ring
    /// per pair. No queue state is replaced while a pair is on loan or
    /// contains software backlog. A successful change starts fresh counters.
    pub fn set_fq_codel(&mut self, config: Option<FqCodelConfig>) -> crate::Result<()> {
        if self.events.is_none() {
            return Err(NetError(19));
        }
        let mut queues = Vec::new();
        for slot in &self.pairs {
            let pair = slot.as_ref().ok_or(NetError(16))?;
            if pair.udp_tx.is_some()
                || !pair.backlog.is_empty()
                || pair.fair.as_ref().is_some_and(|f| !f.queue.is_empty())
            {
                return Err(NetError(16));
            }
            let next = if let Some(mut cfg) = config {
                cfg.packet_limit = cfg.packet_limit.min(u32::from(pair.tx.layout.count));
                cfg.seed ^= u64::from(pair.index);
                let queue = FqCodel::new(cfg).map_err(|e| {
                    if e == Error::Exhausted {
                        NetError(12)
                    } else {
                        NetError(22)
                    }
                })?;
                Some(Box::new(Backlog {
                    start: Instant::now(),
                    queue,
                    reported: 0,
                }))
            } else {
                None
            };
            queues.push(next);
        }
        for (pair, next) in self.pairs.iter_mut().flatten().zip(queues) {
            if let Some(old) = &mut pair.fair {
                self.deferred_drops = self.deferred_drops.saturating_add(old.drops());
            }
            pair.fair = next;
        }
        Ok(())
    }

    /// Software queue counters for an enabled pair held by this NIC.
    /// Descriptors posted directly into the TX ring are excluded.
    pub fn fq_codel_stats(&self, index: u16) -> Option<FqCodelStats> {
        Some(
            self.pairs
                .get(usize::from(index))?
                .as_ref()?
                .fair
                .as_ref()?
                .queue
                .stats(),
        )
    }
}
#[cfg(test)]
#[test]
fn ce_marks_only_the_queued_vlan_copy_and_keeps_its_offload_tag() {
    use trames_tcpip_core::wire::ip::{fill_v4_checksum, IpPacket};

    for (proto, a, b) in [
        (0x0800, "10.0.0.1:1234", "10.0.0.2:5678"),
        (0x86dd, "[fd00::1]:1234", "[fd00::2]:5678"),
    ] {
        let mut ip =
            crate::conntrack::message(a.parse().unwrap(), b.parse().unwrap(), 17, 0, &[42; 540]);
        if proto == 0x0800 {
            ip[1] = 0x2a;
            fill_v4_checksum(&mut ip).unwrap();
        } else {
            ip[0] = 0x62;
            ip[1] = 0xa5;
        }
        let frame = EthernetFrame::build([2; 6], [4; 6], proto, &ip).tagged(Some(17));
        let observer = frame.clone();
        let mut tag = [0; HEADER];
        tag[1] = udp::USO;
        tag[4..6].copy_from_slice(&256u16.to_le_bytes());
        let mut record = Record { frame, tag };
        assert_eq!(record.network_packet().2, 18);
        assert!(record.mark_ce());
        assert_eq!(record.tag, tag);
        assert_eq!(record.frame.vlan(), Some(17));
        assert_eq!(observer.payload(), ip);
        assert_eq!(&record.frame.0[..18], &observer.0[..18]);
        let marked = IpPacket::parse(record.frame.payload()).unwrap();
        assert_eq!(marked.header.traffic_class, 0x2b);
        assert!(marked.valid_checksum());
        assert_eq!(marked.payload, IpPacket::parse(&ip).unwrap().payload);
        if proto == 0x86dd {
            assert_eq!(record.frame.payload()[1], 0xb5);
        }
    }
}
