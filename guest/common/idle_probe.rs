// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-CPU diagnostic counters. Counter ticks include hardware delays and
//! time descheduled by the host. They are not guest kernel CPU time.
use super::{stack_top, time, IdleReason};
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(super) struct Idle {
    count: [AtomicU64; 4],
    ticks: [AtomicU64; 4],
    queue_ready: AtomicU64,
    polls: AtomicU64,
    poll_ticks: AtomicU64,
    ipi: AtomicU64,
    merged: AtomicU64,
}

impl Idle {
    pub(super) const fn new() -> Self {
        Self {
            count: [const { AtomicU64::new(0) }; 4],
            ticks: [const { AtomicU64::new(0) }; 4],
            queue_ready: AtomicU64::new(0),
            polls: AtomicU64::new(0),
            poll_ticks: AtomicU64::new(0),
            ipi: AtomicU64::new(0),
            merged: AtomicU64::new(0),
        }
    }

    pub(super) fn interrupt(&self, merged: bool) {
        let counter = if merged { &self.merged } else { &self.ipi };
        counter.fetch_add(1, Relaxed);
    }

    pub(super) fn poll(&self, start: u64) -> Poll<'_> {
        Poll(self, start)
    }

    pub(super) fn slept(&self, reason: IdleReason, start: u64) {
        let elapsed = time::counter().saturating_sub(start);
        let index = match reason {
            IdleReason::Executor => 0,
            IdleReason::Control => 1,
            IdleReason::Resource => 2,
            IdleReason::Queue { ready, .. } => {
                if ready != 0 {
                    self.queue_ready.fetch_add(1, Relaxed);
                }
                3
            }
        };
        self.count[index].fetch_add(1, Relaxed);
        self.ticks[index].fetch_add(elapsed, Relaxed);
    }

    pub(super) fn report(&self) {
        let fields = [
            0x5452414d49445031,
            time::frequency(),
            self.count[0].load(Relaxed),
            self.count[1].load(Relaxed),
            self.count[2].load(Relaxed),
            self.count[3].load(Relaxed),
            self.ticks[0].load(Relaxed),
            self.ticks[1].load(Relaxed),
            self.ticks[2].load(Relaxed),
            self.ticks[3].load(Relaxed),
            self.queue_ready.load(Relaxed),
            self.polls.load(Relaxed),
            self.poll_ticks.load(Relaxed),
            self.ipi.load(Relaxed),
            self.merged.load(Relaxed),
        ];
        // SAFETY: the owning CPU writes its private, permanently mapped report
        // page at retirement. Words 0..5 hold totals and 8..20 the live trace.
        let base = stack_top() + 8192 + 20 * 8;
        unsafe { (base as *mut [u64; 15]).write_volatile(fields) };
    }
}

pub(super) struct Poll<'a>(&'a Idle, u64);
impl Drop for Poll<'_> {
    fn drop(&mut self) {
        let elapsed = time::counter().saturating_sub(self.1);
        self.0.polls.fetch_add(1, Relaxed);
        self.0.poll_ticks.fetch_add(elapsed, Relaxed);
    }
}
