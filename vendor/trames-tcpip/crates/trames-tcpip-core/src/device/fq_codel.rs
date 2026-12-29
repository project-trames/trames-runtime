//! Opt-in fair queuing with controlled delay, for one egress link.
//!
//! [RFC 8290](https://www.rfc-editor.org/rfc/rfc8290) schedules new and
//! backlogged flows using byte deficits. Each bucket measures its own
//! head delay following [RFC 8289](https://www.rfc-editor.org/rfc/rfc8289).
//! The caller supplies a monotonic clock and services the queue on real
//! downstream credit. There is no timer thread or implicit rate limiter.
use super::{Device, Packet, PacketMeta};
use crate::{
    iface::QueueMap,
    time::{Duration, Instant},
    wire::{Error, Result},
};
use alloc::{collections::VecDeque, vec::Vec};
use core::num::NonZeroUsize;

mod control;
mod packet;
pub use packet::{QueuePacket, mark_ce};
mod link;
pub use link::{Drain, Egress};

/// Limits and control parameters for a single output queue. Configure a
/// different, stable seed for each independently provisioned link.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// Number of flow buckets. A collision shares one FIFO and controller.
    pub flows: u16,
    pub seed: u64,
    /// Maximum number of records, including a reserved device retry.
    pub packet_limit: u32,
    /// Maximum wire bytes, including repeated headers on aggregates.
    pub byte_limit: u32,
    /// Byte credit per scheduling turn.
    pub quantum: u32,
    /// Protect the last MTU of a flow from CoDel drops.
    pub mtu: u32,
    pub target: Duration,
    pub interval: Duration,
    /// Signal congestion to ECT packets when the link can mark them.
    pub ecn: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            flows: 1024,
            seed: 0,
            packet_limit: 10_240,
            byte_limit: 32 << 20,
            quantum: 1514,
            mtu: 1514,
            target: Duration::from_millis(5),
            interval: Duration::from_millis(100),
            ecn: true,
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Stats {
    /// Occupancy in accepted records and charged wire bytes.
    pub queued: u32,
    pub bytes: u64,
    /// These cumulative counters use logical packets, including all
    /// segments represented by an explicitly tagged record.
    pub transmitted: u64,
    pub dropped_limit: u64,
    pub dropped_codel: u64,
    pub marked: u64,
    pub dropped_invalid: u64,
}
impl Stats {
    pub fn dropped(&self) -> u64 {
        self.dropped_codel
            .saturating_add(self.dropped_limit)
            .saturating_add(self.dropped_invalid)
    }
}

struct Entry<T> {
    item: T,
    at: Instant,
    bytes: u32,
    packets: u32,
}

struct Flow<T> {
    fifo: VecDeque<Entry<T>>,
    bytes: u64,
    deficit: i64,
    active: bool,
    controller: control::Controller,
}

impl<T> Flow<T> {
    fn pop(&mut self) -> Option<Entry<T>> {
        let entry = self.fifo.pop_front()?;
        self.bytes -= u64::from(entry.bytes);
        // A sequence of large bursts to different buckets must not leave
        // an entire historical packet limit allocated in each bucket.
        if self.fifo.capacity() > 16 && self.fifo.len() < self.fifo.capacity() / 4 {
            self.fifo.shrink_to(self.fifo.len() * 2);
        }
        Some(entry)
    }
}

/// A single-owner egress scheduler. Use the default [Packet] type for
/// L3 output or implement [QueuePacket] to retain an existing link frame.
///
/// Construct a queue once per link. Keep it across polls. A writable
/// device with remaining backlog needs another bounded drain. If the
/// device refuses a packet, wait for its next writable event.
///
/// ```
/// use trames_tcpip_core::{
///     device::{Device, FqCodel, fq_codel::{Config, Drain}},
///     iface::{Interface, SocketSet}, time::Instant,
/// };
///
/// let mut queue: FqCodel = FqCodel::new(Config::default()).unwrap();
/// fn service(queue: &mut FqCodel, now: Instant, link: &mut impl Device,
///            iface: &mut Interface, sockets: &mut SocketSet<'_>) -> Drain {
///     iface.poll(now, &mut queue.egress(now, link), sockets);
///     queue.drain(now, link, 64)
/// }
/// ```
pub struct FqCodel<T = Packet> {
    config: Config,
    map: QueueMap,
    flows: Vec<Flow<T>>,
    new: VecDeque<u16>,
    old: VecDeque<u16>,
    retry: Option<Entry<T>>,
    stats: Stats,
}

impl<T: QueuePacket> FqCodel<T> {
    /// Validate all sizes and clock parameters before enabling the queue.
    pub fn new(config: Config) -> Result<Self> {
        let Some(n) = NonZeroUsize::new(usize::from(config.flows)) else {
            return Err(Error::Invalid);
        };
        if config.packet_limit == 0
            || config.byte_limit == 0
            || config.quantum == 0
            || config.mtu == 0
            || config.target < Duration::from_micros(1)
            || config.target >= config.interval
            || config.interval > Duration::from_micros(u64::MAX)
        {
            return Err(Error::Invalid);
        }
        let mut flows = Vec::new();
        flows
            .try_reserve_exact(n.get())
            .map_err(|_| Error::Exhausted)?;
        flows.resize_with(n.get(), || Flow {
            fifo: VecDeque::new(),
            bytes: 0,
            deficit: 0,
            active: false,
            controller: control::Controller::default(),
        });
        Ok(Self {
            config,
            map: QueueMap::new(n, config.seed),
            flows,
            new: VecDeque::new(),
            old: VecDeque::new(),
            retry: None,
            stats: Stats::default(),
        })
    }
    pub fn stats(&self) -> Stats {
        self.stats
    }
    pub fn is_empty(&self) -> bool {
        self.stats.queued == 0
    }
    pub fn len(&self) -> usize {
        self.stats.queued as usize
    }

    /// Consume one record. Returns the total number of logical packets
    /// discarded on this enqueue, possibly from a different flow. Limits
    /// are enforced even on an otherwise empty queue.
    pub fn enqueue(&mut self, now: Instant, item: T) -> usize {
        let Some((index, bytes, packets)) = packet::classify(self.map, &item) else {
            self.stats.dropped_invalid = self.stats.dropped_invalid.saturating_add(1);
            return 1;
        };
        if bytes > self.config.byte_limit {
            self.stats.dropped_limit = self.stats.dropped_limit.saturating_add(u64::from(packets));
            return packets as usize;
        }
        let flow = &mut self.flows[usize::from(index)];
        if !flow.active {
            flow.active = true;
            flow.deficit = i64::from(self.config.quantum);
            self.new.push_back(index);
        }
        flow.fifo.push_back(Entry {
            item,
            at: now,
            bytes,
            packets,
        });
        flow.bytes += u64::from(bytes);
        self.stats.bytes += u64::from(bytes);
        // Count the incoming record separately until trimming finishes.
        let mut queued = u64::from(self.stats.queued) + 1;
        let mut dropped = 0usize;
        while queued > u64::from(self.config.packet_limit)
            || self.stats.bytes > u64::from(self.config.byte_limit)
        {
            // The largest byte backlog pays for overload. A reserved
            // device retry has already won service and remains intact.
            let flow = self.flows.iter_mut().max_by_key(|f| f.bytes).unwrap();
            let batch = (flow.fifo.len() / 2).clamp(1, 64);
            for _ in 0..batch {
                let e = flow.pop().expect("an unreserved packet exceeds the limit");
                queued -= 1;
                self.stats.bytes -= u64::from(e.bytes);
                dropped = dropped.saturating_add(e.packets as usize);
            }
            if flow.fifo.is_empty() {
                flow.controller.reset();
            }
        }
        self.stats.queued = queued as u32;
        self.stats.dropped_limit = self.stats.dropped_limit.saturating_add(dropped as u64);
        dropped
    }
    /// Call with downstream credit. A previously refused device packet
    /// always comes first, without a second deficit or CoDel decision.
    pub fn dequeue(&mut self, now: Instant) -> Option<T> {
        let entry = self.select(now)?;
        self.complete(entry.bytes, entry.packets);
        Some(entry.item)
    }

    fn complete(&mut self, bytes: u32, packets: u32) {
        self.stats.queued -= 1;
        self.stats.bytes -= u64::from(bytes);
        self.stats.transmitted = self.stats.transmitted.saturating_add(u64::from(packets));
    }

    fn select(&mut self, now: Instant) -> Option<Entry<T>> {
        if let Some(p) = self.retry.take() {
            return Some(p);
        }
        let quantum = i64::from(self.config.quantum);
        let mut rotated = 0;
        let mut rounds = i64::MAX;
        loop {
            let fresh = !self.new.is_empty();
            let list = if fresh { &mut self.new } else { &mut self.old };
            let &index = list.front()?;
            let flow = &mut self.flows[usize::from(index)];
            // Repay even a currently empty bucket's debt before it can
            // become new again, including after a large offload record.
            if flow.deficit <= 0 {
                flow.deficit += quantum;
                list.pop_front();
                self.old.push_back(index);
                if !fresh {
                    rotated += 1;
                    rounds = rounds.min(if flow.deficit > 0 {
                        0
                    } else {
                        1 - flow.deficit / quantum
                    });
                    if rotated == self.old.len() {
                        // Skip complete idle rounds in bulk. A large
                        // aggregate or tiny quantum cannot cause an
                        // unbounded series of empty visits per byte.
                        if rounds > 0 {
                            for &key in &self.old {
                                self.flows[usize::from(key)].deficit += rounds * quantum;
                            }
                        }
                        rotated = 0;
                        rounds = i64::MAX;
                    }
                }
                continue;
            }
            if flow.fifo.is_empty() {
                list.pop_front();
                flow.controller.reset();
                if fresh {
                    // A sparse bucket must pass the old list once before
                    // becoming new again. Reactivation cannot starve bulk.
                    self.old.push_back(index);
                } else {
                    flow.active = false;
                }
                rotated = 0;
                rounds = i64::MAX;
                continue;
            }
            let mut e = flow.pop().unwrap();
            if flow.controller.signal(&self.config, now, e.at, flow.bytes) {
                if self.config.ecn && e.item.mark_ce() {
                    self.stats.marked = self.stats.marked.saturating_add(u64::from(e.packets));
                } else {
                    self.stats.dropped_codel = self
                        .stats
                        .dropped_codel
                        .saturating_add(u64::from(e.packets));
                    self.stats.queued -= 1;
                    self.stats.bytes -= u64::from(e.bytes);
                    continue;
                }
            }
            flow.deficit -= i64::from(e.bytes);
            return Some(e);
        }
    }
}
