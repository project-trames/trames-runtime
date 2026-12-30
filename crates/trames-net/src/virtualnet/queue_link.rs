// SPDX-License-Identifier: GPL-3.0-or-later
//! Ownership transfers for an established TCP path. An arbitrary external
//! link cannot substitute a private device or grant segmentation offload.
use super::{link::Uplink, *};
use crate::{
    ethernet::Frame,
    virtio::{self, Pair, TcpBatch},
};

pub(super) fn mac(id: u8) -> [u8; 6] {
    [2, 0x54, 0x72, 0x61, 0, id]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct QueueKey {
    pub peer: u8,
    pub index: u16,
}

pub(super) enum Channel {
    #[cfg(not(target_os = "none"))]
    Wire(Box<wire::Channel>),
    Nic(u8, Box<Pair>),
}

impl link::External {
    pub(super) fn tcp_pairs(&self, source: SocketAddr, destination: SocketAddr) -> Option<u16> {
        let Uplink::Nic(nic) = &self.link else {
            return None;
        };
        if self.nat || gso::Device::Guest(nic.local_id()).limit(source, destination) == 0 {
            return None;
        }
        nic.flow_pair_count()
    }

    pub(super) fn queue_key(&self, tuple: Tuple) -> Option<QueueKey> {
        #[cfg(not(target_os = "none"))]
        if let Uplink::Wire(wire) = &self.link {
            return wire.queue_key(tuple);
        }
        let width = self.tcp_pairs(tuple.source, tuple.destination)?;
        Some(QueueKey {
            peer: 1,
            index: virtio::tcp_pair(width, tuple),
        })
    }
    pub(super) fn queue_signal(&self, key: QueueKey) -> Option<Arc<LinkSignal>> {
        match &self.link {
            Uplink::Nic(nic) => nic.pair_signal(key.index),
            _ => None,
        }
    }
    pub(super) fn take_channel(&mut self, key: QueueKey) -> Option<Channel> {
        if !self.deferred.is_empty() {
            return None;
        }
        match &mut self.link {
            #[cfg(not(target_os = "none"))]
            Uplink::Wire(wire) => Some(Channel::Wire(Box::new(wire.take_channel(key)?))),
            Uplink::Nic(nic) => Some(Channel::Nic(nic.local_id(), nic.take_pair(key.index)?)),
            _ => None,
        }
    }
    pub(super) fn put_channel(&mut self, channel: Channel, returned: Vec<(u8, Frame)>) {
        match (&mut self.link, channel) {
            #[cfg(not(target_os = "none"))]
            (Uplink::Wire(wire), Channel::Wire(channel)) => wire.put_channel(*channel, returned),
            (Uplink::Nic(nic), Channel::Nic(_, pair)) => nic.put_pair(pair, returned),
            _ => unreachable!("uplink changed during a loan"),
        }
    }
}

impl Channel {
    pub(super) fn offload(&self) -> usize {
        match self {
            Self::Nic(..) => virtio::GSO_IP,
            #[cfg(not(target_os = "none"))]
            Self::Wire(_) => 0,
        }
    }

    pub(super) fn receive_ip(
        &mut self,
        limit: usize,
        out: &mut Vec<(u8, Frame)>,
        mut accept: impl FnMut(u16, &[u8], u16) -> bool,
    ) {
        if !out.is_empty() {
            return;
        }
        match self {
            #[cfg(not(target_os = "none"))]
            Self::Wire(channel) => {
                channel.receive_ip(limit, out, |protocol, ip| accept(protocol, ip, 0))
            }
            Self::Nic(id, pair) => {
                pair.receive(
                    limit,
                    out,
                    Some(&mut |eth, ip, mss| {
                        eth[..6] == mac(*id)
                            && eth[6..12] == gso::ROUTER
                            && accept(u16::from_be_bytes([eth[12], eth[13]]), ip, mss)
                    }),
                );
            }
        }
    }

    pub(super) fn send_ip(&mut self, packet: Vec<u8>, batch: Option<&TcpBatch>) -> bool {
        match self {
            #[cfg(not(target_os = "none"))]
            Self::Wire(channel) => batch.is_none() && channel.send_ip(packet),
            Self::Nic(id, pair) => {
                let protocol = if packet[0] >> 4 == 4 { 0x0800 } else { 0x86dd };
                let header = batch.map_or([0; 10], TcpBatch::header);
                pair.send_parts(mac(*id), gso::ROUTER, protocol, &packet, header) == 0
            }
        }
    }

    pub(super) fn tx_credit(&mut self) -> usize {
        match self {
            #[cfg(not(target_os = "none"))]
            Self::Wire(channel) => channel.tx_credit(),
            Self::Nic(_, pair) => pair.tx_credit(),
        }
    }
    pub(super) fn flush(&mut self, _driven: impl FnOnce() -> bool) {
        match self {
            #[cfg(not(target_os = "none"))]
            Self::Wire(channel) => channel.flush(_driven),
            Self::Nic(_, pair) => pair.flush(),
        }
    }
    pub(super) fn sources_changed(&mut self) -> bool {
        match self {
            #[cfg(not(target_os = "none"))]
            Self::Wire(channel) => channel.sources_changed(),
            Self::Nic(..) => false,
        }
    }
    pub(super) fn broken(&self) -> bool {
        match self {
            #[cfg(not(target_os = "none"))]
            Self::Wire(channel) => channel.broken(),
            Self::Nic(_, pair) => pair.broken,
        }
    }
    pub(super) fn runnable(&self) -> bool {
        match self {
            #[cfg(not(target_os = "none"))]
            Self::Wire(channel) => channel.runnable(),
            Self::Nic(_, pair) => pair.runnable(),
        }
    }
    pub(super) fn idle(&self) -> bool {
        match self {
            #[cfg(not(target_os = "none"))]
            Self::Wire(channel) => channel.idle(),
            Self::Nic(_, pair) => !pair.runnable(),
        }
    }
}
