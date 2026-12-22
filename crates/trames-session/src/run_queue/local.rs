// SPDX-License-Identifier: GPL-3.0-or-later
//! One owner queue per logical CPU. Coordination may take a wait bucket
//! followed by a single CPU queue. Directed handoffs take those same locks
//! without coordination. A lane never takes another lane, bucket or epoch.
use super::*;
use trames_kernel::placement::{self, Expansion, Slots};

type Link<C> = Option<Box<Job<C>>>;

/// The two ends use the job's own link. Insertion and ordinary FIFO dispatch
/// need no allocation. A batch of arrivals is reversed once upon reaching
/// the front. Policy searches merge the ends before comparing service.
pub(super) struct Lane<C: Cpu> {
    front: Link<C>,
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
        let end = if job.claim.slot(|| job.affinity()).is_some() {
            &mut self.front
        } else {
            &mut self.incoming
        };
        job.next = end.take();
        *end = Some(job);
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
    fn detach(&mut self, mut take: impl FnMut(&Job<C>) -> bool) -> Link<C> {
        self.merge();
        let mut chosen = None;
        let mut tail = &mut chosen;
        let mut cursor = &mut self.front;
        while let Some(job) = cursor.as_ref() {
            if take(job) {
                let mut job = cursor.take().unwrap();
                *cursor = job.next.take();
                self.len -= 1;
                job.publish_cpu(None);
                tail = &mut tail.insert(job).next;
            } else {
                cursor = &mut cursor.as_mut().unwrap().next;
            }
        }
        chosen
    }
    fn pop(&mut self) -> Link<C> {
        if self.front.is_none() {
            self.merge();
        }
        let mut job = self.front.take()?;
        self.front = job.next.take();
        self.len -= 1;
        job.publish_cpu(None);
        Some(job)
    }
    fn remove(&mut self, index: usize) -> Box<Job<C>> {
        if index == 0 {
            return self.pop().expect("selected job");
        }
        let mut end = &mut self.front;
        for _ in 0..index {
            end = &mut end.as_mut().unwrap().next;
        }
        let mut job = end.take().unwrap();
        *end = job.next.take();
        self.len -= 1;
        job.publish_cpu(None);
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
    fn select(&mut self, slot: usize, reserved: bool) -> Option<usize> {
        if self.front.is_none() {
            self.merge();
        }
        let first = self.front.as_deref()?;
        // A claimed job is always pushed at the head of its destination
        // lane, which has at most one reservation. Others keep FIFO order.
        if (!reserved
            || first
                .claim
                .slot(|| first.affinity())
                .is_none_or(|s| s == slot))
            && first.affinity() & (1 << slot) != 0
            && first.cpu_share().is_none_or(|s| s.service() <= self.floor)
        {
            return Some(0);
        }
        self.merge();
        placement::select(
            self.jobs(),
            slot,
            self.floor,
            reserved.then_some(|job: &Job<C>| job.claim.slot(|| job.affinity())),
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
        if self.running() & (1 << cpu) == 0 {
            return;
        }
        if let Preemption::LocalTimer { kick: Some(kick) } = C::PREEMPTION {
            kick(cpu);
        }
    }
    pub(super) fn enqueue(&self, _q: &mut Queues<C>, job: Box<Job<C>>) {
        let mask = job.affinity();
        let slot = job.claim.slot(|| mask).unwrap_or_else(|| {
            self.runnable
                .destination(mask, job.stats.worker, self.active_slots(), self.running())
        });
        self.change_lane(slot, |lane| lane.push(job, slot));
    }
    pub(super) fn withdraw(
        &self,
        _q: &mut Queues<C>,
        lane: usize,
        matches: impl Fn(&Job<C>) -> bool,
    ) -> Link<C> {
        self.change_lane(lane, |queue| queue.find(matches))
    }
    fn steal(&self, q: &mut Queues<C>, slot: usize, donors: u64) -> Link<C> {
        let reserved = !q.initial_slots.is_empty();
        for from in Slots(donors & !(1 << slot)) {
            if let Some(job) = self.change_lane(from, |lane| {
                let i = lane.select(slot, reserved)?;
                Some(lane.remove(i))
            }) {
                return Some(job);
            }
        }
        None
    }
    pub(super) fn pick(&self, q: &mut Queues<C>, slot: usize) -> Link<C> {
        if self.runnable.is_empty() {
            return None;
        }
        if self.runnable.occupied() & (1 << slot) != 0 {
            let reserved = !q.initial_slots.is_empty();
            if let Some(job) = self.change_lane(slot, |lane| {
                let i = lane.select(slot, reserved)?;
                Some(lane.remove(i))
            }) {
                return Some(job);
            }
        }
        // Only a CPU without local work may search other queues. Preserve
        // first claims and leave a sole job to an already notified idle CPU.
        let donors = self.runnable.donors(self.active_slots(), self.running());
        self.steal(q, slot, donors)
    }
    /// A task may have been queued before any allowed CPU was online. The
    /// first such CPU adopts all unclaimed work from inactive lanes, even if
    /// already busy. Otherwise it can run forever without seeing contention.
    pub(super) fn adopt(&self, _q: &mut Queues<C>, slot: usize) {
        for src in Slots(self.runnable.occupied() & !self.active_slots()) {
            let mut batch = self.change_lane(src, |lane| {
                lane.detach(|job| {
                    let mask = job.affinity();
                    mask & (1 << slot) != 0 && job.claim.slot(|| mask).is_none()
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
    pub(super) fn balance(&self, q: &mut Queues<C>) {
        let active = self.active_slots();
        let idle = active & !self.running() & !self.runnable.occupied();
        for slot in Slots(idle) {
            let donors = self.runnable.donors(active, self.running());
            if donors == 0 {
                break;
            }
            if let Some(job) = self.steal(q, slot, donors) {
                self.change_lane(slot, |lane| lane.push(job, slot));
            }
        }
    }
    pub(super) fn account_dispatch(&self, slot: usize, job: &Job<C>) {
        let mut lane = self.lanes[slot].lock();
        lane.account(job);
        self.running_slots.fetch_or(1 << slot, Ordering::Release);
    }
    pub(super) fn expansion(&self, active: u64, cpus: usize) -> u64 {
        let mut policy = Expansion::new(
            active,
            cpus,
            self.running().count_ones() as usize + self.runnable.len(),
        );
        for slot in Slots(self.runnable.occupied()) {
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
        for slot in Slots(self.active_slots() | self.running() | self.runnable.occupied()) {
            // Detach while serialized with rotation. Publishing paused jobs
            // to the domain may grow its collection, so release the CPU first.
            let mut paused = self.change_lane(slot, |lane| {
                lane.detach(|job| all || job.domain.as_ref().expect("registered job").paused())
            });
            while let Some(mut job) = paused.take() {
                paused = job.next.take();
                q.initial_slots.release(&mut job.claim);
                q.domains.hold(job);
            }
        }
    }
    pub(super) fn drain_lanes(&self, _q: &mut Queues<C>) -> Lane<C> {
        let mut detached = Lane::default();
        for slot in Slots(self.runnable.occupied()) {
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
    /// An unindexed wait names its previous CPU. Either it still runs
    /// and can accept a competitor, or its exact idle registration can
    /// take the task directly. Actual placement changes, missing actors
    /// and a fully idle epoch require control.
    pub(super) fn deliver(
        &self,
        pid: u32,
        source: WakeSource<'_>,
        exits: &mut ExitRequests,
    ) -> bool {
        let mut jobs = self.sleepers.for_pid(pid).lock();
        let Some(job) = jobs.get(&pid) else {
            return false;
        };
        if !source.matches(job)
            || !jobs.directed(pid, job.parked_interest)
            || job.work.memory.is_none()
            || job.claim.slot(|| u64::MAX).is_some()
        {
            return false;
        }
        let slot = job.stats.worker;
        let bit = 1u64 << slot;
        let mut lane = self.lanes[slot].lock();
        let running = self.running();
        let affinity = job.affinity();
        let available = self
            .starter
            .get()
            .map_or(self.active_slots(), |s| cpu_mask(s.capacity()));
        let sleeping = self.sleeping_slots.load(Ordering::Relaxed) & bit != 0;
        if affinity & bit == 0
            || if sleeping {
                running == 0 || lane.len != 0
            } else {
                running & bit == 0 || affinity & available & !running != 0
            }
            || self.control.stopped()
            || self.host_pause.load(Ordering::Relaxed)
            || job.domain.as_ref().is_none_or(|d| d.interrupted())
        {
            return false;
        }
        let mut job = jobs.remove(&pid).unwrap();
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
        if !sleeping && before == 0 {
            self.competitor(slot);
            self.wake_preemption();
        }
        true
    }

    /// An early event belongs to the current owner. A real wait may also
    /// hand the admission directly to an eligible sibling in the same mm.
    /// The owner changes only after the original wait is visible. Transfer
    /// to a different mm, actual idling, indexed service and stops coordinate
    /// separately. No CPU waits for a callback while holding either lock.
    pub(super) fn rotate(
        &self,
        slot: usize,
        mut current: Box<Job<C>>,
        action: Return,
        claim: &mut Option<Arc<Ticket>>,
        exits: &mut ExitRequests,
    ) -> Result<Box<Job<C>>, Box<Job<C>>> {
        let bit = 1u64 << slot;
        if action == Return::Maintenance
            || self.maintenance.load(Ordering::Relaxed)
            || self.control.stopped()
            || !self.control.budget_ready()
            || self.deadline_due()
            || current.work.memory.is_none()
            || current.affinity() & bit == 0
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
        if self.runnable.occupied() & bit == 0 {
            // No execution right changes hands. A simultaneous enqueue is
            // observed by the ordinary preemption check on this same CPU.
            if action == Return::Yield || domain.interrupted() {
                return Err(current);
            }
            let complete = match action {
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
        let Some(index) = lane.select(slot, true) else {
            return Err(current);
        };
        let next = lane.jobs().nth(index).unwrap();
        if next
            .domain
            .as_ref()
            .is_none_or(|other| !Arc::ptr_eq(domain, other))
            || next.claim.slot(|| u64::MAX).is_some()
            || domain.interrupted()
        {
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
        if current.affinity() & bit == 0 {
            current.publish_cpu(None);
            return Err(current);
        }

        // From this point a new selection must take the bucket. An earlier
        // winner keeps its decision word and is consumed below.
        if let Some(ticket) = claim.take() {
            let _ = ticket.end_return();
        }
        current.rearm_signals();
        let before = lane.len;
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
            lane.push(current, slot);
            next
        } else {
            current.publish_cpu(None);
            bucket.as_mut().unwrap().insert_directed(pid, current)?;
            let next = lane.remove(index);
            self.runnable.change(slot, before, lane.len);
            next
        };
        lane.account(&next);
        drop(lane);
        drop(bucket);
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
        for slot in Slots(self.runnable.occupied()) {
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
        let bit = 1 << slot;
        let previous = self.sleeping_slots.fetch_or(bit, Ordering::AcqRel);
        debug_assert_eq!(previous & bit, 0);
    }
    fn disarm(&self, slot: usize, _lane: &mut Lane<C>) {
        // The waker normally withdrew this registration already. On
        // timeout or a failed last-owner check it is still ours to cancel.
        let bit = 1 << slot;
        if self.sleeping_slots.load(Ordering::Relaxed) & bit != 0 {
            self.sleeping_slots.fetch_and(!bit, Ordering::Release);
            #[cfg(target_os = "none")]
            drop(_lane.armed.take());
        }
    }
    fn wake_lane(&self, slot: usize, _lane: &mut Lane<C>) -> Option<Arc<trames_shared::IoSignal>> {
        let bit = 1 << slot;
        if self.sleeping_slots.fetch_and(!bit, Ordering::AcqRel) & bit == 0 {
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
            let running = self.running();
            let reason = trames_shared::IdleReason::Queue {
                running,
                sleeping: self.sleeping_slots.load(Ordering::Acquire),
                ready: self.runnable.len(),
                contended: self.runnable.occupied() & running,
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
    pub(super) fn control_idle<'a>(
        &'a self,
        mut q: QueueGuard<'a, C>,
        slot: usize,
        deadline: Option<Instant>,
        sleep: &mut CpuIdle,
    ) -> QueueGuard<'a, C> {
        if let Err(error) = sleep.prepare(deadline) {
            drop(q);
            self.fail_host_io(error);
            return self.queues.lock();
        }
        let mut lane = self.lanes[slot].lock();
        q.sleep_deadlines[slot] = deadline;
        self.arm(slot, &mut lane, sleep);
        #[cfg(all(test, trames_interpreter_conformance))]
        self.changed.notify_all();
        drop(self.sleep_lane(slot, lane, sleep, Some(q)));
        let mut q = self.queues.lock();
        q.sleep_deadlines[slot] = None;
        q
    }
}

impl<C: Cpu> Epoch<C> {
    fn local_service_clear(&self) -> bool {
        #[cfg(target_os = "none")]
        if trames_shared::io_pending() {
            return false;
        }
        !self.maintenance.load(Ordering::Relaxed)
            && !self.control.stopped()
            && self.control.budget_ready()
            && !self.host_pause.load(Ordering::Relaxed)
            && self.preemption_hint().is_none()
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
        let bit = 1u64 << slot;
        let busy = self.running();
        if !matches!(action, Return::Wait | Return::Io | Return::Hardware)
            || busy & bit == 0
            || busy & !bit == 0
            || !self.runnable.is_empty()
            || !exits.is_empty()
            || job.work.memory.is_none()
            || job.wake_deadline().is_some()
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
            || job.affinity() & bit == 0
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
        if self
            .running_slots
            .compare_exchange(busy, busy & !bit, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            let job = bucket.remove(&pid).unwrap();
            self.disarm(slot, &mut lane);
            return Err(job);
        }
        bucket[&pid].domain.as_ref().unwrap().release_cpu();
        drop(bucket);
        #[cfg(all(test, trames_interpreter_conformance))]
        self.changed.notify_all();

        // We no longer own a job. A wake for service, shutdown, an indexed
        // event or initial placement continues at the coordinated selector.
        let Some(mut lane) = self.sleep_lane(slot, lane, sleep, None) else {
            return Ok(None);
        };
        let busy = self.running();
        if busy == 0 || lane.len != 1 || !self.local_service_clear() {
            return Ok(None);
        }
        let Some(index) = lane.select(slot, true) else {
            return Ok(None);
        };
        let next = lane.jobs().nth(index).unwrap();
        if next.claim.slot(|| u64::MAX).is_some() || next.work.memory.is_none() {
            return Ok(None);
        }
        let domain = next.domain.as_ref().expect("registered job");
        if !domain.admit_local() {
            return Ok(None);
        }
        // The first running CPU must invalidate the controller's idle
        // observation. Do not withdraw the job until both claims succeed.
        if self
            .running_slots
            .compare_exchange(busy, busy | bit, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            domain.release_cpu();
            return Ok(None);
        }
        let mut next = lane.remove(index);
        self.runnable.change(slot, 1, 0);
        lane.account(&next);
        drop(lane);
        Self::bind_cpu(&mut next, slot);
        Ok(Some(next))
    }
}
