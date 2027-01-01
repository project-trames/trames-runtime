//! Stream reassembly. Wire sequence numbers wrap; queue positions are u64
//! byte offsets relative to the peer's first data byte. Out-of-order storage
//! is proportional to received data, independent of the size of the gap.
use crate::time::Instant;
use crate::wire::transport::{FIN, Tcp, URG};
use alloc::{
    boxed::Box,
    collections::{BTreeMap, VecDeque},
};

#[derive(Debug)]
struct Span {
    data: VecDeque<u8>,
    stamp: u64,
}
// Allocate ordering state only while there is a gap to fill.
#[derive(Debug, Default)]
struct Reassembly {
    gaps: BTreeMap<u64, Span>,
    // Contiguous ranges independent of timestamp spans. A long run beyond
    // a gap can then be reported without visiting every buffered segment.
    ranges: BTreeMap<u64, u64>,
    latest: Option<u64>,
}
#[derive(Debug, Default)]
pub(super) struct Receive {
    base: u32,
    pub head: u64,
    tail: u64,
    pub data: VecDeque<u8>,
    reorder: Option<Box<Reassembly>>,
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
    pub fn early_data(&mut self, bytes: &[u8], stamp: u64) {
        debug_assert!(self.data.is_empty() && bytes.len() <= usize::from(self.initial_window()));
        self.append(bytes, stamp);
    }
    // A synchronous Fast Open responder consumed the entire borrowed
    // request. Advance both sequence cursors without materializing it.
    pub fn early_consumed(&mut self, n: usize) {
        debug_assert!(self.data.is_empty() && n <= usize::from(self.initial_window()));
        self.tail += n as u64;
        self.head = self.tail;
        self.credit = self.credit.saturating_sub(n);
    }
    pub fn reset_early(&mut self) {
        self.data = VecDeque::new();
        self.stamps = VecDeque::new();
        self.head = 0;
        self.tail = 0;
        self.read_sample = None;
        self.capacity = self.capacity.min(self.budget);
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
    pub fn allocated(&self) -> usize {
        let mut bytes = self.data.capacity();
        if let Some(r) = &self.reorder {
            for span in r.gaps.values() {
                bytes = bytes.saturating_add(span.data.capacity());
            }
        }
        bytes
    }
    pub fn idle(&self) -> bool {
        self.data.is_empty() && self.reorder.is_none()
    }
    pub fn trim(&mut self) {
        self.data.shrink_to_fit();
        self.stamps.shrink_to_fit();
        if let Some(r) = &mut self.reorder {
            for span in r.gaps.values_mut() {
                span.data.shrink_to_fit();
            }
        }
    }
    pub fn budget(&mut self, n: usize) {
        if n < self.budget {
            self.data.shrink_to(n);
        }
        self.budget = n;
        self.capacity = self.capacity.min(n).max(self.data.len());
    }
    pub fn resize(&mut self, n: usize) {
        self.budget(n);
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
    pub fn ceiling(&self) -> usize {
        self.autotune.unwrap_or(self.budget)
    }
    pub fn scale(&self) -> u8 {
        let mut scale = 0;
        while scale < 14 && (self.ceiling() >> scale) > 65535 {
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
    // A prospective child owns none of the previous tuple's advertised credit.
    pub fn initial_window(&self) -> u16 {
        self.budget.min(self.clamp).min(65535) as u16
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
        // The owner may have reduced the budget below the unread tail.
        // Retire a large allocation once the last outstanding byte drains.
        if self.data.is_empty()
            && (self.data.capacity() > self.budget.saturating_mul(2) || self.finished())
        {
            self.data = VecDeque::new();
        }
        self.advance_head(count);
    }
    pub fn take_data(&mut self) -> alloc::vec::Vec<u8> {
        let data = core::mem::take(&mut self.data);
        self.advance_head(data.len());
        data.into()
    }
    fn advance_head(&mut self, count: usize) {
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
    // Charge for a data run and its possible SACK range. Payload is
    // already bounded by the right edge. Keep a small allowance for
    // tiny sockets and never retain more than 256 separate allocations.
    fn span_limit(&self) -> usize {
        const METADATA_CHARGE: usize = 128;
        (self.budget / METADATA_CHARGE).clamp(4, 256)
    }

    fn promote(&mut self, span: Span) {
        let (a, b) = span.data.as_slices();
        self.append(a, span.stamp);
        self.append(b, span.stamp);
    }
    fn insert(&mut self, first: u64, data: &[u8], stamp: u64) -> u64 {
        if first == self.tail && self.reorder.is_none() {
            self.append(data, stamp);
            return self.tail;
        }
        let mut reorder = self.reorder.take().unwrap_or_default();
        let out_of_order = first > self.tail;
        let end = reorder.insert(self, first, data, stamp);
        if out_of_order && end > first {
            reorder.report(self, first, end);
        }
        if !reorder.gaps.is_empty() {
            self.reorder = Some(reorder);
        }
        end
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
    /// Return (immediate cumulative ACK, reassembly budget exhausted).
    pub fn accept(&mut self, t: Tcp<'_>, stamp: u64) -> (bool, bool) {
        if self.finished() {
            return (true, false);
        }
        let before = self.tail;
        let delta = t.seq.wrapping_sub(self.ack()) as i32 as i64;
        let end_delta = delta + t.payload.len() as i64;
        let right = self.credit as i64;
        let first = delta.max(0) as u64 + before;
        let last = before + end_delta.clamp(0, right) as u64;
        let last = last.min(self.fin.unwrap_or(u64::MAX));
        if first < last {
            let skip = (-delta).max(0) as usize;
            let retained = self.insert(
                first,
                &t.payload[skip..skip + (last - first) as usize],
                stamp,
            );
            if skip != 0 {
                self.duplicate = Some((t.seq, self.base.wrapping_add(before as u32)));
            }
            // Never SACK discarded bytes or remember FIN/URG from a
            // truncated suffix. The sender can retransmit it later.
            if retained < last {
                return (true, true);
            }
        }
        if t.has(URG) && t.urgent != 0 {
            let rel = delta + i64::from(t.urgent) - 1;
            if rel >= 0 && rel < right {
                let mark = before + rel as u64;
                if self.urgent.is_none_or(|old| old < mark) {
                    self.urgent = Some(mark);
                    self.urgent_read = false;
                }
            }
        }
        if t.has(FIN) && end_delta >= 0 && end_delta < right && self.fin.is_none() {
            let fin = before + end_delta as u64;
            if fin >= self.tail
                && self
                    .reorder
                    .as_ref()
                    .and_then(|r| r.gaps.last_key_value())
                    .is_none_or(|(k, v)| k + v.data.len() as u64 <= fin)
            {
                self.fin = Some(fin);
            }
        }
        (
            delta != 0
                || self.tail - before != t.payload.len() as u64
                || self.credit == 0
                || self.data.len() >= self.budget
                || t.has(FIN | URG)
                || self.reorder.is_some(),
            false,
        )
    }
    pub fn sacks(&self, max: usize) -> [(u32, u32); 4] {
        let mut out = [(0, 0); 4];
        let mut slots = out[..max].iter_mut();
        if let Some(dup) = self.duplicate
            && let Some(slot) = slots.next()
        {
            *slot = dup;
        }
        let Some(reorder) = &self.reorder else {
            return out;
        };
        if let Some(lo) = reorder.latest
            && let Some(&hi) = reorder.ranges.get(&lo)
            && let Some(slot) = slots.next()
        {
            *slot = self.wire_block(lo, hi);
        }
        for (&lo, &hi) in reorder.ranges.iter().rev() {
            if Some(lo) != reorder.latest {
                let Some(slot) = slots.next() else {
                    break;
                };
                *slot = self.wire_block(lo, hi);
            }
        }
        out
    }
}

impl Reassembly {
    // Only coalesce equal arrival stamps. A deque lets reverse arrivals
    // grow at the front without repeatedly shifting the entire run.
    fn store_gap(&mut self, pos: u64, bytes: &[u8], stamp: u64, limit: usize) -> bool {
        let end = pos + bytes.len() as u64;
        let left = self.gaps.range(..pos).next_back().and_then(|(&k, run)| {
            (run.stamp == stamp && k + run.data.len() as u64 == pos).then_some(k)
        });
        let right = self.gaps.get(&end).is_some_and(|run| run.stamp == stamp);
        if let Some(k) = left {
            let next = right.then(|| self.gaps.remove(&end).unwrap());
            let run = &mut self.gaps.get_mut(&k).unwrap().data;
            run.extend(bytes);
            if let Some(mut next) = next {
                // Move only the smaller side when bridging two runs.
                if run.len() < next.data.len() {
                    for b in run.drain(..).rev() {
                        next.data.push_front(b);
                    }
                    *run = next.data;
                } else {
                    run.append(&mut next.data);
                }
            }
        } else if right {
            let mut run = self.gaps.remove(&end).unwrap();
            for &b in bytes.iter().rev() {
                run.data.push_front(b);
            }
            self.gaps.insert(pos, run);
        } else {
            if self.gaps.len() >= limit {
                return false;
            }
            self.gaps.insert(
                pos,
                Span {
                    data: bytes.iter().copied().collect(),
                    stamp,
                },
            );
        }
        true
    }
    /// Return the first unretained offset. Earlier bytes keep their stamps.
    fn insert(&mut self, rx: &mut Receive, mut pos: u64, mut data: &[u8], stamp: u64) -> u64 {
        let end_pos = pos + data.len() as u64;
        while !data.is_empty() {
            if pos == rx.tail
                && let Some(span) = self.gaps.remove(&pos)
            {
                let n = span.data.len().min(data.len());
                rx.promote(span);
                pos += n as u64;
                data = &data[n..];
                continue;
            }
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
            if pos == rx.tail {
                rx.append(&data[..n], stamp);
            } else if !self.store_gap(pos, &data[..n], stamp, rx.span_limit()) {
                return pos;
            }
            data = &data[n..];
            pos += n as u64;
        }
        while let Some(span) = self.gaps.remove(&rx.tail) {
            rx.promote(span);
        }
        while self
            .ranges
            .first_key_value()
            .is_some_and(|(&k, _)| k <= rx.tail)
        {
            self.ranges.pop_first();
        }
        end_pos
    }
    fn report(&mut self, rx: &mut Receive, mut first: u64, mut last: u64) {
        if let Some((&lo, &hi)) = self.ranges.range(..=first).next_back()
            && hi >= first
        {
            if hi >= last {
                rx.duplicate = Some(rx.wire_block(first, last));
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
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(budget: usize) -> Receive {
        let mut rx = Receive::new(budget);
        rx.start(u32::MAX - 3);
        rx.credit = budget;
        rx
    }

    fn deliver(rx: &mut Receive, at: u32, bytes: &[u8], stamp: u64) -> bool {
        rx.accept(
            Tcp {
                seq: rx.base.wrapping_add(at),
                payload: bytes,
                ..Tcp::default()
            },
            stamp,
        )
        .1
    }

    #[test]
    fn bounded_runs_preserve_the_right_edge_and_allow_in_order_recovery() {
        let mut rx = fixture(1 << 20);
        assert_eq!(rx.span_limit(), 256);
        for i in 0..rx.span_limit() {
            assert!(!deliver(&mut rx, (2 * i + 1) as u32, b"a", 0));
        }
        let sacks = rx.sacks(4);
        let credit = rx.credit;
        for offset in [513, 1000, 8000, 65536] {
            assert!(deliver(&mut rx, offset, b"b", 0));
            assert_eq!(rx.sacks(4), sacks);
        }
        assert_eq!(rx.credit, credit);
        assert_eq!(rx.reorder.as_ref().unwrap().gaps.len(), 256);
        assert_eq!(rx.reorder.as_ref().unwrap().ranges.len(), 256);
        // A bridge can still make room at the cap.
        assert!(!deliver(&mut rx, 2, b"a", 0));
        assert_eq!(rx.reorder.as_ref().unwrap().gaps.len(), 255);
        assert!(!deliver(&mut rx, 513, b"b", 0));
        rx.resize(1);
        assert!(!deliver(&mut rx, 0, &[b'a'; 514], 0));
        assert_eq!(rx.data.len(), 514);
        assert_eq!(rx.data[513], b'b');
        assert!(rx.reorder.is_none());
        assert_eq!(rx.credit, credit - 514);
    }

    #[test]
    fn bridges_and_overlap_keep_first_arrivals_and_individual_timestamps() {
        let mut rx = fixture(1024);
        rx.timestamping(true);
        assert!(!deliver(&mut rx, 7, b"hij", 1));
        assert!(!deliver(&mut rx, 6, b"g", 1));
        assert!(!deliver(&mut rx, 2, b"c", 1));
        assert!(!deliver(&mut rx, 1, b"b", 1));
        assert!(!deliver(&mut rx, 3, b"def", 1));
        assert_eq!(rx.reorder.as_ref().unwrap().gaps.len(), 1);
        assert!(!deliver(&mut rx, 9, b"Xkl", 2));
        assert_eq!(rx.reorder.as_ref().unwrap().gaps.len(), 2);
        assert_eq!(rx.reorder.as_ref().unwrap().ranges.len(), 1);
        assert!(!deliver(&mut rx, 0, b"aXXXXXXXXXXXm", 3));
        assert!(rx.data.iter().copied().eq(b"abcdefghijklm".iter().copied()));
        for (n, stamp) in [(1, 3), (2, 1), (10, 1), (11, 2), (12, 2), (13, 3)] {
            assert_eq!(rx.timestamp(n), Some(stamp));
        }
    }

    #[test]
    fn partial_admission_reports_only_retained_bytes_and_defers_fin() {
        let mut rx = fixture(512);
        rx.timestamping(true);
        for pos in [1, 3, 5] {
            assert!(!deliver(&mut rx, pos, b"x", 1));
        }
        let arrives = Tcp {
            seq: rx.base.wrapping_add(2),
            payload: b"12345",
            flags: FIN | URG,
            urgent: 5,
            ..Tcp::default()
        };
        assert_eq!(rx.accept(arrives, 2), (true, true));
        assert_eq!(rx.sacks(1)[0], rx.wire_block(1, 4));
        assert_eq!(rx.reorder.as_ref().unwrap().gaps.len(), 4);
        assert_eq!(rx.fin, None);
        assert_eq!(rx.urgent, None);
        assert!(!deliver(&mut rx, 0, b"0", 3));
        assert_eq!(rx.accept(arrives, 2), (true, false));
        assert!(rx.finished());
        assert!(rx.data.iter().copied().eq(*b"0x1x3x5"));
        assert_eq!(rx.urgent_offset(), Some(6));
    }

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
