// SPDX-License-Identifier: GPL-3.0-or-later
//! Session futex adapter. Kernel tickets retain only scheduler targets, never
//! Process, Memory or Rc. Notification follows the kernel queue transaction.
use alloc::{sync::Arc, sync::Weak};
use core::cell::Cell;
#[cfg(all(test, trames_interpreter_conformance))]
use core::sync::atomic::Ordering;
#[cfg(all(test, trames_interpreter_conformance))]
use trames_kernel::futex::queue::shard;
use trames_kernel::futex::queue::{self, Selection, Table};
use trames_kernel::futex::ready::{Driver, Inbox};
#[cfg(test)]
use trames_kernel::futex::State;
use trames_shared::prelude::*;
use trames_shared::sync::ControlMutex as Mutex;
#[cfg(all(test, trames_interpreter_conformance))]
use trames_vfs::Errno;

pub(super) use queue::{Effect, Key};
#[cfg(not(target_os = "none"))]
type Backend = queue::Hosted<dyn Wake>;
#[cfg(target_os = "none")]
pub(super) struct Backend;
#[cfg(target_os = "none")]
pub(super) struct Blocked(Arc<dyn trames_shared::ResourceWait>);
#[cfg(target_os = "none")]
impl queue::Contention<trames_kernel::user_access::Failure<Arc<trames_memory::PageWait>>>
    for Blocked
{
    fn suspend(self) -> trames_kernel::user_access::Failure<Arc<trames_memory::PageWait>> {
        trames_kernel::user_access::Failure::Page(trames_memory::PageWait::resource(self.0))
    }
}
#[cfg(target_os = "none")]
impl queue::Platform for Backend {
    type Blocked = Blocked;
    fn enter<'a, T: 'a>(
        lock: &'a Self::Mutex<T>,
    ) -> Result<impl core::ops::DerefMut<Target = T> + 'a, Blocked> {
        lock.lock_or_wait().map_err(Blocked)
    }
    fn cleanup<'a, T: 'a>(
        lock: &'a Self::Mutex<T>,
    ) -> Option<impl core::ops::DerefMut<Target = T> + 'a> {
        lock.try_lock().ok()
    }
    type Target = dyn Wake;
    // Bucket access may allocate or access user words. Only ticket key
    // and wake-target swaps qualify for the non-preemptible gate.
    type Mutex<T> = trames_shared::sync::Mutex<T>;
    type TicketLock<T> = trames_shared::queue::Gate<T>;
}
pub(super) type Ticket = queue::Ticket<Backend>;
pub(super) type Wait = queue::Wait<Backend>;

pub(super) trait Wake: Send + Sync {
    fn wake(&self, ticket: &Arc<Ticket>) -> bool;
    /// Accepted tickets stay with the original executor; return only those
    /// needing the original unbound-ready handoff.
    fn wake_many(&self, tickets: &[Arc<Ticket>]) -> Vec<Arc<Ticket>>;
}
impl<C: crate::profile::Cpu> Wake for crate::run_queue::Epoch<C> {
    fn wake(&self, ticket: &Arc<Ticket>) -> bool {
        self.wake(ticket)
    }
    fn wake_many(&self, tickets: &[Arc<Ticket>]) -> Vec<Arc<Ticket>> {
        self.wake_many(tickets)
    }
}
#[derive(Default)]
struct Inner {
    table: Arc<Table<Backend>>,
    ready: Mutex<Ready>,
}
enum Retry {
    Delivery(Arc<Ticket>),
    #[cfg(target_os = "none")]
    Exec(Key),
}
#[derive(Default)]
struct Ready {
    inbox: Inbox<Arc<Ticket>, ReadySource, Vec<trames_shared::IoSubscription>, Retry>,
    #[cfg(all(test, trames_interpreter_conformance))]
    owner: Option<Arc<dyn Fn() + Send + Sync>>,
}
struct ReadySource {
    signal: Weak<trames_shared::IoSignal>,
    control: Weak<crate::workers::Control>,
}
impl Driver for ReadySource {
    type Signal = trames_shared::IoSignal;
    fn owns(&self, signal: &Arc<Self::Signal>) -> bool {
        self.signal.ptr_eq(&Arc::downgrade(signal))
    }
    fn active(&self) -> Option<Arc<trames_shared::IoSignal>> {
        self.control.upgrade().filter(|c| !c.stopped())?;
        self.signal.upgrade()
    }
}
enum Notify {
    Source(Arc<trames_shared::IoSignal>),
    #[cfg(all(test, trames_interpreter_conformance))]
    Owner(Arc<dyn Fn() + Send + Sync>),
}
impl Ready {
    fn notifier(&self) -> Option<Notify> {
        let target = self.inbox.active().map(Notify::Source);
        #[cfg(all(test, trames_interpreter_conformance))]
        let target = target.or_else(|| self.owner.clone().map(Notify::Owner));
        target
    }
}
fn notify(target: Option<Notify>) {
    match target {
        Some(Notify::Source(signal)) => signal.notify(),
        #[cfg(all(test, trames_interpreter_conformance))]
        Some(Notify::Owner(wake)) => wake(),
        None => {}
    }
}
impl trames_shared::IoWake for Inner {
    fn wake_io(&self, signal: &Arc<trames_shared::IoSignal>) {
        let target = {
            let mut ready = self.ready.lock().unwrap();
            if !ready.inbox.release(signal) {
                return;
            }
            ready.notifier()
        };
        notify(target);
    }
}
pub(super) struct ReadyDriver {
    table: Futexes,
    pub signal: Arc<trames_shared::IoSignal>,
}
impl Drop for ReadyDriver {
    fn drop(&mut self) {
        let (retired, target) = {
            let mut ready = self.table.0.ready.lock().unwrap();
            let Some(retired) = ready.inbox.detach(&self.signal) else {
                return;
            };
            (
                retired,
                ready.inbox.runnable().then(|| ready.notifier()).flatten(),
            )
        };
        drop(retired);
        notify(target);
    }
}
#[derive(Clone, Default)]
pub(super) struct Futexes(Arc<Inner>, trames_shared::monotonic::Monotonic);
impl Futexes {
    pub fn with_clock(clock: trames_shared::monotonic::Monotonic) -> Self {
        Self(Default::default(), clock)
    }
    pub fn clock(&self) -> &trames_shared::monotonic::Monotonic {
        &self.1
    }
}
#[derive(Clone)]
pub(super) struct Deadline {
    clock: trames_shared::monotonic::Monotonic,
    at: trames_shared::time::Instant,
}
impl Deadline {
    pub fn new(
        at: trames_shared::time::Instant,
        clock: &trames_shared::monotonic::Monotonic,
    ) -> Self {
        Self {
            at,
            clock: clock.clone(),
        }
    }
    pub fn host(&self) -> Option<trames_shared::time::Instant> {
        self.clock.host_deadline(self.at)
    }
}
impl From<trames_shared::time::Instant> for Deadline {
    fn from(at: trames_shared::time::Instant) -> Self {
        Self {
            at,
            clock: Default::default(),
        }
    }
}

impl Futexes {
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn wait<E>(
        &self,
        key: Key,
        pid: u32,
        bits: u32,
        compare: impl FnOnce() -> Result<(), E>,
    ) -> Result<Arc<Wait>, E> {
        self.wait_target(key, pid, bits, None, compare)
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn wait_target<E>(
        &self,
        key: Key,
        pid: u32,
        bits: u32,
        target: Option<Weak<dyn Wake>>,
        compare: impl FnOnce() -> Result<(), E>,
    ) -> Result<Arc<Wait>, E> {
        self.0.table.wait_target(key, pid, bits, target, compare)
    }
    pub(super) fn kernel(&self) -> &Arc<Table<Backend>> {
        &self.0.table
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn wait_vector<E>(
        &self,
        keys: &[Key],
        pid: u32,
        target: Option<Weak<dyn Wake>>,
        compare: impl FnOnce() -> Result<(), E>,
    ) -> Result<Arc<Wait>, E> {
        self.0.table.wait_vector(keys, pid, target, compare)
    }
    #[cfg(test)]
    pub fn wake(&self, key: Key, count: u32, bits: u32) -> u64 {
        self.publish(self.0.table.wake_local(key, count, bits).unwrap())
            .woken
    }

    // An exec peer has already been replaced. Retain the resolved key on
    // its original table, never a pointer to the old mm or a reused PID.
    pub fn wake_exec(&self, key: Key) {
        match self.0.table.wake_local(key, 1, u32::MAX) {
            Ok(selection) => {
                self.publish(selection);
            }
            #[cfg(target_os = "none")]
            Err(Blocked(wait)) => {
                let signal = trames_shared::IoSignal::new(0, self.ready_target());
                let subscriptions = wait.subscribe(&signal);
                self.defer(Retry::Exec(key), signal, subscriptions);
            }
            #[cfg(not(target_os = "none"))]
            Err(never) => match never {},
        }
    }
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn pi_lock(
        &self,
        key: Key,
        memory: &mut impl trames_memory::CpuMemory,
        address: u64,
        pid: u32,
        tid: u32,
        target: Option<Weak<dyn Wake>>,
        try_only: bool,
    ) -> Result<Option<Arc<Wait>>, trames_vfs::Errno> {
        self.0
            .table
            .pi_lock(
                key,
                &mut crate::futex_entry::View(memory),
                address,
                pid,
                tid,
                target,
                try_only,
            )
            .map_err(|e| crate::futex_entry::Error::from(e).errno())
    }
    #[cfg(test)]
    pub fn pi_unlock(
        &self,
        key: Key,
        memory: &mut impl trames_memory::CpuMemory,
        address: u64,
        tid: u32,
    ) -> Result<Effect, trames_vfs::Errno> {
        let selected = self
            .0
            .table
            .pi_unlock(
                key,
                &mut crate::futex_entry::View(memory),
                address,
                tid,
                &mut Default::default(),
            )
            .map_err(|e| crate::futex_entry::Error::from(e).errno())?;
        Ok(self.publish(selected))
    }
    pub(super) fn publish(&self, selection: Selection<Backend>) -> Effect {
        let (effect, unbound) = selection.dispatch(
            |target, ticket| target.wake(ticket),
            |target, tickets| target.wake_many(tickets),
        );
        if !unbound.is_empty() {
            let target = {
                let mut ready = self.0.ready.lock().unwrap();
                ready.inbox.publish(unbound);
                ready.notifier()
            };
            notify(target);
        }
        effect
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn take_ready(&self, out: &mut Vec<Arc<Ticket>>) {
        out.extend(self.take_for(None));
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn bind_owner(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        self.0.ready.lock().unwrap().owner = Some(wake);
    }
    pub fn bind_source(
        &self,
        signal: Arc<trames_shared::IoSignal>,
        control: &Arc<crate::workers::Control>,
    ) -> ReadyDriver {
        let (retired, pending) = {
            let mut ready = self.0.ready.lock().unwrap();
            let retired = ready.inbox.bind(ReadySource {
                signal: Arc::downgrade(&signal),
                control: Arc::downgrade(control),
            });
            (retired, ready.inbox.runnable())
        };
        drop(retired);
        if pending {
            signal.notify();
        }
        ReadyDriver {
            table: self.clone(),
            signal,
        }
    }
    pub fn take_source_ready(&self, signal: &Arc<trames_shared::IoSignal>) -> Vec<Arc<Ticket>> {
        self.take_for(Some(signal))
    }
    pub fn source_pending(&self, signal: &Arc<trames_shared::IoSignal>) -> bool {
        let ready = self.0.ready.lock().unwrap();
        ready.inbox.pending()
            && ready
                .inbox
                .active()
                .is_some_and(|current| Arc::ptr_eq(&current, signal))
    }
    fn take_for(&self, source: Option<&Arc<trames_shared::IoSignal>>) -> Vec<Arc<Ticket>> {
        let delivery = self.0.ready.lock().unwrap().inbox.take(source);
        // Receipt retirement can reenter the original resource.
        delivery.map_or_else(Vec::new, |batch| {
            batch.resume(|retry| match retry {
                Retry::Delivery(ticket) => Some(ticket),
                #[cfg(target_os = "none")]
                Retry::Exec(key) => {
                    self.wake_exec(key);
                    None
                }
            })
        })
    }
    pub fn ready_target(&self) -> Weak<dyn trames_shared::IoWake> {
        Arc::downgrade(&(self.0.clone() as Arc<dyn trames_shared::IoWake>))
    }
    pub fn defer_ready(
        &self,
        ticket: Arc<Ticket>,
        signal: Arc<trames_shared::IoSignal>,
        subscriptions: Vec<trames_shared::IoSubscription>,
    ) {
        self.defer(Retry::Delivery(ticket), signal, subscriptions);
    }
    fn defer(
        &self,
        ticket: Retry,
        signal: Arc<trames_shared::IoSignal>,
        subscriptions: Vec<trames_shared::IoSubscription>,
    ) {
        let target = {
            let mut ready = self.0.ready.lock().unwrap();
            ready
                .inbox
                .defer(
                    ticket,
                    signal,
                    subscriptions,
                    trames_shared::IoSignal::ready,
                )
                .then(|| ready.notifier())
                .flatten()
        };
        notify(target);
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn requeue<E>(
        &self,
        old: Key,
        new: Key,
        wake: u32,
        count: u32,
        compare: impl FnOnce() -> Result<(), E>,
    ) -> Result<Effect, E> {
        let selected = self.0.table.requeue(old, new, wake, count, compare, |_| {
            unreachable!("ordinary waiters")
        })?;
        Ok(self.publish(selected))
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub fn requeue_regular<E: From<trames_vfs::Errno>>(
        &self,
        old: Key,
        new: Key,
        wake: u32,
        count: u32,
        compare: impl FnOnce() -> Result<(), E>,
    ) -> Result<Effect, E> {
        let selected = self
            .0
            .table
            .requeue(old, new, wake, count, compare, |e| Errno(e).into())?;
        Ok(self.publish(selected))
    }
}
/// Per-dispatch authority only; the actual queues persist across epochs.
pub(super) struct Authority {
    pub table: Futexes,
    pub vm: u64,
    completed: Cell<u64>,
    requeues: Cell<u64>,
    woken: Cell<u64>,
}
impl Default for Authority {
    fn default() -> Self {
        Self::new(Futexes::default(), 0)
    }
}
impl Authority {
    pub fn new(table: Futexes, vm: u64) -> Self {
        Self {
            table,
            vm,
            completed: Cell::new(0),
            requeues: Cell::new(0),
            woken: Cell::new(0),
        }
    }
    pub fn record(&self, effect: &Effect, requeue: bool) {
        if requeue {
            self.requeues.set(self.requeues.get() + 1);
        } else {
            self.completed.set(self.completed.get() + 1);
        }
        self.woken.set(self.woken.get() + effect.woken);
    }
    pub fn requeues(&self) -> u64 {
        self.requeues.get()
    }
    pub fn woken(&self) -> u64 {
        self.woken.get()
    }
    pub fn completed(&self) -> u64 {
        self.completed.get()
    }
}

#[cfg(test)]
impl Authority {
    pub fn robust_exit(&self, memory: &mut impl trames_memory::CpuMemory, head: u64, tid: u32) {
        let table = self.table.kernel();
        table
            .retire(
                &mut table.retirement(head),
                &mut crate::futex_entry::View(memory),
                tid,
                self.vm,
                |_| Ok(None),
                |selection| {
                    self.record(&self.table.publish(selection), false);
                },
            )
            .unwrap_or_else(|_| panic!("unexpected wait on resident test memory"));
    }
}

#[cfg(all(test, trames_interpreter_conformance))]
mod tests {
    use super::*;
    struct BatchWake {
        table: Weak<Inner>,
        singles: core::sync::atomic::AtomicUsize,
        batches: Mutex<Vec<Vec<u32>>>,
        reject: u32,
    }
    impl Wake for BatchWake {
        fn wake(&self, ticket: &Arc<Ticket>) -> bool {
            self.singles.fetch_add(1, Ordering::Relaxed);
            ticket.pid != self.reject
        }
        fn wake_many(&self, tickets: &[Arc<Ticket>]) -> Vec<Arc<Ticket>> {
            let table = self.table.upgrade().unwrap();
            assert!(table.table.buckets_available());
            assert!(table.ready.try_lock().is_ok());
            self.batches
                .lock()
                .unwrap()
                .push(tickets.iter().map(|ticket| ticket.pid).collect());
            tickets
                .iter()
                .filter(|ticket| ticket.pid == self.reject)
                .cloned()
                .collect()
        }
    }
    fn batch_target(table: &Futexes, reject: u32) -> (Arc<BatchWake>, Weak<dyn Wake>) {
        let wake = Arc::new(BatchWake {
            table: Arc::downgrade(&table.0),
            singles: Default::default(),
            batches: Default::default(),
            reject,
        });
        let target: Arc<dyn Wake> = wake.clone();
        (wake, Arc::downgrade(&target))
    }
    #[test]
    fn broadcast_groups_original_targets_and_hands_rejected_or_expired_tickets_off_once() {
        let table = Futexes::default();
        let key = (0, 9, 0x1000);
        let (a, ta) = batch_target(&table, 3);
        let (b, tb) = batch_target(&table, 0);
        let (expired, te) = batch_target(&table, 0);
        drop(expired);
        let mut waits = Vec::new();
        for (pid, target) in [
            (1, Some(ta.clone())),
            (2, Some(tb.clone())),
            (3, Some(ta.clone())),
            (4, Some(tb)),
            (5, Some(te)),
            (6, None),
        ] {
            waits.push(
                table
                    .wait_target(key, pid, 1, target, || Ok::<_, ()>(()))
                    .unwrap(),
            );
        }
        // Vector wait members must publish their original ticket, including
        // its selected-member return value, rather than a second runnable job.
        let vector = table
            .wait_vector(&[key, (0, 9, 0x2000)], 7, Some(ta), || Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(table.wake(key, u32::MAX, u32::MAX), 7);
        assert_eq!(*a.batches.lock().unwrap(), vec![vec![1, 3, 7]]);
        assert_eq!(*b.batches.lock().unwrap(), vec![vec![2, 4]]);
        assert_eq!(a.singles.load(Ordering::Relaxed), 0);
        assert_eq!(b.singles.load(Ordering::Relaxed), 0);
        assert!(vector.woken());
        assert_eq!(vector.value(), 0);
        let mut ready = Vec::new();
        table.take_ready(&mut ready);
        let mut pids: Vec<_> = ready.iter().map(|ticket| ticket.pid).collect();
        pids.sort_unstable();
        assert_eq!(pids, vec![3, 5, 6]);
        assert_eq!(table.wake(key, u32::MAX, u32::MAX), 0);
        assert_eq!(table.wake((0, 9, 0x2000), u32::MAX, u32::MAX), 0);
        drop(vector);
        drop(waits);
        empty(&table);
    }
    #[test]
    fn single_wake_uses_original_direct_target_without_broadcast_grouping() {
        let table = Futexes::default();
        let key = (0, 9, 0x1000);
        let (wake, target) = batch_target(&table, 0);
        let wait = table
            .wait_target(key, 1, 1, Some(target), || Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(table.wake(key, 1, 1), 1);
        assert_eq!(wake.singles.load(Ordering::Relaxed), 1);
        assert!(wake.batches.lock().unwrap().is_empty());
        let mut ready = Vec::new();
        table.take_ready(&mut ready);
        assert!(ready.is_empty());
        drop(wait);
        empty(&table);
    }
    #[test]
    fn vector_wait_keeps_one_original_wake_and_cancels_all_members_after_requeue() {
        let table = Futexes::default();
        let keys = [(0, 7, 0x1000), (0, 7, 0x2004)];
        let destination = (0, 7, 0x3008);
        let wait = table
            .wait_vector(&keys, 11, None, || Ok::<_, ()>(()))
            .unwrap();
        assert_eq!(
            table
                .requeue_regular(
                    keys[0],
                    destination,
                    0,
                    1,
                    || Ok::<_, trames_vfs::Errno>(())
                )
                .unwrap()
                .moved,
            1
        );
        assert_eq!(table.wake(keys[1], 1, u32::MAX), 1);
        assert!(wait.woken());
        assert_eq!(wait.value(), 1);
        // A second member cannot consume a wake or publish another task.
        assert_eq!(table.wake(destination, 1, u32::MAX), 0);
        let mut ready = Vec::new();
        table.take_ready(&mut ready);
        assert_eq!(ready.len(), 1);
        assert!(Arc::ptr_eq(&ready[0], &wait.ticket));
        drop(wait);
        empty(&table);
    }
    #[test]
    fn vector_wake_race_reports_the_claimed_member_and_never_consumes_two_wakes() {
        let table = Futexes::default();
        let keys = [(0, 8, 0x1000), (0, 8, 0x2004)];
        let wait = table
            .wait_vector(&keys, 12, None, || Ok::<_, ()>(()))
            .unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let peers: Vec<_> = keys
            .into_iter()
            .map(|key| {
                let (table, barrier) = (table.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    table.wake(key, 1, u32::MAX)
                })
            })
            .collect();
        barrier.wait();
        let results: Vec<_> = peers.into_iter().map(|peer| peer.join().unwrap()).collect();
        assert_eq!(results.iter().sum::<u64>(), 1);
        assert_eq!(results[wait.value() as usize], 1);
        assert!(!wait.timeout());
        drop(wait);
        empty(&table);
    }
    #[test]
    fn vector_compare_failure_and_timeout_leave_no_member_that_can_consume_a_wake() {
        let table = Futexes::default();
        let keys = [(0, 9, 0x1000), (0, 9, 0x2004)];
        assert!(table.wait_vector(&keys, 13, None, || Err(())).is_err());
        empty(&table);
        let wait = table
            .wait_vector(&keys, 13, None, || Ok::<_, ()>(()))
            .unwrap();
        assert!(wait.timeout());
        wait.cancel();
        for key in keys {
            assert_eq!(table.wake(key, 1, u32::MAX), 0);
        }
        drop(wait);
        empty(&table);
    }
    use std::{
        sync::{mpsc, Barrier},
        thread,
    };

    fn register(table: &Futexes, key: Key, pid: u32, bits: u32) -> Arc<Wait> {
        table.wait(key, pid, bits, || Ok::<_, ()>(())).unwrap()
    }
    fn empty(table: &Futexes) {
        assert!(table.0.table.is_empty());
    }
    struct ReadyWake {
        table: Weak<Inner>,
        hits: core::sync::atomic::AtomicUsize,
    }
    impl trames_shared::IoWake for ReadyWake {
        fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {
            let table = self.table.upgrade().unwrap();
            // Both readiness and futex bucket locks must be released before
            // callbacks can enter the original executor queue.
            assert!(table.ready.try_lock().is_ok());
            assert!(table.table.buckets_available());
            self.hits.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn ready_signal(table: &Futexes) -> (Arc<ReadyWake>, Arc<trames_shared::IoSignal>) {
        let wake = Arc::new(ReadyWake {
            table: Arc::downgrade(&table.0),
            hits: Default::default(),
        });
        let target: Arc<dyn trames_shared::IoWake> = wake.clone();
        let signal = trames_shared::IoSignal::new(0, Arc::downgrade(&target));
        (wake, signal)
    }
    #[test]
    fn deferred_futex_release_only_notifies_for_the_original_published_subscription() {
        let table = Futexes::default();
        let (wake, signal) = ready_signal(&table);
        let control = Arc::new(crate::workers::Control::new(100));
        let _driver = table.bind_source(signal.clone(), &control);
        let key = (0, 9, 0x1000);
        let wait = register(&table, key, 3, 1);
        assert_eq!(table.wake(key, 1, 1), 1);
        let ticket = table.take_source_ready(&signal).pop().unwrap();
        signal.reset();
        let retry = trames_shared::IoSignal::new(3, table.ready_target());
        table.defer_ready(ticket, retry.clone(), Vec::new());
        // A subscription abandoned after successful recheck may still fire.
        trames_shared::IoSignal::new(3, table.ready_target()).notify();
        assert!(!signal.ready());
        assert_eq!(wake.hits.load(Ordering::Relaxed), 1);
        assert!(table.source_pending(&signal));
        retry.notify();
        assert!(signal.ready());
        let ready = table.take_source_ready(&signal);
        assert_eq!(ready.len(), 1);
        assert!(Arc::ptr_eq(&ready[0], &wait.ticket));
        signal.reset();
        retry.reset();
        retry.notify();
        assert!(!signal.ready());
        assert_eq!(wake.hits.load(Ordering::Relaxed), 2);
        assert!(!table.source_pending(&signal));
    }
    #[test]
    fn unbound_ready_delivery_follows_exact_driver_replacement_and_stopped_owner_handoff() {
        let table = Futexes::default();
        let (old_wake, old_signal) = ready_signal(&table);
        let (new_wake, new_signal) = ready_signal(&table);
        let old_control = Arc::new(crate::workers::Control::new(100));
        let new_control = Arc::new(crate::workers::Control::new(100));
        let old = table.bind_source(old_signal.clone(), &old_control);
        let wait = register(&table, (0, 7, 0x1000), 3, 1);
        assert_eq!(table.wake((0, 7, 0x1000), 1, 1), 1);
        assert_eq!(old_wake.hits.load(Ordering::Relaxed), 1);
        let new = table.bind_source(new_signal.clone(), &new_control);
        assert_eq!(new_wake.hits.load(Ordering::Relaxed), 1);
        drop(old);
        assert!(table.take_source_ready(&old_signal).is_empty());
        let mut owner = Vec::new();
        table.take_ready(&mut owner);
        assert!(owner.is_empty());
        let ready = table.take_source_ready(&new_signal);
        assert_eq!(ready.len(), 1);
        assert!(Arc::ptr_eq(&ready[0], &wait.ticket));
        assert!(!table.source_pending(&new_signal));
        let retry = trames_shared::IoSignal::new(3, table.ready_target());
        table.defer_ready(wait.ticket.clone(), retry.clone(), Vec::new());
        assert!(table.source_pending(&new_signal));
        assert!(table.take_source_ready(&new_signal).is_empty());
        let owner_hits = Arc::new(core::sync::atomic::AtomicUsize::new(0));
        let hits = owner_hits.clone();
        let original = Arc::downgrade(&table.0);
        table.bind_owner(Arc::new(move || {
            assert!(original.upgrade().unwrap().ready.try_lock().is_ok());
            hits.fetch_add(1, Ordering::Relaxed);
        }));
        new_control.stop();
        retry.notify();
        assert_eq!(owner_hits.load(Ordering::Relaxed), 1);
        assert!(table.take_source_ready(&new_signal).is_empty());
        table.take_ready(&mut owner);
        assert_eq!(owner.len(), 1);
        assert!(Arc::ptr_eq(&owner[0], &wait.ticket));
        drop(new);
        drop(wait);
        drop(owner);
        drop(ready);
        empty(&table);
        assert!(!table.0.ready.lock().unwrap().inbox.pending());
    }
    #[test]
    fn deferred_futex_release_before_publication_and_final_driver_drop_cannot_lose_wakes() {
        let table = Futexes::default();
        let (wake, signal) = ready_signal(&table);
        let control = Arc::new(crate::workers::Control::new(100));
        let driver = table.bind_source(signal.clone(), &control);
        let wait = register(&table, (0, 7, 0x1000), 3, 1);
        table.wake((0, 7, 0x1000), 1, 1);
        let tickets = table.take_source_ready(&signal);
        assert_eq!(tickets.len(), 1);
        signal.reset();
        let retry = trames_shared::IoSignal::new(3, table.ready_target());
        retry.notify();
        table.defer_ready(tickets[0].clone(), retry, Vec::new());
        assert!(signal.ready());
        assert!(wake.hits.load(Ordering::Relaxed) >= 2);
        let owner_hits = Arc::new(core::sync::atomic::AtomicUsize::new(0));
        let hits = owner_hits.clone();
        table.bind_owner(Arc::new(move || {
            hits.fetch_add(1, Ordering::Relaxed);
        }));
        drop(driver);
        assert_eq!(owner_hits.load(Ordering::Relaxed), 1);
        let mut owner = Vec::new();
        table.take_ready(&mut owner);
        assert_eq!(owner.len(), 1);
        assert!(Arc::ptr_eq(&owner[0], &wait.ticket));
    }
    #[test]
    fn compare_requeue_is_one_transaction_and_moves_original_keys_and_bitsets() {
        let table = Futexes::default();
        let old = (0, 7, 0x1000);
        let new = (0, 7, 0x1104);
        let waits: Vec<_> = (1..=3)
            .map(|pid| register(&table, old, pid, 1 << pid))
            .collect();
        assert_eq!(
            table
                .requeue(old, new, 1, 2, || Err::<(), _>(11))
                .unwrap_err(),
            11
        );
        assert!(waits.iter().all(|w| !w.woken() && w.ticket.key() == old));
        let effect = table.requeue(old, new, 1, 2, || Ok::<_, ()>(())).unwrap();
        assert_eq!((effect.woken, effect.moved), (1, 2));
        assert!(waits[0].woken());
        assert!(waits[1..].iter().all(|w| w.ticket.key() == new));
        assert_eq!(table.wake(old, 3, u32::MAX), 0);
        assert_eq!(table.wake(new, 3, 1 << 2), 1);
        assert!(waits[1].woken() && !waits[2].woken());
        drop(waits);
        empty(&table);
        assert_eq!(
            table
                .requeue(old, new, 0, 0, || Err::<(), _>(11))
                .unwrap_err(),
            11
        );
        empty(&table);
    }
    #[test]
    fn concurrent_opposite_requeues_and_cancellation_leave_no_stale_tickets() {
        let table = Futexes::default();
        let keys = [(0, 7, 0x1000), (0, 7, 0x1104), (0, 7, 0x1100)];
        let waits: Vec<_> = (0..2048)
            .map(|i| register(&table, keys[i % 3], i as u32 + 1, 1))
            .collect();
        let barrier = Arc::new(Barrier::new(3));
        let movers: Vec<_> = [false, true]
            .into_iter()
            .map(|reverse| {
                let (table, barrier) = (table.clone(), barrier.clone());
                thread::spawn(move || {
                    barrier.wait();
                    for i in 0..2048 {
                        let a = i % 3;
                        let b = (i + 1) % 3;
                        let (a, b) = if reverse { (b, a) } else { (a, b) };
                        table
                            .requeue(keys[a], keys[b], 0, 64, || Ok::<_, ()>(()))
                            .unwrap();
                    }
                })
            })
            .collect();
        barrier.wait();
        drop(waits);
        for mover in movers {
            mover.join().unwrap();
        }
        empty(&table);
    }
    #[test]
    fn compare_and_enqueue_exclude_wake_and_mismatches_leave_no_registration() {
        let table = Futexes::default();
        let key = (0, 7, 0x1000);
        assert!(table.wait(key, 1, 1, || Err::<(), _>(11)).is_err());
        empty(&table);
        let (entered, entry) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let peer = table.clone();
        let waker = thread::spawn(move || {
            entry.recv().unwrap();
            release.send(()).unwrap();
            peer.wake(key, 1, 1)
        });
        let wait = table
            .wait(key, 1, 1, || {
                entered.send(()).unwrap();
                released.recv().unwrap();
                Ok::<_, ()>(())
            })
            .unwrap();
        assert_eq!(waker.join().unwrap(), 1);
        assert!(wait.woken());
        assert!(!wait.timeout());
        empty(&table);
    }
    #[test]
    fn concurrent_wakes_claim_each_ticket_once_and_preserve_bitsets_and_keys() {
        let table = Futexes::default();
        let key = (0, 7, 0x1000);
        let waits: Vec<_> = (1..=257).map(|pid| register(&table, key, pid, 1)).collect();
        let filtered = register(&table, key, 258, 2);
        let private_vm = register(&table, (0, 8, 0x1000), 259, 1);
        let shared = register(&table, (1, 7, 0x1000), 260, 1);
        let barrier = Arc::new(Barrier::new(4));
        let peers: Vec<_> = (0..4)
            .map(|_| {
                let (table, barrier) = (table.clone(), barrier.clone());
                thread::spawn(move || {
                    barrier.wait();
                    (0..257).map(|_| table.wake(key, 1, 1)).sum::<u64>()
                })
            })
            .collect();
        assert_eq!(
            peers.into_iter().map(|p| p.join().unwrap()).sum::<u64>(),
            257
        );
        assert!(waits.iter().all(|w| w.woken()));
        assert!(!filtered.woken() && !private_vm.woken() && !shared.woken());
        let mut ready = Vec::new();
        table.take_ready(&mut ready);
        let ids: alloc::collections::BTreeSet<_> = ready.iter().map(|t| t.pid).collect();
        assert_eq!(ids.len(), 257);
        assert_eq!(ready.len(), 257);
        drop((waits, filtered, private_vm, shared));
        empty(&table);
    }
    #[test]
    fn futex_wake_timeout_and_interruption_report_the_same_winner() {
        let table = Futexes::default();
        let keys = [(0, 7, 0x1000), (0, 7, 0x2004)];
        let waits: Vec<_> = (1..=256)
            .map(|pid| {
                table
                    .wait_vector(&keys, pid, None, || Ok::<_, ()>(()))
                    .unwrap()
            })
            .collect();
        let start = Barrier::new(3);
        thread::scope(|scope| {
            let wake = scope.spawn(|| {
                start.wait();
                table.wake(keys[1], u32::MAX, 1)
            });
            let timer = scope.spawn(|| {
                start.wait();
                waits.iter().rev().filter(|wait| wait.timeout()).count()
            });
            start.wait();
            let results: Vec<_> = waits.iter().map(|wait| wait.interrupt()).collect();
            let woke = wake.join().unwrap() as usize;
            let expired = timer.join().unwrap();
            assert_eq!(results.iter().filter(|r| **r == Ok(1)).count(), woke);
            assert_eq!(results.iter().filter(|r| **r == Err(110)).count(), expired);
            assert_eq!(
                results.iter().filter(|r| **r == Err(4)).count(),
                waits.len() - woke - expired
            );
            let mut ready = Vec::new();
            table.take_ready(&mut ready);
            assert_eq!(ready.len(), woke);
            for ticket in ready {
                assert_eq!(results[ticket.pid as usize - 1], Ok(1));
            }
        });
        empty(&table);
    }
    #[test]
    fn timeout_and_wake_race_have_one_winner() {
        let table = Futexes::default();
        let key = (0, 7, 0x1000);
        let waits: Vec<_> = (1..=512).map(|pid| register(&table, key, pid, 1)).collect();
        let tickets = waits.clone();
        let barrier = Arc::new(Barrier::new(2));
        let (peer, start) = (table.clone(), barrier.clone());
        let waker = thread::spawn(move || {
            start.wait();
            (0..512).map(|_| peer.wake(key, 1, 1)).sum::<u64>()
        });
        let timer = thread::spawn(move || {
            barrier.wait();
            tickets.iter().filter(|t| t.timeout()).count() as u64
        });
        let (woke, timed) = (waker.join().unwrap(), timer.join().unwrap());
        assert_eq!(woke + timed, 512);
        let mut ready = Vec::new();
        table.take_ready(&mut ready);
        assert_eq!(ready.len() as u64, woke);
        assert_eq!(waits.iter().filter(|w| w.woken()).count() as u64, woke);
        drop(waits);
        empty(&table);
    }
    #[test]
    fn interrupted_wait_cannot_steal_a_new_wake_while_owner_clone_is_retained() {
        let table = Futexes::default();
        let old = (0, 7, 0x1000);
        for new in [old, (0, 7, 0x1104)] {
            let interrupted = register(&table, old, 1, 1);
            let owner_checkpoint = interrupted.clone();
            if new != old {
                assert_eq!(
                    table
                        .requeue(old, new, 0, 1, || Ok::<_, ()>(()))
                        .unwrap()
                        .total(),
                    1
                );
            }
            interrupted.cancel();
            drop(interrupted);
            let next_wait = register(&table, new, 1, 1);
            assert_eq!(table.wake(new, 1, 1), 1);
            assert!(next_wait.woken());
            assert!(!owner_checkpoint.woken());
            assert_eq!(owner_checkpoint.ticket.state(), State::Cancelled);
            drop(owner_checkpoint);
            assert_eq!(table.wake(new, 1, 1), 0);
            drop(next_wait);
            empty(&table);
        }
    }
    #[test]
    fn cancellation_unlinks_the_last_registration_owner_without_stale_keys() {
        let table = Futexes::default();
        let key = (0, 7, 0x1000);
        let wait = register(&table, key, 1, 1);
        let state_clone = wait.clone();
        drop(wait);
        assert_eq!(table.wake(key, 1, 1), 1);
        drop(state_clone);
        for i in 0..512 {
            let wait = register(&table, (0, i, 0x1000 + i * 4), 1, 1);
            let ticket = wait.ticket.clone();
            drop(wait);
            assert_eq!(ticket.state(), State::Cancelled);
        }
        empty(&table);
        assert_eq!(table.wake(key, u32::MAX, u32::MAX), 0);
    }
    #[test]
    fn requeue_of_timed_out_tickets_does_not_leave_empty_destination_keys() {
        let table = Futexes::default();
        let old = (0, 7, 0x1000);
        for new in [(0, 7, 0x1100), (0, 7, 0x1104)] {
            let wait = register(&table, old, 1, 1);
            assert!(wait.timeout());
            assert_eq!(
                table
                    .requeue(old, new, 0, 1, || Ok::<_, ()>(()))
                    .unwrap()
                    .total(),
                0
            );
            empty(&table);
            drop(wait);
        }
    }
    #[test]
    fn requeue_preserves_tickets_and_cleans_both_same_and_different_shards() {
        let table = Futexes::default();
        let old = (0, 7, 0x1000);
        let same = (0, 7, 0x1100);
        let different = (0, 7, 0x1104);
        assert_eq!(shard(old), shard(same));
        assert_ne!(shard(old), shard(different));
        let waits: Vec<_> = (1..=4)
            .map(|pid| register(&table, old, pid, 1 << pid))
            .collect();
        assert_eq!(table.wake(old, 1, u32::MAX), 1);
        assert_eq!(
            table
                .requeue(old, old, 0, 2, || Ok::<_, ()>(()))
                .unwrap()
                .total(),
            2
        );
        for (target, count) in [(same, 2), (different, 8)] {
            let n = table
                .requeue(old, target, 0, count, || Ok::<_, ()>(()))
                .unwrap()
                .total();
            assert_eq!(n, if target == same { 2 } else { 1 });
        }
        assert_eq!(table.wake(old, 8, u32::MAX), 0);
        assert_eq!(table.wake(same, 8, 1 << 2), 1);
        assert!(waits[1].woken());
        assert!(!waits[2].woken());
        assert_eq!(table.wake(different, 8, u32::MAX), 1);
        drop(waits); // remaining moved registration unlinks its new key
        empty(&table);
    }
}

#[cfg(test)]
#[test]
fn robust_pi_exit_transfers_ownership_and_marks_the_new_owner() {
    use trames_memory::{Memory, Permissions};
    let authority = Authority::default();
    let mut memory = Memory::new(1 << 20);
    memory.map(0x1000, 4096, Permissions::RW).unwrap();
    // Head -> tagged entry -> head. Futex word is eight bytes before the entry.
    for (at, value) in [
        (0x1000, 0x1109u64),
        (0x1008, (-8i64) as u64),
        (0x1108, 0x1000),
    ] {
        memory.write_array(at, value.to_le_bytes()).unwrap();
    }
    let key = crate::worker_syscalls::futex_key(&memory, authority.vm, 0x1100, false).unwrap();
    memory.write_array(0x1100, 17u32.to_le_bytes()).unwrap();
    let wait = authority
        .table
        .pi_lock(key, &mut memory, 0x1100, 18, 18, None, false)
        .unwrap()
        .unwrap();
    authority.robust_exit(&mut memory, 0x1000, 16);
    assert_eq!(wait.ticket.state(), State::Waiting);
    authority.robust_exit(&mut memory, 0x1000, 17);
    assert_eq!(wait.ticket.state(), State::Woken);
    assert_eq!(
        memory.read_array::<4>(0x1100).unwrap(),
        (0xc000_0000u32 | 18).to_le_bytes()
    );
    authority
        .table
        .pi_unlock(key, &mut memory, 0x1100, 18)
        .unwrap();
    assert_eq!(memory.read_array::<4>(0x1100).unwrap(), [0; 4]);
}

#[cfg(test)]
#[test]
fn pi_exit_after_user_space_unlink_hands_off_without_a_robust_head() {
    use trames_memory::{Memory, Permissions};
    for private in [false, true] {
        let authority = Authority::default();
        let mut memory = Memory::new(1 << 20);
        memory.map(0x1000, 4096, Permissions::RW).unwrap();
        let key =
            crate::worker_syscalls::futex_key(&memory, authority.vm, 0x1100, private).unwrap();
        memory.write_array(0x1100, 17u32.to_le_bytes()).unwrap();
        let wait = authority
            .table
            .pi_lock(key, &mut memory, 0x1100, 18, 18, None, false)
            .unwrap()
            .unwrap();
        memory
            .write_array(0x1100, 0x4000_0000u32.to_le_bytes())
            .unwrap();
        authority.robust_exit(&mut memory, 0, 16);
        assert_eq!(wait.ticket.state(), State::Waiting);
        authority.robust_exit(&mut memory, 0, 17);
        assert_eq!(wait.ticket.state(), State::Woken);
        assert_eq!(
            memory.read_array::<4>(0x1100).unwrap(),
            (0xc000_0000u32 | 18).to_le_bytes()
        );
    }
}
