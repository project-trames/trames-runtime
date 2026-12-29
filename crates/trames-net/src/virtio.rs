// SPDX-License-Identifier: GPL-3.0-or-later
//! Ethernet over a pair of split virtqueues. The board negotiates coherent
//! little-endian queues, optional private TCP GSO, no merged buffers or EVENT_IDX.
//! Only the device grant is DMA-visible. The fabric owns both driver cursors.
use crate::{EthernetFrame, ExternalLink, LinkSignal, LinkWait};
use alloc::{collections::VecDeque, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{fence, AtomicU16, Ordering::*};

#[path = "virtio_gso.rs"]
mod gso;
pub(crate) use gso::{TcpBatch, GSO_IP};

#[cfg(not(target_os = "none"))]
mod device;
#[cfg(not(target_os = "none"))]
pub use device::Device;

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

/// The interrupt side can only observe producer and consumer indices.
/// The fabric remains the sole owner of descriptor validation and retirement.
pub struct Completions {
    queues: [(usize, Arc<AtomicU16>); 2],
    signal: Arc<LinkSignal>,
}
impl Completions {
    /// # Safety
    /// The DMA grant supplied to Nic::new must still be mapped and coherent.
    pub unsafe fn interrupt(&self) -> bool {
        for (index, retired) in &self.queues {
            // SAFETY: both used.idx words are aligned inside this grant.
            let used = unsafe { &*(*index as *const AtomicU16) };
            if used.load(Acquire) != retired.load(Acquire) {
                self.signal.wake();
                return true;
            }
        }
        false
    }
}

pub struct Nic {
    id: u8,
    rx: Queue,
    tx: Queue,
    kick: fn(u16),
    signal: Arc<LinkSignal>,
    private_gso: bool,
    backlog: VecDeque<(EthernetFrame, [u8; HEADER])>,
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
        if base == 0 || !base.is_multiple_of(PAGE) || !dma.is_multiple_of(PAGE as u64) {
            return None;
        }
        base.checked_add(layout.bytes())?;
        dma.checked_add(layout.bytes() as u64)?;
        let mut rx = Queue::new(base, dma, layout);
        let tx = Queue::new(base + layout.span, dma + layout.span as u64, layout);
        let private_gso = tx.negotiate_tcp_gso();
        for _ in 0..layout.count {
            rx.post(None);
        }
        if rx.publish() {
            kick(0);
        }
        let events = Arc::new(Completions {
            queues: [&rx, &tx].map(|q| (q.base + q.layout.used + 2, q.retired.clone())),
            signal: signal.clone(),
        });
        Some(Self {
            id: 2,
            rx,
            tx,
            kick,
            signal,
            private_gso,
            backlog: VecDeque::new(),
            events: Some(events),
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
    fn submit(&mut self, frame: EthernetFrame, header: [u8; HEADER]) -> usize {
        if self.events.is_none() || frame.0.len() > self.tx.layout.stride - HEADER {
            return 1;
        }
        if self.tx.free.is_empty() {
            self.drain_tx();
        }
        if self.events.is_none() {
            return 1;
        }
        if !self.tx.free.is_empty() {
            self.tx.post(Some(Transmission::frame(&frame, header)));
        } else if self.backlog.len() < usize::from(self.tx.layout.count) {
            self.backlog.push_back((frame, header));
        } else {
            return 1;
        }
        0
    }
    fn drain_tx(&mut self) {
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
            let Some((frame, header)) = self.backlog.pop_front() else {
                break;
            };
            self.tx.post(Some(Transmission::frame(&frame, header)));
        }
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
        self.submit(frame, [0; HEADER])
    }
    fn send_tcp_batch(&mut self, frame: EthernetFrame) -> usize {
        if !self.private_gso {
            return 1;
        }
        let Some(header) = frame.tcp_gso_header() else {
            return 1;
        };
        self.submit(frame, header)
    }
    fn send_tcp_parts(
        &mut self,
        source: [u8; 6],
        destination: [u8; 6],
        protocol: u16,
        ip: &[u8],
    ) -> usize {
        if !self.private_gso || self.events.is_none() {
            return 1;
        }
        let Some(batch) = TcpBatch::parse(ip).filter(|b| b.protocol == protocol) else {
            return 1;
        };
        if self.tx.free.is_empty() {
            // Let the existing completion and backlog path take ownership.
            return self.submit(
                EthernetFrame::build(source, destination, protocol, ip),
                batch.header(),
            );
        }
        self.tx.post(Some(Transmission {
            header: batch.header(),
            ethernet: Some(crate::ethernet::header(source, destination, protocol)),
            bytes: ip,
        }));
        0
    }
    fn flush(&mut self) -> usize {
        if self.events.is_some() {
            self.drain_tx();
            if self.events.is_some() && self.tx.publish() {
                (self.kick)(1);
            }
        }
        0
    }
    fn receive(&mut self, limit: usize, out: &mut Vec<(u8, EthernetFrame)>) {
        if self.events.is_none() {
            return;
        }
        for _ in 0..limit
            .saturating_sub(out.len())
            .min(usize::from(self.rx.layout.count))
        {
            let (id, len) = match self.rx.take() {
                Ok(None) => break,
                Ok(Some(entry)) => entry,
                Err(()) => {
                    self.close();
                    return;
                }
            };
            if (HEADER + 14..=self.rx.layout.stride).contains(&len) {
                // SAFETY: this slot was returned by the device. Copy into
                // the original frame storage before recycling the slot.
                let bytes = unsafe {
                    core::slice::from_raw_parts((self.rx.base + self.rx.slot(id)) as *const u8, len)
                };
                if let Ok(f) = EthernetFrame::new(&bytes[HEADER..]) {
                    let allowed = if self.private_gso && f.0.len() > 1514 {
                        f.tcp_gso_header().is_some_and(|h| h == bytes[..HEADER])
                    } else {
                        bytes[0] == 0 && bytes[1] == 0 && (!self.private_gso || f.0.len() <= 1514)
                    };
                    if allowed {
                        out.push((1, f));
                    }
                }
            }
            self.rx.free.push(id);
        }
        // Keep every returned ID retired until the whole completion batch
        // has been checked. A duplicate must not alias a freshly posted slot.
        while !self.rx.free.is_empty() {
            self.rx.post(None);
        }
        if self.rx.publish() {
            (self.kick)(0);
        }
    }
    fn has_pending(&self) -> bool {
        self.events.is_some()
            && (self.rx.pending() != 0
                || self.tx.pending() != 0
                || self.tx.posted != self.tx.published)
    }
    fn waiter(&self) -> LinkWait {
        LinkWait::Local(self.signal.clone())
    }
    fn close(&mut self) {
        self.events = None;
        self.backlog.clear();
    }
}

#[cfg(test)]
mod tests;
