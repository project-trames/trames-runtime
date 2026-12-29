// SPDX-License-Identifier: GPL-3.0-or-later
//! Ethernet over one or more split virtqueue pairs. The board negotiates coherent
//! little-endian queues, optional private TCP and UDP GSO, no merged buffers or EVENT_IDX.
//! Only the device grant is DMA-visible. Each driver pair has one owner.
use crate::{EthernetFrame, ExternalLink, LinkSignal, LinkWait};
use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{fence, AtomicU16, Ordering::*};

#[path = "virtio_gso.rs"]
mod gso;
pub(crate) use gso::{TcpBatch, GSO_IP};

#[cfg(not(target_os = "none"))]
mod device;
#[cfg(not(target_os = "none"))]
pub use device::Device;

use trames_shared::flows::Tuple;
use trames_tcpip_core::iface::QueueMap;
mod fair;
pub use trames_tcpip_core::device::fq_codel::{Config as FqCodelConfig, Stats as FqCodelStats};
mod pair;
pub(crate) use pair::Pair;
pub(crate) mod udp;

/// The board reserves up to 126 extra doorbells on its device page.
pub const MAX_PAIRS: u16 = 64;
const HEADER: usize = 10;
const WRITE: u16 = 2;
const NO_NOTIFY: u16 = 1;
const PAGE: usize = 4096;

#[derive(Clone, Copy)]
pub struct Layout {
    count: u16,
    stride: usize,
    avail: usize,
    used: usize,
    data: usize,
    span: usize,
}
impl Layout {
    pub fn new(count: usize, stride: usize) -> Option<Self> {
        let n = u16::try_from(count).ok()?;
        // The split ring index is a wrapping u16. Each descriptor holds
        // a complete Ethernet frame including two possible VLAN tags.
        if !n.is_power_of_two() || stride < HEADER + 22 + 1500 || stride > u32::MAX as usize {
            return None;
        }
        let avail = 16 * count;
        let used = (avail + 6 + 2 * count).next_multiple_of(PAGE);
        let data = (used + 6 + 8 * count).next_multiple_of(PAGE);
        let span = data
            .checked_add(count.checked_mul(stride)?)?
            .checked_next_multiple_of(PAGE)?;
        span.checked_mul(2)?;
        Some(Self {
            count: n,
            stride,
            avail,
            used,
            data,
            span,
        })
    }
    pub fn bytes(self) -> usize {
        2 * self.span
    }
}

struct Queue {
    base: usize,
    dma: u64,
    layout: Layout,
    posted: u16,
    published: u16,
    retired: Arc<AtomicU16>,
    active: Vec<bool>,
    free: Vec<u16>,
}

struct Transmission<'a> {
    header: [u8; HEADER],
    ethernet: Option<[u8; 14]>,
    bytes: &'a [u8],
}

impl<'a> Transmission<'a> {
    fn frame(frame: &'a EthernetFrame, header: [u8; HEADER]) -> Self {
        Self {
            header,
            ethernet: None,
            bytes: &frame.0,
        }
    }
}
// The device never owns the driver indices, free list or active set.
// All device-returned indices are validated before addressing the grant.
impl Queue {
    fn new(base: usize, dma: u64, layout: Layout) -> Self {
        Self {
            base,
            dma,
            layout,
            posted: 0,
            published: 0,
            retired: Arc::default(),
            active: vec![false; layout.count as usize],
            free: (0..layout.count).rev().collect(),
        }
    }
    fn word(&self, offset: usize) -> &AtomicU16 {
        // SAFETY: aligned split ring header in the coherent grant.
        unsafe { &*((self.base + offset) as *const AtomicU16) }
    }
    fn slot(&self, id: u16) -> usize {
        self.layout.data + usize::from(id) * self.layout.stride
    }
    fn pending(&self) -> u16 {
        self.word(self.layout.used + 2)
            .load(Acquire)
            .wrapping_sub(self.retired.load(Relaxed))
    }
    fn post(&mut self, packet: Option<Transmission<'_>>) {
        let id = self.free.pop().unwrap();
        let slot = self.slot(id);
        let desc = (self.base + 16 * usize::from(id)) as *mut u64;
        let ring = self.base
            + self.layout.avail
            + 4
            + 2 * usize::from(self.posted & (self.layout.count - 1));
        // SAFETY: the descriptor and slot are private until avail.idx
        // release. No chain, indirect access or shared payload alias.
        unsafe {
            let (len, flags) = if let Some(packet) = packet {
                let buf = (self.base + slot) as *mut u8;
                let start = HEADER + packet.ethernet.as_ref().map_or(0, |h| h.len());
                assert!(packet.bytes.len() <= self.layout.stride - start);
                buf.copy_from_nonoverlapping(packet.header.as_ptr(), HEADER);
                if let Some(eth) = packet.ethernet {
                    buf.add(HEADER)
                        .copy_from_nonoverlapping(eth.as_ptr(), eth.len());
                }
                buf.add(start)
                    .copy_from_nonoverlapping(packet.bytes.as_ptr(), packet.bytes.len());
                (start + packet.bytes.len(), 0)
            } else {
                (self.layout.stride, WRITE)
            };
            desc.write(self.dma + slot as u64);
            desc.add(1).write(len as u64 | (u64::from(flags) << 32));
            (ring as *mut u16).write(id);
        }
        self.active[usize::from(id)] = true;
        self.posted = self.posted.wrapping_add(1);
    }
    fn publish(&mut self) -> bool {
        if self.published == self.posted {
            return false;
        }
        self.published = self.posted;
        self.word(self.layout.avail + 2)
            .store(self.published, Release);
        // Pair index publication with the device's enable-and-recheck
        // before suppressing a kick on an already running queue.
        fence(SeqCst);
        self.word(self.layout.used).load(Relaxed) & NO_NOTIFY == 0
    }
    fn take(&mut self) -> Result<Option<(u16, usize)>, ()> {
        let pending = self.pending();
        if pending == 0 {
            return Ok(None);
        }
        if pending > self.published.wrapping_sub(self.retired.load(Relaxed)) {
            return Err(());
        }
        let at = self.base
            + self.layout.used
            + 4
            + 8 * usize::from(self.retired.load(Relaxed) & (self.layout.count - 1));
        // SAFETY: the acquired used.idx covers this aligned element. Copy
        // the pair once. Never trust returned lengths, IDs or descriptors.
        let elem = unsafe { (at as *const u32).read_volatile() };
        let len = unsafe { ((at + 4) as *const u32).read_volatile() } as usize;
        if elem >= u32::from(self.layout.count) || !core::mem::take(&mut self.active[elem as usize])
        {
            return Err(());
        }
        self.retired
            .store(self.retired.load(Relaxed).wrapping_add(1), Release);
        Ok(Some((elem as u16, len)))
    }
}

// Device control, publications, DNS and IP reassembly share pair zero.
// External TCP and negotiated UDP flows keep the same owner throughout
// their lifetime, including reverse traffic and GSO. Both sides derive
// this from wire addresses, never a guest-provided owner or host mapping.
pub(crate) fn tcp_pair(count: u16, tuple: Tuple) -> u16 {
    flow_owner(count, 6, tuple)
}
fn flow_owner(count: u16, protocol: u8, tuple: Tuple) -> u16 {
    if count <= 1
        || crate::virtualnet::gateway_ip(tuple.source.ip())
        || crate::virtualnet::gateway_ip(tuple.destination.ip())
    {
        return 0;
    }
    let map = QueueMap::new(
        usize::from(count).try_into().unwrap(),
        0x5452_4d53_4d51_3031,
    );
    map.with_port_striping()
        .flow(protocol, tuple.source, tuple.destination) as u16
}
pub(crate) fn route(count: u16, h: &crate::virtualnet::packet::Header, udp: bool) -> (u16, bool) {
    if h.fragmented {
        return (0, false);
    }
    match h.protocol {
        6 => (tcp_pair(count, h.tuple), false),
        17 if udp && udp::external(h.tuple) => (flow_owner(count, 17, h.tuple), true),
        _ => (0, false),
    }
}
pub(crate) fn packet_pair(count: u16, ip: &[u8]) -> u16 {
    crate::virtualnet::packet::header(ip).map_or(0, |h| route(count, &h, false).0)
}

struct Completion {
    rings: [(usize, Arc<AtomicU16>); 2],
    signal: Arc<LinkSignal>,
}

/// The shared interrupt observes producer and consumer indices only.
/// One interrupt can cover completions on several independent pairs.
pub struct Completions {
    pairs: Vec<Completion>,
    signal: Arc<LinkSignal>,
}
impl Completions {
    /// # Safety
    /// The entire DMA grant must still be mapped and coherent.
    pub unsafe fn interrupt(&self) -> bool {
        let mut pending = false;
        for pair in &self.pairs {
            if pair.rings.iter().any(|(index, retired)| {
                // SAFETY: both used.idx words are aligned inside this grant.
                let used = unsafe { &*(*index as *const AtomicU16) };
                used.load(Acquire) != retired.load(Acquire)
            }) {
                if self.pairs.len() > 1 {
                    pair.signal.wake();
                }
                pending = true;
            }
        }
        if pending {
            // The fabric driver handles control traffic and timers. A
            // blocked data operation can also observe just its own pair.
            self.signal.wake();
        }
        pending
    }
}

pub struct Nic {
    id: u8,
    // An empty slot is on loan to its established TCP queue. No full
    // control turn may run until the original owner has returned it.
    pairs: Vec<Option<Box<Pair>>>,
    next: usize,
    signal: Arc<LinkSignal>,
    private_gso: bool,
    private_udp: bool,
    deferred_drops: usize,
    events: Option<Arc<Completions>>,
}
impl Nic {
    /// # Safety
    /// The board pins a fresh zeroed grant at base, mapped to dma for
    /// layout.bytes() bytes until the device is stopped and the NIC dropped.
    /// The backend follows split-ring ownership and cannot DMA outside it.
    pub unsafe fn new(
        base: usize,
        dma: u64,
        layout: Layout,
        signal: Arc<LinkSignal>,
        kick: fn(u16),
    ) -> Option<Self> {
        // SAFETY: this caller grants exactly one pair.
        unsafe { Self::new_pairs(base, dma, layout, 1, signal, kick) }
    }

    /// Bind the private board's fixed RX/TX pairs. Each has its own
    /// cursors, free lists, bounded backlog and notification flags.
    ///
    /// # Safety
    /// As for [Nic::new], with `count * layout.bytes()` consecutive
    /// bytes and exclusive driver access to every queue. The monitor
    /// reserves all pairs and their doorbells before starting any CPU.
    pub unsafe fn new_pairs(
        base: usize,
        dma: u64,
        layout: Layout,
        count: u16,
        signal: Arc<LinkSignal>,
        kick: fn(u16),
    ) -> Option<Self> {
        if base == 0
            || !base.is_multiple_of(PAGE)
            || !dma.is_multiple_of(PAGE as u64)
            || !(1..=MAX_PAIRS).contains(&count)
        {
            return None;
        }
        let bytes = layout.bytes().checked_mul(count.into())?;
        base.checked_add(bytes)?;
        dma.checked_add(bytes as u64)?;
        let mut pairs = Vec::with_capacity(count.into());
        let mut interrupts = Vec::with_capacity(count.into());
        for index in 0..count {
            let at = layout.bytes() * usize::from(index);
            let pair = Pair::new(base + at, dma + at as u64, layout, index, kick);
            if count > 1 && !pair.private_gso {
                return None;
            }
            interrupts.push(Completion {
                rings: [&pair.rx, &pair.tx]
                    .map(|q| (q.base + q.layout.used + 2, q.retired.clone())),
                signal: Arc::default(),
            });
            pairs.push(Some(Box::new(pair)));
        }
        // Do not acknowledge or post any descriptors on a partial offer.
        let private_udp = pairs[0].as_ref()?.private_udp;
        if pairs.iter().flatten().any(|p| p.private_udp != private_udp) {
            return None;
        }
        for pair in pairs.iter_mut().flatten() {
            pair.start();
        }
        let private_gso = pairs[0].as_ref()?.private_gso;
        let events = Some(Arc::new(Completions {
            pairs: interrupts,
            signal: signal.clone(),
        }));
        Some(Self {
            id: 2,
            pairs,
            next: 0,
            signal,
            private_gso,
            private_udp,
            deferred_drops: 0,
            events,
        })
    }
    /// Use the board's node number for this endpoint. Fabric::attach_link
    /// validates the ID before routing any traffic to the driver.
    pub fn with_id(mut self, id: u8) -> Self {
        self.id = id;
        self
    }
    /// The board must not keep a detached link alive.
    pub fn completions(&self) -> alloc::sync::Weak<Completions> {
        self.events.as_ref().map(Arc::downgrade).unwrap_or_default()
    }
    pub fn queue_pairs(&self) -> u16 {
        self.pairs.len() as u16
    }
    pub(crate) fn flow_pair(&self, flow: Tuple) -> Option<u16> {
        (self.events.is_some() && self.queue_pairs() > 1)
            .then(|| tcp_pair(self.queue_pairs(), flow))
    }
    pub(crate) fn pair_signal(&self, index: u16) -> Option<Arc<LinkSignal>> {
        Some(
            self.events
                .as_ref()?
                .pairs
                .get(usize::from(index))?
                .signal
                .clone(),
        )
    }
    pub(crate) fn take_pair(&mut self, index: u16) -> Option<Box<Pair>> {
        self.events.as_ref()?;
        let slot = self.pairs.get_mut(usize::from(index))?;
        if !slot.as_ref()?.returned.is_empty() || slot.as_ref()?.udp_tx.is_some() {
            return None;
        }
        slot.take()
    }
    pub(crate) fn put_pair(&mut self, mut pair: Box<Pair>, returned: Vec<(u8, EthernetFrame)>) {
        // A borrowed owner can stop on the first datagram of a UDP
        // aggregate. Preserve it ahead of the remaining datagrams.
        for packet in returned.into_iter().rev() {
            pair.returned.push_front(packet);
        }
        if pair.broken {
            self.close();
        }
        let index = usize::from(pair.index);
        assert!(self.pairs[index].replace(pair).is_none());
    }
    /// Keep explicit UDP metadata only for the private fabric consumer.
    pub(crate) fn receive_private(
        &mut self,
        limit: usize,
        out: &mut VecDeque<(u8, EthernetFrame, u16)>,
    ) {
        self.drain_rx(limit, out);
    }
    fn drain_rx(&mut self, limit: usize, out: &mut impl pair::Receive) {
        if self.events.is_none() || limit <= out.len() {
            return;
        }
        // One ring depth per visit. Rotate the first ring even when the
        // first producer fills the entire control turn.
        let mut remaining = limit - out.len();
        for _ in 0..self.pairs.len() {
            let index = self.next;
            self.next = (index + 1) % self.pairs.len();
            let Some(pair) = self.pairs[index].as_mut() else {
                continue;
            };
            let n = remaining.min(pair.returned.len());
            for (peer, frame) in pair.returned.drain(..n) {
                out.packet(peer, frame, 0);
            }
            remaining -= n;
            remaining -= pair.receive(remaining, out, None);
            if pair.broken {
                self.close();
                break;
            }
            if remaining == 0 {
                break;
            }
        }
    }
    fn send_on(&mut self, at: u16, count: usize, op: impl FnOnce(&mut Pair) -> usize) -> usize {
        if self.events.is_none() {
            return count;
        }
        let Some(pair) = self.pairs[usize::from(at)].as_mut() else {
            return count;
        };
        let dropped = op(pair);
        if pair.broken {
            self.close();
        }
        dropped
    }
    fn send_tcp_on(&mut self, index: u16, op: impl FnOnce(&mut Pair) -> usize) -> usize {
        // TCP callers multiply drops by MSS segment count. Report any
        // preceding datagram loss separately on the ordinary link flush.
        let mut pending = 0;
        let dropped = self.send_on(index, 1, |pair| {
            pending = pair.flush_udp();
            op(pair)
        });
        self.deferred_drops += pending;
        dropped
    }
}

impl ExternalLink for Nic {
    fn local_id(&self) -> u8 {
        self.id
    }
    fn owns_gateway(&self) -> bool {
        true
    }
    fn private_tcp_gso(&self) -> bool {
        self.private_gso
    }
    fn send(&mut self, _: Option<u8>, frame: EthernetFrame) -> usize {
        if self.private_gso && frame.0.len() > 1514 {
            return 1;
        }
        let (index, udp) = if (self.pairs.len() > 1 || self.private_udp)
            && matches!(frame.outer_protocol(), 0x0800 | 0x86dd)
        {
            crate::virtualnet::packet::header(frame.payload()).map_or((0, false), |h| {
                route(self.queue_pairs(), &h, self.private_udp)
            })
        } else {
            (0, false)
        };
        let coalesce = udp
            && frame.source() == [2, 0x54, 0x72, 0x61, 0, self.id]
            && frame.destination() == [2, 0x54, 0x72, 0x61, 0, 1]
            && matches!(
                (frame.outer_protocol(), frame.payload()[0] >> 4),
                (0x0800, 4) | (0x86dd, 6)
            );
        self.send_on(index, 1, |pair| {
            if coalesce {
                pair.send_udp(frame)
            } else {
                pair.flush_udp() + pair.submit(frame, [0; HEADER])
            }
        })
    }
    fn send_tcp_batch(&mut self, frame: EthernetFrame) -> usize {
        if !self.private_gso {
            return 1;
        }
        let Some(header) = frame.tcp_gso_header() else {
            return 1;
        };
        let index = packet_pair(self.queue_pairs(), frame.payload());
        self.send_tcp_on(index, |pair| pair.submit(frame, header))
    }
    fn send_tcp_parts(
        &mut self,
        source: [u8; 6],
        destination: [u8; 6],
        protocol: u16,
        ip: &[u8],
    ) -> usize {
        if !self.private_gso {
            return 1;
        }
        let Some(batch) = TcpBatch::parse(ip).filter(|b| b.protocol == protocol) else {
            return 1;
        };
        let index = tcp_pair(self.queue_pairs(), batch.flow.tuple);
        self.send_tcp_on(index, |pair| {
            pair.send_parts(source, destination, protocol, ip, batch.header())
        })
    }
    fn flush(&mut self) -> usize {
        let mut dropped = core::mem::take(&mut self.deferred_drops);
        if self.events.is_some() {
            for pair in self.pairs.iter_mut().flatten() {
                dropped += pair.flush_udp();
                pair.flush();
                if let Some(queue) = &mut pair.fair {
                    dropped = dropped.saturating_add(queue.drops());
                }
                if pair.broken {
                    self.close();
                    break;
                }
            }
        }
        dropped
    }
    fn receive(&mut self, limit: usize, out: &mut Vec<(u8, EthernetFrame)>) {
        self.drain_rx(limit, out);
    }
    fn has_pending(&self) -> bool {
        self.events.is_some() && self.pairs.iter().flatten().any(|p| p.runnable())
    }
    fn waiter(&self) -> LinkWait {
        LinkWait::Local(self.signal.clone())
    }
    fn close(&mut self) {
        self.events = None;
        for pair in self.pairs.iter_mut().flatten() {
            pair.close();
        }
    }
}

#[cfg(test)]
mod tests;
