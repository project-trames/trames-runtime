// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-ring dispatch. A pass owns no borrow across issue. Return all final
//! references to the embedding for release outside its serialization guard.
use super::{
    buffers::Pools,
    registration::Event,
    request::{Clock, Operation},
    *,
};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};

pub struct Execution<'a, R, F, D> {
    pub queue: &'a mut Queue,
    pub pending: &'a mut VecDeque<R>,
    pub running: &'a mut BTreeMap<u64, UringRunning>,
    pub provided: &'a mut Pools<D>,
    pub eventfd: &'a mut Option<Event<F>>,
}

/// A fairness quantum for repeated completions, never a request limit.
pub struct Pass {
    owner: u64,
    task: u32,
    attempted: BTreeSet<u64>,
    cutoff: u64,
    budget: u32,
}
impl Pass {
    pub fn new(queue: &Queue, owner: u64, task: u32) -> Self {
        Self {
            owner,
            task,
            attempted: BTreeSet::new(),
            cutoff: queue.multishot_cursor,
            budget: 64,
        }
    }
}

pub enum Step<R> {
    Idle,
    Issue(R),
    Posted(Option<R>),
}

type Outcome = Result<(i32, bool)>;
impl<R: Operation, F, D> Execution<'_, R, F, D> {
    pub fn insert(&mut self, r: R) {
        self.queue.insert(r.entry());
        self.pending.push_back(r);
    }

    fn candidate(&mut self, pass: &mut Pass) -> Option<R> {
        loop {
            let mut busy = Vec::new();
            let index = self.pending.iter().position(|r| {
                if r.owner != pass.owner
                    || r.task != pass.task
                    || pass.attempted.contains(&r.sequence)
                    || !self.queue.eligible(r.entry())
                {
                    return false;
                }
                if let Some(id) = r.busy(self.provided) {
                    busy.push(id);
                    return false;
                }
                !r.sqe.multishot()
                    || r.error.is_some()
                    || pass.budget != 0 && r.sequence > pass.cutoff
            });
            self.provided.contend(busy);
            if let Some(i) = index {
                return self.pending.remove(i);
            }
            if pass.cutoff == 0 || pass.budget == 0 {
                return None;
            }
            pass.cutoff = 0;
            self.queue.multishot_cursor = 0;
        }
    }

    pub fn next(
        &mut self,
        pass: &mut Pass,
        layout: Layout,
        memory: &impl RingMemory,
        clock: &impl Clock<Instant = R::Instant>,
        retired: &mut Vec<R>,
    ) -> Step<R> {
        while let Some(mut r) = self.candidate(pass) {
            if r.error.is_none() && self.queue.cancelled_link(r.entry()) {
                r.post(self.queue, Err(Errno(125)), 0, Some(false));
                pass.attempted.clear();
                return Step::Posted(Some(r));
            }
            let Some(result) = self.control(&mut r, clock, retired) else {
                self.running.insert(r.sequence, r.running());
                return Step::Issue(r);
            };
            if matches!(result, Err(Errno(11))) && r.error.is_none() {
                self.retry(pass, r);
                continue;
            }
            return Step::Posted(self.finish(pass, (layout, memory), clock, r, result, (0, false)));
        }
        Step::Idle
    }

    fn retry(&mut self, pass: &mut Pass, r: R) {
        pass.attempted.insert(r.sequence);
        self.pending.push_back(r);
    }

    /// None from the issuer requests a checkpoint. EAGAIN parks an
    /// interruptible operation unless its transport requested NOWAIT.
    #[must_use]
    pub fn resume(
        &mut self,
        pass: &mut Pass,
        ring: (Layout, &impl RingMemory),
        clock: &impl Clock<Instant = R::Instant>,
        r: R,
        result: Option<Outcome>,
        flags: u32,
    ) -> (bool, Option<R>) {
        let issued = self
            .running
            .remove(&r.sequence)
            .expect("issued ring request");
        let terminal = match result {
            Some(Err(Errno(11))) if r.error.is_none() && !r.nowait() => None,
            other => other,
        };
        let outcome = match terminal {
            Some(actual) => actual,
            None if issued.exiting => Err(Errno(125)),
            None => {
                self.retry(pass, r);
                return (false, None);
            }
        };
        (
            true,
            self.finish(pass, ring, clock, r, outcome, (flags, issued.exiting)),
        )
    }

    fn finish(
        &mut self,
        pass: &mut Pass,
        (layout, memory): (Layout, &impl RingMemory),
        clock: &impl Clock<Instant = R::Instant>,
        mut r: R,
        result: Outcome,
        (flags, exiting): (u32, bool),
    ) -> Option<R> {
        let (value, success) = result.unwrap_or_else(|e| (-(e.0 as i32), false));
        r.shots = r.shots.saturating_add(1);
        let more = !exiting
            && r.error.is_none()
            && r.sqe.more(value, r.shots)
            && self.queue.shot_fits(layout, memory);
        if r.error.is_none() {
            if let Some(event) = self.eventfd {
                event.issued(self.queue, &r.sqe);
            }
        }
        r.post(
            self.queue,
            Ok(value),
            flags | if more { 2 } else { 0 },
            (!more).then_some(success),
        );
        pass.attempted.clear();
        if !more {
            return Some(r);
        }
        pass.budget -= 1;
        self.queue.multishot_cursor = r.sequence;
        if r.sqe.opcode() == 11 {
            r.deadline = r.timeout_duration.and_then(|d| clock.after(clock.now(), d));
        }
        self.pending.push_back(r);
        None
    }

    /// Remove a set in one traversal. Preserve surviving SQ order and the
    /// original allocation even for a full ring of cancelled requests.
    fn remove(&mut self, retired: &mut Vec<R>, mut matches: impl FnMut(&R) -> bool) -> usize {
        let start = retired.len();
        for _ in 0..self.pending.len() {
            let mut r = self.pending.pop_front().unwrap();
            if matches(&r) {
                r.post(self.queue, Err(Errno(125)), 0, Some(false));
                retired.push(r);
            } else {
                self.pending.push_back(r);
            }
        }
        retired.len() - start
    }
    pub fn cancel_task(&mut self, owner: u64, task: u32, retired: &mut Vec<R>) -> usize {
        for issue in self.running.values_mut() {
            if issue.owner == owner && issue.task == task {
                issue.exiting = true;
            }
        }
        self.remove(retired, |r| r.owner == owner && r.task == task)
    }
    fn cancel(&mut self, r: &R, retired: &mut Vec<R>) -> Outcome {
        let cancel = Cancel::decode(&r.sqe, r.key())?;
        if cancel.all() {
            let count = self.remove(retired, |p| {
                p.sequence < r.sequence && cancel.matches(&p.running())
            });
            return Ok((count as i32, true));
        }
        if let Some(i) = self
            .pending
            .iter()
            .position(|p| p.sequence < r.sequence && cancel.matches(&p.running()))
        {
            let mut target = self.pending.remove(i).unwrap();
            target.post(self.queue, Err(Errno(125)), 0, Some(false));
            retired.push(target);
            return Ok((0, true));
        }
        if self.running.values().any(|p| cancel.matches(p)) {
            Err(Errno(114))
        } else {
            Err(Errno(2))
        }
    }

    fn control(
        &mut self,
        r: &mut R,
        clock: &impl Clock<Instant = R::Instant>,
        retired: &mut Vec<R>,
    ) -> Option<Outcome> {
        if let Some(e) = r.error {
            return Some(Err(e));
        }
        if r.import_pending {
            return None;
        }
        let s = &r.sqe;
        Some(match s.opcode() {
            0 if s.op_flags() == 0 => Ok((0, true)),
            0 => Err(Errno(22)),
            31 | 32 => self.provided.manage(s).map(|n| (n, true)),
            11 | 15 => self.timer(r, clock, retired),
            7 if s.length() != 0 => self.update_poll(r),
            12 if s.op_flags() & 2 != 0 => self.update_timer(r, clock),
            7 | 12 | 14 => self.cancel(r, retired),
            _ => return None,
        })
    }
    fn target(&mut self, r: &R, op: u8) -> Result<&mut R> {
        self.pending
            .iter_mut()
            .find(|p| {
                p.sequence < r.sequence
                    && p.sqe.opcode() == op
                    && p.sqe.user_data() == r.sqe.address()
            })
            .ok_or(Errno(2))
    }
    fn update_poll(&mut self, r: &R) -> Outcome {
        let s = &r.sqe;
        let flags = s.op_flags();
        if s.length() & 2 != 0 && flags & !crate::poll_mask::SUPPORTED != 0 {
            return Err(Errno(22));
        }
        let target = self.target(r, 6)?;
        if s.length() & 2 != 0 {
            target.sqe.0[28..32].copy_from_slice(&flags.to_le_bytes());
        }
        if s.length() & 4 != 0 {
            target.sqe.0[32..40].copy_from_slice(&s.offset().to_le_bytes());
        }
        target.poll_ready = 0;
        target.poll_epoch = [0; 2];
        Ok((0, true))
    }
    fn update_timer(&mut self, r: &R, clock: &impl Clock<Instant = R::Instant>) -> Outcome {
        let flags = r.sqe.op_flags();
        let link = flags & 16 != 0;
        let target = self.target(r, if link { 15 } else { 11 })?;
        let duration = r.timeout_duration.ok_or(Errno(22))?;
        let now = clock.now();
        let old = target.sqe.op_flags();
        let deadline = if flags & 1 == 0 {
            clock.after(now, duration)
        } else if old & 8 != 0 {
            clock.after(now, duration.saturating_sub(clock.realtime(now)?))
        } else {
            r.deadline
        }
        .ok_or(Errno(22))?;
        target.deadline = Some(deadline);
        target.timeout_count = None;
        target.timeout_duration = Some(duration);
        target.sqe.0[28..32].copy_from_slice(&((old & !1) | (flags & 1)).to_le_bytes());
        if !link && !target.sqe.multishot() {
            target.sqe.0[8..16].fill(0);
        }
        target.started = true;
        Ok((0, true))
    }
    fn timer(
        &mut self,
        r: &mut R,
        clock: &impl Clock<Instant = R::Instant>,
        retired: &mut Vec<R>,
    ) -> Outcome {
        let linked = r.sqe.opcode() == 15;
        if let Some(id) = r.timeout_target {
            if let Some(&success) = self.queue.completed.get(&id) {
                return Ok((-125, success));
            }
            if !r.started
                && !self.running.contains_key(&id)
                && !self.pending.iter().any(|p| p.sequence == id && p.started)
            {
                return Err(Errno(11));
            }
        }
        if !r.started {
            if r.sqe.op_flags() & 1 == 0 {
                r.deadline = clock.after(clock.now(), r.timeout_duration.ok_or(Errno(22))?);
                if r.deadline.is_none() {
                    return Err(Errno(22));
                }
            }
            if !linked && !r.sqe.multishot() && r.sqe.timeout_offset() != 0 {
                r.timeout_count = Some(
                    self.queue
                        .completion_count
                        .saturating_add(r.sqe.timeout_offset().into()),
                );
            }
            r.started = true;
        }
        if r.timeout_count
            .is_some_and(|n| self.queue.completion_count >= n)
        {
            return Ok((0, true));
        }
        if !r.deadline.is_some_and(|d| clock.now() >= d) {
            return Err(Errno(11));
        }
        if let Some(id) = r.timeout_target {
            self.remove(retired, |p| p.sequence == id);
        }
        // ETIME_SUCCESS changes link propagation, not the CQE result.
        Ok((-62, r.sqe.op_flags() & 32 != 0))
    }
}
