// SPDX-License-Identifier: GPL-3.0-or-later
//! Process-group and session IDs publish as one word. The family transaction
//! supplies namespace translation, the original process and group membership.
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[derive(Default)]
pub struct Ids(AtomicU64);
impl Ids {
    pub fn get(&self) -> (u32, u32) {
        let ids = self.0.load(Relaxed);
        (ids as u32, (ids >> 32) as u32)
    }
    pub fn set(&self, group: u32, session: u32) {
        self.0.store(group as u64 | (session as u64) << 32, Relaxed);
    }
    pub fn set_group(&self, group: u32) {
        let _ = self.0.try_update(Relaxed, Relaxed, |ids| {
            Some((ids & !(u32::MAX as u64)) | group as u64)
        });
    }
    pub fn set_session(&self, session: u32) {
        let _ = self.0.try_update(Relaxed, Relaxed, |ids| {
            Some((ids & u32::MAX as u64) | (session as u64) << 32)
        });
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Change {
    pub target: u32,
    caller: u32,
    // None means setsid, Some(0) means use the target's process ID.
    pgid: Option<u32>,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Membership {
    pub group: u32,
    pub session: u32,
    pub detach_terminal: bool,
}
impl Change {
    pub fn set_session(caller: u32) -> Self {
        Self {
            target: caller,
            caller,
            pgid: None,
        }
    }
    pub fn set_group(
        caller: u32,
        pid: u32,
        pgid: u32,
        global: impl FnOnce(u32) -> Option<u32>,
    ) -> Result<Self, u32> {
        if pgid > i32::MAX as u32 {
            return Err(22);
        }
        let target = if pid == 0 {
            caller
        } else {
            global(pid).ok_or(3u32)?
        };
        Ok(Self {
            target,
            caller,
            pgid: Some(pgid),
        })
    }
    /// Check parentage, session and exec in order before looking up the
    /// requested group. setsid checks for a conflicting group in any session.
    pub fn resolve(
        &self,
        caller_ids: (u32, u32),
        parent: u32,
        target_session: u32,
        execed: bool,
        global: impl FnOnce(u32) -> Option<u32>,
        exists: impl FnOnce(u32, Option<u32>) -> bool,
    ) -> Result<Membership, u32> {
        let (current, session) = caller_ids;
        let Some(pgid) = self.pgid else {
            if current == self.target || exists(self.target, None) {
                return Err(1);
            }
            return Ok(Membership {
                group: self.target,
                session: self.target,
                detach_terminal: true,
            });
        };
        if self.target != self.caller {
            if parent != self.caller {
                return Err(3);
            }
            if target_session != session {
                return Err(1);
            }
            if execed {
                return Err(13);
            }
        }
        let group = if pgid == 0 {
            self.target
        } else {
            global(pgid).ok_or(1u32)?
        };
        if target_session != session
            || self.target == session
            || group != self.target && group != current && !exists(group, Some(session))
        {
            return Err(1);
        }
        Ok(Membership {
            group,
            session,
            detach_terminal: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parentage_then_session_then_exec_precede_group_lookup() {
        let change = Change::set_group(10, 11, 99, Some).unwrap();
        for (parent, session, error) in [(9, 3, 3), (10, 3, 1), (10, 2, 13)] {
            assert_eq!(
                change.resolve(
                    (10, 2),
                    parent,
                    session,
                    true,
                    |_| unreachable!(),
                    |_, _| unreachable!()
                ),
                Err(error)
            );
        }
        assert_eq!(
            Change::set_group(10, 99, u32::MAX, |_| unreachable!()),
            Err(22)
        );
        assert_eq!(Change::set_group(10, 99, 0, |_| None), Err(3));
        assert_eq!(
            change.resolve((10, 2), 10, 2, false, |_| None, |_, _| unreachable!()),
            Err(1)
        );
    }

    #[test]
    fn group_creation_join_and_session_leadership_use_global_ids() {
        let caller = 101;
        let child = 102;
        let ids = Ids::default();
        ids.set(100, 100);
        let create = Change::set_group(caller, 2, 0, |id| Some(id + 100)).unwrap();
        assert_eq!(create.target, child);
        let next = create
            .resolve(
                ids.get(),
                caller,
                100,
                false,
                |_| unreachable!(),
                |_, _| unreachable!(),
            )
            .unwrap();
        assert_eq!(
            (next.group, next.session, next.detach_terminal),
            (child, 100, false)
        );
        let join = Change::set_group(caller, 2, 3, |id| Some(id + 100)).unwrap();
        for present in [true, false] {
            let result = join.resolve(
                ids.get(),
                caller,
                100,
                false,
                |id| Some(id + 100),
                |id, sid| {
                    assert_eq!((id, sid), (103, Some(100)));
                    present
                },
            );
            assert_eq!(
                result.map(|m| m.group),
                if present { Ok(103) } else { Err(1) }
            );
        }
        let session = Change::set_session(caller);
        let new = session
            .resolve(
                ids.get(),
                0,
                100,
                false,
                |_| unreachable!(),
                |id, sid| {
                    assert_eq!((id, sid), (caller, None));
                    false
                },
            )
            .unwrap();
        assert!(new.detach_terminal);
        ids.set(new.group, new.session);
        assert_eq!(ids.get(), (caller, caller));
        assert_eq!(
            session.resolve(
                ids.get(),
                0,
                caller,
                false,
                |_| unreachable!(),
                |_, _| unreachable!()
            ),
            Err(1)
        );
        let own = Change::set_group(caller, 0, 0, |_| unreachable!()).unwrap();
        assert_eq!(
            own.resolve(
                ids.get(),
                0,
                caller,
                false,
                |_| unreachable!(),
                |_, _| unreachable!()
            ),
            Err(1)
        );
        ids.set_group(103);
        assert_eq!(ids.get(), (103, caller));
        ids.set_session(104);
        assert_eq!(ids.get(), (103, 104));
    }
}

/// A reader must not combine the stopped bit of one event with the next
/// event's generation. The group transaction serializes all writers.
/// A nonzero generation is a permit to run through that one stop only.
#[derive(Default)]
pub struct Stops(AtomicU64);
impl Stops {
    const STOPPED: u64 = 1 << 63;
    pub fn generation(&self) -> u64 {
        self.0.load(Relaxed) & !Self::STOPPED
    }
    pub fn current(&self) -> Option<u64> {
        let value = self.0.load(Relaxed);
        (value & Self::STOPPED != 0).then_some(value & !Self::STOPPED)
    }
    /// Called only for the first accepted stop of a group, under the
    /// membership lock. Zero is reserved for a task without a run permit.
    pub fn begin(&self) {
        let next = ((self.generation() + 1) & !Self::STOPPED).max(1);
        self.0.store(Self::STOPPED | next, Relaxed);
    }
    pub fn resume(&self) {
        self.0.store(self.generation(), Relaxed);
    }
}

#[cfg(test)]
mod stop_tests {
    use super::*;
    #[test]
    fn a_continue_preserves_the_observed_generation_and_wrap_skips_zero() {
        let stops = Stops::default();
        assert_eq!(stops.current(), None);
        assert_eq!(stops.generation(), 0);
        stops.begin();
        assert_eq!(stops.current(), Some(1));
        stops.resume();
        assert_eq!(stops.generation(), 1);
        assert_eq!(stops.current(), None);
        stops.begin();
        assert_eq!(stops.current(), Some(2));
        stops.resume();
        stops.0.store(Stops::STOPPED - 1, Relaxed);
        stops.begin();
        assert_eq!(stops.current(), Some(1));
    }
}
