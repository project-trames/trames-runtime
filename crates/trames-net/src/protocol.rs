// SPDX-License-Identifier: GPL-3.0-or-later
//! Namespace-group protocol readiness, consumed by existing executors.
use crate::*;
use alloc::sync::Weak;
use trames_shared::{IoSignal, ProtocolTurn, Published};

#[derive(Default)]
pub(crate) struct Group {
    state: Published<Fabric>,
    pub changed: Arc<trames_shared::Readiness>,
}
impl Group {
    pub fn install(&self, candidate: Fabric) -> &Fabric {
        // A new fabric has only private packet storage. No device or route
        // is attached until its group has selected the winning allocation.
        drop(self.state.set(candidate));
        self.state.get().expect("published fabric")
    }
    pub fn installed(&self) -> Option<&Fabric> {
        self.state.get()
    }
    pub fn fabric(&self) -> Result<&Fabric> {
        match self.state.get() {
            Some(f) => Ok(f),
            None => Ok(self.install(Fabric::new()?)),
        }
    }
}
impl Drop for Group {
    fn drop(&mut self) {
        self.changed.notify_atomic();
    }
}
pub struct Driver {
    group: Weak<Group>,
    changed: Arc<trames_shared::Readiness>,
}
impl Driver {
    pub(crate) fn new(group: &Arc<Group>) -> Self {
        Self {
            group: Arc::downgrade(group),
            changed: group.changed.clone(),
        }
    }
    fn fabric(&self) -> Option<Fabric> {
        self.group.upgrade()?.state.get().cloned()
    }
}
impl trames_shared::Protocol for Driver {
    fn identity(&self) -> usize {
        self.group.as_ptr() as usize
    }
    fn alive(&self) -> bool {
        self.group.strong_count() != 0
    }
    fn changed(&self) -> Arc<trames_shared::Readiness> {
        self.changed.clone()
    }
    fn progress(&self, signal: &Arc<IoSignal>) -> trames_shared::io::Result<ProtocolTurn> {
        let Some(fabric) = self.fabric() else {
            return Ok(ProtocolTurn::Observed((vec![], None)));
        };
        let snapshot = match fabric.protocol_turn(signal) {
            Ok(snapshot) => snapshot,
            Err(binding) => return Ok(ProtocolTurn::Contended(binding)),
        };
        let mut sources = Vec::new();
        match snapshot.external {
            Some(LinkWait::Local(s)) => {
                sources.push(trames_shared::ProtocolSource::Local(s.ready.clone()))
            }
            #[cfg(not(target_os = "none"))]
            Some(LinkWait::Wire(w)) => {
                for source in w.sources() {
                    sources.push(WaitSource::Wire(source).protocol_source()?);
                }
            }
            None => (),
        }
        #[cfg(not(target_os = "none"))]
        for (socket, _) in snapshot.native {
            for source in socket.wait_interests() {
                sources.push(source.protocol_source()?);
            }
        }
        let mut deadline = snapshot.deadline;
        if let Some((queue, expiry)) = snapshot.dns {
            sources.push(trames_shared::ProtocolSource::Local(queue.ready.clone()));
            deadline = Some(deadline.map_or(expiry, |d| d.min(expiry)));
        }
        Ok(ProtocolTurn::Observed((sources, deadline)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    use core::time::Duration;
    use std::sync::{mpsc, Barrier};
    use trames_shared::{IoWake, ProtocolEntry};
    #[derive(Default)]
    struct Task(AtomicUsize);
    impl IoWake for Task {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            self.0.fetch_add(1, Relaxed);
        }
    }
    fn progress(entry: &mut ProtocolEntry) {
        entry
            .progress(&|| panic!("idle fabric opened native events"))
            .unwrap();
    }
    #[test]
    fn concurrent_first_use_publishes_one_fabric_for_the_group() {
        let group = Group::default();
        let start = Barrier::new(4);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    start.wait();
                    let candidate = group.fabric().unwrap();
                    assert!(candidate.same(group.state.get().unwrap()));
                });
            }
        });
        let other = Group::default();
        assert!(!group.fabric().unwrap().same(other.fabric().unwrap()));
    }

    #[test]
    fn one_busy_fabric_parks_only_its_own_driver_and_cancellation_unsubscribes() {
        let task = Arc::new(Task::default());
        let target: Arc<dyn IoWake> = task.clone();
        let group = Arc::new(Group::default());
        let other = Arc::new(Group::default());
        let fabric = group.fabric().unwrap();
        other.fabric().unwrap();
        let make = |g| ProtocolEntry::new(Arc::new(Driver::new(g)), Arc::downgrade(&target));
        let mut live = make(&group);
        let mut canceled = make(&group);
        let mut free = make(&other);
        let (entered, started) = mpsc::sync_channel(0);
        let (leave, release) = mpsc::sync_channel(0);
        let holder = IoSignal::new(1, Arc::downgrade(&target));
        std::thread::scope(|s| {
            s.spawn(move || {
                fabric
                    .with_admission(&holder, || {
                        entered.send(()).unwrap();
                        release.recv_timeout(Duration::from_secs(5)).unwrap();
                    })
                    .ok()
                    .unwrap();
            });
            started.recv_timeout(Duration::from_secs(5)).unwrap();
            progress(&mut live);
            assert!(live.has_sources() && !live.due() && live.deadline().is_none());
            progress(&mut canceled);
            drop(canceled);
            progress(&mut free);
            assert!(!free.has_sources() && !free.due());
            assert_eq!(task.0.load(Relaxed), 0);
            leave.send(()).unwrap();
        });
        assert_eq!(task.0.load(Relaxed), 1);
        assert!(live.due());
        progress(&mut live);
        assert!(!live.due() && !live.has_sources());
        assert_eq!(task.0.load(Relaxed), 1);
    }
}
