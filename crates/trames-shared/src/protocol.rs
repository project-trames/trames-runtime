// SPDX-License-Identifier: GPL-3.0-or-later
//! One protocol's progress, event registrations and deadline. The executor
//! owns the turn. No task, CPU, guest memory or blocking lock is retained.
use crate::{io, time::Instant, IoSignal, IoSubscription, IoWake, Readiness};
use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};

pub enum ProtocolSource {
    Local(Arc<Readiness>),
    #[cfg(feature = "hosted")]
    Native(usize, crate::HostFd),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Local(usize),
    #[cfg(feature = "hosted")]
    Native(usize),
}
impl ProtocolSource {
    fn key(&self) -> Key {
        match self {
            Self::Local(s) => Key::Local(Arc::as_ptr(s) as usize),
            #[cfg(feature = "hosted")]
            Self::Native(id, _) => Key::Native(*id),
        }
    }
}
enum Subscription {
    Local {
        _binding: IoSubscription,
    },
    #[cfg(feature = "hosted")]
    Native(crate::HostSubscription),
}

pub type ProtocolInterests = (Vec<ProtocolSource>, Option<Instant>);

/// An observer either captured a complete set of interests or subscribed to
/// the owner that prevented the turn. No partial snapshot can be installed.
pub enum ProtocolTurn {
    Observed(ProtocolInterests),
    Contended(IoSubscription),
}

/// Owns transport state only. Never add task, CPU, memory or syscall authority.
pub trait Protocol: Send + Sync {
    fn identity(&self) -> usize;
    fn alive(&self) -> bool;
    fn changed(&self) -> Arc<Readiness>;
    fn progress(&self, signal: &Arc<IoSignal>) -> io::Result<ProtocolTurn>;
}
pub struct ProtocolEntry {
    protocol: Arc<dyn Protocol>,
    signal: Arc<IoSignal>,
    _changed: IoSubscription,
    admission: Option<IoSubscription>,
    sources: BTreeMap<Key, Subscription>,
    deadline: Option<Instant>,
    armed: bool,
}

impl ProtocolEntry {
    pub fn new(protocol: Arc<dyn Protocol>, target: Weak<dyn IoWake>) -> Self {
        let signal = IoSignal::new(0, target);
        let changed = protocol.changed().subscribe(&signal);
        Self {
            protocol,
            signal,
            _changed: changed,
            admission: None,
            sources: BTreeMap::new(),
            deadline: None,
            armed: false,
        }
    }
    pub fn alive(&self) -> bool {
        self.protocol.alive()
    }
    pub fn signal(&self) -> &Arc<IoSignal> {
        &self.signal
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }
    pub fn has_sources(&self) -> bool {
        self.admission.is_some() || !self.sources.is_empty()
    }
    pub fn due(&self) -> bool {
        !self.armed || self.signal.ready() || self.deadline.is_some_and(|d| d <= Instant::now())
    }
    pub fn progress(
        &mut self,
        #[cfg(feature = "hosted")] events: &impl Fn() -> io::Result<Arc<crate::HostEvents>>,
    ) -> io::Result<()> {
        if !self.due() {
            return Ok(());
        }
        // Errors must leave the operation eligible for a later retry.
        self.armed = false;
        // Retire admission before retrying. Otherwise our own unlock wakes us.
        self.admission = None;
        self.signal.reset();
        let (mut sources, next) = match self.protocol.progress(&self.signal)? {
            ProtocolTurn::Observed(interests) => interests,
            ProtocolTurn::Contended(binding) => {
                // The owner may already have released and latched the signal.
                // Its release forces a complete resample, including any expired
                // timer. Do not repeatedly dispatch an old deadline while busy.
                self.admission = Some(binding);
                self.deadline = None;
                self.armed = true;
                return Ok(());
            }
        };
        sources.sort_unstable_by_key(ProtocolSource::key);
        sources.dedup_by_key(|s| s.key());
        self.sources.retain(|key, _| {
            sources
                .binary_search_by_key(key, ProtocolSource::key)
                .is_ok()
        });
        let mut resample = false;
        for source in sources {
            let key = source.key();
            if let Some(previous) = self.sources.get(&key) {
                match previous {
                    Subscription::Local { .. } => (),
                    #[cfg(feature = "hosted")]
                    Subscription::Native(subscription) => subscription.rearm()?,
                }
                continue;
            }
            let subscription = match source {
                ProtocolSource::Local(queue) => {
                    // A message arriving between progress and subscription
                    // has no observer. Recheck once after first registration.
                    resample = true;
                    let binding = queue.subscribe(&self.signal);
                    #[cfg(feature = "hosted")]
                    binding.rearm_host()?;
                    Subscription::Local { _binding: binding }
                }
                #[cfg(feature = "hosted")]
                ProtocolSource::Native(_, fd) => {
                    Subscription::Native(events()?.subscribe(fd, false, &self.signal)?)
                }
            };
            self.sources.insert(key, subscription);
        }
        self.deadline = next;
        self.armed = true;
        if resample {
            self.signal.notify();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

    #[derive(Default)]
    struct Task(AtomicUsize);
    impl IoWake for Task {
        fn wake_io(&self, signal: &Arc<IoSignal>) {
            assert!(signal.ready());
            self.0.fetch_add(1, Relaxed);
        }
    }
    #[derive(Default)]
    struct Device {
        changed: Arc<Readiness>,
        queues: [Arc<Readiness>; 2],
        active: AtomicUsize,
        injected: AtomicBool,
        pending: AtomicBool,
        delivered: AtomicUsize,
        fail: AtomicBool,
    }
    impl Protocol for Device {
        fn identity(&self) -> usize {
            self as *const Self as usize
        }
        fn alive(&self) -> bool {
            true
        }
        fn changed(&self) -> Arc<Readiness> {
            self.changed.clone()
        }
        fn progress(&self, _: &Arc<IoSignal>) -> io::Result<crate::ProtocolTurn> {
            if self.pending.swap(false, Relaxed) {
                self.delivered.fetch_add(1, Relaxed);
            }
            if self.fail.swap(false, Relaxed) {
                return Err(io::Error::from_raw_os_error(5));
            }
            let q = &self.queues[self.active.load(Relaxed)];
            if !self.injected.swap(true, Relaxed) {
                self.pending.store(true, Relaxed);
                q.notify_atomic();
            }
            Ok(crate::ProtocolTurn::Observed((
                vec![
                    ProtocolSource::Local(q.clone()),
                    ProtocolSource::Local(q.clone()),
                ],
                None,
            )))
        }
    }
    fn run(e: &mut ProtocolEntry) -> io::Result<()> {
        #[cfg(feature = "hosted")]
        return e.progress(&|| panic!("resident source allocated an OS poller"));
        #[cfg(not(feature = "hosted"))]
        e.progress()
    }
    #[test]
    fn release_before_park_survives_expired_deadline_and_does_not_self_wake() {
        struct Busy {
            owner: crate::Custody<usize>,
            changed: Arc<Readiness>,
        }
        impl Protocol for Busy {
            fn identity(&self) -> usize {
                self as *const _ as usize
            }
            fn alive(&self) -> bool {
                true
            }
            fn changed(&self) -> Arc<Readiness> {
                self.changed.clone()
            }
            fn progress(&self, signal: &Arc<IoSignal>) -> io::Result<ProtocolTurn> {
                if *self.owner.borrow() == 0 {
                    let mut held = self.owner.borrow_mut();
                    let wait = self.owner.borrow_mut_on(signal).err().unwrap();
                    *held = 1;
                    // Release between the final failed acquisition and the
                    // executor publishing its subscription.
                    drop(held);
                    return Ok(ProtocolTurn::Contended(wait));
                }
                let mut state = self.owner.borrow_mut_on(signal).ok().unwrap();
                *state += 1;
                Ok(ProtocolTurn::Observed((vec![], None)))
            }
        }
        let device = Arc::new(Busy {
            owner: crate::Custody::new(0),
            changed: Arc::default(),
        });
        let task = Arc::<Task>::default();
        let target: Arc<dyn IoWake> = task.clone();
        let mut entry = ProtocolEntry::new(device.clone(), Arc::downgrade(&target));
        entry.deadline = Some(Instant::now());
        run(&mut entry).unwrap();
        assert!(entry.has_sources() && entry.deadline().is_none() && entry.signal().ready());
        run(&mut entry).unwrap();
        assert_eq!(*device.owner.borrow(), 2);
        assert_eq!(task.0.load(Relaxed), 1);
        assert!(!entry.due() && !entry.has_sources());
    }

    #[test]
    fn registration_race_retry_replacement_and_cancellation() {
        let device = Arc::<Device>::default();
        let task = Arc::<Task>::default();
        let target: Arc<dyn IoWake> = task.clone();
        let mut e = ProtocolEntry::new(device.clone(), Arc::downgrade(&target));
        run(&mut e).unwrap();
        assert!(e.due());
        assert_eq!(task.0.load(Relaxed), 1);
        assert_eq!(e.sources.len(), 1);
        run(&mut e).unwrap();
        assert_eq!(device.delivered.load(Relaxed), 1);
        assert!(!e.due());
        device.queues[0].notify_atomic();
        device.queues[0].notify_atomic();
        assert_eq!(task.0.load(Relaxed), 2);
        device.fail.store(true, Relaxed);
        assert_eq!(run(&mut e).unwrap_err().raw_os_error(), Some(5));
        assert!(e.due());
        run(&mut e).unwrap();
        assert!(!e.due());
        device.active.store(1, Relaxed);
        device.changed.notify_atomic();
        run(&mut e).unwrap();
        assert!(e.due());
        run(&mut e).unwrap();
        device.queues[0].notify_atomic();
        assert!(!e.due());
        device.queues[1].notify_atomic();
        assert!(e.due());
        run(&mut e).unwrap();
        let signal = e.signal().clone();
        drop(e);
        device.changed.notify_atomic();
        device.queues[1].notify_atomic();
        assert!(!signal.ready());
    }
}
