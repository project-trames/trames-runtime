// SPDX-License-Identifier: GPL-3.0-or-later
//! The caller holds its queue guard for each observation. A native service
//! check may run unlocked, so work that appeared and disappeared between
//! observations must still invalidate the earlier probe.

#[derive(Default)]
pub struct Idle {
    generation: u64,
    announced: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Retry,
    Sleep,
    Deadlocked,
}

impl Idle {
    pub fn invalidate(&mut self) {
        self.announced = false;
    }

    pub fn announced(&self) -> bool {
        self.announced
    }

    pub fn begin(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.announced = true;
        self.generation
    }

    pub fn decide(&self, observed: u64, native: bool, quiet: impl FnOnce() -> bool) -> Decision {
        if !self.announced || self.generation != observed || !quiet() {
            Decision::Retry
        } else if native {
            Decision::Sleep
        } else {
            Decision::Deadlocked
        }
    }
}

/// Ready sources that can make progress without dispatching a user task.
/// Use the same priority and lazy checks for wake hints and actual service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    Host,
    Layouts,
    Retirement,
    Futex,
    Proc,
    Reclaim,
}

impl Service {
    pub fn next(mut ready: impl FnMut(Self) -> bool) -> Option<Self> {
        [
            Self::Host,
            Self::Layouts,
            Self::Retirement,
            Self::Futex,
            Self::Proc,
            Self::Reclaim,
        ]
        .into_iter()
        .find(|&op| ready(op))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_observations_cannot_decide_idle_even_after_reparking() {
        let mut idle = Idle::default();
        let first = idle.begin();
        idle.invalidate();
        assert_eq!(idle.decide(first, false, || panic!()), Decision::Retry);
        let second = idle.begin();
        assert_eq!(idle.decide(first, true, || panic!()), Decision::Retry);
        assert_eq!(idle.decide(second, false, || false), Decision::Retry);
        assert_eq!(idle.decide(second, true, || true), Decision::Sleep);
        assert_eq!(idle.decide(second, false, || true), Decision::Deadlocked);
    }

    #[test]
    fn earlier_service_wins_without_sampling_later_producers() {
        let mut reads = 0;
        let next = Service::next(|op| {
            reads += 1;
            matches!(op, Service::Retirement | Service::Reclaim)
        });
        assert_eq!(next, Some(Service::Retirement));
        assert_eq!(reads, 3);
        assert_eq!(Service::next(|_| false), None);
    }
}
