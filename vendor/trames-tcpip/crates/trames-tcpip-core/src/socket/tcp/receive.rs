//! Stream reassembly. Wire sequence numbers wrap; queue positions are u64
//! byte offsets relative to the peer's first data byte. Out-of-order storage
//! is proportional to received data, independent of the size of the gap.
use crate::time::Instant;
use crate::wire::transport::{FIN, Tcp, URG};
use alloc::{
    collections::{BTreeMap, VecDeque},
    vec::Vec,
};

#[derive(Debug)]
struct Span {
    data: Vec<u8>,
    stamp: u64,
}
#[derive(Debug, Default)]
pub(super) struct Receive {
    base: u32,
    pub head: u64,
    tail: u64,
    pub data: VecDeque<u8>,
    gaps: BTreeMap<u64, Span>,
    // Contiguous ranges independent of timestamp spans. A long run beyond
    // a gap can then be reported without visiting every buffered segment.
    ranges: BTreeMap<u64, u64>,
    latest: Option<u64>,
    pub duplicate: Option<(u32, u32)>,
    stamps: VecDeque<(u64, u64)>,
    pub timestamps: bool,
    fin: Option<u64>,
    urgent: Option<u64>,
    pub urgent_read: bool,
    capacity: usize,
    budget: usize,
    clamp: usize,
    autotune: Option<usize>,
    read_sample: Option<(Instant, u64)>,
    /// Remaining credit in the most recently advertised window.
    pub credit: usize,
    zero_advertised: bool,
    pub shift: u8,
}
impl Receive {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            budget: capacity,
            clamp: usize::MAX,
            ..Default::default()
        }
    }
    pub fn start(&mut self, seq: u32) {
        self.base = seq.wrapping_add(1);
    }
    pub fn timestamping(&mut self, enabled: bool) {
        self.timestamps = enabled;
        if !enabled {
            self.stamps = VecDeque::new();
        }
    }
    pub fn timestamp(&self, count: usize) -> Option<u64> {
        if count == 0 || count > self.data.len() {
            return None;
        }
        let end = self.head + count as u64;
        self.stamps.iter().find(|(n, _)| *n >= end).map(|(_, t)| *t)
    }
    pub fn capacity(&self) -> usize {
        self.capacity
    }
    pub fn budget(&mut self, n: usize) {
        self.budget = n;
        self.capacity = self.capacity.min(n).max(self.data.len());
    }
    pub fn resize(&mut self, n: usize) {
        self.budget = n;
        self.capacity = n.max(self.data.len());
    }
    pub fn set_limit(&mut self, n: usize) {
        self.clamp = n;
    }
    pub fn autotune(&mut self, maximum: Option<usize>) {
        self.autotune = maximum.filter(|&n| n > self.budget);
        self.read_sample = None;
    }
    pub fn limit(&self) -> usize {
        self.budget
    }
    pub fn tune(&mut self, now: Instant, srtt_us: u64) {
        let Some(limit) = self.autotune else {
            return;
        };
        let (at, head) = *self.read_sample.get_or_insert((now, self.head));
        // Allow a full millisecond of application scheduling on local links.
        let rtt = srtt_us.max(1000);
        let elapsed = (now - at).as_micros();
        if elapsed < u128::from(rtt) {
            return;
        }
        self.read_sample = Some((now, self.head));
        // Size for two RTTs of actual application drain. Slow readers
        // cannot grow their window merely by accumulating a receive queue.
        let drained = u128::from(self.head - head);
        let target = (drained * 2 * u128::from(rtt) / elapsed).min(limit as u128) as usize;
        self.budget = self.budget.max(target);
        self.capacity = self.capacity.max(self.budget);
        if self.budget == limit {
            self.autotune = None;
        }
    }
    pub fn scale(&self) -> u8 {
        let mut scale = 0;
        while scale < 14 && (self.autotune.unwrap_or(self.budget) >> scale) > 65535 {
            scale += 1;
        }
        scale
    }
    fn available(&self) -> usize {
        self.budget
            .min(self.clamp)
            .saturating_sub(self.data.len())
            .min(65535 << self.shift)
    }
    pub fn window(&self, syn: bool) -> u16 {
        let scale = if syn { 0 } else { self.shift };
        let available = self.available();
        let free = if let Some(maximum) = self.autotune {
            // A fractional scale unit can strand the tail of a full write.
            // Round only remaining space in the nominal budget, and only
            // within the caller's hard ceiling and TCP_WINDOW_CLAMP. Never
            // round the last advertisement or extend credit cumulatively.
            let hard = maximum.min(self.clamp).saturating_sub(self.data.len());
            available.div_ceil(1 << scale).min(hard >> scale)
        } else {
            available >> scale
        };
        // Rounding the remaining credit up on *every* ACK grants new
        // bytes forever to a sender writing less than one scale unit.
        // Remember the old right edge locally even when it cannot be
        // represented exactly in this advertisement.
        let reserved = self.credit >> scale;
        free.max(reserved).min(65535) as u16
    }
    pub fn advertised(&mut self, window: u16, syn: bool) {
        self.zero_advertised = window == 0;
        self.credit = self
            .credit
            .max(usize::from(window) << if syn { 0 } else { self.shift });
    }
    pub fn window_update(&self, mss: usize) -> bool {
        let new = usize::from(self.window(false)) << self.shift;
        new > self.credit
            && (self.zero_advertised
                || self.credit == 0
                || new - self.credit >= mss.min(self.budget / 2).max(1))
    }
    pub fn ack(&self) -> u32 {
        self.base
            .wrapping_add(self.tail as u32)
            .wrapping_add(u32::from(self.finished()))
    }
    pub fn finished(&self) -> bool {
        self.fin == Some(self.tail)
    }
    pub fn urgent_offset(&self) -> Option<usize> {
        self.urgent
            .and_then(|pos| usize::try_from(pos.checked_sub(self.head)?).ok())
    }
    pub fn consume(&mut self, count: usize) {
        self.data.drain(..count);
        self.head += count as u64;
        if self.urgent.is_some_and(|pos| pos < self.head) {
            self.urgent = None;
            self.urgent_read = false;
        }
        while self.stamps.front().is_some_and(|(n, _)| *n <= self.head) {
            self.stamps.pop_front();
        }
    }
    fn append(&mut self, data: &[u8], stamp: u64) {
        self.data.extend(data);
        self.tail += data.len() as u64;
        self.capacity = self.capacity.max(self.data.len());
        self.credit = self.credit.saturating_sub(data.len());
        if self.timestamps && !data.is_empty() {
            if let Some((end, last)) = self.stamps.back_mut()
                && *last == stamp
            {
                *end = self.tail;
            } else {
                self.stamps.push_back((self.tail, stamp));
            }
        }
    }
    /// Only fill holes. Earlier arrivals keep their bytes and timestamps.
    fn insert(&mut self, mut pos: u64, mut data: &[u8], stamp: u64) {
        while !data.is_empty() {
            if let Some((&k, part)) = self.gaps.range(..=pos).next_back() {
                let end = k + part.data.len() as u64;
                if end > pos {
                    let skip = (end - pos) as usize;
                    if skip >= data.len() {
                        break;
                    }
                    data = &data[skip..];
                    pos = end;
                    continue;
                }
            }
            let n = self
                .gaps
                .range(pos..)
                .next()
                .map_or(data.len(), |(&k, _)| data.len().min((k - pos) as usize));
            if pos == self.tail {
                self.append(&data[..n], stamp);
            } else {
                self.gaps.insert(
                    pos,
                    Span {
                        data: data[..n].to_vec(),
                        stamp,
                    },
                );
            }
            data = &data[n..];
            pos += n as u64;
        }
        while let Some(span) = self.gaps.remove(&self.tail) {
            self.append(&span.data, span.stamp);
        }
        while self
            .ranges
            .first_key_value()
            .is_some_and(|(&k, _)| k <= self.tail)
        {
            self.ranges.pop_first();
        }
    }
    fn report(&mut self, mut first: u64, mut last: u64) {
        if let Some((&lo, &hi)) = self.ranges.range(..=first).next_back()
            && hi >= first
        {
            if hi >= last {
                self.duplicate = Some(self.wire_block(first, last));
                self.latest = Some(lo);
                return;
            }
            first = lo;
        }
        while let Some((&lo, &hi)) = self.ranges.range(first..=last).next() {
            last = last.max(hi);
            self.ranges.remove(&lo);
        }
        self.ranges.insert(first, last);
        self.latest = Some(first);
    }
    fn wire_block(&self, start: u64, end: u64) -> (u32, u32) {
        (
            self.base.wrapping_add(start as u32),
            self.base.wrapping_add(end as u32),
        )
    }
    pub fn old_duplicate(&mut self, t: Tcp<'_>) {
        let n = t.payload.len();
        let back = self.ack().wrapping_sub(t.seq) as usize;
        if n > 0 && n <= back && back as u64 <= self.tail {
            self.duplicate = Some((t.seq, t.seq.wrapping_add(n as u32)));
        }
    }
    pub fn in_window(&self, t: Tcp<'_>) -> bool {
        let delta = t.seq.wrapping_sub(self.ack()) as i32 as i64;
        let n = i64::from(t.sequence_len());
        if self.credit == 0 {
            return n == 0 && delta == 0;
        }
        delta < self.credit as i64 && (delta >= 0 || delta + n > 0)
    }
    /// Return whether an immediate cumulative ACK is needed.
    pub fn accept(&mut self, t: Tcp<'_>, stamp: u64) -> bool {
        if self.finished() {
            return true;
        }
        let before = self.tail;
        let delta = t.seq.wrapping_sub(self.ack()) as i32 as i64;
        let end_delta = delta + t.payload.len() as i64;
        if t.has(URG) && t.urgent != 0 {
            let rel = delta + i64::from(t.urgent) - 1;
            if rel >= 0 && rel < self.credit as i64 {
                let mark = before + rel as u64;
                if self.urgent.is_none_or(|old| old < mark) {
                    self.urgent = Some(mark);
                    self.urgent_read = false;
                }
            }
        }
        if t.has(FIN) && end_delta >= 0 && end_delta < self.credit as i64 && self.fin.is_none() {
            let fin = before + end_delta as u64;
            if self
                .gaps
                .last_key_value()
                .is_none_or(|(k, v)| k + v.data.len() as u64 <= fin)
            {
                self.fin = Some(fin);
            }
        }
        let first = delta.max(0) as u64 + before;
        let last = before + end_delta.clamp(0, self.credit as i64) as u64;
        let last = last.min(self.fin.unwrap_or(u64::MAX));
        if first < last {
            let skip = (-delta).max(0) as usize;
            if first > self.tail {
                self.report(first, last);
            } else if skip != 0 {
                self.duplicate = Some((t.seq, self.ack()));
            }
            self.insert(
                first,
                &t.payload[skip..skip + (last - first) as usize],
                stamp,
            );
        }
        delta != 0
            || self.tail - before != t.payload.len() as u64
            || self.credit == 0
            || self.data.len() >= self.budget
            || t.has(FIN | URG)
            || !self.gaps.is_empty()
    }
    pub fn sacks(&self, max: usize) -> [(u32, u32); 4] {
        let mut out = [(0, 0); 4];
        let mut slots = out[..max].iter_mut();
        if let Some(dup) = self.duplicate
            && let Some(slot) = slots.next()
        {
            *slot = dup;
        }
        if let Some(lo) = self.latest
            && let Some(&hi) = self.ranges.get(&lo)
            && let Some(slot) = slots.next()
        {
            *slot = self.wire_block(lo, hi);
        }
        for (&lo, &hi) in self.ranges.iter().rev() {
            if Some(lo) != self.latest {
                let Some(slot) = slots.next() else {
                    break;
                };
                *slot = self.wire_block(lo, hi);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scaled_window_shrink_preserves_the_old_edge_without_granting_more_bytes() {
        let mut rx = Receive::new(16);
        rx.start(u32::MAX - 4);
        rx.shift = 3;
        rx.advertised(2, false);
        rx.resize(1);
        for left in (0..16).rev() {
            let packet = Tcp {
                seq: rx.ack(),
                payload: b"x",
                ..Tcp::default()
            };
            assert!(rx.in_window(packet));
            rx.accept(packet, 0);
            rx.advertised(rx.window(false), false);
            assert_eq!(rx.credit, left);
        }
        assert!(!rx.in_window(Tcp {
            seq: rx.ack(),
            payload: b"x",
            ..Tcp::default()
        }));
        rx.resize(24);
        assert!(rx.window_update(1460));
        assert_eq!(rx.window(false), 1);
    }

    #[test]
    fn scaling_rounds_only_the_nominal_space_and_never_the_previous_grant() {
        for (cap, clamp) in [(65536, usize::MAX), (131072, 65536), (131072, usize::MAX)] {
            let mut rx = Receive::new(17);
            rx.start(100);
            rx.autotune(Some(cap));
            rx.set_limit(clamp);
            rx.shift = 3;
            rx.advertised(rx.window(false), false);
            for sent in 0..24 {
                assert!(rx.credit + sent <= 24);
                let packet = Tcp {
                    seq: rx.ack(),
                    payload: b"x",
                    ..Tcp::default()
                };
                assert!(rx.in_window(packet));
                rx.accept(packet, 0);
                rx.advertised(rx.window(false), false);
            }
            assert_eq!(rx.credit, 0);
            assert_eq!(rx.window(false), 0);
        }
        let mut rx = Receive::new(17);
        rx.autotune(Some(22));
        rx.shift = 3;
        assert_eq!(rx.window(false), 2);
        rx.autotune(Some(29));
        rx.set_limit(20);
        assert_eq!(rx.window(false), 2);
    }
}
