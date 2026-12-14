// SPDX-License-Identifier: GPL-3.0-or-later
use super::Info;
use alloc::collections::{BTreeMap, VecDeque};
use core::ops::{Deref, DerefMut, Index};

/// One original task or process inbox. S retains a sender translation until
/// the consumer finishes its ABI conversion. Serialize at the inbox boundary.
/// The bitset and count are updated in the same transaction as the records.
pub struct PendingQueue<S> {
    queues: BTreeMap<u32, VecDeque<Delivery<S>>>,
    bits: u64,
    count: usize,
}
impl<S> Default for PendingQueue<S> {
    fn default() -> Self {
        Self {
            queues: BTreeMap::new(),
            bits: 0,
            count: 0,
        }
    }
}

#[derive(Clone)]
pub struct Delivery<S> {
    observed: bool,
    info: Info,
    _sender: Option<S>,
}
impl<S> Delivery<S> {
    pub fn unretained(info: Info) -> Self {
        Self {
            observed: false,
            info,
            _sender: None,
        }
    }
}
impl<S> Deref for Delivery<S> {
    type Target = Info;
    fn deref(&self) -> &Info {
        &self.info
    }
}
impl<S> DerefMut for Delivery<S> {
    fn deref_mut(&mut self) -> &mut Info {
        &mut self.info
    }
}

pub(super) fn select(mut bits: u64) -> Option<u32> {
    // Linux prioritizes synchronous-class signal numbers even when their
    // source is kill(), before selecting the lowest remaining number.
    const SYNCHRONOUS: u64 = (1 << 3) | (1 << 4) | (1 << 6) | (1 << 7) | (1 << 10) | (1 << 30);
    if bits & SYNCHRONOUS != 0 {
        bits &= SYNCHRONOUS;
    }
    (bits != 0).then(|| bits.trailing_zeros() + 1)
}

const LIMIT: usize = 4096;
impl<S> PendingQueue<S> {
    fn queue(&mut self, sig: u32) -> &mut VecDeque<Delivery<S>> {
        self.bits |= 1u64 << (sig - 1);
        self.count += 1;
        self.queues.entry(sig).or_default()
    }
    pub fn push(&mut self, sig: u32, info: Info) -> Result<bool, u32> {
        self.push_with(sig, info, |_| None)
    }
    /// Resolve a sender only for a new, kernel-generated sender record.
    pub fn push_with(
        &mut self,
        sig: u32,
        info: Info,
        retain: impl FnOnce(u32) -> Option<S>,
    ) -> Result<bool, u32> {
        if !(1..=64).contains(&sig) {
            return Err(22);
        }
        if sig < 32 && self.contains_key(&sig) {
            return Ok(false);
        }
        if sig >= 32 && self.count >= LIMIT {
            return Err(11);
        }
        let sender = if info.has_sender() && info.sender != 0 {
            retain(info.sender)
        } else {
            None
        };
        self.queue(sig).push_back(Delivery {
            info,
            observed: false,
            _sender: sender,
        });
        Ok(true)
    }
    /// Every POSIX timer has its own record, including for standard signals.
    /// An overrun updates that record without reordering or a second wake.
    pub fn timer(
        &mut self,
        sig: u32,
        info: Info,
        retain: impl FnOnce(u32) -> Option<S>,
    ) -> (i32, bool) {
        let Some((id, extra, _)) = info.timer else {
            return (0, self.push_with(sig, info, retain).unwrap_or(false));
        };
        if let Some(previous) = self.timer_mut(sig, id) {
            let (_, overrun, _) = previous.timer.as_mut().unwrap();
            *overrun = overrun.saturating_add(extra).saturating_add(1);
            return (*overrun, false);
        }
        if self.count >= LIMIT || !(1..=64).contains(&sig) {
            return (extra, false);
        }
        self.queue(sig).push_back(Delivery::unretained(info));
        (extra, true)
    }
    /// A precise thread fault supersedes ordinary coalesced payloads, but
    /// may not erase separate POSIX timer obligations of the same number.
    pub fn replace_fault(&mut self, sig: u32, info: Info) {
        assert!((1..32).contains(&sig) && info.fault.is_some());
        if let Some(q) = self.queues.get_mut(&sig) {
            let before = q.len();
            q.retain(|record| record.timer.is_some());
            self.count -= before - q.len();
        }
        self.queue(sig).push_front(Delivery::unretained(info));
    }
    pub fn resume_observed(&mut self, sig: u32, mut info: Delivery<S>) {
        info.observed = true;
        self.restore(sig, info);
    }
    /// A deferred or traced selection keeps its sender and FIFO position.
    /// Restoring an accepted record cannot fail a second admission check.
    pub fn restore(&mut self, sig: u32, info: Delivery<S>) {
        self.queue(sig).push_front(info);
    }
    pub fn remove_for_trace(&mut self, sig: u32) -> Option<Delivery<S>> {
        if self.queues.get(&sig)?.front()?.observed {
            return None;
        }
        self.remove(&sig)
    }
    pub fn remove(&mut self, sig: &u32) -> Option<Delivery<S>> {
        let q = self.queues.get_mut(sig)?;
        let info = q.pop_front()?;
        self.count -= 1;
        if q.is_empty() {
            self.queues.remove(sig);
            self.bits &= !(1u64 << (*sig - 1));
        }
        Some(info)
    }
    pub fn discard(&mut self, sig: u32) {
        self.detach(sig);
    }
    pub(super) fn detach(&mut self, sig: u32) -> Option<VecDeque<Delivery<S>>> {
        let q = self.queues.remove(&sig)?;
        self.count -= q.len();
        self.bits &= !(1u64 << (sig - 1));
        Some(q)
    }
    pub fn clear(&mut self) {
        self.queues.clear();
        self.count = 0;
        self.bits = 0;
    }
    pub fn bits(&self) -> u64 {
        self.bits
    }
    pub fn contains_key(&self, sig: &u32) -> bool {
        (1..=64).contains(sig) && self.bits & (1u64 << (*sig - 1)) != 0
    }
    pub fn peek(&self, sig: u32) -> Option<Info> {
        self.queues.get(&sig)?.front().map(|v| v.info)
    }
    pub fn first_fault(&self) -> Option<u32> {
        self.iter()
            .find_map(|(&sig, info)| info.fault.is_some().then_some(sig))
    }
    pub fn dequeue(&mut self, mask: u64) -> Option<(u32, Delivery<S>)> {
        let sig = self.next(mask)?;
        Some((sig, self.remove(&sig)?))
    }
    /// Number of records readable by signalfd, including repeated deliveries
    /// of the same signal. Never scan individual queued payloads.
    pub fn matching_count(&self, mask: u64) -> usize {
        if self.bits & mask == 0 {
            return 0;
        }
        if self.bits & !mask == 0 {
            return self.count;
        }
        self.queues
            .iter()
            .filter_map(|(&sig, q)| (mask & (1u64 << (sig - 1)) != 0).then_some(q.len()))
            .sum()
    }
    pub fn next(&self, mask: u64) -> Option<u32> {
        select(self.bits() & mask)
    }
    pub fn values(&self) -> impl Iterator<Item = &Info> {
        self.queues.values().flatten().map(|queued| &queued.info)
    }
    pub fn iter(&self) -> impl Iterator<Item = (&u32, &Info)> {
        self.queues
            .iter()
            .map(|(sig, q)| (sig, &q.front().expect("nonempty signal queue").info))
    }
    pub fn timer_mut(&mut self, sig: u32, id: i32) -> Option<&mut Info> {
        self.queues
            .get_mut(&sig)?
            .iter_mut()
            .find(|i| i.timer.is_some_and(|t| t.0 == id))
            .map(|queued| &mut queued.info)
    }
    pub fn is_empty(&self) -> bool {
        self.queues.is_empty()
    }
}
impl<S> Index<&u32> for PendingQueue<S> {
    type Output = Info;
    fn index(&self, sig: &u32) -> &Info {
        &self.queues[sig].front().unwrap().info
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deferred_delivery_restores_fifo_and_preserves_trace_observation() {
        let mut q = PendingQueue::<()>::default();
        q.push(
            34,
            Info {
                sender: 11,
                ..Default::default()
            },
        )
        .unwrap();
        let first = q.remove(&34).unwrap();
        q.push(
            34,
            Info {
                sender: 22,
                ..Default::default()
            },
        )
        .unwrap();
        q.restore(34, first);
        let first = q
            .remove_for_trace(34)
            .expect("deferred delivery still needs its original trace point");
        assert_eq!(first.sender, 11);
        q.resume_observed(34, first);
        let first = q.remove(&34).unwrap();
        q.restore(34, first);
        assert!(
            q.remove_for_trace(34).is_none(),
            "an observed delivery is not traced twice"
        );
        assert_eq!(q.remove(&34).unwrap().sender, 11);
        assert_eq!(q.remove(&34).unwrap().sender, 22);
        assert!(q.is_empty());
    }
    #[test]
    fn realtime_budget_preserves_fifo_and_cannot_drop_sigkill() {
        let mut q = PendingQueue::<()>::default();
        let info = |sender| Info {
            user: None,
            sender,
            uid: 123,
            status: 0,
            code: 0,
            timer: None,
            fault: None,
            poll: None,
        };
        for i in 0..4096 {
            q.push(34, info(i)).unwrap();
        }
        assert_eq!(q.push(34, info(9999)), Err(11));
        q.push(9, info(1)).unwrap();
        q.push(9, info(2)).unwrap();
        assert_eq!(q.matching_count(0), 0);
        assert_eq!(q.matching_count(1 << 8), 1);
        assert_eq!(q.matching_count(1 << 33), 4096);
        assert_eq!(q.matching_count(u64::MAX), 4097);
        assert_eq!(q.remove(&9).unwrap().sender, 1);
        assert!(!q.contains_key(&9));
        for i in 0..4096 {
            assert_eq!(q.remove(&34).unwrap().sender, i);
        }
        assert!(q.is_empty());
    }
}
