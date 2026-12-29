// SPDX-License-Identifier: GPL-3.0-or-later
//! One transferable driver owner. The ring cursors, posted IDs and
//! unsubmitted suffix always move together, including across handoff.
use super::*;

type Accept<'a> = dyn FnMut(&[u8; 14], &[u8], u16) -> bool + 'a;

// A borrowed TCP turn or an ordinary link receives complete Ethernet
// frames. Only the private fabric can retain an explicit UDP tag.
pub(crate) trait Receive {
    const UDP: bool;
    fn len(&self) -> usize;
    fn packet(&mut self, peer: u8, frame: EthernetFrame, size: u16);
}
impl Receive for Vec<(u8, EthernetFrame)> {
    const UDP: bool = false;
    fn len(&self) -> usize {
        self.len()
    }
    fn packet(&mut self, peer: u8, frame: EthernetFrame, size: u16) {
        debug_assert_eq!(size, 0);
        self.push((peer, frame));
    }
}
impl Receive for VecDeque<(u8, EthernetFrame, u16)> {
    const UDP: bool = true;
    fn len(&self) -> usize {
        self.len()
    }
    fn packet(&mut self, peer: u8, frame: EthernetFrame, size: u16) {
        self.push_back((peer, frame, size));
    }
}

pub(crate) struct Pair {
    pub(super) index: u16,
    pub(super) rx: Queue,
    pub(super) tx: Queue,
    kick: fn(u16),
    pub(super) private_gso: bool,
    pub(super) private_udp: bool,
    pub(super) udp_tx: Option<udp::Pending>,
    pub(super) backlog: VecDeque<(EthernetFrame, [u8; HEADER])>,
    pub(super) fair: Option<Box<fair::Backlog>>,
    pub(super) returned: VecDeque<(u8, EthernetFrame)>,
    pub(crate) broken: bool,
}

impl Pair {
    pub(super) fn new(base: usize, dma: u64, layout: Layout, index: u16, kick: fn(u16)) -> Self {
        let rx = Queue::new(base, dma, layout);
        let tx = Queue::new(base + layout.span, dma + layout.span as u64, layout);
        let private_gso = tx.offers_tcp_gso();
        let private_udp = tx.offers_udp_gso();
        Self {
            rx,
            tx,
            index,
            kick,
            private_gso,
            private_udp,
            udp_tx: None,
            broken: false,
            backlog: VecDeque::new(),
            fair: None,
            returned: VecDeque::new(),
        }
    }

    pub(super) fn start(&mut self) {
        if self.private_gso {
            self.tx.accept_tcp_gso();
        }
        self.refill();
    }

    fn refill(&mut self) {
        while !self.rx.free.is_empty() {
            self.rx.post(None);
        }
        if self.rx.publish() {
            (self.kick)(2 * self.index);
        }
    }

    pub(super) fn submit(&mut self, frame: EthernetFrame, header: [u8; HEADER]) -> usize {
        if self.broken || frame.0.len() > self.tx.layout.stride - HEADER {
            return 1;
        }
        if self.tx.free.is_empty() {
            self.drain_tx();
        }
        if self.broken {
            return 1;
        }
        if !self.tx.free.is_empty() {
            self.tx.post(Some(Transmission::frame(&frame, header)));
        } else if let Some(queue) = &mut self.fair {
            // Report logical packet loss once at NIC flush. The discarded
            // head may belong to a different flow or offload record.
            queue.push(frame, header);
        } else if self.backlog.len() < usize::from(self.tx.layout.count) {
            self.backlog.push_back((frame, header));
        } else {
            return 1;
        }
        0
    }
    pub(super) fn drain_tx(&mut self) {
        for _ in 0..self.tx.layout.count {
            match self.tx.take() {
                Ok(Some((id, _))) => self.tx.free.push(id),
                Ok(None) => break,
                Err(()) => {
                    self.close();
                    return;
                }
            }
        }
        while !self.tx.free.is_empty() {
            let frame = match &mut self.fair {
                Some(queue) => queue.pop(),
                None => self.backlog.pop_front(),
            };
            let Some((frame, header)) = frame else {
                break;
            };
            self.tx.post(Some(Transmission::frame(&frame, header)));
        }
    }

    pub(crate) fn send_parts(
        &mut self,
        source: [u8; 6],
        destination: [u8; 6],
        protocol: u16,
        ip: &[u8],
        header: [u8; HEADER],
    ) -> usize {
        if self.broken || ip.len() > self.tx.layout.stride - HEADER - 14 {
            return 1;
        }
        if self.tx.free.is_empty() {
            return self.submit(
                EthernetFrame::build(source, destination, protocol, ip),
                header,
            );
        }
        self.tx.post(Some(Transmission {
            header,
            ethernet: Some(crate::ethernet::header(source, destination, protocol)),
            bytes: ip,
        }));
        0
    }

    pub(crate) fn tx_credit(&mut self) -> usize {
        if !self.broken {
            self.drain_tx();
        }
        if self.broken {
            0
        } else {
            self.tx.free.len()
        }
    }

    pub(crate) fn flush(&mut self) {
        if !self.broken {
            self.drain_tx();
            if !self.broken && self.tx.publish() {
                (self.kick)(2 * self.index + 1);
            }
        }
    }

    /// A borrowed data owner stops at the first control record. It
    /// returns that frame ahead of the untouched suffix to the fabric.
    /// Ordinary control turns copy complete Ethernet frames directly.
    pub(crate) fn receive<R: Receive>(
        &mut self,
        limit: usize,
        out: &mut R,
        mut accept: Option<&mut Accept<'_>>,
    ) -> usize {
        if self.broken || limit == 0 {
            return 0;
        }
        let mut retired = 0;
        for _ in 0..limit.min(usize::from(self.rx.layout.count)) {
            if retired == limit {
                break;
            }
            let (id, len) = match self.rx.take() {
                Ok(None) => break,
                Ok(Some(entry)) => entry,
                Err(()) => {
                    self.close();
                    return retired;
                }
            };
            retired += 1;
            self.rx.free.push(id);
            if !(HEADER + 14..=self.rx.layout.stride).contains(&len) {
                continue;
            }
            // SAFETY: this slot was returned by the device. It stays
            // exclusively owned through validation, TCP input or copying.
            let record = unsafe {
                core::slice::from_raw_parts((self.rx.base + self.rx.slot(id)) as *const u8, len)
            };
            let (header, bytes) = record.split_at(HEADER);
            let (eth, ip) = bytes.split_first_chunk::<14>().unwrap();
            if header[1] == udp::USO {
                if !self.private_udp || EthernetFrame::check_link(bytes, false).is_err() {
                    continue;
                }
                let Some((group, size)) = udp::parse(eth, ip, header) else {
                    continue;
                };
                let count = group.payloads().len();
                if R::UDP && count <= limit - retired + 1 {
                    out.packet(1, EthernetFrame(Arc::from(bytes), 0), size);
                    retired += count - 1;
                    continue;
                }
                let source = eth[6..12].try_into().unwrap();
                let destination = eth[..6].try_into().unwrap();
                let protocol = u16::from_be_bytes([eth[12], eth[13]]);
                // Charge logical datagrams. At most one record's suffix
                // can remain, ahead of the next descriptor. A TCP loan
                // hands the whole run back to the regular receive path.
                retired -= 1;
                for packet in group.packets() {
                    let frame = EthernetFrame::build(source, destination, protocol, &packet);
                    if retired == limit || (accept.is_some() && out.len() > 0) {
                        self.returned.push_back((1, frame));
                    } else {
                        out.packet(1, frame, 0);
                        retired += 1;
                    }
                }
                if accept.is_some() || !self.returned.is_empty() {
                    break;
                }
                continue;
            }
            let mss = if self.private_gso && bytes.len() > 1514 {
                let Some(batch) = TcpBatch::parse(ip)
                    .filter(|b| b.protocol.to_be_bytes() == eth[12..] && b.header() == header)
                else {
                    continue;
                };
                batch.mss
            } else if header[0] == 0 && header[1] == 0 {
                0
            } else {
                continue;
            };
            if accept.as_mut().is_some_and(|f| f(eth, ip, mss)) {
                continue;
            }
            if let Ok(frame) = EthernetFrame::new(bytes) {
                out.packet(1, frame, 0);
                if accept.is_some() {
                    break;
                }
            }
        }
        // Retire the entire prefix before offering any ID back. An
        // invalid duplicate must never alias a freshly posted slot.
        self.refill();
        retired
    }

    pub(crate) fn runnable(&self) -> bool {
        self.rx.pending() != 0
            || self.tx.pending() != 0
            || self.tx.posted != self.tx.published
            || self.udp_tx.is_some()
            || !self.returned.is_empty()
    }
    pub(super) fn close(&mut self) {
        self.broken = true;
        self.udp_tx = None;
        self.fair = None;
        self.backlog.clear();
        self.returned.clear();
    }
}
