// SPDX-License-Identifier: GPL-3.0-or-later
//! Original protocol resources run on existing executors, independently of guest waits.
use crate::io;
use crate::prelude::*;
use crate::time::Instant;
#[cfg(feature = "hosted")]
use crate::HostEvents;
use crate::{
    collections::CatalogMap,
    state::{Catalog, Slot},
    sync::Mutex,
    IoSignal, IoWake,
};
use crate::{Protocol as HostProtocol, ProtocolEntry as Entry};
#[cfg(all(test, feature = "hosted"))]
use crate::{ProtocolSource, Readiness};
use alloc::{sync::Arc, sync::Weak};
use core::{sync::atomic::AtomicBool, sync::atomic::Ordering::Relaxed};
// Both indexes refer to the original subscription. Publish them together;
// the protocol itself runs outside the catalog and may reenter wake().
#[derive(Clone, Default)]
struct Registry {
    entries: CatalogMap<usize, Arc<Mutex<Entry>>>,
    signals: CatalogMap<usize, ()>,
}
#[derive(Default)]
pub struct Protocols {
    registry: Catalog<Registry>,
    progressing: Mutex<()>,
    dirty: AtomicBool,
    external: AtomicBool,
    has_deadline: AtomicBool,
    deadline: Slot<Option<Instant>>,
}
impl Protocols {
    pub fn register(&self, protocol: Arc<dyn HostProtocol>, target: Weak<dyn IoWake>) {
        let id = protocol.identity();
        if self.registry.inspect(|r| r.entries.contains_key(&id)) {
            return;
        }
        let entry = Entry::new(protocol, target);
        let signal = Arc::as_ptr(entry.signal()) as usize;
        let entry = Arc::new(Mutex::new(entry));
        if self.registry.edit(|r| {
            if r.entries.contains_key(&id) {
                return false;
            }
            r.signals.insert(signal, ());
            r.entries.insert(id, entry.clone());
            true
        }) {
            self.dirty.store(true, Relaxed);
        }
    }
    pub fn wake(&self, signal: &Arc<IoSignal>) -> bool {
        if signal.pid != 0
            || !self
                .registry
                .inspect(|r| r.signals.contains_key(&(Arc::as_ptr(signal) as usize)))
        {
            return false;
        }
        self.dirty.store(true, Relaxed);
        true
    }
    /// The final idle check must count both unserviced registrations and
    /// armed producers, including a deadline that has not elapsed yet.
    pub fn pending(&self) -> bool {
        self.dirty.load(Relaxed) || self.external.load(Relaxed) || self.has_deadline.load(Relaxed)
    }
    pub fn due(&self) -> bool {
        self.dirty.load(Relaxed)
            || self.has_deadline.load(Relaxed)
                && self.deadline.get().is_some_and(|d| d <= Instant::now())
    }
    pub fn external(&self) -> bool {
        self.external.load(Relaxed)
    }
    pub fn deadline(&self) -> Option<Instant> {
        if self.has_deadline.load(Relaxed) {
            self.deadline.get()
        } else {
            None
        }
    }
    pub fn progress(
        &self,
        #[cfg(feature = "hosted")] events: &impl Fn() -> io::Result<Arc<HostEvents>>,
    ) -> io::Result<()> {
        let Ok(_turn) = self.progressing.try_lock() else {
            return Ok(());
        };
        self.dirty.store(false, Relaxed);
        let entries: Vec<_> = self
            .registry
            .inspect(|r| r.entries.iter().map(|(&id, e)| (id, e.clone())).collect());
        let mut retired = Vec::new();
        let mut deadline = None;
        let mut external = false;
        for (id, entry) in entries {
            let mut e = entry.lock().unwrap();
            if !e.alive() {
                retired.push((id, Arc::as_ptr(e.signal()) as usize));
                continue;
            }
            if let Err(error) = e.progress(
                #[cfg(feature = "hosted")]
                events,
            ) {
                self.dirty.store(true, Relaxed);
                return Err(error);
            }
            external |= e.has_sources();
            deadline = match (deadline, e.deadline()) {
                (Some(a), Some(b)) => Some(core::cmp::min(a, b)),
                (a, b) => a.or(b),
            };
        }
        if !retired.is_empty() {
            // A single progress owner can retire entries. Concurrent
            // registrations only add absent identities. Drop subscriptions
            // after publishing both index changes and releasing the catalog.
            let removed = self.registry.edit(|r| {
                retired
                    .iter()
                    .map(|(id, signal)| {
                        r.signals.remove(signal);
                        r.entries.remove(id)
                    })
                    .collect::<Vec<_>>()
            });
            drop(removed);
        }
        self.deadline.replace(deadline);
        self.has_deadline.store(deadline.is_some(), Relaxed);
        self.external.store(external, Relaxed);
        Ok(())
    }
}

#[cfg(all(test, feature = "hosted"))]
mod tests {
    use super::*;
    use crate::HostProtocols;
    use crate::{io::Read, io::Write};
    use core::{sync::atomic::AtomicUsize, time::Duration};
    use trames_platform::{fd::AsFd, unix_net::UnixStream};
    #[derive(Default)]
    struct Wake {
        registry: HostProtocols,
        calls: AtomicUsize,
    }
    impl IoWake for Wake {
        fn wake_io(&self, signal: &Arc<IoSignal>) {
            assert!(self.registry.wake(signal));
            // Notification can re-enter registry metadata on an executor.
            self.registry.deadline();
            self.calls.fetch_add(1, Relaxed);
        }
    }
    struct Resource {
        live: AtomicBool,
        changed: Arc<Readiness>,
        input: Option<UnixStream>,
        bytes: AtomicUsize,
        turns: AtomicUsize,
        deadline: Option<Instant>,
    }
    impl HostProtocol for Resource {
        fn identity(&self) -> usize {
            self as *const Self as usize
        }
        fn alive(&self) -> bool {
            self.live.load(Relaxed)
        }
        fn changed(&self) -> Arc<Readiness> {
            self.changed.clone()
        }
        fn progress(&self, _: &Arc<IoSignal>) -> io::Result<crate::ProtocolTurn> {
            self.turns.fetch_add(1, Relaxed);
            if let Some(input) = &self.input {
                let mut input = input;
                let mut b = [0; 32];
                while let Ok(n) = input.read(&mut b) {
                    if n == 0 {
                        break;
                    }
                    self.bytes.fetch_add(n, Relaxed);
                }
            }
            Ok(crate::ProtocolTurn::Observed((
                self.input
                    .as_ref()
                    .map(|s| {
                        s.as_fd()
                            .try_clone_to_owned()
                            .map(|fd| vec![ProtocolSource::Native(1, fd.into())])
                    })
                    .transpose()?
                    .unwrap_or_default(),
                self.deadline,
            )))
        }
    }
    fn resource(input: Option<UnixStream>) -> Arc<Resource> {
        Arc::new(Resource {
            live: AtomicBool::new(true),
            changed: Arc::default(),
            input,
            bytes: AtomicUsize::new(0),
            turns: AtomicUsize::new(0),
            deadline: None,
        })
    }
    fn register(wake: &Arc<Wake>, resource: &Arc<Resource>) {
        let target: Arc<dyn IoWake> = wake.clone();
        wake.registry
            .register(resource.clone(), Arc::downgrade(&target));
    }
    #[test]
    fn idle_protocol_has_no_periodic_timer_or_host_queue_and_final_owner_retires() {
        let wake = Arc::new(Wake::default());
        let r = resource(None);
        register(&wake, &r);
        assert!(wake.registry.pending());
        register(&wake, &r);
        assert!(wake.registry.pending());
        wake.registry
            .progress(&|| panic!("idle protocol allocated a host poller"))
            .unwrap();
        assert_eq!(r.turns.load(Relaxed), 1);
        assert!(!wake.registry.due());
        assert!(!wake.registry.external());
        assert!(!wake.registry.pending());
        assert!(wake.registry.deadline().is_none());
        r.live.store(false, Relaxed);
        r.changed.notify_atomic();
        assert!(wake.registry.due());
        wake.registry
            .progress(&|| panic!("retired protocol allocated a host poller"))
            .unwrap();
        assert!(wake.registry.registry.inspect(|r| r.entries.is_empty()));
        assert!(wake.registry.registry.inspect(|r| r.signals.is_empty()));
        assert!(!wake.registry.due());
    }
    #[test]
    fn future_protocol_deadline_keeps_the_original_producer_live() {
        let wake = Arc::new(Wake::default());
        let mut r = resource(None);
        Arc::get_mut(&mut r).unwrap().deadline = Some(Instant::now() + Duration::from_secs(60));
        register(&wake, &r);
        wake.registry
            .progress(&|| panic!("timer needs no socket"))
            .unwrap();
        assert!(!wake.registry.due());
        assert!(!wake.registry.external());
        assert!(wake.registry.pending());
        r.live.store(false, Relaxed);
        r.changed.notify_atomic();
        wake.registry
            .progress(&|| panic!("no native descriptor"))
            .unwrap();
        assert!(!wake.registry.pending());
    }
    #[test]
    fn original_fd_drives_sleeping_protocol_and_rearms_without_guest_wait() {
        let (input, mut output) = UnixStream::pair().unwrap();
        input.set_nonblocking(true).unwrap();
        let wake = Arc::new(Wake::default());
        let r = resource(Some(input));
        register(&wake, &r);
        assert!(wake.registry.pending());
        let events = HostEvents::new().unwrap();
        wake.registry.progress(&|| Ok(events.clone())).unwrap();
        assert!(wake.registry.external());
        assert!(wake.registry.pending());
        assert!(wake.registry.deadline().is_none());
        for expected in [3, 6] {
            output.write_all(b"abc").unwrap();
            events
                .wait(Some(Instant::now() + Duration::from_secs(1)))
                .unwrap();
            assert!(wake.registry.due());
            wake.registry.progress(&|| Ok(events.clone())).unwrap();
            assert_eq!(r.bytes.load(Relaxed), expected);
            assert!(!wake.registry.due());
        }
        r.live.store(false, Relaxed);
        r.changed.notify_atomic();
        wake.registry.progress(&|| Ok(events.clone())).unwrap();
        assert!(!wake.registry.external());
        assert!(!wake.registry.pending());
    }
}
