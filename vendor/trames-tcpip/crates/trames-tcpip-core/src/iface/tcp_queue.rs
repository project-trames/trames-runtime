//! Borrow established transports from one socket table. Listener selection,
//! binding and connection admission remain on the original interface.
use super::{Instant, Interface, SocketHandle, SocketSet, TcpIngress};
use crate::{
    device::{Batch, Device, Packet, PacketMeta, gro::TcpGro},
    socket::{Shared, tcp},
};
use alloc::{
    collections::{BTreeMap, VecDeque},
    vec::Vec,
};
use core::net::SocketAddr;

#[cfg(target_has_atomic = "ptr")]
type Counter = core::sync::atomic::AtomicUsize;
#[cfg(not(target_has_atomic = "ptr"))]
type Counter = core::cell::Cell<usize>;

// IPv4 fragments use an address-pair ID space. Never clone the parent's
// counter into several transmitters. Single-owner interfaces stay local.
pub(super) enum IpIds {
    Local(u16),
    Shared(Shared<Counter>),
}
impl IpIds {
    fn share(&mut self) -> Self {
        if let Self::Local(value) = *self {
            *self = Self::Shared(Shared::new(Counter::new(usize::from(value))));
        }
        let Self::Shared(ids) = self else {
            unreachable!()
        };
        Self::Shared(ids.clone())
    }
    fn same(&self, other: &Self) -> bool {
        matches!((self, other), (Self::Shared(a), Self::Shared(b)) if Shared::ptr_eq(a, b))
    }
    pub(super) fn reserve(&mut self, count: usize) -> u16 {
        match self {
            Self::Local(id) => {
                let first = *id;
                *id = first.wrapping_add(count as u16);
                first
            }
            Self::Shared(ids) => {
                #[cfg(target_has_atomic = "ptr")]
                {
                    ids.fetch_add(count, core::sync::atomic::Ordering::Relaxed) as u16
                }
                #[cfg(not(target_has_atomic = "ptr"))]
                {
                    ids.replace(ids.get().wrapping_add(count)) as u16
                }
            }
        }
    }
}

/// Reason a TCP queue handoff did not change ownership.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum QueueError {
    /// Use the socket table supplied to [TcpQueue::new].
    WrongTable,
    /// Restore on the interface from which the queue was created.
    WrongInterface,
    /// No resident TCP socket at this handle, including an existing loan.
    Unavailable,
    /// The socket is not an accepted, aggregatable stream.
    Ineligible,
    /// The local queue cannot allocate another handle.
    Exhausted,
    /// Poll queued input before restoring.
    PendingInput,
    /// Poll and drain pending device output before restoring.
    PendingOutput,
}

/// An independently polled set of established TCP flows on one interface.
///
/// After admission, [Self::attach] moves the original transport into this
/// queue. The parent slot stays reserved and inaccessible. Drive this queue
/// on application I/O, device readiness and [Self::poll_at], on any worker.
/// Handles and readiness events always name the original generation.
///
/// The caller owns steering, routing, policy and observation. Keep one
/// [super::QueueMap] stable while flows are assigned. Before processing a
/// control packet, installing an observer, changing the route or closing a
/// socket, finish pending I/O and call [Self::restore]. Never send a packet
/// for a borrowed flow through the parent's demultiplexer until then.
/// For irreversible teardown use [Self::discard]. Dropping a nonempty queue
/// abandons its transports. After dropping all queues the parent can call
/// [SocketSet::reclaim_abandoned_tcp] to release any abandoned slots.
#[must_use = "restore borrowed TCP sockets before dropping their queue"]
pub struct TcpQueue {
    parent: Shared<()>,
    iface: Interface,
    sockets: SocketSet<'static>,
    handles: BTreeMap<SocketHandle, SocketHandle>,
    link: Batch,
    gro: TcpGro,
    direct: usize,
    export_retry: bool,
}

impl TcpQueue {
    /// Snapshot the interface configuration and share its IPv4 ID allocator.
    /// Capacity in packets applies to each direction independently.
    pub fn new(
        parent: &mut Interface,
        sockets: &mut SocketSet<'_>,
        mtu: usize,
        capacity: usize,
    ) -> Self {
        let mut iface = Interface::new(parent.cx.config, parent.cx.now);
        iface.cx.next_id = parent.cx.next_id.share();
        iface.cx.addresses.clone_from(&parent.cx.addresses);
        iface.cx.sack = parent.cx.sack;
        iface.any_ip = parent.any_ip;
        Self {
            parent: sockets
                .identity
                .get_or_insert_with(|| Shared::new(()))
                .clone(),
            iface,
            sockets: SocketSet::new(Vec::new()),
            handles: BTreeMap::new(),
            link: Batch::new(mtu, capacity),
            gro: TcpGro::default(),
            direct: 0,
            export_retry: true,
        }
    }

    fn owns(&self, set: &SocketSet<'_>) -> bool {
        set.identity
            .as_ref()
            .is_some_and(|id| Shared::ptr_eq(id, &self.parent))
    }

    /// Fail without changing either owner for a stale handle, wrong table,
    /// listener, unaccepted stream or socket needing per-segment processing.
    pub fn attach(&mut self, parent: &mut SocketSet<'_>, h: SocketHandle) -> bool {
        self.try_attach(parent, h).is_ok()
    }

    /// Like [Self::attach], with a reason for rejection. The handle must
    /// come from `parent`. A loan continues to count against its socket limit.
    pub fn try_attach(
        &mut self,
        parent: &mut SocketSet<'_>,
        h: SocketHandle,
    ) -> Result<(), QueueError> {
        if !self.owns(parent) {
            return Err(QueueError::WrongTable);
        }
        let socket = parent
            .try_get::<tcp::Socket>(h)
            .ok_or(QueueError::Unavailable)?;
        if !socket.can_aggregate() {
            return Err(QueueError::Ineligible);
        }
        if !self.sockets.has_room() {
            return Err(QueueError::Exhausted);
        }
        let local = self.sockets.add(parent.take(h));
        self.handles.insert(h, local);
        Ok(())
    }

    /// Number of transports on loan to this queue.
    pub fn len(&self) -> usize {
        self.handles.len()
    }

    pub fn is_empty(&self) -> bool {
        self.handles.is_empty()
    }

    /// Scan the borrowed TCP sockets. Excludes device rings and pending packets.
    pub fn resources(&self) -> super::SocketResources {
        self.sockets.resources()
    }

    pub fn socket(&mut self, h: SocketHandle) -> Option<&mut tcp::Socket> {
        self.sockets.try_get_mut(*self.handles.get(&h)?)
    }

    /// Set the maximum complete IP record size negotiated by this queue's
    /// private device. Zero (the default) disables TCP segmentation offload.
    /// Each credit covers one descriptor, including a tagged aggregate.
    /// Drain old output before switching devices. The caller must preserve
    /// the segment size or segment the output before sending on a wire.
    pub fn set_tcp_offload(&mut self, maximum: usize) {
        self.link.set_offload(maximum);
    }

    /// Consume one checked data or ACK record directly from a stable
    /// device slot, including a negotiated TCP aggregate. An untagged
    /// record must fit in the link MTU. Complete routing,
    /// filtering and observation first. No reference survives this call.
    /// Each success uses one receive credit until the next poll. It is
    /// already reflected in socket state and transport counters, so it
    /// does not count as another receive in the poll result.
    ///
    /// Queued input always goes first. On false retain the record and
    /// its suffix for ordered retry or handoff. Poll for output and timers
    /// after each batch, even when transmit credit is zero.
    pub fn receive_direct(&mut self, now: Instant, record: TcpIngress<'_>) -> bool {
        if !self.link.rx.is_empty() || !self.has_room() {
            return false;
        }
        let mss = usize::from(record.meta.tcp_segment_size);
        let headers = record.bytes.len() - record.tcp.payload.len();
        if mss == 0 && record.bytes.len() > self.link.mtu()
            || mss != 0
                && (record.bytes.len() > self.link.offload || headers + mss > self.link.mtu())
        {
            return false;
        }
        if !self.iface.receive_tcp(now, &mut self.sockets, record) {
            return false;
        }
        self.direct += 1;
        true
    }

    /// Accept only ordinary, complete data or ACK packets for an assigned
    /// flow. An exception, including a FIN, returns the intact packet to the
    /// caller for ordered handoff. Poll still verifies the checksums.
    pub fn receive(&mut self, now: Instant, packet: Packet) -> Result<(), Packet> {
        if packet.1.tcp_segment_size != 0 || !self.has_room() {
            return Err(packet);
        }
        let Ok((p, t)) = TcpIngress::headers(&packet.0, packet.1) else {
            return Err(packet);
        };
        if !self.accepts(
            now,
            SocketAddr::new(p.header.destination, t.dst_port),
            SocketAddr::new(p.header.source, t.src_port),
            packet.1.ingress_index,
        ) {
            return Err(packet);
        }
        self.gro.seal(&mut self.link.rx, false);
        self.link.rx.push_back(packet);
        Ok(())
    }

    /// Receive a single borrowed, ordinary IP packet from a reusable
    /// device buffer. Check both checksums before copying. Consecutive TCP
    /// payloads with recoverable headers can share one allocation. Each
    /// packet still consumes a slot until the next poll.
    ///
    /// On false the caller retains the packet for ordered handoff, as for
    /// [`Self::receive`]. The queue never retains a reference to the slice.
    pub fn receive_slice(&mut self, now: Instant, bytes: &[u8], meta: PacketMeta) -> bool {
        self.has_room()
            && TcpIngress::parse(bytes, meta).is_ok_and(|record| self.receive_checked(now, record))
    }

    /// Queue the same checked record that a driver used for steering.
    /// As with [Self::receive_slice], accept only individual wire packets.
    /// The queue owns its copy before this call returns.
    pub fn receive_checked(&mut self, now: Instant, record: TcpIngress<'_>) -> bool {
        if record.meta.tcp_segment_size != 0
            || !self.has_room()
            || !self.accepts(
                now,
                record.destination(),
                record.source(),
                record.meta.ingress_index,
            )
        {
            return false;
        }
        self.gro.append(
            &mut self.link.rx,
            record.bytes,
            record.meta,
            record.ip,
            record.tcp,
        );
        true
    }

    fn has_room(&self) -> bool {
        self.link.receive_capacity() > self.gro.extra + self.direct
    }

    fn accepts(
        &mut self,
        now: Instant,
        local: SocketAddr,
        remote: SocketAddr,
        ingress: u32,
    ) -> bool {
        self.sockets
            .tcp_flow(now, local, remote, ingress)
            .is_some_and(|id| self.sockets.get::<tcp::Socket>(id).can_aggregate())
    }

    /// Run a bounded ordinary protocol turn. A blocked output remains in
    /// order after the transmit ring. Drain it before polling again.
    pub fn poll(&mut self, now: Instant) -> super::Progress {
        self.poll_with_credit(now, usize::MAX)
    }

    /// Limit new output to the supplied number of packets. Drain previous
    /// output before granting new credit. A queue with zero credit can still
    /// consume ordinary ACKs and data without advancing unsent sequence space.
    /// When blocked, resume on transmit capacity or new input. A due send in
    /// [Self::poll_at] alone cannot make progress without credit.
    pub fn poll_with_credit(&mut self, now: Instant, packets: usize) -> super::Progress {
        self.direct = 0;
        self.gro.seal(&mut self.link.rx, false);
        self.gro.extra = 0;
        self.iface
            .coalesce(now, &mut self.sockets, &mut self.link.rx);
        // Reserve each pending input turn before granting a burst. Each
        // output takes two turns (prepare, transmit). On very small rings
        // retain the ordinary single-packet retry path.
        let turns = self
            .iface
            .cx
            .config
            .batch
            .saturating_sub(self.link.rx.len())
            / 2;
        let credit = if turns == 0 {
            packets
        } else {
            packets.min(turns)
        };
        // Software bursts reserve a slot for each segment. A negotiated
        // device can carry a whole checked aggregate in one slot instead.
        let room = if self.link.offload > self.link.mtu() {
            0
        } else {
            self.link.transmit_capacity().min(turns).min(credit)
        };
        let mut progress =
            self.iface
                .exchange(now, &mut self.link, &mut self.sockets, None, credit, room);
        if progress.blocked && progress.transmitted == credit && credit < packets {
            // An odd turn budget can leave one preparation slot after the
            // last full packet. The caller still has credit; do not wait
            // for a writability edge that need never arrive.
            progress.blocked = false;
            progress.budget_exhausted = true;
            self.iface.more = true;
        }
        self.export_retry = progress.transmitted < packets;
        progress
    }

    pub fn poll_at(&mut self, now: Instant) -> Option<Instant> {
        if !self.link.rx.is_empty() {
            return Some(now);
        }
        self.iface.poll_at(now, &mut self.sockets)
    }

    /// Move all emitted packets, including the retained last transmit if
    /// the batch limit or ring capacity stopped the turn and there is
    /// remaining credit. The caller owns
    /// the ordered suffix across a partial device write.
    pub fn transmit_batch(&mut self, out: &mut VecDeque<Packet>) -> usize {
        let n = self.link.transmit_batch(out);
        if self.export_retry
            && let Some(packet) = self.iface.retry.take()
        {
            out.push_back(packet);
            n + 1
        } else {
            n
        }
    }

    pub fn drain_ready(&mut self) -> impl Iterator<Item = SocketHandle> + '_ {
        self.iface.drain_tcp_ready()
    }

    /// Move every socket back together, preserving timers, unsent data,
    /// retransmissions and unconsumed readiness. A wrong parent or pending
    /// device work leaves the queue untouched. Poll the parent again to
    /// rearm its deadline.
    pub fn restore(&mut self, parent: &mut Interface, set: &mut SocketSet<'_>) -> bool {
        self.try_restore(parent, set).is_ok()
    }

    /// Like [Self::restore], with actionable ownership and device errors.
    /// On error no socket, packet or readiness notification moves.
    pub fn try_restore(
        &mut self,
        parent: &mut Interface,
        set: &mut SocketSet<'_>,
    ) -> Result<(), QueueError> {
        if !self.owns(set) {
            return Err(QueueError::WrongTable);
        }
        if !self.iface.cx.next_id.same(&parent.cx.next_id) {
            return Err(QueueError::WrongInterface);
        }
        if !self.link.rx.is_empty() || self.iface.ingress.is_some() {
            return Err(QueueError::PendingInput);
        }
        let (a, b) = self.link.pending();
        if !a.is_empty()
            || !b.is_empty()
            || self.iface.retry.is_some()
            || self.iface.segments.is_some()
            || self.iface.fragments.is_some()
        {
            return Err(QueueError::PendingOutput);
        }
        for (original, local) in core::mem::take(&mut self.handles) {
            set.put(original, self.sockets.remove(local));
        }
        self.direct = 0;
        self.iface.cx.flush_tcp(&mut parent.cx);
        Ok(())
    }

    /// Permanently discard all transports and pending I/O, releasing their
    /// parent slots. Sends no FIN or RST. Stop steering and invalidate any
    /// externally queued packets first. For graceful handoff use [Self::restore].
    ///
    /// Returns the number of retired handles, or the original queue intact
    /// if the table is wrong. Old handles cannot name recycled slots.
    #[allow(clippy::result_large_err)] // Return the queue without allocating on failure.
    pub fn discard(self, set: &mut SocketSet<'_>) -> Result<usize, Self> {
        if !self.owns(set) {
            return Err(self);
        }
        for &h in self.handles.keys() {
            set.retire_loan(h);
        }
        Ok(self.len())
    }
}
