//! Point-to-point TCP offload. No checksum exemption travels in PacketMeta: bytes
//! supplied by Device, including a looped-back untrusted packet, are always
//! parsed and verified. Only a synchronous borrow of both endpoints qualifies.
use super::{Context, Instant, Interface};
use crate::{
    socket::tcp,
    wire::{Error, Result},
};

/// Wire equivalents of one virtual transmission. Bytes include IP and TCP
/// headers once per logical segment, not once per aggregate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualTransfer {
    pub segments: usize,
    pub bytes: usize,
    pub payload: usize,
}

/// One end of a private, lossless TCP link, with its own clock and counters.
/// The caller must check route, device, policy, capture and connection ownership
/// before use and switch back to ordinary polling before any becomes observable.
/// Neither endpoint may have undelivered wire traffic. The sender's MSS, ACKs,
/// flow control and receive queue still belong to the original sockets.
pub struct VirtualTcp(Context);

impl VirtualTcp {
    pub fn new(interface: &Interface) -> Self {
        let mut cx = Interface::new(interface.cx.config, interface.cx.now).cx;
        cx.mtu = interface.cx.mtu;
        cx.ipv6_mtu = interface.cx.ipv6_mtu;
        Self(cx)
    }

    /// Both halves must already be established, accepted and unfiltered.
    pub fn eligible(a: &tcp::Socket, b: &tcp::Socket) -> bool {
        a.virtual_peer(b) && b.virtual_peer(a)
    }

    /// Drive at most one due transmission. A caller alternates both ends,
    /// observing the regular batch limit and protocol deadlines.
    pub fn transmit(
        &mut self,
        now: Instant,
        sender: &mut tcp::Socket,
        target: &mut Self,
        receiver: &mut tcp::Socket,
    ) -> Result<Option<VirtualTransfer>> {
        if !Self::eligible(sender, receiver) {
            return Err(Error::Invalid);
        }
        if sender.deadline(now).is_none_or(|time| time > now) {
            return Ok(None);
        }
        self.0.now = now;
        target.0.now = now;
        Ok(sender.deliver_virtual(&mut self.0, receiver, &mut target.0))
    }

    pub fn deadline(&self, now: Instant, socket: &mut tcp::Socket) -> Option<Instant> {
        socket.deadline(now)
    }

    pub fn drain_ready(&mut self) -> impl Iterator<Item = super::SocketHandle> + '_ {
        self.0.tcp_ready.drain(..)
    }

    /// Return counters and any undelivered readiness edges to the owner once.
    pub fn flush(&mut self, interface: &mut Interface) {
        self.0.flush_tcp(&mut interface.cx);
    }
}

impl Context {
    pub(super) fn flush_tcp(&mut self, parent: &mut Self) {
        let stats = core::mem::take(&mut self.protection);
        parent.protection.challenges_limited += stats.challenges_limited;
        parent.protection.reassembly_limited += stats.reassembly_limited;
        let delta = core::mem::take(&mut self.counters);
        let totals = &mut parent.counters;
        totals.estab_resets += delta.estab_resets;
        totals.in_segs += delta.in_segs;
        totals.out_segs += delta.out_segs;
        totals.out_rsts += delta.out_rsts;
        totals.retrans_segs += delta.retrans_segs;
        totals.orig_data_sent += delta.orig_data_sent;
        totals.dsack_recv += delta.dsack_recv;
        totals.dsack_ofo_recv += delta.dsack_ofo_recv;
        for handle in self.tcp_ready.drain(..) {
            parent.ready(handle);
        }
    }
}
