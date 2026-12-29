// SPDX-License-Identifier: GPL-3.0-or-later
//! Private terminating gateway. The descriptor always owns a single complete
//! packet with valid checksums. No partial sums, chains or guest pointers.
use super::*;
use trames_tcpip_core::wire::{
    ip::{IpPacket, TCP},
    transport::{Tcp, ACK, PSH},
};

pub(crate) const GSO_STRIDE: usize = 65536;
pub(crate) const GSO_IP: usize = GSO_STRIDE - HEADER - 14;
pub(crate) struct TcpBatch {
    pub flow: crate::conntrack::Key,
    pub mss: u16,
    pub protocol: u16,
    pub payload: usize,
}

impl TcpBatch {
    /// Validate the geometry of an explicitly tagged TCP packet. Never
    /// use this alone to infer offload capability or checksum status.
    pub(crate) fn parse(p: &[u8]) -> Option<Self> {
        if !(1501..=GSO_IP).contains(&p.len()) {
            return None;
        }
        let ip = IpPacket::parse(p).ok()?;
        let h = ip.header;
        if h.protocol != TCP
            || ip.fragment.is_some()
            || h.size() != ip.prefix.len()
            || !ip.valid_checksum()
            || ip.prefix.len() + ip.payload.len() != p.len()
        {
            return None;
        }
        let tcp = Tcp::parse(ip.payload).ok()?;
        if !tcp.has(ACK) || tcp.flags & !(ACK | PSH) != 0 || tcp.urgent != 0 {
            return None;
        }
        let headers = p.len() - tcp.payload.len();
        Some(Self {
            flow: crate::conntrack::key(p)?,
            mss: (1500 - headers) as u16,
            protocol: if h.source.is_ipv4() { 0x0800 } else { 0x86dd },
            payload: tcp.payload.len(),
        })
    }
    pub(crate) fn segments(&self) -> u64 {
        self.payload.div_ceil(self.mss as usize) as u64
    }
    pub(crate) fn ip_bytes(&self, p: &[u8]) -> u64 {
        self.payload as u64 + (p.len() - self.payload) as u64 * self.segments()
    }
    pub(crate) fn header(&self) -> [u8; HEADER] {
        let mut header = [0; HEADER];
        header[1] = if self.protocol == 0x0800 { 1 } else { 4 };
        header[2..4].copy_from_slice(&(1514 - self.mss).to_le_bytes());
        header[4..6].copy_from_slice(&self.mss.to_le_bytes());
        header
    }
}

impl EthernetFrame {
    /// Virtio TCPv4/TCPv6 GSO header for the negotiated private gateway.
    /// The aggregate has a complete checksum. Never set NEEDS_CSUM.
    pub fn tcp_gso_header(&self) -> Option<[u8; HEADER]> {
        let batch = TcpBatch::parse(self.payload())?;
        if self.outer_protocol() != batch.protocol {
            return None;
        }
        Some(batch.header())
    }
}

impl Queue {
    /// The TCP offer and acknowledgement occupy two unused words after
    /// the available ring (including used_event). A third word confirms
    /// the optional UDP boot capability before any pair starts.
    pub(super) fn offers_tcp_gso(&self) -> bool {
        let slot = self.layout.avail + 8 + 2 * usize::from(self.layout.count);
        self.layout.stride == GSO_STRIDE
            && slot + 4 <= self.layout.used
            && self.word(slot).load(Acquire) == 0x5453
    }
    pub(super) fn accept_tcp_gso(&self) {
        let slot = self.layout.avail + 8 + 2 * usize::from(self.layout.count);
        self.word(slot + 2).store(0x5347, Release);
    }
    pub(super) fn offers_udp_gso(&self) -> bool {
        let slot = self.layout.avail + 8 + 2 * usize::from(self.layout.count);
        self.offers_tcp_gso()
            && slot + 6 <= self.layout.used
            && self.word(slot + 4).load(Acquire) == 0x5544
    }
}
