// SPDX-License-Identifier: GPL-3.0-or-later
//! One owner queue per logical CPU. Coordination may take a wait bucket
//! followed by a single CPU queue. Directed handoffs take those same locks
//! without coordination. A lane never waits for another lane, bucket
//! or epoch. A cross-CPU move can try the destination once under the source.
use super::*;
use trames_kernel::placement::{self, Claim, Expansion};

type Link<C> = Option<Box<Job<C>>>;

/// The two ends use the job's own link. Insertion and ordinary FIFO dispatch
/// need no allocation. A batch of arrivals is reversed once upon reaching
/// the front. Policy searches merge the ends before comparing service.
pub(super) struct Lane<C: Cpu> {
    front: Link<C>,
    first: Claim,
    incoming: Link<C>,
    len: usize,
    floor: u64,
    #[cfg(target_os = "none")]
    armed: Option<Arc<trames_shared::IoSignal>>,
}
impl<C: Cpu> Default for Lane<C> {
    fn default() -> Self {
        Self {
            front: None,
            first: Claim::default(),
            incoming: None,
            len: 0,
            floor: 0,
            #[cfg(target_os = "none")]
            armed: None,
        }
    }
}
impl<C: Cpu> Drop for Lane<C> {
    fn drop(&mut self) {
        // Never recursively drop an unbounded chain of jobs on a kernel stack.
        while self.pop().is_some() {}
    }
}

impl<C: Cpu> Job<C> {
    // The lane is locked. An unchanged mm keeps its existing admission.
    // Otherwise acquire the new mm before withdrawing the selected job.
    // A pause either wins that CAS or captures the lane after publication.
    fn admit_after(&self, previous: &Arc<Domain<C::Access>>) -> bool {
        self.work.memory.is_some()
            && self.domain.as_ref().is_some_and(|next| {
                !next.interrupted() && (Arc::ptr_eq(previous, next) || next.admit_local())
            })
    }
    pub(super) fn owns_signal(&self, signal: &Arc<trames_shared::IoSignal>) -> bool {
        self.work.pid == signal.pid
            && self
                .work
                .syscalls
                .as_ref()
                .and_then(|s| s.io_wake.as_ref())
                .is_some_and(|s| Arc::ptr_eq(s, signal))
    }
    // Both lanes are locked. A later affinity publisher must see the
    // new lane. If it chose the old one, acquire its release and recheck
    // before unlink. The caller restores the source on failure.
    fn claim_lane(&self, to: usize) -> bool {
        if let Some(signal) = self.work.syscalls.as_ref().and_then(|s| s.io_wake.as_ref()) {
            signal.begin_rotation(to);
        }
        self.affinity().contains(to)
    }
    fn publish_cpu(&self, slot: Option<usize>) {
        if let Some(signal) = self.work.syscalls.as_ref().and_then(|s| s.io_wake.as_ref()) {
            signal.publish_queue(slot);
        }
    }
}
impl<C: Cpu> Lane<C> {
    fn push(&mut self, mut job: Box<Job<C>>, cpu: usize) {
        debug_assert!(job.next.is_none());
        job.publish_cpu(Some(cpu));
        job.next = self.incoming.take();
        self.incoming = Some(job);
        self.len += 1;
    }
    fn reserve(&mut self, mut job: Box<Job<C>>, cpu: usize) {
        job.publish_cpu(Some(cpu));
        job.next = self.front.take();
        self.front = Some(job);
        self.len += 1;
    }
    fn merge(&mut self) {
        if self.incoming.is_none() {
            return;
        }
        let mut end = &mut self.front;
        while let Some(job) = end {
            end = &mut job.next;
        }
        while let Some(mut job) = self.incoming.take() {
            self.incoming = job.next.take();
            job.next = end.take();
            *end = Some(job);
        }
    }
    // Return a detached FIFO. Only used when a CPU first comes online or a
    // domain is being stopped. Retained jobs keep their stable order and hint.
    fn detach(&mut self, mut take: impl FnMut(&Job<C>, bool) -> bool) -> Link<C> {
        self.merge();
        let mut chosen = None;
        let mut tail = &mut chosen;
        let mut head = true;
        let mut cursor = &mut self.front;
        while let Some(job) = cursor.as_ref() {
            if take(job, head && self.first.slot(&job.affinity()).is_some()) {
                if head {
                    self.first.release();
                }
                let mut job = cursor.take().unwrap();
                *cursor = job.next.take();
                self.len -= 1;
                job.publish_cpu(None);
                tail = &mut tail.insert(job).next;
            } else {
                cursor = &mut cursor.as_mut().unwrap().next;
            }
            head = false;
        }
        chosen
    }
    fn pop(&mut self) -> Link<C> {
        (self.len != 0).then(|| self.remove(0))
    }
    fn remove(&mut self, index: usize) -> Box<Job<C>> {
        let job = self.unlink(index);
        job.publish_cpu(None);
        job
    }
    fn unlink(&mut self, index: usize) -> Box<Job<C>> {
        if self.front.is_none() {
            self.merge();
        }
        if index == 0 {
            self.first.release();
        }
        let mut end = &mut self.front;
        for _ in 0..index {
            end = &mut end.as_mut().unwrap().next;
        }
        let mut job = end.take().unwrap();
        *end = job.next.take();
        self.len -= 1;
        job
    }
    fn jobs(&self) -> impl Iterator<Item = &Job<C>> + Clone {
        core::iter::successors(self.front.as_deref(), |job| job.next.as_deref())
    }
    fn find(&mut self, predicate: impl Fn(&Job<C>) -> bool) -> Link<C> {
        self.merge();
        let index = self.jobs().position(predicate)?;
        Some(self.remove(index))
    }
    fn select(&mut self, slot: usize) -> Option<usize> {
        if self.front.is_none() {
            self.merge();
        }
        let first = self.front.as_deref()?;
        let reserved = self.first.slot(&first.affinity());
        if reserved == Some(slot)
            || (reserved.is_none()
                && first.affinity().contains(slot)
                && first.cpu_share().is_none_or(|s| s.service() <= self.floor))
        {
            return Some(0);
        }
        self.merge();
        let head = self.front.as_deref().unwrap();
        placement::select(
            self.jobs(),
            slot,
            self.floor,
            reserved.map(|owner| move |job: &Job<C>| core::ptr::eq(job, head).then_some(owner)),
            Job::affinity,
            |job| job.cpu_share().map(|s| s.service()),
        )
    }
    fn account(&mut self, job: &Job<C>) {
        if let Some(share) = job.cpu_share() {
            self.floor = self.floor.max(share.service());
            share.start(self.floor);
        }
    }
}

impl<C: Cpu> Epoch<C> {
    fn change_lane<R>(&self, cpu: usize, f: impl FnOnce(&mut Lane<C>) -> R) -> R {
        let mut lane = self.lanes[cpu].lock();
        let before = lane.len;
        let result = f(&mut lane);
        let after = lane.len;
        self.runnable.change(cpu, before, after);
        drop(lane);
        if before == 0 && after != 0 {
            self.competitor(cpu);
        }
        result
    }
    fn competitor(&self, cpu: usize) {
        if !self.running_slots.contains(cpu, Ordering::Acquire) {
            return;
        }
        if let Preemption::LocalTimer { kick: Some(kick) } = C::PREEMPTION {
            kick(cpu);
        }
    }
    /// Initial assignment and a returning actor may reserve only their own
    /// lane head. The preference never travels with the detached job.
    pub(super) fn enqueue(&self, job: Box<Job<C>>, initial: Option<usize>) -> bool {
        let affinity = job.affinity();
        let previous = job.stats.worker;
        let returning = initial.is_none() && job.stats.assignments != 0;
        let sleeping = self.sleeping_slots.load(Ordering::Acquire);
        let preferred = initial.or_else(|| {
            (returning && sleeping.contains(previous) && affinity.contains(previous))
                .then_some(previous)
        });
        let mut pending = Some(job);
        if let Some(cpu) = preferred {
            let reserved = self.change_lane(cpu, |lane| {
                if if returning {
                    lane.first
                        .returning(cpu, &affinity, &sleeping, self.runnable.len())
                } else {
                    lane.first.assign(cpu, &affinity)
                } {
                    lane.reserve(pending.take().unwrap(), cpu);
                    true
                } else {
                    false
                }
            });
            if reserved {
                return returning;
            }
        }
        let slot =
            self.runnable
                .destination(&affinity, previous, &self.active_slots(), &self.running());
        self.change_lane(slot, |lane| lane.push(pending.unwrap(), slot));
        false
    }
    pub(super) fn withdraw(&self, lane: usize, matches: impl Fn(&Job<C>) -> bool) -> Link<C> {
        self.change_lane(lane, |queue| queue.find(matches))
    }
    fn steal(&self, slot: usize, mut donors: CpuSet) -> Link<C> {
        donors.remove(slot);
        for from in donors {
            if let Some(job) = self.change_lane(from, |lane| {
                let i = lane.select(slot)?;
                Some(lane.remove(i))
            }) {
                return Some(job);
            }
        }
        None
    }
    pub(super) fn pick(&self, slot: usize) -> Link<C> {
        if self.runnable.is_empty() {
            return None;
        }
        if self.runnable.local(slot) {
            if let Some(job) = self.change_lane(slot, |lane| {
                let i = lane.select(slot)?;
                Some(lane.remove(i))
            }) {
                return Some(job);
            }
        }
        // Only a CPU without local work may search other queues. Preserve
        // first claims and leave a sole job to an already notified idle CPU.
        let donors = self.runnable.donors(&self.active_slots(), &self.running());
        self.steal(slot, donors)
    }
    /// A task may have been queued before any allowed CPU was online. The
    /// first such CPU adopts all unclaimed work from inactive lanes, even if
    /// already busy. Otherwise it can run forever without seeing contention.
    pub(super) fn adopt(&self, slot: usize) {
        for src in self.runnable.occupied().without(&self.active_slots()) {
            let mut batch = self.change_lane(src, |lane| {
                lane.detach(|job, reserved| {
                    let mask = job.affinity();
                    mask.contains(slot) && !reserved
                })
            });
            if batch.is_some() {
                self.change_lane(slot, |lane| {
                    while let Some(mut job) = batch.take() {
                        batch = job.next.take();
                        lane.push(job, slot);
                    }
                });
            }
        }
    }
    pub(super) fn balance(&self) {
        let active = self.active_slots();
        let idle = active
            .without(&self.running())
            .without(&self.runnable.occupied());
        for slot in idle {
            let donors = self.runnable.donors(&active, &self.running());
            if donors == 0 {
                break;
            }
            if let Some(job) = self.steal(slot, donors) {
                self.change_lane(slot, |lane| lane.push(job, slot));
            }
        }
    }
    pub(super) fn account_dispatch(&self, slot: usize, job: &Job<C>) {
        let mut lane = self.lanes[slot].lock();
        lane.account(job);
        self.running_slots.insert(slot, Ordering::Release);
    }
    pub(super) fn expansion(&self, active: CpuSet, cpus: usize) -> CpuSet {
        let mut policy = Expansion::new(active, cpus, self.running().count() + self.runnable.len());
        for slot in self.runnable.occupied() {
            let mut lane = self.lanes[slot].lock();
            lane.merge();
            for job in lane.jobs() {
                policy.consider(job.affinity());
            }
        }
        policy.additional()
    }
    pub(super) fn capture_lanes(&self, q: &mut Queues<C>) {
        let all = q.domains.all_paused();
        // The admission gate is closed before this walk. Include empty
        // online lanes: a CPU can be publishing a waiter or reentering its
        // domain as we close it. Observe its final decision before capture.
        for slot in self
            .active_slots()
            .union(&self.running())
            .union(&self.runnable.occupied())
        {
            // Detach while serialized with rotation. Publishing paused jobs
            // to the domain may grow its collection, so release the CPU first.
            let mut paused = self.change_lane(slot, |lane| {
                lane.detach(|job, _| all || job.domain.as_ref().expect("registered job").paused())
            });
            while let Some(mut job) = paused.take() {
                paused = job.next.take();
                q.domains.hold(job);
            }
        }
    }
    pub(super) fn drain_lanes(&self, _q: &mut Queues<C>) -> Lane<C> {
        let mut detached = Lane::default();
        for slot in self.runnable.occupied() {
            self.change_lane(slot, |lane| {
                while let Some(job) = lane.pop() {
                    detached.detach_owner(job);
                }
            });
        }
        detached
    }
}
impl<C: Cpu> Lane<C> {
    /// The detached list has no affinity claims or notifications. Reuse
    /// job links so the last shutdown cannot allocate a second task table.
    pub(super) fn detach_owner(&mut self, mut job: Box<Job<C>>) {
        job.next = self.incoming.take();
        self.incoming = Some(job);
        self.len += 1;
    }
}
impl<C: Cpu> Iterator for Lane<C> {
    type Item = Box<Job<C>>;
    fn next(&mut self) -> Link<C> {
        self.pop()
    }
}

impl<C: Cpu> Epoch<C> {
    /// A runnable owner may move only while both lane decisions are stable.
    /// Never wait under the source for a competing move in the other direction.
    /// Activation, stop, a missing old access and real contention retain the
    /// original job for the coordinated transaction.
    fn destination_lane(&self, from: usize, job: &Job<C>) -> Option<(usize, LaneGuard<'_, C>)> {
        let affinity = job.affinity();
        let active = self.active_slots().union(&self.running());
        if affinity.contains(from) || !affinity.intersects(&active) || job.work.memory.is_none() {
            return None;
        }
        let to = self
            .runnable
            .destination(&affinity, from, &active, &self.running());
        let lane = self.lanes[to].try_lock()?;
        if (!self.running_slots.contains(to, Ordering::Acquire)
            && !self.sleeping_slots.contains(to, Ordering::Acquire))
            || self.control.stopped()
            || job.domain.as_ref().is_none_or(|d| d.interrupted())
        {
            return None;
        }
        if !job.claim_lane(to) {
            return None;
        }
        Some((to, lane))
    }
    fn announce_move(&self, to: usize, wake: Option<Arc<trames_shared::IoSignal>>, first: bool) {
        if let Some(signal) = wake {
            signal.notify();
        }
        if first {
            self.competitor(to);
            self.wake_preemption();
        }
    }
    pub(super) fn migrate_ready(&self, signal: &Arc<trames_shared::IoSignal>) -> bool {
        let Some(from) = signal.ready_cpu() else {
            return false;
        };
        let mut source = self.lanes[from].lock();
        source.merge();
        let Some(index) = source.jobs().position(|job| job.owns_signal(signal)) else {
            return false;
        };
        let job = source.jobs().nth(index).unwrap();
        if job.affinity().contains(from) {
            return true;
        }
        let Some((to, mut destination)) = self.destination_lane(from, job) else {
            job.publish_cpu(Some(from));
            return false;
        };
        let before = destination.len;
        let len = source.len;
        // No transient unowned hint. The other lane remains locked until
        // its job, count and exact sleep registration have been transferred.
        let job = source.unlink(index);
        destination.push(job, to);
        self.runnable.change(to, before, destination.len);
        self.runnable.change(from, len, source.len);
        let wake = self.wake_lane(to, &mut destination);
        drop(destination);
        drop(source);
        self.announce_move(to, wake, before == 0);
        true
    }
    /// A running task whose CPU is no longer eligible hands its original
    /// record to the new lane. The source CPU may select a different mm.
    fn migrate_running(&self, slot: usize, mut job: Box<Job<C>>) -> Result<Link<C>, Box<Job<C>>> {
        let mut source = self.lanes[slot].lock();
        let selected = source.select(slot);
        let Some((to, mut destination)) = self.destination_lane(slot, &job) else {
            job.publish_cpu(None);
            return Err(job);
        };
        job.rearm_signals();
        job.stats.yields += 1;
        let before = destination.len;
        let domain = job.domain.as_ref().unwrap().clone();
        destination.push(job, to);
        self.runnable.change(to, before, destination.len);
        let wake = self.wake_lane(to, &mut destination);
        let next = selected
            .filter(|&index| {
                self.local_service_clear() && source.jobs().nth(index).unwrap().admit_after(&domain)
            })
            .map(|index| {
                let len = source.len;
                let next = source.remove(index);
                self.runnable.change(slot, len, source.len);
                source.account(&next);
                next
            });
        if next
            .as_ref()
            .is_none_or(|job| !Arc::ptr_eq(&domain, job.domain.as_ref().unwrap()))
        {
            domain.release_cpu();
        }
        if next.is_none() {
            self.running_slots.remove(slot, Ordering::AcqRel);
        }
        drop(destination);
        drop(source);
        self.announce_move(to, wake, before == 0);
        #[cfg(all(test, trames_interpreter_conformance))]
        self.changed.notify_all();
        Ok(next.map(|mut next| {
            Self::bind_cpu(&mut next, slot);
            next
        }))
    }

    /// An unindexed wait may resume on any eligible active CPU. A fully idle
    /// epoch, a cold CPU or an indexed resource still needs service selection.
    pub(super) fn deliver(
        &self,
        pid: u32,
        source: WakeSource<'_>,
        exits: &mut ExitRequests,
    ) -> WakeResult {
        #[cfg(target_os = "none")]
        let here = trames_shared::current_slot();
        #[cfg(not(target_os = "none"))]
        let here: Option<usize> = None;
        let mut jobs = self.sleepers.for_pid(pid).lock();
        let Some(job) = jobs.get(&pid) else {
            return if self.sleepers.entering(pid) {
                WakeResult::Coordinated
            } else {
                WakeResult::Absent
            };
        };
        if !source.matches(job)
            || !parked::Parked::<C>::directed(job.parked_interest)
            || job.work.memory.is_none()
        {
            return WakeResult::Coordinated;
        }
        let previous = job.stats.worker;
        let affinity = job.affinity();
        let active = self.active_slots().union(&self.running());
        if !affinity.intersects(&active) {
            return WakeResult::Coordinated;
        }
        let running = self.running();
        // The waker can stay runnable after a futex broadcast or signal.
        // Preserve the idle destination even when the waker's queue is empty:
        // that queue excludes the running task, and no other CPU will look
        // for a lone waiter while it sleeps.
        // A local service callback can hand one I/O completion to its
        // own *vacant* executor after returning the previous task. Never
        // infer a future block from FUTEX_WAKE or a user-thread signal.
        let handoff = here.filter(|&cpu| {
            matches!(source, WakeSource::Signal(_))
                && !running.contains(cpu)
                && active.contains(cpu)
                && affinity.contains(cpu)
                && !self.runnable.local(cpu)
        });
        let slot = handoff.unwrap_or_else(|| {
            self.runnable
                .destination(&affinity, previous, &active, &running)
        });
        let mut lane = self.lanes[slot].lock();
        let running = self.running();
        let affinity = job.affinity();
        let available = self
            .starter
            .get()
            .map_or(self.active_slots(), |s| CpuSet::possible(s.capacity()));
        let sleeping = self.sleeping_slots.contains(slot, Ordering::Relaxed);
        if !affinity.contains(slot)
            || if handoff.is_some() {
                running == 0
                    || lane.len != 0
                    || running.contains(slot)
                    || !self.active_slots().contains(slot)
            } else if sleeping {
                running == 0 || lane.len != 0
            } else {
                !running.contains(slot) || affinity.intersects(&available.without(&running))
            }
            || self.control.stopped()
            || self.host_pause.load(Ordering::Relaxed)
            || job.domain.as_ref().is_none_or(|d| d.interrupted())
        {
            return WakeResult::Coordinated;
        }
        let mut job = jobs.remove(&pid).unwrap();
        self.sleepers.publish_local(pid, &jobs);
        let completed = source.resume(&mut job, exits);
        if let Some(snapshot) = &job.work.syscalls {
            snapshot.io_signals.proc_view.waiting(false);
        }
        let before = lane.len;
        lane.push(job, slot);
        self.runnable.change(slot, before, lane.len);
        let wake = sleeping.then(|| self.wake_lane(slot, &mut lane)).flatten();
        drop(lane);
        drop(jobs);
        if let Some(signal) = wake {
            signal.notify();
        }
        drop(completed);
        if !sleeping && before == 0 && here != Some(slot) {
            self.competitor(slot);
            self.wake_preemption();
        }
        WakeResult::Local
    }

    // Pull work before giving up the CPU. Use the same donor, first-claim,
    // affinity and fair-service rules as pick(). Never wait for a second
    // lane or leave the job unowned while a pause scans runnable queues.
    fn fill_local(&self, slot: usize) -> bool {
        if self.runnable.is_empty() {
            return false;
        }
        let mut local = self.lanes[slot].lock();
        if local.len != 0 {
            return true;
        }
        let running = self.running();
        let mut donors = self.runnable.donors(&self.active_slots(), &running);
        donors.remove(slot);
        for from in donors {
            let Some(mut source) = self.lanes[from].try_lock() else {
                continue;
            };
            let before = source.len;
            if before == 1 && self.sleeping_slots.contains(from, Ordering::Acquire) {
                continue;
            }
            let Some(index) = source.select(slot) else {
                continue;
            };
            let job = source.jobs().nth(index).unwrap();
            if job.work.memory.is_none() || job.domain.as_ref().is_none_or(|d| d.interrupted()) {
                continue;
            }
            if !job.claim_lane(slot) {
                job.publish_cpu(Some(from));
                continue;
            }
            local.push(source.unlink(index), slot);
            self.runnable.change(slot, 0, local.len);
            self.runnable.change(from, before, source.len);
            return true;
        }
        false
    }

    // A CPU may have gone idle since the competing job arrived. The
    // selected job keeps its local turn. Offer the outgoing runnable job
    // to one sleeping peer without taking the control lock or waiting for
    // a second lane. A racing wake simply leaves the normal rotation intact.
    fn idle_peer(&self, slot: usize, job: &Job<C>) -> Option<(usize, LaneGuard<'_, C>)> {
        if self.sleeping_slots.is_empty(Ordering::Acquire) {
            return None;
        }
        let mut eligible = self
            .sleeping_slots
            .load(Ordering::Acquire)
            .intersection(&job.affinity())
            .without(&self.runnable.occupied());
        eligible.remove(slot);
        let to = eligible.first()?;
        let target = self.lanes[to].try_lock()?;
        if target.len != 0
            || !self.sleeping_slots.contains(to, Ordering::Acquire)
            || self.running_slots.contains(to, Ordering::Acquire)
            || !job.claim_lane(to)
        {
            return None;
        }
        Some((to, target))
    }

    /// An early event belongs to the current owner. A real wait may also
    /// hand this CPU directly to the next eligible task on its lane.
    /// The owner changes only after the original wait is visible. Idling,
    /// indexed service and stops coordinate separately.
    pub(super) fn rotate(
        &self,
        slot: usize,
        mut current: Box<Job<C>>,
        action: Return,
        claim: &mut Option<Arc<Ticket>>,
        exits: &mut ExitRequests,
    ) -> Result<Box<Job<C>>, Box<Job<C>>> {
        if action == Return::Maintenance
            || self.maintenance.load(Ordering::Relaxed)
            || self.control.stopped()
            || !self.control.budget_ready()
            || self.deadline_due()
            || current.work.memory.is_none()
            || !current.affinity().contains(slot)
            || current.stopped()
        {
            return Err(current);
        }
        #[cfg(target_os = "none")]
        if trames_shared::io_pending() {
            return Err(current);
        }

        let Some(domain) = &current.domain else {
            return Err(current);
        };
        let pid = current.work.pid;
        #[cfg(all(target_os = "none", feature = "handoff-probe"))]
        let claimed = claim.is_some();
        if !self.runnable.local(slot) && !self.fill_local(slot) {
            // No execution right changes hands. A simultaneous enqueue is
            // observed by the ordinary preemption check on this same CPU.
            if domain.interrupted() {
                return Err(current);
            }
            let complete = match action {
                // A preemption request may outlive its competitor. Keep the
                // current admission, but still return through the worker for
                // a fresh execution token and quantum. A failed steal alone
                // does not prove there is no runnable work.
                Return::Yield => self.runnable.is_empty() && !current.guest_waiting(),
                Return::Wait => current.waiting.as_ref().is_some_and(WaitState::woken),
                Return::Io => current.io.waiting().unwrap().signal.ready(),
                Return::Hardware => current.hardware_wait.as_ref().unwrap().ready(),
                Return::Gpu => !current.gpu_pending.as_ref().unwrap().waiting(),
                _ => false,
            };
            if !complete {
                return Err(current);
            }
            if let Some(ticket) = claim.take() {
                assert!(ticket.end_return());
            }
            if action == Return::Yield {
                current.rearm_signals();
            }
            if !current.resolve_return(
                action,
                exits,
                #[cfg(all(target_os = "none", feature = "handoff-probe"))]
                claimed,
            ) {
                return Err(current);
            }
            Self::bind_cpu(&mut current, slot);
            return Ok(current);
        }
        let mut bucket = (action != Return::Yield).then(|| self.sleepers.for_pid(pid).lock());
        let mut lane = self.lanes[slot].lock();
        let Some(index) = lane.select(slot) else {
            return Err(current);
        };
        let next = lane.jobs().nth(index).unwrap();
        if domain.interrupted() {
            return Err(current);
        }
        if let Some(signal) = current
            .work
            .syscalls
            .as_ref()
            .and_then(|s| s.io_wake.as_ref())
        {
            signal.begin_rotation(slot);
        }
        if !current.affinity().contains(slot) || !next.admit_after(domain) {
            current.publish_cpu(None);
            return Err(current);
        }
        let entering = next.domain.as_ref().unwrap();
        let leaving = (!Arc::ptr_eq(domain, entering)).then(|| domain.clone());

        // From this point a new selection must take the bucket. An earlier
        // winner keeps its decision word and is consumed below.
        if let Some(ticket) = claim.take() {
            let _ = ticket.end_return();
        }
        current.rearm_signals();
        let before = lane.len;
        let mut earlier = None;
        let mut wake = None;
        let mut next = if current.resolve_return(
            action,
            exits,
            #[cfg(all(target_os = "none", feature = "handoff-probe"))]
            claimed,
        ) {
            let next = lane.remove(index);
            if let Some(snapshot) = &current.work.syscalls {
                snapshot.io_signals.proc_view.waiting(false);
            }
            if let Some((to, mut target)) = (action == Return::Yield)
                .then(|| self.idle_peer(slot, &current))
                .flatten()
            {
                target.push(current, to);
                self.runnable.change(to, 0, 1);
                self.runnable.change(slot, before, lane.len);
                wake = self.wake_lane(to, &mut target);
            } else {
                lane.push(current, slot);
            }
            next
        } else {
            current.publish_cpu(None);
            if let Err(job) = bucket.as_mut().unwrap().insert_directed(pid, current) {
                // A newly indexed wait belongs to the coordinated selector.
                // The original owner still holds its CPU and its charge.
                if leaving.is_some() {
                    entering.release_cpu();
                }
                return Err(job);
            }
            earlier = self.publish_park(pid, bucket.as_ref().unwrap());
            let next = lane.remove(index);
            self.runnable.change(slot, before, lane.len);
            next
        };
        if let Some(previous) = leaving {
            previous.release_cpu();
        }
        lane.account(&next);
        drop(lane);
        drop(bucket);
        if let Some(signal) = wake {
            signal.notify();
        }
        if let Some(at) = earlier {
            self.rearm_earlier(at);
        }
        Self::bind_cpu(&mut next, slot);
        Ok(next)
    }
    pub(super) fn bind_cpu(job: &mut Job<C>, slot: usize) {
        if job.stats.worker != slot {
            job.work.cpu.clear_exclusive();
        }
        job.stats.worker = slot;
        if let Some(s) = &job.work.syscalls {
            #[cfg(target_os = "none")]
            if let Some(signal) = &s.io_wake {
                signal.dispatch(slot);
            }
            s.io_signals.proc_view.dispatched(slot);
        }
    }
    #[cfg(test)]
    pub(super) fn inspect_ready(&self, _q: &Queues<C>, mut inspect: impl FnMut(&mut Job<C>)) {
        for slot in self.runnable.occupied() {
            let mut lane = self.lanes[slot].lock();
            lane.merge();
            let mut current = lane.front.as_deref_mut();
            while let Some(job) = current {
                inspect(job);
                current = job.next.as_deref_mut();
            }
        }
    }
    #[cfg(all(test, trames_interpreter_conformance))]
    pub(super) fn ready_contains(&self, q: &Queues<C>, pid: u32) -> bool {
        let mut found = false;
        self.inspect_ready(q, |job| found |= job.work.pid == pid);
        found
    }
}

// The intent bit and the wait generation both belong to this lane. A local
// wake and a controller taking a timer or shutting down use the same handoff.
// Hosted uses the atomic unlock/sleep of the lane's condition variable.
// In a resident kernel the exact signal stays valid across an early IPI.
#[cfg(not(target_os = "none"))]
type LaneGuard<'a, C> = Guard<'a, Lane<C>>;
#[cfg(target_os = "none")]
type LaneGuard<'a, C> = resident::ControlGuard<'a, Lane<C>>;

/// The physical wait belongs to the executor, not to any particular
/// task. It is never shared between workers or carried by a migrated task.
#[derive(Default)]
pub(crate) struct CpuIdle {
    #[cfg(target_os = "none")]
    wait: Option<trames_shared::EmbeddingWait>,
    #[cfg(not(target_os = "none"))]
    deadline: Option<Instant>,
}
impl CpuIdle {
    fn limit(&mut self, at: Instant) {
        #[cfg(target_os = "none")]
        self.wait.as_mut().unwrap().until(at);
        #[cfg(not(target_os = "none"))]
        {
            self.deadline = Some(self.deadline.map_or(at, |old| old.min(at)));
        }
    }

    fn prepare(&mut self, deadline: Option<Instant>) -> trames_shared::io::Result<()> {
        #[cfg(target_os = "none")]
        return trames_shared::EmbeddingWait::arm_idle(&mut self.wait, deadline);
        #[cfg(not(target_os = "none"))]
        {
            self.deadline = deadline;
            Ok(())
        }
    }
}

impl<C: Cpu> Epoch<C> {
    fn arm(&self, slot: usize, _lane: &mut Lane<C>, _sleep: &CpuIdle) {
        #[cfg(target_os = "none")]
        {
            debug_assert!(_lane.armed.is_none());
            _lane.armed = Some(_sleep.wait.as_ref().unwrap().signal().clone());
        }
        // Clear the previous sleep before publishing this registration.
        // A concurrent observer can then only err toward an extra wake.
        self.sleep_deadlines[slot].store(u64::MAX, Ordering::Relaxed);
        let inserted = self.sleeping_slots.insert(slot, Ordering::AcqRel);
        debug_assert!(inserted);
    }
    fn disarm(&self, slot: usize, _lane: &mut Lane<C>) {
        // The waker normally withdrew this registration already. On
        // timeout or a failed last-owner check it is still ours to cancel.
        if self.sleeping_slots.contains(slot, Ordering::Relaxed) {
            self.sleeping_slots.remove(slot, Ordering::Release);
            #[cfg(target_os = "none")]
            drop(_lane.armed.take());
        }
    }
    fn wake_lane(&self, slot: usize, _lane: &mut Lane<C>) -> Option<Arc<trames_shared::IoSignal>> {
        if !self.sleeping_slots.remove(slot, Ordering::AcqRel) {
            return None;
        }
        #[cfg(test)]
        self.wake_traffic[0].fetch_add(1, Ordering::Relaxed);
        #[cfg(target_os = "none")]
        return _lane.armed.take();
        #[cfg(not(target_os = "none"))]
        {
            self.slot_changed[slot].notify_one();
            None
        }
    }
    pub(super) fn notify_slot(&self, _q: &mut Queues<C>, slot: usize) {
        let mut lane = self.lanes[slot].lock();
        let wake = self.wake_lane(slot, &mut lane);
        drop(lane);
        #[cfg(target_os = "none")]
        if let Some(signal) = wake {
            _q.selected.append(signal);
        }
        #[cfg(not(target_os = "none"))]
        debug_assert!(wake.is_none());
    }
    fn sleep_lane<'a>(
        &'a self,
        slot: usize,
        lane: LaneGuard<'a, C>,
        sleep: &CpuIdle,
        control: Option<QueueGuard<'a, C>>,
    ) -> Option<LaneGuard<'a, C>> {
        #[cfg(not(target_os = "none"))]
        let mut lane = {
            let mut lane = lane;
            drop(control);
            if let Some(deadline) = sleep.deadline {
                self.slot_changed[slot].wait_until(&mut lane, deadline);
            } else {
                self.slot_changed[slot].wait(&mut lane);
            }
            lane
        };
        #[cfg(target_os = "none")]
        let (mut lane, result) = {
            let running = self.running_slots.local_word(slot);
            let reason = trames_shared::IdleReason::Queue {
                running,
                sleeping: self.sleeping_slots.local_word(slot),
                ready: self.runnable.len(),
                contended: self.runnable.local_word(slot) & running,
                completing: control.as_ref().map_or(0, |q| q.completing),
            };
            drop(lane);
            drop(control);
            let result = sleep.wait.as_ref().unwrap().wait_for(reason);
            (self.lanes[slot].lock(), result)
        };
        self.disarm(slot, &mut lane);
        #[cfg(all(test, trames_interpreter_conformance))]
        self.idle_wakes.fetch_add(1, Ordering::Relaxed);
        #[cfg(target_os = "none")]
        if let Err(error) = result {
            drop(lane);
            self.fail_host_io(error);
            return None;
        }
        Some(lane)
    }
    pub(super) fn control_idle(
        &self,
        q: QueueGuard<'_, C>,
        slot: usize,
        deadline: Option<Instant>,
        sleep: &mut CpuIdle,
    ) -> Link<C> {
        if let Err(error) = sleep.prepare(deadline) {
            drop(q);
            self.fail_host_io(error);
            return None;
        }
        let mut lane = self.lanes[slot].lock();
        self.arm(slot, &mut lane, sleep);
        // A local rotation can publish without the control lock between
        // the control scan and registration of this sleeper.
        let earlier = self
            .sleepers
            .next_deadline()
            .into_iter()
            .chain(self.protocols.deadline())
            .min();
        if let Some(at) = earlier {
            sleep.limit(at);
        }
        if let Some(at) = deadline.into_iter().chain(earlier).min() {
            self.sleep_deadlines[slot].store(self.sleepers.ticks(at), Ordering::Release);
        }
        #[cfg(all(test, trames_interpreter_conformance))]
        self.changed.notify_all();
        let lane = self.sleep_lane(slot, lane, sleep, Some(q))?;
        // Preserve dispatch_selected's relay for other runnable tasks and
        // for a timer that may need another sleeping executor.
        if self.runnable.len() != 1
            || (!self.sleeping_slots.is_empty(Ordering::Acquire)
                && self.preemption_hint().is_some())
        {
            return None;
        }
        self.resume_local(slot, lane)
    }
}

impl<C: Cpu> Epoch<C> {
    pub(super) fn timer_covered(&self, sleeping: &CpuSet, at: u64) -> bool {
        sleeping
            .into_iter()
            .any(|slot| self.sleep_deadlines[slot].load(Ordering::Acquire) <= at)
    }

    pub(super) fn rearm_earlier(&self, at: u64) {
        let sleeping = self.sleeping_slots.synchronize();
        if self.timer_covered(&sleeping, at) {
            return;
        }
        if let Some(cpu) = sleeping.first() {
            let wake = self.wake_lane(cpu, &mut self.lanes[cpu].lock());
            if let Some(wake) = wake {
                wake.notify();
            }
        } else {
            self.wake_preemption();
            #[cfg(not(target_os = "none"))]
            if let Some(Ok(events)) = self.host_events.get() {
                events.wake();
            }
        }
    }

    fn publish_park(&self, pid: u32, jobs: &parked::Parked<C>) -> Option<u64> {
        self.sleepers.publish_local(pid, jobs);
        let at = self.sleepers.ticks(jobs.next_deadline()?);
        (at < self.next_deadline.fetch_min(at, Ordering::Release)).then_some(at)
    }

    fn local_service_clear(&self) -> bool {
        #[cfg(target_os = "none")]
        if trames_shared::io_pending() {
            return false;
        }
        !self.maintenance.load(Ordering::Relaxed)
            && !self.control.stopped()
            && self.control.budget_ready()
            && !self.host_pause.load(Ordering::Relaxed)
            && !self.deadline_due()
    }

    /// Give up an otherwise empty CPU. Release the task and admission
    /// together under bucket -> lane. The final CPU alone must coordinate
    /// quiescence, external activity and timer ownership. A CAS conflict
    /// leaves the caller in charge of the original job, without retrying.
    pub(super) fn park_local(
        &self,
        slot: usize,
        mut job: Box<Job<C>>,
        action: Return,
        claim: &mut Option<Arc<Ticket>>,
        exits: &mut ExitRequests,
        sleep: &mut CpuIdle,
    ) -> Result<Link<C>, Box<Job<C>>> {
        let busy = self.running_slots.contains(slot, Ordering::Acquire);
        if action == Return::Yield && busy && !job.affinity().contains(slot) && !job.stopped() {
            return self.migrate_running(slot, job);
        }
        if !matches!(action, Return::Wait | Return::Io | Return::Hardware)
            || !busy
            || !self.runnable.is_empty()
            || !exits.is_empty()
            || job.work.memory.is_none()
            || !self.local_service_clear()
        {
            return Err(job);
        }
        if sleep.prepare(None).is_err() {
            return Err(job);
        };
        let pid = job.work.pid;
        let mut bucket = self.sleepers.for_pid(pid).lock();
        let mut lane = self.lanes[slot].lock();
        self.arm(slot, &mut lane, sleep);
        if !self.runnable.is_empty()
            || !self.local_service_clear()
            || job.domain.as_ref().is_none_or(|d| d.interrupted())
            || !job.affinity().contains(slot)
            || job.stopped()
        {
            self.disarm(slot, &mut lane);
            return Err(job);
        }
        #[cfg(all(target_os = "none", feature = "handoff-probe"))]
        let claimed = claim.is_some();
        if let Some(ticket) = claim.take() {
            let _ = ticket.end_return();
        }
        job.rearm_signals();
        if job.resolve_return(
            action,
            exits,
            #[cfg(all(target_os = "none", feature = "handoff-probe"))]
            claimed,
        ) {
            self.disarm(slot, &mut lane);
            drop(lane);
            drop(bucket);
            Self::bind_cpu(&mut job, slot);
            return Ok(Some(job));
        }
        if let Err(job) = bucket.insert_directed(pid, job) {
            self.disarm(slot, &mut lane);
            return Err(job);
        }
        if !self.running_slots.try_local_change(slot, false) {
            let job = bucket.remove(&pid).unwrap();
            self.disarm(slot, &mut lane);
            return Err(job);
        }
        self.publish_park(pid, &bucket);
        // The lane is already armed. A concurrent publication either
        // participates in this scan or sees our registered sleep word.
        if let Some(at) = self
            .sleepers
            .next_deadline()
            .into_iter()
            .chain(self.preemption_hint())
            .min()
        {
            sleep.limit(at);
            self.sleep_deadlines[slot].store(self.sleepers.ticks(at), Ordering::Release);
        }
        bucket[&pid].domain.as_ref().unwrap().release_cpu();
        drop(bucket);
        #[cfg(all(test, trames_interpreter_conformance))]
        self.changed.notify_all();

        // We no longer own a job. A wake for service, shutdown, an indexed
        // event or initial placement continues at the coordinated selector.
        Ok(self
            .sleep_lane(slot, lane, sleep, None)
            .and_then(|lane| self.resume_local(slot, lane)))
    }

    // Both idle paths return with the lane locked and the sleeper disarmed.
    // Failed admission leaves the original job in place for the controller.
    pub(super) fn resume_local(&self, slot: usize, mut lane: LaneGuard<'_, C>) -> Link<C> {
        if self.running_slots.is_empty(Ordering::Acquire)
            || lane.len != 1
            || !self.local_service_clear()
        {
            return None;
        }
        let index = lane.select(slot)?;
        let next = lane.jobs().nth(index).unwrap();
        if next.work.memory.is_none() {
            return None;
        }
        let domain = next.domain.as_ref().expect("registered job");
        if !domain.admit_local() {
            return None;
        }
        // The first running CPU must invalidate the controller's idle
        // observation. Do not withdraw the job until both claims succeed.
        if !self.running_slots.try_local_change(slot, true) {
            domain.release_cpu();
            return None;
        }
        let mut next = lane.remove(index);
        self.runnable.change(slot, 1, 0);
        lane.account(&next);
        drop(lane);
        Self::bind_cpu(&mut next, slot);
        Some(next)
    }
}
