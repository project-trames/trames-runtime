// SPDX-License-Identifier: GPL-3.0-or-later
//! Mapping rendezvous for the original execution and its checkpoint owner.
//! Serialize each step with the record's own guard. Release retired views,
//! wake actors and commit waits only after releasing that guard.
use core::mem;

enum View<T> {
    Original(T),
    Empty,
    Prepared(T),
}

#[derive(PartialEq, Eq)]
enum Phase {
    Waiting,
    Released,
    Aborted,
}

pub struct Handoff<T> {
    view: View<T>,
    phase: Phase,
}

#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub enum Step<T> {
    /// Register under the same guard before the scheduler commits sleep.
    Wait,
    /// Resume the original CPU with this replacement.
    Resume(T),
    /// The CPU must exit. Drop any remaining old view outside the guard.
    Return(Option<T>),
}

impl<T> Handoff<T> {
    pub fn new(original: T) -> Self {
        Self {
            view: View::Original(original),
            phase: Phase::Waiting,
        }
    }

    /// The checkpoint may retry after a resource wait. Retire at most once.
    #[must_use]
    pub fn retire(&mut self) -> Option<T> {
        if !matches!(self.view, View::Original(_)) {
            return None;
        }
        let View::Original(old) = mem::replace(&mut self.view, View::Empty) else {
            unreachable!()
        };
        Some(old)
    }

    /// The original job still needs its replacement after an aborted wait.
    pub fn prepare(&mut self, next: T) {
        assert!(matches!(self.view, View::Empty) && self.phase != Phase::Released);
        self.view = View::Prepared(next);
    }

    pub fn aborted(&self) -> bool {
        self.phase == Phase::Aborted
    }

    /// Abort may precede waiting, retirement, or preparation. No view drops.
    pub fn abort(&mut self) {
        self.phase = Phase::Aborted;
    }

    /// Publish before waking. Abort leaves a replacement in the record,
    /// even if the scheduler has already observed the CPU returning.
    #[must_use]
    pub fn release(&mut self) -> Option<T> {
        if self.aborted() {
            return self.retire();
        }
        assert!(matches!(self.view, View::Prepared(_)));
        self.phase = Phase::Released;
        None
    }

    fn take_next(&mut self) -> Option<T> {
        if !matches!(self.view, View::Prepared(_)) {
            return None;
        }
        let View::Prepared(next) = mem::replace(&mut self.view, View::Empty) else {
            unreachable!()
        };
        Some(next)
    }

    /// Only the returning job, never the aborted CPU, can take this view.
    pub fn returned(&mut self) -> Option<T> {
        assert!(self.aborted());
        self.take_next()
    }

    pub fn step(&mut self) -> Step<T> {
        match self.phase {
            Phase::Waiting => Step::Wait,
            Phase::Aborted => Step::Return(self.retire()),
            Phase::Released => Step::Resume(self.take_next().expect("one resume per execution")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::boxed::Box;

    #[test]
    fn resume_requires_publication_even_if_replacement_is_prepared() {
        let mut h = Handoff::new(Box::new(1));
        assert_eq!(h.step(), Step::Wait);
        assert_eq!(h.retire().as_deref(), Some(&1));
        assert_eq!(h.retire(), None);
        let next = Box::new(2);
        let address = &*next as *const _;
        h.prepare(next);
        assert_eq!(h.step(), Step::Wait);
        assert_eq!(h.release(), None);
        let Step::Resume(view) = h.step() else {
            panic!("resume");
        };
        assert!(core::ptr::eq(&*view, address));
    }

    #[test]
    fn cancellation_without_a_replacement_retires_original_once() {
        for cpu_first in [true, false] {
            let mut h = Handoff::new(1);
            h.abort();
            h.abort();
            if cpu_first {
                assert_eq!(h.step(), Step::Return(Some(1)));
                assert_eq!(h.release(), None);
            } else {
                assert_eq!(h.release(), Some(1));
                assert_eq!(h.step(), Step::Return(None));
            }
            assert_eq!(h.returned(), None);
            assert_eq!(h.retire(), None);
        }
    }

    #[test]
    fn aborted_replacement_belongs_only_to_the_original_job() {
        // Checkpoint retirement, preparation and wake (R P W) interleave
        // with abort, CPU step and job collection (A S J). The scheduler
        // aborts before wake and hands off to the job after preparation.
        for order in [
            "RPAWSJ", "RPASWJ", "RPASJW", "RAPWSJ", "RAPSWJ", "RAPSJW", "RASPWJ", "RASPJW",
            "ARPWSJ", "ARPSWJ", "ARPSJW", "ARSPWJ", "ARSPJW", "ASRPWJ", "ASRPJW",
        ] {
            let mut h = Handoff::new(1);
            let mut retired = 0;
            for action in order.bytes() {
                let old = match action {
                    b'R' => h.retire(),
                    b'P' => {
                        h.prepare(2);
                        None
                    }
                    b'W' => h.release(),
                    b'A' => {
                        h.abort();
                        None
                    }
                    b'S' => {
                        let Step::Return(old) = h.step() else {
                            panic!("{order}");
                        };
                        old
                    }
                    b'J' => {
                        assert_eq!(h.returned(), Some(2), "{order}");
                        None
                    }
                    _ => unreachable!(),
                };
                if let Some(view) = old {
                    assert_eq!(view, 1, "{order}");
                    retired += 1;
                }
            }
            assert_eq!(retired, 1, "{order}");
            assert_eq!(h.returned(), None);
            assert_eq!(h.release(), None);
        }
    }
}
