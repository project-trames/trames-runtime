//! ICMP echo sockets, keyed by identifier rather than port.
use super::{Shared, raw::ErrorReceiver};
use crate::{
    device::PacketMeta,
    storage::PacketQueue,
    wire::{
        Error, Result, icmp,
        ip::{self, IpHeader},
    },
};
use alloc::{vec, vec::Vec};
use core::net::IpAddr;
#[derive(Debug, Clone, Copy)]
pub struct MessageMetadata {
    pub peer: IpAddr,
    pub local: Option<IpAddr>,
    pub ip: PacketMeta,
    pub received_ns: u64,
}
impl From<IpAddr> for MessageMetadata {
    fn from(peer: IpAddr) -> Self {
        Self {
            peer,
            local: None,
            ip: PacketMeta::default(),
            received_ns: 0,
        }
    }
}
#[derive(Debug)]
pub struct Socket {
    pub(crate) ident: Option<u16>,
    hops: u8,
    rx: PacketQueue<MessageMetadata>,
    tx: PacketQueue<MessageMetadata>,
    pub(crate) errors: Option<Shared<dyn ErrorReceiver>>,
}
impl Socket {
    pub fn new_owned(records: usize, bytes: usize) -> Self {
        Self {
            ident: None,
            hops: 64,
            rx: PacketQueue::new(records, bytes),
            tx: PacketQueue::new(records, bytes),
            errors: None,
        }
    }
    pub fn bind(&mut self, id: u16) -> Result<()> {
        if self.ident.is_some() {
            return Err(Error::Invalid);
        }
        self.ident = Some(id);
        Ok(())
    }
    pub fn observe_errors(&mut self, observer: Shared<dyn ErrorReceiver>) {
        self.errors = Some(observer)
    }
    pub fn set_hop_limit(&mut self, hops: Option<u8>) {
        self.hops = hops.unwrap_or(64)
    }
    pub fn packet_send_capacity(&self) -> usize {
        self.tx.packet_capacity()
    }
    pub fn payload_recv_capacity(&self) -> usize {
        self.rx.payload_capacity()
    }
    pub fn can_recv(&self) -> bool {
        !self.rx.is_empty()
    }
    pub fn can_send(&self) -> bool {
        self.tx.admits(1)
    }
    pub fn recv_queue(&self) -> usize {
        self.rx.bytes()
    }
    pub fn send_queue(&self) -> usize {
        self.tx.bytes()
    }
    pub fn send(&mut self, n: usize, peer: IpAddr) -> Result<&mut [u8]> {
        self.send_with_metadata(n, peer.into())
    }
    pub fn send_with_metadata(&mut self, n: usize, metadata: MessageMetadata) -> Result<&mut [u8]> {
        if n < 4
            || n > if metadata.peer.is_ipv4() {
                65515
            } else {
                65535
            }
        {
            return Err(Error::Invalid);
        }
        self.tx.enqueue(n, metadata)
    }
    pub fn peek_with_metadata(&self) -> Result<(&[u8], MessageMetadata)> {
        let (m, b) = self.rx.peek()?;
        Ok((b, *m))
    }
    pub fn recv(&mut self) -> Result<(Vec<u8>, MessageMetadata)> {
        let (m, b) = self.rx.dequeue()?;
        Ok((b, m))
    }
    pub(crate) fn deliver(&mut self, h: IpHeader, ip: PacketMeta, data: &[u8], received_ns: u64) {
        let _ = self.rx.push(
            MessageMetadata {
                peer: h.source,
                local: Some(h.destination),
                ip,
                received_ns,
            },
            data,
        );
    }
    pub(crate) fn pending(&self) -> bool {
        !self.tx.is_empty()
    }
    pub(crate) fn output(
        &mut self,
        source: impl FnOnce(IpAddr, u32) -> Option<IpAddr>,
    ) -> Option<(Vec<u8>, PacketMeta)> {
        let (m, data) = self.tx.dequeue().ok()?;
        let src = m.local.or_else(|| source(m.peer, m.ip.mark))?;
        let mut h = IpHeader::new(
            src,
            m.peer,
            if src.is_ipv4() { ip::ICMP } else { ip::ICMPV6 },
        );
        h.traffic_class = m.ip.traffic_class;
        h.hop_limit = m.ip.hop_limit.unwrap_or(self.hops);
        let n = h.size();
        let mut packet = vec![0; n + data.len()];
        h.emit(&mut packet, data.len()).ok()?;
        packet[n..].copy_from_slice(&data);
        icmp::fill_checksum(src, m.peer, &mut packet[n..]).ok()?;
        // Only TCP output may tag an aggregate. Applications can reuse
        // received metadata, including on a pre-populated transmit queue.
        let mut meta = m.ip;
        meta.tcp_segment_size = 0;
        Some((packet, meta))
    }
}
