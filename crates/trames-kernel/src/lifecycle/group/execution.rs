// SPDX-License-Identifier: GPL-3.0-or-later
//! One execution slot on the original thread. The member directory can
//! change its numeric key without moving this state or its subscribers.
//! Group transitions may pin a target under this gate, never the reverse.
//! No executor, waiter, allocator or destructor runs inside the gate.
use alloc::sync::Arc;
use trames_shared::state::Slot;

#[derive(PartialEq)]
enum Membership {
    New,
    Live,
    Detached,
}
struct State<W, I> {
    membership: Membership,
    running: bool,
    held: bool,
    killed: bool,
    interrupt: Option<I>,
    departure: Option<Arc<W>>,
}
pub struct Execution<W, I>(Slot<State<W, I>>);
impl<W, I> Default for Execution<W, I> {
    fn default() -> Self {
        Self(Slot::new(State {
            membership: Membership::New,
            running: false,
            held: false,
            killed: false,
            interrupt: None,
            departure: None,
        }))
    }
}
#[must_use]
pub struct Release<W, I> {
    pub interrupt: Option<I>,
    pub migration: Option<Arc<W>>,
}
pub struct Binding<I> {
    pub previous: Option<I>,
    pub pending: Option<I>,
}
pub struct Migration<W, I> {
    pub wait: Option<Arc<W>>,
    pub target: Option<I>,
}
impl<W, I> State<W, I> {
    fn release(&mut self) -> Release<W, I> {
        self.running = false;
        Release {
            interrupt: self.interrupt.take(),
            migration: self.departure.take(),
        }
    }
}
impl<W, I: Clone> Execution<W, I> {
    pub(super) fn attach(&self, killed: bool, held: bool) -> bool {
        self.0.with(|s| {
            if s.membership != Membership::New {
                return false;
            }
            s.held = held;
            s.killed = killed;
            s.membership = Membership::Live;
            true
        })
    }
    pub(super) fn detach(&self) -> Release<W, I> {
        self.0.with(|s| {
            s.membership = Membership::Detached;
            s.held = false;
            s.release()
        })
    }
    pub(super) fn kill(&self) {
        self.0.with(|s| s.killed = true);
    }
    /// The first entry may need to establish membership. Only the group
    /// transaction can do that. A displaced original cannot be readmitted.
    pub fn enter(&self, interrupt: Option<I>) -> Result<Option<I>, Option<I>> {
        self.0.with(|s| {
            if s.membership != Membership::Live {
                return Err(interrupt);
            }
            assert!(!s.running, "one executor per original task");
            s.running = true;
            s.interrupt = interrupt;
            Ok(if s.killed { s.interrupt.clone() } else { None })
        })
    }
    pub fn bind_interrupt(&self, interrupt: I) -> Result<Binding<I>, I> {
        self.0.with(|s| {
            if !s.running {
                return Err(interrupt);
            }
            let pending = (s.killed || s.departure.is_some()).then(|| interrupt.clone());
            Ok(Binding {
                previous: s.interrupt.replace(interrupt),
                pending,
            })
        })
    }
    /// All callers changing the mask of one running lease wait for exactly
    /// the same event. They subscribe and cancel independently on that event.
    /// Prepare a completion only if one is missing, rechecking the *current*
    /// lease before publishing the mask. The callback is a single atomic edit.
    pub fn migrate(
        &self,
        publish: impl FnOnce() -> bool,
        prepare: impl FnOnce() -> Arc<W>,
    ) -> Option<Migration<W, I>> {
        let mut publish = Some(publish);
        let mut update = |s: &mut State<W, I>, candidate: Option<&Arc<W>>| {
            if !publish.take().unwrap()() {
                return None;
            }
            let wait = s.running.then(|| {
                s.departure
                    .get_or_insert_with(|| candidate.unwrap().clone())
                    .clone()
            });
            Some(Migration {
                wait,
                target: s.interrupt.clone(),
            })
        };
        if let Some(done) = self
            .0
            .with(|s| (!s.running || s.departure.is_some()).then(|| update(s, None)))
        {
            return done;
        }
        let candidate = prepare();
        self.0.with(|s| update(s, Some(&candidate)))
    }
    pub fn interrupt_target(&self) -> Option<I> {
        self.0.with(|s| s.interrupt.clone())
    }
    pub fn quiescent(&self) -> bool {
        self.0.with(|s| !s.running && !s.held)
    }
    /// A first publication must establish the member and its hold together.
    pub fn hold(&self, held: bool) -> bool {
        self.0.with(|s| match s.membership {
            Membership::New => false,
            Membership::Detached => true,
            Membership::Live => {
                s.held = held;
                true
            }
        })
    }
    pub fn finish(&self, held: Option<bool>) -> Option<Release<W, I>> {
        self.0.with(|s| {
            if !s.running {
                return None;
            }
            if let Some(held) = held {
                s.held = held;
            }
            Some(s.release())
        })
    }
}
