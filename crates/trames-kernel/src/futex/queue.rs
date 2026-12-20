// SPDX-License-Identifier: GPL-3.0-or-later
//! Futex registrations and wake selection. The embedding supplies lock
//! primitives, a scheduler target and access to the original guest memory.
//! No scheduler callback runs under a futex bucket or ticket lock.
use super::{Decision, State};
use crate::sync::batch::Batch;
use alloc::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};

mod dispatch;
pub use dispatch::Effect;

pub type Key = (u64, u64, u64);
pub mod bounded;
pub const SHARDS: usize = 64;

pub fn shard((a, b, c): Key) -> usize {
    // Word offset must participate (page-aligned addresses otherwise collide).
    ((a ^ b.rotate_left(17) ^ (c >> 2) ^ (c >> 12)) as usize) & (SHARDS - 1)
}

pub use crate::sync::Lock;
/// Implementations permit distinct buckets in ascending order, then tickets.
/// Bucket operations may touch guest memory and allocate, so these cannot
/// simply be mapped to a Guest spinlock.
pub trait Platform: Sized {
    type Target: ?Sized;
    type Mutex<T>: Lock<T>;
    /// Only copy keys, replace a weak reference, or upgrade it under this
    /// gate. Never drop the retired reference or access a guest word here.
    type TicketLock<T>: Lock<T>;
}

#[cfg(any(feature = "hosted", test))]
mod hosted {
    extern crate std;
    use super::*;
    pub struct Hosted<W: ?Sized>(core::marker::PhantomData<fn(&W)>);
    impl<W: ?Sized> Platform for Hosted<W> {
        type Target = W;
        type TicketLock<T> = Self::Mutex<T>;
        #[cfg(target_vendor = "apple")]
        type Mutex<T> = std::sync::RwLock<T>;
        #[cfg(not(target_vendor = "apple"))]
        type Mutex<T> = std::sync::Mutex<T>;
    }
    impl<W: ?Sized> Table<Hosted<W>> {
        /// Diagnostic for verifying callback lock ordering.
        pub fn buckets_available(&self) -> bool {
            self.queues.iter().all(|q| {
                #[cfg(target_vendor = "apple")]
                let result = q.queues.try_write();
                #[cfg(not(target_vendor = "apple"))]
                let result = q.queues.try_lock();
                result.is_ok()
            })
        }
    }
}
#[cfg(any(feature = "hosted", test))]
pub use hosted::Hosted;

/// Accesses use the same memory, faults and barriers as the CPU. PI and
/// robust cleanup need no VFS or executor types in the kernel.
pub trait Words {
    type Error;
    fn error(errno: u32) -> Self::Error;
    fn read<const N: usize>(&self, address: u64) -> Result<[u8; N], Self::Error>;
    fn compare_exchange(
        &mut self,
        address: u64,
        expected: u32,
        next: u32,
    ) -> Result<u32, Self::Error>;
    fn fence(&mut self, order: Ordering);
    fn key(&self, vm: u64, address: u64) -> Result<Key, u32>;
}

/// A successful CAS can lose its candidate to a simultaneous timeout.
/// Only the original unlock may finish transferring this exact word.
#[derive(Default)]
pub struct Handoff(Option<(Key, u32, u32)>);

enum PiRelease<'a> {
    Unlock(&'a mut Handoff),
    RobustEntry,
    WaiterSnapshot,
}
type Queues<P> = BTreeMap<Key, VecDeque<Arc<Ticket<P>>>>;

// Keep the lock and waiter hint of adjacent shards off the same cache
// line. Individual tickets need no padding.
#[cfg_attr(all(feature = "hosted", target_vendor = "apple"), repr(align(128)))]
#[repr(align(64))]
struct Bucket<P: Platform> {
    queues: P::Mutex<Queues<P>>,
    pending: AtomicBool,
}

struct Guard<'a, P: Platform, G: DerefMut<Target = Queues<P>>> {
    bucket: &'a Bucket<P>,
    held: G,
}
impl<P: Platform, G: DerefMut<Target = Queues<P>>> Deref for Guard<'_, P, G> {
    type Target = Queues<P>;
    fn deref(&self) -> &Self::Target {
        &self.held
    }
}
impl<P: Platform, G: DerefMut<Target = Queues<P>>> DerefMut for Guard<'_, P, G> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.held
    }
}
impl<P: Platform, G: DerefMut<Target = Queues<P>>> Drop for Guard<'_, P, G> {
    fn drop(&mut self) {
        // Includes failed comparisons, cancellation, transfer and PI exit.
        // Only the lock holder clears the hint, before releasing the bucket.
        if self.held.is_empty() {
            self.bucket.pending.store(false, Ordering::Relaxed);
        }
    }
}

impl<P: Platform> Bucket<P> {
    fn guard(&self) -> impl DerefMut<Target = Queues<P>> + '_ {
        Guard {
            bucket: self,
            held: self.queues.guard(),
        }
    }

    fn register(&self) -> impl DerefMut<Target = Queues<P>> + '_ {
        let held = self.guard();
        self.announce();
        held
    }

    // Called under the bucket lock, before the user-word comparison or
    // requeue. The paired store/load barriers rule out observing both the
    // old futex value here and an empty bucket in wake. No scheduler or
    // memory-backend lock substitutes for this ordering.
    fn announce(&self) {
        self.pending.store(true, Ordering::Relaxed);
        fence(Ordering::SeqCst);
    }

    fn may_have_waiters(&self) -> bool {
        fence(Ordering::SeqCst);
        self.pending.load(Ordering::Relaxed)
    }
}

pub struct Table<P: Platform> {
    pi_shards: AtomicU64,
    queues: [Bucket<P>; SHARDS],
}
impl<P: Platform> Default for Table<P> {
    fn default() -> Self {
        Self {
            pi_shards: AtomicU64::new(0),
            queues: core::array::from_fn(|_| Bucket {
                queues: P::Mutex::from(Queues::new()),
                pending: AtomicBool::new(false),
            }),
        }
    }
}

pub struct Ticket<P: Platform> {
    pub pid: u32,
    pi_tid: u32,
    pi_owner: AtomicU32,
    bits: u32,
    registration: Registration<P>,
    index: Option<u8>,
    key: P::TicketLock<Key>,
}
enum Registration<P: Platform> {
    Single(Outcome<P>),
    Vector(Arc<Outcome<P>>),
}
struct Outcome<P: Platform> {
    result: Decision,
    target: P::TicketLock<Option<Weak<P::Target>>>,
    original: Option<Weak<Ticket<P>>>,
}
impl<P: Platform> Outcome<P> {
    fn new(target: Option<Weak<P::Target>>, original: Option<Weak<Ticket<P>>>) -> Self {
        Self {
            result: Decision::default(),
            target: P::TicketLock::from(target),
            original,
        }
    }
}
impl<P: Platform> core::ops::Deref for Registration<P> {
    type Target = Outcome<P>;
    fn deref(&self) -> &Outcome<P> {
        match self {
            Self::Single(outcome) => outcome,
            Self::Vector(outcome) => outcome,
        }
    }
}

pub type Delivery<P> = (Arc<Ticket<P>>, Option<Arc<<P as Platform>::Target>>);

impl<P: Platform> Ticket<P> {
    /// The returning task owns delivery until its queue transaction
    /// publishes the wait. Call end_return exactly once on success.
    #[must_use]
    pub fn begin_return(&self) -> bool {
        self.registration.result.begin_return()
    }

    /// True means selection is already committed, and the returning
    /// owner must process it before releasing the queue.
    #[must_use]
    pub fn end_return(&self) -> bool {
        self.registration.result.end_return()
    }

    pub fn bind(&self, target: Weak<P::Target>) {
        // The last weak reference can free the old executor's allocation.
        let retired = self.registration.target.guard().replace(target);
        drop(retired);
    }
    pub fn state(&self) -> State {
        self.registration.result.state()
    }
    pub fn value(&self) -> u64 {
        self.registration.result.value()
    }
    pub fn key(&self) -> Key {
        *self.key.guard()
    }
    fn wake(&self) -> bool {
        self.registration.result.wake(self.index)
    }
    fn resolve(ticket: &mut Arc<Self>) -> bool {
        // Single wake, vector, requeue and broadcast all pass this point.
        // Selection already counted the winner and published its value.
        if ticket.registration.result.selected_locally() {
            return false;
        }
        if let Some(original) = &ticket.registration.original {
            let Some(original) = original.upgrade() else {
                return false;
            };
            *ticket = original;
        }
        true
    }
    fn target(&self) -> Option<Arc<P::Target>> {
        self.registration
            .target
            .guard()
            .as_ref()
            .and_then(Weak::upgrade)
    }
    /// Every waitv member routes to the same original scheduler ticket.
    pub fn delivery(mut self: Arc<Self>) -> Option<Delivery<P>> {
        if !Self::resolve(&mut self) {
            return None;
        }
        let target = self.target();
        Some((self, target))
    }
}

/// A committed queue operation. The scheduler must deliver these winners
/// after the bucket guards have been released.
#[must_use]
pub struct Selection<P: Platform> {
    pub tickets: Batch<Arc<Ticket<P>>>,
    pub moved: u64,
}
impl<P: Platform> Default for Selection<P> {
    fn default() -> Self {
        Self {
            tickets: Batch::Empty,
            moved: 0,
        }
    }
}
/// Cloned task states retain the same synchronized registration. Interruption
/// and exit cancel it explicitly; final-owner Drop is a cleanup backstop.
/// Queues retain Ticket, not Wait (no ownership cycle).
/// Wake notifies the scheduler only after releasing its futex bucket.
pub struct Wait<P: Platform> {
    pub ticket: Arc<Ticket<P>>,
    members: Vec<Arc<Ticket<P>>>,
    table: Arc<Table<P>>,
}
/// A wake already claimed this ticket, or its deadline can now compete for it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Resume {
    Wake,
    Deadline,
}

impl<P: Platform> Wait<P> {
    /// Settle the syscall before publishing the runnable task. Keep the
    /// original registration alive across scheduler unlock if its final drop
    /// could acquire one or more bucket locks. A claimed single was removed
    /// by selection, so the common path needs no deferred action.
    pub fn complete(self: Arc<Self>, cause: Resume, defer: impl FnOnce(Arc<Self>)) -> u64 {
        if cause == Resume::Deadline {
            self.timeout();
        }
        let value = self.ticket.registration.result.settled();
        if self.needs_unlink() {
            defer(self);
        }
        value.unwrap_or_else(|errno| 0u64.wrapping_sub(errno as u64))
    }

    /// An interrupted task still returns a previously claimed wake (including
    /// its waitv index) or timeout. Exit uses cancel without writing registers.
    pub fn interrupt(&self) -> Result<u64, u32> {
        self.cancel();
        self.ticket.registration.result.settled()
    }

    fn needs_unlink(&self) -> bool {
        !self.members.is_empty() || !self.woken()
    }

    pub fn woken(&self) -> bool {
        self.ticket.state() == State::Woken
    }
    pub fn value(&self) -> u64 {
        self.ticket.value()
    }
    pub fn timeout(&self) -> bool {
        self.ticket.registration.result.timeout()
    }
    /// Retire the logical wait even while an owner checkpoint retains a clone.
    /// Dropping just the executing worker's Arc must not leave a ticket that
    /// can consume a later wake intended for the task's new wait.
    pub fn cancel(&self) {
        if !self.needs_unlink() {
            return;
        }
        self.ticket.registration.result.cancel();
        for ticket in core::iter::once(&self.ticket).chain(&self.members) {
            self.unlink(ticket);
        }
    }
    fn unlink(&self, ticket: &Arc<Ticket<P>>) {
        loop {
            let key = *ticket.key.guard();
            let mut queues = self.table.queues[shard(key)].guard();
            // Requeue owns the old/new buckets before updating this key. A
            // cancellation that raced that move retries the new bucket; it
            // cannot strand a cancelled ticket there or invert key/bucket locks.
            if *ticket.key.guard() != key {
                continue;
            }
            if let Some(queue) = queues.get_mut(&key) {
                queue.retain(|queued| !Arc::ptr_eq(queued, ticket));
                if queue.is_empty() {
                    queues.remove(&key);
                }
            }
            break;
        }
    }
}
impl<P: Platform> Drop for Wait<P> {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl<P: Platform> Table<P> {
    pub fn is_empty(&self) -> bool {
        self.queues.iter().all(|q| q.guard().is_empty())
    }
    pub fn wait_target<E>(
        self: &Arc<Self>,
        key: Key,
        pid: u32,
        bits: u32,
        target: Option<Weak<P::Target>>,
        compare: impl FnOnce() -> Result<(), E>,
    ) -> Result<Arc<Wait<P>>, E> {
        // Construct the ticket before taking the bucket. On a mismatch
        // or a page wait the guard drops before the unpublished ticket.
        let ticket = Arc::new(Ticket {
            pid,
            pi_tid: 0,
            pi_owner: AtomicU32::new(0),
            bits,
            registration: Registration::Single(Outcome::new(target, None)),
            index: None,
            key: P::TicketLock::from(key),
        });
        let mut queues = self.queues[shard(key)].register();
        // Compare and registration share the wake lock, so a concurrent wake
        // cannot fall between them. Mapping edits still require joined views.
        compare()?;
        queues.entry(key).or_default().push_back(ticket.clone());
        drop(queues);
        Ok(Arc::new(Wait {
            ticket,
            members: Vec::new(),
            table: self.clone(),
        }))
    }
    pub fn wait_vector<E>(
        self: &Arc<Self>,
        keys: &[Key],
        pid: u32,
        target: Option<Weak<P::Target>>,
        compare: impl FnOnce() -> Result<(), E>,
    ) -> Result<Arc<Wait<P>>, E> {
        assert!(!keys.is_empty() && keys.len() <= 128);
        let mut shards: Vec<_> = keys.iter().map(|&key| shard(key)).collect();
        shards.sort_unstable();
        shards.dedup();
        // Initialize the weak backlink before exposing any vector member.
        // No extra synchronization or strong cycle is needed.
        let mut tickets = Vec::with_capacity(keys.len());
        let member = |index: usize, outcome| Ticket {
            pid,
            pi_tid: 0,
            pi_owner: AtomicU32::new(0),
            bits: u32::MAX,
            registration: Registration::Vector(outcome),
            index: Some(index as u8),
            key: P::TicketLock::from(keys[index]),
        };
        let ticket = Arc::new_cyclic(|original| {
            member(0, Arc::new(Outcome::new(target, Some(original.clone()))))
        });
        let Registration::Vector(outcome) = &ticket.registration else {
            unreachable!()
        };
        tickets.push(ticket.clone());
        tickets.extend((1..keys.len()).map(|i| Arc::new(member(i, outcome.clone()))));
        // Allocate before acquiring any bucket. Ascending unique shard
        // order matches requeue and WAKE_OP, including duplicate keys.
        let mut queues = Vec::with_capacity(shards.len());
        for &index in &shards {
            queues.push(self.queues[index].register());
        }
        compare()?;
        for (&key, ticket) in keys.iter().zip(&tickets) {
            let index = shards.binary_search(&shard(key)).unwrap();
            queues[index]
                .entry(key)
                .or_default()
                .push_back(ticket.clone());
        }
        drop(queues);
        Ok(Arc::new(Wait {
            ticket,
            members: tickets.into_iter().skip(1).collect(),
            table: self.clone(),
        }))
    }
    fn has_pi(&self, queues: &Queues<P>, key: Key) -> bool {
        // We hold the shard. Insertion sets its bit and robust cleanup
        // clears it under this same guard. A stale set bit only costs a scan.
        if self.pi_shards.load(Ordering::Relaxed) & (1 << shard(key)) == 0 {
            return false;
        }
        queues.get(&key).is_some_and(|q| {
            q.iter()
                .any(|t| t.pi_tid != 0 && t.state() == State::Waiting)
        })
    }

    fn select(
        queues: &mut Queues<P>,
        key: Key,
        mut count: u32,
        bits: Option<u32>,
        out: &mut Batch<Arc<Ticket<P>>>,
    ) {
        if count == 0 {
            return;
        }
        if let Some(queue) = queues.get_mut(&key) {
            let claim = |ticket: &Arc<Ticket<P>>| {
                bits.is_none_or(|mask| ticket.bits & mask != 0) && ticket.wake()
            };
            if count == 1 {
                // The common wake can take the head directly. Bitset misses
                // and cancelled or already selected waitv members stay put.
                if let Some(index) = queue.iter().position(claim) {
                    out.append(queue.remove(index).unwrap());
                }
            } else {
                queue.retain(|ticket| {
                    if count != 0 && claim(ticket) {
                        count -= 1;
                        out.append(ticket.clone());
                        false
                    } else {
                        true
                    }
                });
            }
            if queue.is_empty() {
                queues.remove(&key);
            }
        }
    }

    pub fn wake_regular(&self, key: Key, count: u32, bits: u32) -> Result<Selection<P>, u32> {
        self.wake(key, count, bits, true)
    }

    pub fn wake_local(&self, key: Key, count: u32, bits: u32) -> Selection<P> {
        self.wake(key, count, bits, false).expect("internal wake")
    }

    fn wake(&self, key: Key, count: u32, bits: u32, ordinary: bool) -> Result<Selection<P>, u32> {
        let mut result = Selection::default();
        let bucket = &self.queues[shard(key)];
        if count != 0 && bucket.may_have_waiters() {
            let mut queues = bucket.guard();
            if ordinary && self.has_pi(&queues, key) {
                return Err(22);
            }
            Self::select(&mut queues, key, count, Some(bits), &mut result.tickets);
        }
        Ok(result)
    }
    /// PI lock admission and guest-word transition share the keyed wait lock.
    /// Contended tasks release their execution slot, using ordinary retained
    /// tickets; no host mutex is held while executing guest code.
    #[allow(clippy::too_many_arguments)]
    pub fn pi_lock<M: Words>(
        self: &Arc<Self>,
        key: Key,
        memory: &mut M,
        address: u64,
        pid: u32,
        tid: u32,
        target: Option<Weak<P::Target>>,
        try_only: bool,
    ) -> Result<Option<Arc<Wait<P>>>, M::Error> {
        let mut queues = self.queues[shard(key)].register();
        // Do not allocate an empty queue on an uncontended lock or a
        // guest-word fault. A retry will check the same bucket again.
        if let Some(queue) = queues.get_mut(&key) {
            queue.retain(|t| t.state() == State::Waiting);
            if queue.iter().any(|t| t.pi_tid == 0) {
                return Err(M::error(22));
            }
            if queue.is_empty() {
                queues.remove(&key);
            }
        }
        let (result, owner): (Result<bool, u32>, u32) = loop {
            let word = u32::from_le_bytes(memory.read(address)?);
            let owner = word & 0x3fff_ffff;
            let (next, result) = if owner == tid {
                (word, Err(35))
            } else if owner == 0 {
                (tid | (word & 0x4000_0000), Ok(true))
            } else if try_only {
                (word, Err(11))
            } else {
                (word | 0x8000_0000, Ok(false))
            };
            if next == word {
                break (result, owner);
            }
            let old = memory.compare_exchange(address, word, next)?;
            if old == word {
                memory.fence(Ordering::Acquire);
                break (result, owner);
            }
        };
        if result.map_err(M::error)? {
            return Ok(None);
        }
        let ticket = Arc::new(Ticket {
            pid,
            pi_tid: tid,
            pi_owner: AtomicU32::new(owner),
            bits: u32::MAX,
            registration: Registration::Single(Outcome::new(target, None)),
            index: None,
            key: P::TicketLock::from(key),
        });
        queues.entry(key).or_default().push_back(ticket.clone());
        self.pi_shards.fetch_or(1 << shard(key), Ordering::Relaxed);
        drop(queues);
        Ok(Some(Arc::new(Wait {
            ticket,
            members: Vec::new(),
            table: self.clone(),
        })))
    }
    pub fn pi_unlock<M: Words>(
        &self,
        key: Key,
        memory: &mut M,
        address: u64,
        tid: u32,
        handoff: &mut Handoff,
    ) -> Result<Selection<P>, M::Error> {
        self.pi_release(key, memory, address, tid, PiRelease::Unlock(handoff))
    }
    fn pi_release<M: Words>(
        &self,
        key: Key,
        memory: &mut M,
        address: u64,
        tid: u32,
        mut reason: PiRelease<'_>,
    ) -> Result<Selection<P>, M::Error> {
        let mut selected = Batch::Empty;
        {
            let mut queues = self.queues[shard(key)].guard();
            let mut empty = VecDeque::new();
            let queue = queues.get_mut(&key).unwrap_or(&mut empty);
            queue.retain(|t| t.state() == State::Waiting);
            if queue.iter().any(|t| t.pi_tid == 0) {
                return Err(M::error(22));
            }
            if matches!(reason, PiRelease::WaiterSnapshot)
                && !queue
                    .front()
                    .is_some_and(|ticket| ticket.pi_owner.load(Ordering::Relaxed) == tid)
            {
                return Err(M::error(1));
            }
            let owner_died = !matches!(reason, PiRelease::Unlock(_));
            memory.fence(Ordering::Release);
            let mut expected = match &reason {
                PiRelease::Unlock(progress) => match progress.0 {
                    Some((original, caller, word)) if original == key && caller == tid => {
                        Some(word)
                    }
                    Some(_) => return Err(M::error(1)),
                    None => None,
                },
                _ => None,
            };
            let mut owner = expected.map_or(tid, |word| word & 0x3fff_ffff);
            loop {
                queue.retain(|ticket| ticket.state() == State::Waiting);
                let word = u32::from_le_bytes(memory.read(address)?);
                if expected.is_some_and(|saved| saved != word) {
                    return Err(M::error(1));
                }
                // Some libcs unlink the mutex and publish OWNER_DIED before
                // exit. The waiter still belongs to the exiting owner. Recheck
                // under the original bucket lock after the exit snapshot.
                let abandoned = owner_died
                    && word & 0x7fff_ffff == 0x4000_0000
                    && queue
                        .front()
                        .is_some_and(|t| t.pi_owner.load(Ordering::Relaxed) == owner);
                if word & 0x3fff_ffff != owner && !abandoned {
                    return Err(M::error(1));
                }
                let candidate = queue.front().cloned();
                let next = candidate
                    .as_ref()
                    .map_or(0, |ticket| ticket.pi_tid | 0x8000_0000)
                    | if owner_died { 0x4000_0000 } else { 0 };
                let old = memory.compare_exchange(address, word, next)?;
                if old != word {
                    continue;
                }
                let Some(ticket) = candidate else {
                    break;
                };
                queue.pop_front();
                if ticket.wake() {
                    for pending in queue.iter() {
                        pending.pi_owner.store(ticket.pi_tid, Ordering::Relaxed);
                    }
                    selected.append(ticket);
                    break;
                }
                // Cancellation won after selecting the candidate. Transfer the
                // still kernel-owned word onward before releasing this existing
                // bucket lock. No callback/state change is replayed by CAS retry.
                owner = ticket.pi_tid;
                if let PiRelease::Unlock(progress) = &mut reason {
                    expected = Some(next);
                    progress.0 = Some((key, tid, next));
                }
            }
            if let PiRelease::Unlock(progress) = reason {
                progress.0 = None;
            }
            if queue.is_empty() {
                queues.remove(&key);
            }
        }
        Ok(Selection {
            tickets: selected,
            moved: 0,
        })
    }
    /// Acquire the lower shard first, independently of the direction of
    /// transfer. The callback sees source first and None for a shared shard.
    fn with_pair<R>(
        &self,
        first: Key,
        second: Key,
        run: impl FnOnce(&mut Queues<P>, Option<&mut Queues<P>>) -> R,
    ) -> R {
        let (a, b) = (shard(first), shard(second));
        let mut low = self.queues[a.min(b)].guard();
        if a == b {
            return run(&mut low, None);
        }
        let mut high = self.queues[a.max(b)].guard();
        if a < b {
            run(&mut low, Some(&mut high))
        } else {
            run(&mut high, Some(&mut low))
        }
    }

    pub fn wake_op<E>(
        &self,
        first: Key,
        second: Key,
        counts: [u32; 2],
        update: impl FnOnce() -> Result<bool, E>,
        errno: impl FnOnce(u32) -> E,
    ) -> Result<Selection<P>, E> {
        self.with_pair(first, second, |a, b| {
            // WAKE_OP applies the guest update before checking for PI waiters.
            let comparison = update()?;
            if self.has_pi(a, first) || self.has_pi(b.as_deref().unwrap_or(a), second) {
                return Err(errno(22));
            }
            let mut result = Selection::default();
            Self::select(a, first, counts[0], None, &mut result.tickets);
            if comparison {
                Self::select(b.unwrap_or(a), second, counts[1], None, &mut result.tickets);
            }
            Ok(result)
        })
    }

    /// Comparison, wake and transfer share a single transaction. A ticket
    /// retains its original target and deadline across a key change.
    pub fn requeue<E>(
        &self,
        old: Key,
        new: Key,
        wake: u32,
        count: u32,
        compare: impl FnOnce() -> Result<(), E>,
        errno: impl FnOnce(u32) -> E,
    ) -> Result<Selection<P>, E> {
        self.with_pair(old, new, |from, to| {
            if count != 0 && shard(old) != shard(new) {
                self.queues[shard(new)].announce();
            }
            if self.has_pi(from, old) || self.has_pi(to.as_deref().unwrap_or(from), new) {
                return Err(errno(22));
            }
            // Even an empty queue must perform CMP_REQUEUE's comparison.
            compare()?;
            let mut result = Selection::default();
            Self::select(from, old, wake, None, &mut result.tickets);
            if count == 0 {
                return Ok(result);
            }
            if old == new {
                if let Some(queue) = from.get(&old) {
                    result.moved = queue
                        .iter()
                        .filter(|t| t.state() == State::Waiting)
                        .take(count as usize)
                        .count() as u64;
                }
                return Ok(result);
            }
            let Some(mut source) = from.remove(&old) else {
                return Ok(result);
            };
            let destination = to.unwrap_or(&mut *from);
            let target = destination.entry(new).or_default();
            while result.moved < count as u64 {
                let Some(ticket) = source.pop_front() else {
                    break;
                };
                if ticket.state() != State::Waiting {
                    continue;
                }
                *ticket.key.guard() = new;
                target.push_back(ticket);
                result.moved += 1;
            }
            if target.is_empty() {
                destination.remove(&new);
            }
            if !source.is_empty() {
                from.insert(old, source);
            }
            Ok(result)
        })
    }

    pub fn robust_exit(
        &self,
        memory: &mut impl Words,
        head: u64,
        tid: u32,
        vm: u64,
        mut publish: impl FnMut(Selection<P>),
    ) {
        // Private and anonymous same-mm keys carry the original virtual
        // address. Never interpret a shared backing offset as a guest pointer.
        let mut shards = self.pi_shards.load(Ordering::Relaxed);
        while shards != 0 {
            let i = shards.trailing_zeros() as usize;
            shards &= shards - 1;
            let mut owned = Vec::new();
            {
                let queues = self.queues[i].guard();
                let mut active = false;
                for (&key, queue) in queues.iter() {
                    let Some(waiter) = queue
                        .iter()
                        .find(|t| t.pi_tid != 0 && t.state() == State::Waiting)
                    else {
                        continue;
                    };
                    active = true;
                    if matches!(key.0, 0 | 2)
                        && key.1 == vm
                        && waiter.pi_owner.load(Ordering::Relaxed) == tid
                    {
                        owned.push(key);
                    }
                }
                if !active {
                    self.pi_shards.fetch_and(!(1 << i), Ordering::Relaxed);
                }
            }
            for key in owned {
                if let Ok(effect) =
                    self.pi_release(key, memory, key.2, tid, PiRelease::WaiterSnapshot)
                {
                    publish(effect);
                }
            }
        }
        walk_robust(memory, head, tid, |memory, address, pi| {
            if let Ok(key) = memory.key(vm, address) {
                if pi {
                    if let Ok(effect) =
                        self.pi_release(key, memory, address, tid, PiRelease::RobustEntry)
                    {
                        publish(effect);
                    }
                } else {
                    publish(self.wake_local(key, 1, u32::MAX));
                }
            }
        });
    }
}

/// Walk one user list, including the pending entry, with a bounded
/// traversal. The callback either transfers a tagged PI lock (true) or
/// wakes a waiter after a successful OWNER_DIED exchange (false).
pub fn walk_robust<M: Words>(
    memory: &mut M,
    head: u64,
    tid: u32,
    mut notify: impl FnMut(&mut M, u64, bool),
) {
    if head == 0 {
        return;
    }
    let Ok(header) = memory.read::<24>(head) else {
        return;
    };
    let first = u64::from_le_bytes(header[..8].try_into().unwrap());
    let offset = i64::from_le_bytes(header[8..16].try_into().unwrap());
    let pending = u64::from_le_bytes(header[16..].try_into().unwrap());
    let mut release = |memory: &mut M, entry: u64| {
        // PI lists use bit zero as a tag. Ordinary robust pthread mutexes
        // use the same atomic word and shared-key wake as Linux do_exit.
        let address = (entry & !1).wrapping_add_signed(offset);
        if address & 3 != 0 {
            return;
        }
        // A tagged PI owner must pass ownership to the queued waiter
        // and publish OWNER_DIED in the same CAS. A plain wake cannot
        // complete FUTEX_LOCK_PI or give its caller the mutex.
        if entry & 1 != 0 {
            notify(memory, address, true);
            return;
        }
        let old = (|| -> Result<(u32, bool), M::Error> {
            loop {
                let word = u32::from_le_bytes(memory.read(address)?);
                if word & 0x3fff_ffff != tid {
                    return Ok((word, false));
                }
                let next = (word & 0x8000_0000) | 0x4000_0000;
                let observed = memory.compare_exchange(address, word, next)?;
                if observed == word {
                    return Ok((word, true));
                }
            }
        })();
        if let Ok((word, true)) = old {
            if word & 0x8000_0000 != 0 {
                notify(memory, address, false);
            }
        }
    };
    let mut entry = first;
    for _ in 0..2048 {
        if entry & !1 == head || entry & !1 == 0 {
            break;
        }
        let Ok(next) = memory.read::<8>(entry & !1) else {
            break;
        };
        if entry & !1 != pending & !1 {
            release(memory, entry);
        }
        entry = u64::from_le_bytes(next);
    }
    if pending & !1 != 0 {
        release(memory, pending);
    }
}

#[cfg(test)]
mod tests;
