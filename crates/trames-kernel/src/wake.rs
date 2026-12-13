// SPDX-License-Identifier: GPL-3.0-or-later
//! Idle-slot wake selection. The caller publishes sleep, plans a wake, and
//! withdraws those sleep registrations under the same scheduler guard.
mod binding;
pub mod idle;
use crate::placement::cover;
pub use binding::Binding;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub struct Capacity {
    pub active: u64,
    pub running: u64,
    pub sleeping: u64,
    /// Executors completing work outside the queue, excluding the event waiter.
    pub completing: usize,
    pub waiting_for_events: bool,
}

#[derive(Default)]
pub struct Demand {
    pub maintenance_due: bool,
    pub earlier_sleep: bool,
    pub earlier_event: bool,
    pub external: bool,
    pub idle_probe: bool,
}

#[derive(Default, Debug, PartialEq, Eq)]
#[must_use]
pub struct Plan {
    pub slots: u64,
    pub interrupt_wait: bool,
}

impl Capacity {
    /// A signalled executor counts as idle until it claims a job. It also
    /// handles maintenance. Read event and timer hints only if they can
    /// change a wake decision. Never consume work from the hint callback.
    pub fn plan(
        &self,
        stopped: bool,
        ready: impl ExactSizeIterator<Item = (u64, usize)>,
        hints: impl FnOnce() -> Demand,
    ) -> Plan {
        if stopped {
            return Plan {
                slots: self.sleeping,
                interrupt_wait: self.waiting_for_events,
            };
        }
        let coverage = cover(ready, self.sleeping, 0);
        let mut result = Plan {
            slots: coverage.assigned,
            interrupt_wait: self.waiting_for_events && coverage.unmatched,
        };
        if result.slots != 0
            || (self.sleeping == 0 && (!self.waiting_for_events || result.interrupt_wait))
        {
            return result;
        }
        let available = (self.active & !self.running & !self.sleeping).count_ones() as usize;
        if available > self.completing + usize::from(self.waiting_for_events) {
            return result;
        }
        let demand = hints();
        if self.sleeping != 0
            && (demand.maintenance_due
                || demand.earlier_sleep
                || demand.external && !self.waiting_for_events
                || demand.idle_probe)
        {
            result.slots = self.sleeping.isolate_lowest_one();
        } else if self.waiting_for_events && (demand.maintenance_due || demand.earlier_event) {
            result.interrupt_wait = true;
        }
        result
    }
}

/// A hint shared by cooperative execution and physical preemption. No work
/// or guest data is published by this election. The queue owns the work.
pub struct Maintenance(AtomicU64);

impl Default for Maintenance {
    fn default() -> Self {
        Self(AtomicU64::new(u64::MAX))
    }
}

impl Maintenance {
    pub fn elect(&self, slot: usize) -> usize {
        match self
            .0
            .compare_exchange(u64::MAX, slot as u64, Relaxed, Relaxed)
        {
            Ok(_) => slot,
            Err(existing) => existing as usize,
        }
    }
    pub fn clear(&self) {
        self.0.store(u64::MAX, Relaxed);
    }
    pub fn owner(&self) -> Option<usize> {
        let slot = self.0.load(Relaxed);
        (slot != u64::MAX).then_some(slot as usize)
    }
}

#[cfg(test)]
mod tests;
