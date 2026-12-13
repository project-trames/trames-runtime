// SPDX-License-Identifier: GPL-3.0-or-later
//! The debugger and natural parent have distinct wait records. Adoption
//! may change how the natural parent receives an already deferred exit.
use super::Record;
use alloc::{boxed::Box, sync::Arc};

type Policy = Option<(bool, u64)>;
type Exit = (i32, Policy);

pub struct Observation<T> {
    wait: Arc<T>,
    deferred: Option<Exit>,
}

impl<T> Observation<T> {
    pub fn new(wait: Arc<T>) -> Self {
        Self {
            wait,
            deferred: None,
        }
    }
    pub fn exited(&self) -> bool {
        self.deferred.is_some()
    }

    /// Only the original exit is forwarded to the debugger. An adoption
    /// updates policy without replacing the first exit status.
    pub fn forward(&mut self, status: Option<i32>, parent: Policy) -> Option<(Arc<T>, i32)> {
        if let Some((_, policy)) = &mut self.deferred {
            if status.is_none() {
                *policy = parent;
            }
            return None;
        }
        let status = status?;
        self.deferred = Some((status, parent));
        Some((self.wait.clone(), status))
    }

    /// A late acknowledgment must not detach a subsequent debugger.
    pub fn acknowledge(slot: &mut Option<Box<Self>>, wait: &Arc<T>) -> Option<Exit> {
        if !slot.as_ref().is_some_and(|o| Arc::ptr_eq(&o.wait, wait)) {
            return None;
        }
        slot.take().unwrap().deferred
    }
}

impl Record {
    pub fn detach_trace(&mut self) -> bool {
        self.trap = None;
        self.traced_by_parent = false;
        if self.observer_only {
            self.reaped = true;
        }
        self.observer_only
    }

    /// Only the natural parent's unreaped zombies belong to this sweep.
    pub fn reap_on_namespace_exit(&mut self) -> bool {
        if self.observer_only || self.reaped || !self.exited {
            return false;
        }
        self.reaped = true;
        self.event = None;
        true
    }
}

/// A single registration lives inline. Additional registrations share a
/// flat buffer, so neither delivery nor cancellation recurses on the stack.
#[derive(Default)]
pub enum Batch<T> {
    #[default]
    Empty,
    One(T),
    Many(alloc::vec::Vec<T>),
}
impl<T> Batch<T> {
    pub fn append(&mut self, item: T) {
        match self {
            Self::Empty => *self = Self::One(item),
            Self::One(_) => {
                let Self::One(first) = core::mem::take(self) else {
                    unreachable!()
                };
                *self = Self::Many(alloc::vec![first, item]);
            }
            Self::Many(all) => all.push(item),
        }
    }
    pub fn take(&mut self) -> Option<Self> {
        match core::mem::take(self) {
            Self::Empty => None,
            batch => Some(batch),
        }
    }
    pub fn drain(self, mut apply: impl FnMut(T)) {
        match self {
            Self::Empty => (),
            Self::One(first) => apply(first),
            Self::Many(all) => all.into_iter().for_each(apply),
        }
    }
}

// Action order within a child's exit notice is retirement, then pidfd publication.
type Actions<R, T> = (Option<R>, Option<(T, bool)>);
pub type Completion<R, T> = Batch<Actions<R, T>>;
impl<R, T> Batch<Actions<R, T>> {
    pub fn push(&mut self, retire: Option<R>, publish: Option<(T, bool)>) {
        if retire.is_some() || publish.is_some() {
            self.append((retire, publish));
        }
    }

    /// Consume the detached actions once outside the structural guard.
    pub fn deliver(self, mut retire: impl FnMut(R), mut publish: impl FnMut(T, bool)) {
        self.drain(|(cleanup, target)| {
            if let Some(cleanup) = cleanup {
                retire(cleanup);
            }
            if let Some((target, reaped)) = target {
                publish(target, reaped);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_registrations_detach_once_in_original_order() {
        let mut batch = Batch::default();
        assert!(batch.take().is_none());
        batch.append(0);
        assert!(matches!(batch, Batch::One(0)));
        for id in 1..4096 {
            batch.append(id);
        }
        let mut next = 0;
        batch.take().unwrap().drain(|id| {
            assert_eq!(id, next);
            next += 1;
        });
        assert_eq!(next, 4096);
        assert!(batch.take().is_none());
    }
    #[test]
    fn deferred_exit_keeps_first_status_and_uses_latest_adoption() {
        let tracer = Arc::new(1);
        let mut slot = Some(Box::new(Observation::new(tracer.clone())));
        let o = slot.as_mut().unwrap();
        assert_eq!(o.forward(None, Some((false, 0))), None);
        assert!(!o.exited());
        let (target, status) = o.forward(Some(17), Some((false, 1))).unwrap();
        assert!(Arc::ptr_eq(&target, &tracer));
        assert_eq!(status, 17);
        assert!(o.exited());
        assert!(o.forward(Some(18), Some((true, 2))).is_none());
        assert!(o.forward(None, Some((true, 3))).is_none());
        assert!(Observation::acknowledge(&mut slot, &Arc::new(1)).is_none());
        assert_eq!(
            Observation::acknowledge(&mut slot, &tracer),
            Some((17, Some((true, 3))))
        );
        assert!(slot.is_none());
        assert!(Observation::acknowledge(&mut slot, &tracer).is_none());
    }
    #[test]
    fn detach_live_debugger_and_namespace_reap_are_independent() {
        let tracer = Arc::new(2);
        let mut slot = Some(Box::new(Observation::new(tracer.clone())));
        assert!(Observation::acknowledge(&mut slot, &tracer).is_none());
        assert!(slot.is_none());
        for observed in [false, true] {
            let mut record = Record {
                observer_only: observed,
                traced_by_parent: true,
                ..Default::default()
            };
            assert!(!record.reap_on_namespace_exit());
            record.finish(42, None);
            assert_eq!(record.reap_on_namespace_exit(), !observed);
            assert!(!record.reap_on_namespace_exit());
            assert_eq!(record.event, observed.then_some(42));
            assert_eq!(record.detach_trace(), observed);
            assert!(record.reaped);
        }
    }
    #[test]
    fn publication_follows_retirement_in_original_order() {
        use core::cell::RefCell;
        for count in 0..5 {
            let mut actions = Completion::Empty;
            let log = RefCell::new(alloc::vec::Vec::new());
            actions.push(None, None);
            for n in 0..count {
                actions.push(Some(n), Some((n, n % 2 != 0)));
            }
            actions.deliver(
                |n| log.borrow_mut().push((n, None)),
                |n, reaped| log.borrow_mut().push((n, Some(reaped))),
            );
            assert_eq!(
                log.into_inner(),
                (0..count)
                    .flat_map(|n| [(n, None), (n, Some(n % 2 != 0))])
                    .collect::<alloc::vec::Vec<_>>()
            );
        }
    }
}
