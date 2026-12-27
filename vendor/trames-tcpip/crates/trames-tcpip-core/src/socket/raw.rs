//! Raw IP endpoints retain the original packet, including IP headers.
use super::Shared;
use crate::{
    storage::PacketQueue,
    wire::{
        Result,
        ip::{self, IpHeader, IpPacket},
    },
};
use alloc::vec::Vec;

pub trait ErrorReceiver: core::fmt::Debug + Send + Sync {
    fn report(
        &self,
        outer: &IpHeader,
        quoted: &IpHeader,
        error: crate::wire::icmp::Report,
        data: &[u8],
        interface: u32,
    ) -> bool {
        error.unreachable(outer.source.is_ipv6())
            && self.unreachable(outer, quoted, error.code, data, interface)
    }
    fn unreachable(
        &self,
        outer: &IpHeader,
        quoted: &IpHeader,
        code: u8,
        data: &[u8],
        interface: u32,
    ) -> bool;
}
#[derive(Debug, Clone, Copy)]
pub struct Metadata {
    pub interface: u32,
    pub received_ns: u64,
}

#[derive(Debug)]
pub struct Socket {
    pub(crate) ipv6: bool,
    pub(crate) protocol: u8,
    rx: PacketQueue<Metadata>,
    tx: PacketQueue<u32>,
    mark: u32,
    allow_oversized_receive: bool,
    filter: u32,
    filter_v6: [u8; 32],
    pub(crate) errors: Option<Shared<dyn ErrorReceiver>>,
}
impl Socket {
    pub fn new(ipv6: bool, protocol: u8, packets: usize, bytes: usize) -> Self {
        Self {
            ipv6,
            protocol,
            rx: PacketQueue::new(packets, bytes),
            tx: PacketQueue::new(packets, bytes),
            mark: 0,
            allow_oversized_receive: false,
            filter: 0,
            filter_v6: [0; 32],
            errors: None,
        }
    }
    pub fn resize_owned_buffer(&mut self, receive: bool, packets: usize, bytes: usize) {
        if receive {
            self.rx.resize(packets, bytes)
        } else {
            self.tx.resize(packets, bytes)
        }
    }
    /// Permit a single complete IP packet to exceed the byte limit of an
    /// empty nonzero queue. All headers remain charged until consumption.
    pub fn set_allow_oversized_receive(&mut self, enabled: bool) {
        self.allow_oversized_receive = enabled;
    }
    pub fn observe_errors(&mut self, observer: Shared<dyn ErrorReceiver>) {
        self.errors = Some(observer)
    }
    pub fn set_mark(&mut self, mark: u32) {
        self.mark = mark
    }
    pub fn set_icmp_filter(&mut self, mask: u32) {
        self.filter = mask;
    }
    pub fn set_icmp6_filter(&mut self, mask: [u8; 32]) {
        self.filter_v6 = mask;
    }
    pub fn can_send(&self) -> bool {
        self.tx.admits(1)
    }
    pub fn can_recv(&self) -> bool {
        !self.rx.is_empty()
    }
    pub fn send_queue(&self) -> usize {
        self.tx.bytes()
    }
    pub fn recv_queue(&self) -> usize {
        self.rx.bytes()
    }
    pub fn enqueue_ip_packet(&mut self, data: &[u8], interface: u32, received_ns: u64) -> bool {
        let Ok(packet) = IpPacket::parse(data) else {
            return false;
        };
        if self.ipv6 != packet.header.source.is_ipv6() || self.protocol != packet.header.protocol {
            return false;
        }
        if let Some(&kind) = packet.payload.first() {
            let blocked = match self.protocol {
                ip::ICMP => kind < 32 && self.filter & (1u32 << kind) != 0,
                ip::ICMPV6 => self.filter_v6[usize::from(kind) / 8] & (1 << (kind % 8)) != 0,
                _ => false,
            };
            if blocked {
                return false;
            }
        }
        self.rx
            .push_datagram(
                Metadata {
                    interface,
                    received_ns,
                },
                &data[..packet.prefix.len() + packet.payload.len()],
                self.allow_oversized_receive,
            )
            .is_ok()
    }
    /// Borrow the oldest IP packet without releasing its receive budget.
    pub fn peek_with_metadata(&self) -> Result<(Metadata, &[u8])> {
        self.rx.peek().map(|(meta, bytes)| (*meta, bytes))
    }
    pub fn recv_with_metadata(&mut self) -> Result<(Metadata, Vec<u8>)> {
        self.rx.dequeue()
    }
    pub fn send_slice(&mut self, data: &[u8]) -> Result<()> {
        let packet = IpPacket::parse(data)?;
        if packet.header.source.is_ipv6() != self.ipv6 || packet.header.protocol != self.protocol {
            return Err(crate::wire::Error::Invalid);
        }
        self.tx.push(
            self.mark,
            &data[..packet.prefix.len() + packet.payload.len()],
        )
    }
    pub(crate) fn pending(&self) -> bool {
        !self.tx.is_empty()
    }
    pub(crate) fn output(&mut self) -> Option<(u32, Vec<u8>)> {
        self.tx.dequeue().ok()
    }
}
