// SPDX-License-Identifier: GPL-3.0-or-later
//! Real resident completion and device queues with an explicit test executor.
#[path = "../../../../crates/trames-session/src/workers/resident_disk.rs"]
mod disk;
#[path = "../../../../crates/trames-session/src/workers/mailbox.rs"]
mod mailbox;
use alloc::{boxed::Box, sync::Arc, vec};
use core::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    time::Duration,
};
use trames_shared::{
    io, state::Slot, time::Instant, with_embedding, EmbeddingDriver, Executors, IoSignal, IoWake,
    Protocol, ProtocolSource, ProtocolTurn, Protocols, Readiness,
};

#[derive(Default)]
struct Service {
    work: Slot<Option<Box<dyn FnOnce() + Send>>>,
    reject: AtomicBool,
}
impl Executors for Service {
    fn dispatch(&self, _: usize, turn: Box<dyn FnOnce() + Send>) -> io::Result<()> {
        self.submit(turn)
    }
    fn submit(&self, work: Box<dyn FnOnce() + Send>) -> io::Result<()> {
        assert!(!crate::PREEMPT.disabled());
        if self.reject.load(Relaxed) {
            return Err(io::Error::from_raw_os_error(5));
        }
        assert!(self.work.replace(Some(work)).is_none());
        Ok(())
    }
    fn wait_control(&self, _: &Arc<IoSignal>) {
        panic!()
    }
    fn wake_control(&self, _: &Arc<IoSignal>) {
        panic!()
    }
}
#[derive(Default)]
struct Driver {
    service: Arc<Service>,
    protocols: Protocols,
    calls: AtomicUsize,
}
impl EmbeddingDriver for Driver {
    fn executors(&self) -> Option<Arc<dyn Executors>> {
        Some(self.service.clone())
    }
    fn execution_slots(&self) -> core::num::NonZeroUsize {
        core::num::NonZeroUsize::new(73).unwrap()
    }
    fn wait(&self, signal: &Arc<IoSignal>, _: Option<Instant>) -> io::Result<()> {
        assert!(!crate::PREEMPT.disabled());
        self.service.work.take().expect("expected cold work")();
        assert!(signal.ready());
        Ok(())
    }
}
impl IoWake for Driver {
    fn wake_io(&self, signal: &Arc<IoSignal>) {
        assert!(!crate::PREEMPT.disabled());
        if self.protocols.wake(signal) {
            self.calls.fetch_add(1, Relaxed);
        }
    }
}
struct Work(Arc<AtomicUsize>);
impl disk::Work for Work {
    fn run(self) {
        assert!(!crate::PREEMPT.disabled());
        self.0.fetch_add(1, Relaxed);
    }
    fn fail(self) {
        assert!(!crate::PREEMPT.disabled());
        self.0.fetch_add(10, Relaxed);
    }
    fn may_run_inline(&self) -> bool {
        false
    }
}

#[derive(Default)]
struct Link {
    changed: Arc<Readiness>,
    input: Arc<Readiness>,
    closed: AtomicBool,
    visits: AtomicUsize,
}
impl Protocol for Link {
    fn identity(&self) -> usize {
        self as *const Self as usize
    }
    fn alive(&self) -> bool {
        !self.closed.load(Relaxed)
    }
    fn changed(&self) -> Arc<Readiness> {
        self.changed.clone()
    }
    fn progress(&self, _: &Arc<IoSignal>) -> io::Result<ProtocolTurn> {
        assert!(!crate::PREEMPT.disabled());
        self.visits.fetch_add(1, Relaxed);
        Ok(ProtocolTurn::Observed((
            vec![ProtocolSource::Local(self.input.clone())],
            None,
        )))
    }
}
pub fn session(elf: &[u8]) {
    let driver = Arc::new(Driver::default());
    with_embedding(driver.clone(), || crate::session::probe(elf));
    assert!(driver.service.work.take().is_none());
}
pub fn probe() {
    let driver = Arc::new(Driver::default());
    with_embedding(driver.clone(), || {
        assert_eq!(trames_shared::execution_slots(), 73);
        let (send, receive) = mailbox::channel();
        let peer = send.clone();
        assert!(matches!(
            receive.recv_timeout(Duration::ZERO),
            Err(mailbox::RecvTimeoutError::Timeout)
        ));
        for id in 0..100 {
            assert!(send.send(id).is_ok());
        }
        for id in 0..100 {
            assert!(matches!(receive.recv(),Ok(value) if value==id));
        }
        drop(send);
        driver
            .service
            .dispatch(
                0,
                Box::new(move || {
                    assert!(peer.send(777).is_ok());
                }),
            )
            .unwrap();
        assert!(matches!(receive.recv(), Ok(777)));
        assert!(matches!(
            receive.recv(),
            Err(mailbox::RecvTimeoutError::Disconnected)
        ));
        let (late, gone) = mailbox::channel();
        drop(gone);
        assert!(late.send(7).is_err());
        let count = Arc::new(AtomicUsize::new(0));
        let queue = disk::Queue::new();
        queue.submit(Work(count.clone()));
        assert_eq!(count.load(Relaxed), 0);
        queue.shutdown();
        assert_eq!(count.load(Relaxed), 1);
        queue.submit(Work(count.clone()));
        driver.service.reject.store(true, Relaxed);
        let other = disk::Queue::new();
        other.submit(Work(count.clone()));
        other.shutdown();
        assert_eq!(count.load(Relaxed), 21);

        let resource = Arc::new(Link::default());
        let target: Arc<dyn IoWake> = driver.clone();
        let registry = &driver.protocols;
        for _ in 0..2 {
            registry.register(resource.clone(), Arc::downgrade(&target));
        }
        assert!(registry.pending() && registry.due());
        registry.progress().unwrap();
        // First subscription must resample to cover input racing registration.
        assert!(registry.due() && registry.external());
        registry.progress().unwrap();
        assert!(!registry.due() && registry.external() && registry.deadline().is_none());
        resource.input.notify_atomic();
        assert!(registry.due());
        registry.progress().unwrap();
        assert_eq!(resource.visits.load(Relaxed), 3);
        resource.closed.store(true, Relaxed);
        resource.changed.notify_atomic();
        registry.progress().unwrap();
        assert!(!registry.pending());
        assert_eq!(driver.calls.load(Relaxed), 3);
    });
}
