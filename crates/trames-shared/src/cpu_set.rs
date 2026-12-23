// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux CPU numbers stay usize through placement, wakeup and migration.
//! A single machine word covers small machines without heap traffic. Wider
//! task masks are immutable snapshots. Only the affected word of a live
//! scheduler bitmap is updated, under that CPU's own queue custody.
use crate::state::Slot;
use alloc::{boxed::Box, string::String, sync::Arc, vec};
use core::{
    borrow::Borrow,
    fmt::Write,
    sync::atomic::{AtomicU64, Ordering},
};

const BITS: usize = u64::BITS as usize;
#[derive(Clone, Debug)]
pub enum CpuSet {
    Word(u64),
    Wide(Arc<[u64]>),
}
impl Default for CpuSet {
    fn default() -> Self {
        Self::Word(0)
    }
}
impl From<u64> for CpuSet {
    fn from(value: u64) -> Self {
        Self::Word(value)
    }
}
impl PartialEq<u64> for CpuSet {
    fn eq(&self, other: &u64) -> bool {
        self == &Self::Word(*other)
    }
}
impl PartialEq for CpuSet {
    fn eq(&self, other: &Self) -> bool {
        (0..self.words().len().max(other.words().len())).all(|i| self.word(i) == other.word(i))
    }
}
impl Eq for CpuSet {}

impl CpuSet {
    pub const fn bytes(cpus: usize) -> usize {
        cpus.div_ceil(BITS) * 8
    }
    pub fn possible(cpus: usize) -> Self {
        Self::from_words(cpus.div_ceil(BITS), |i| {
            u64::MAX >> (BITS - (cpus - BITS * i).min(BITS))
        })
    }
    pub fn one(cpu: usize) -> Self {
        let mut set = Self::default();
        set.insert(cpu);
        set
    }
    fn from_words(n: usize, mut get: impl FnMut(usize) -> u64) -> Self {
        match n {
            0 => Self::default(),
            1 => Self::Word(get(0)),
            _ => Self::Wide((0..n).map(get).collect()),
        }
    }
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self::from_words(bytes.len().div_ceil(8), |i| {
            let mut word = [0; 8];
            let part = &bytes[8 * i..bytes.len().min(8 * i + 8)];
            word[..part.len()].copy_from_slice(part);
            u64::from_le_bytes(word)
        })
    }
    pub fn write_bytes(&self, output: &mut [u8]) {
        for (i, bytes) in output.chunks_mut(8).enumerate() {
            bytes.copy_from_slice(&self.word(i).to_le_bytes()[..bytes.len()]);
        }
    }
    fn words(&self) -> &[u64] {
        match self {
            Self::Word(x) => core::slice::from_ref(x),
            Self::Wide(x) => x,
        }
    }
    fn word(&self, i: usize) -> u64 {
        self.words().get(i).copied().unwrap_or(0)
    }
    fn edit(&mut self, i: usize) -> &mut u64 {
        if i >= self.words().len() {
            let mut words = vec![0; i + 1];
            words[..self.words().len()].copy_from_slice(self.words());
            *self = Self::Wide(words.into());
        }
        match self {
            Self::Word(w) => w,
            Self::Wide(w) => &mut Arc::make_mut(w)[i],
        }
    }
    pub fn insert(&mut self, cpu: usize) {
        *self.edit(cpu / BITS) |= 1 << (cpu % BITS);
    }
    pub fn remove(&mut self, cpu: usize) {
        if self.contains(cpu) {
            *self.edit(cpu / BITS) &= !(1 << (cpu % BITS));
        }
    }
    pub fn contains(&self, cpu: usize) -> bool {
        self.word(cpu / BITS) & (1 << (cpu % BITS)) != 0
    }
    pub fn count(&self) -> usize {
        self.words().iter().map(|w| w.count_ones() as usize).sum()
    }
    pub fn is_empty(&self) -> bool {
        self.words().iter().all(|&w| w == 0)
    }
    pub fn first(&self) -> Option<usize> {
        self.into_iter().next()
    }
    pub fn intersects(&self, other: &Self) -> bool {
        self.words()
            .iter()
            .zip(other.words())
            .any(|(a, b)| a & b != 0)
    }
    pub fn intersection(&self, other: &Self) -> Self {
        Self::from_words(self.words().len().min(other.words().len()), |i| {
            self.word(i) & other.word(i)
        })
    }
    pub fn union(&self, other: &Self) -> Self {
        Self::from_words(self.words().len().max(other.words().len()), |i| {
            self.word(i) | other.word(i)
        })
    }
    pub fn without(&self, other: &Self) -> Self {
        Self::from_words(self.words().len(), |i| self.word(i) & !other.word(i))
    }
    /// procfs/cgroup list syntax coalesces consecutive CPU numbers, even
    /// across word boundaries.
    pub fn list(&self) -> String {
        let mut out = String::new();
        let mut slots = self.into_iter().peekable();
        while let Some(first) = slots.next() {
            let mut last = first;
            while slots.next_if_eq(&(last + 1)).is_some() {
                last += 1;
            }
            if !out.is_empty() {
                out.push(',');
            }
            write!(out, "{first}").unwrap();
            if first != last {
                write!(out, "-{last}").unwrap();
            }
        }
        out
    }
    pub fn hex(&self, cpus: usize) -> String {
        let mut out = String::new();
        for i in (0..cpus.max(1).div_ceil(32)).rev() {
            if !out.is_empty() {
                out.push(',');
            }
            let part = (self.word(i / 2) >> ((i % 2) * 32)) as u32;
            write!(out, "{part:08x}").unwrap();
        }
        out
    }
}

pub struct Slots<S> {
    set: S,
    word: usize,
    pending: u64,
}
impl<S: Borrow<CpuSet>> Slots<S> {
    fn new(set: S) -> Self {
        Self {
            pending: set.borrow().word(0),
            word: 0,
            set,
        }
    }
}
impl<S: Borrow<CpuSet>> Iterator for Slots<S> {
    type Item = usize;
    fn next(&mut self) -> Option<usize> {
        while self.pending == 0 {
            self.word += 1;
            self.pending = *self.set.borrow().words().get(self.word)?;
        }
        let slot = self.word * BITS + self.pending.trailing_zeros() as usize;
        self.pending &= self.pending - 1;
        Some(slot)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let rest = self.set.borrow().words().iter().skip(self.word + 1);
        let n = self.pending.count_ones() as usize
            + rest.map(|v| v.count_ones() as usize).sum::<usize>();
        (n, Some(n))
    }
}
impl<S: Borrow<CpuSet>> ExactSizeIterator for Slots<S> {}
impl IntoIterator for CpuSet {
    type Item = usize;
    type IntoIter = Slots<Self>;
    fn into_iter(self) -> Self::IntoIter {
        Slots::new(self)
    }
}
impl IntoIterator for &CpuSet {
    type Item = usize;
    type IntoIter = Slots<Self>;
    fn into_iter(self) -> Self::IntoIter {
        Slots::new(self)
    }
}

/// Independent hints. A multi-word observation is not an atomic snapshot.
/// Admission, ownership and final idle decisions use the actual queues.
pub struct CpuMap(Box<[AtomicU64]>);
impl CpuMap {
    pub fn new(cpus: usize) -> Self {
        Self(
            (0..cpus.div_ceil(BITS))
                .map(|_| AtomicU64::new(0))
                .collect(),
        )
    }
    pub fn load(&self, order: Ordering) -> CpuSet {
        CpuSet::from_words(self.0.len(), |i| self.0[i].load(order))
    }
    pub fn synchronize(&self) -> CpuSet {
        CpuSet::from_words(self.0.len(), |i| self.0[i].fetch_or(0, Ordering::AcqRel))
    }
    pub fn contains(&self, slot: usize, order: Ordering) -> bool {
        self.0[slot / BITS].load(order) & (1 << (slot % BITS)) != 0
    }
    pub fn is_empty(&self, order: Ordering) -> bool {
        self.0.iter().all(|word| word.load(order) == 0)
    }
    pub fn local_word(&self, slot: usize) -> u64 {
        self.0[slot / BITS].load(Ordering::Acquire)
    }
    /// A local handoff may neither clear the last owner nor add the
    /// first owner of this word. Empty-word transitions go through the
    /// scheduler so a complete idle observation cannot miss a handoff
    /// between words. Failed claims leave the caller in charge.
    pub fn try_local_change(&self, slot: usize, enter: bool) -> bool {
        let word = &self.0[slot / BITS];
        let bit = 1 << (slot % BITS);
        let old = word.load(Ordering::Acquire);
        old & !bit != 0
            && (old & bit == 0) == enter
            && word
                .compare_exchange(old, old ^ bit, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
    }
    pub fn insert(&self, slot: usize, order: Ordering) -> bool {
        let bit = 1 << (slot % BITS);
        self.0[slot / BITS].fetch_or(bit, order) & bit == 0
    }
    pub fn remove(&self, slot: usize, order: Ordering) -> bool {
        let bit = 1 << (slot % BITS);
        self.0[slot / BITS].fetch_and(!bit, order) & bit != 0
    }
}

/// Atomic publication of one task's whole policy. Zero means unrestricted.
/// A wide policy and the all-ones word share the out-of-line case. Readers
/// pin the Arc only for that case, rechecking a concurrent narrow update.
#[derive(Default)]
pub struct Affinity {
    fast: AtomicU64,
    slow: Slot<Option<CpuSet>>,
}
impl Affinity {
    fn compact(value: u64) -> Option<CpuSet> {
        (value != 0).then_some(CpuSet::Word(value))
    }
    pub fn load(&self) -> Option<CpuSet> {
        let word = self.fast.load(Ordering::Relaxed);
        if word != u64::MAX {
            return Self::compact(word);
        }
        self.slow.with(|slot| {
            slot.clone()
                .or_else(|| Self::compact(self.fast.load(Ordering::Relaxed)))
        })
    }
    pub fn replace(&self, mut next: Option<CpuSet>) -> bool {
        self.exchange(&mut next)
    }
    /// Leave the previous policy with the caller. Migration also holds the
    /// task execution gate, where freeing the last wide mask is illegal.
    pub fn exchange(&self, next: &mut Option<CpuSet>) -> bool {
        let word = match *next {
            None => 0,
            Some(CpuSet::Word(w)) if w != 0 => w,
            _ => u64::MAX,
        };
        self.slow.with(|slot| {
            let old = self.fast.swap(word, Ordering::Relaxed);
            let changed = old != word || word == u64::MAX && *slot != *next;
            let retired = if old == u64::MAX {
                slot.take()
            } else {
                Self::compact(old)
            };
            if word == u64::MAX {
                *slot = next.take();
            }
            *next = retired;
            changed
        })
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use core::sync::atomic::Ordering::{AcqRel, Acquire};
    #[test]
    fn migration_hands_the_last_wide_reference_out_of_the_execution_gate() {
        let policy = Affinity::default();
        let words: Arc<[u64]> = Arc::from([0, 1]);
        let old = Arc::downgrade(&words);
        policy.replace(Some(CpuSet::Wide(words)));
        for cpu in [64, 0] {
            let mut exchange = Some(CpuSet::one(cpu));
            assert_eq!(policy.exchange(&mut exchange), cpu != 64);
            assert_eq!(exchange, Some(CpuSet::one(64)));
            assert_eq!(policy.load(), Some(CpuSet::one(cpu)));
            if cpu == 64 {
                assert!(old.upgrade().is_some());
                drop(exchange);
                assert!(old.upgrade().is_none());
            }
        }
    }
    #[test]
    fn sparse_policy_round_trip_crosses_every_word_and_the_last_partial_byte() {
        let mut set = CpuSet::default();
        for cpu in [0, 61, 62, 63, 64, 65, 127, 128, 256] {
            set.insert(cpu);
        }
        assert_eq!(set.count(), 9);
        assert_eq!(set.list(), "0,61-65,127-128,256");
        let frozen = set.clone();
        set.remove(127);
        assert!(!set.contains(127) && frozen.contains(127));
        assert_eq!(frozen.without(&set), CpuSet::one(127));
        assert_eq!(set.union(&CpuSet::one(127)), frozen);
        assert_eq!(
            set.intersection(&CpuSet::possible(64)),
            CpuSet::from(0xe000000000000001)
        );
        assert_eq!(CpuSet::bytes(257), 40);
        let mut dst = [0xab; 40];
        frozen.write_bytes(&mut dst);
        assert_eq!(&dst[32..], &1u64.to_le_bytes());
        assert_eq!(CpuSet::from_bytes(&dst[..33]), frozen);
        assert_eq!(CpuSet::from_bytes(&dst[..8]).count(), 4);
        assert_eq!(CpuSet::possible(257).count(), 257);
        assert!(CpuSet::possible(0).is_empty());
        assert_eq!(CpuSet::one(64).hex(96), "00000001,00000000,00000000");
    }

    #[test]
    fn local_handoff_requires_another_owner_in_the_same_word() {
        let live = CpuMap::new(257);
        assert!(live.insert(0, AcqRel));
        assert!(!live.try_local_change(64, true));
        assert!(live.insert(127, AcqRel));
        assert!(live.try_local_change(64, true));
        assert!(!live.try_local_change(64, true));
        assert!(live.try_local_change(127, false));
        assert!(!live.try_local_change(64, false));
        assert!(live.insert(256, AcqRel));
        assert!(live.remove(0, AcqRel));
        assert!(live.remove(64, AcqRel));
        assert_eq!(live.synchronize(), CpuSet::one(256));
        assert!(!live.is_empty(Acquire));
        assert!(live.remove(256, AcqRel));
        assert!(live.is_empty(Acquire));
    }

    #[test]
    fn affinity_exposes_one_complete_policy_during_wide_narrow_transitions() {
        let policy = Affinity::default();
        let choices = [
            None,
            Some(CpuSet::one(3)),
            Some(CpuSet::possible(64)),
            Some(CpuSet::one(255)),
            Some(CpuSet::possible(0)),
            Some(CpuSet::one(257).union(&CpuSet::one(64))),
        ];
        for choice in &choices {
            policy.replace(choice.clone());
            assert!(!policy.replace(choice.clone()));
            assert_eq!(&policy.load(), choice);
        }
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for c in choices.iter().cycle().take(4096) {
                    policy.replace(c.clone());
                }
            });
            for _ in 0..4096 {
                assert!(choices.contains(&policy.load()));
            }
        });
    }
}
