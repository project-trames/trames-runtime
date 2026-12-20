// SPDX-License-Identifier: GPL-3.0-or-later
//! Real resident completion and device queues on the common resident executor.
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
    io, time::Instant, CpuEvents, EmbeddingWait, IoSignal, IoWake, Protocol, ProtocolSource,
    ProtocolTurn, Readiness, Resident,
};

// The static ELF cannot enter Linux for interrupts. All work in this probe
// is issued locally, including a notification before the first idle arm.
struct Events;
impl CpuEvents for Events {
    fn current(&self) -> usize {
        crate::locals::trames_guest_cpu()
    }
    fn interrupt(&self, _: usize) {
        panic!("unarmed interrupt")
    }
    fn sleep(&self, _: Option<Instant>, reason: trames_shared::IdleReason) {
        panic!("unexpected hardware idle {reason:?}")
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
    completed: Arc<Readiness>,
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
        if self.visits.fetch_add(1, Relaxed) != 0 {
            self.completed.notify_atomic();
        }
        Ok(ProtocolTurn::Observed((
            vec![ProtocolSource::Local(self.input.clone())],
            None,
        )))
    }
}
pub fn session(elf: &[u8]) {
    let board = Resident::new(core::num::NonZeroUsize::MIN, Arc::new(Events));
    board.boot(|| crate::session::probe(elf)).unwrap();
    assert!(trames_shared::executors().is_none());
}
pub fn probe() {
    let board = Resident::new(core::num::NonZeroUsize::new(73).unwrap(), Arc::new(Events));
    board
        .boot(|| {
            assert_eq!(trames_shared::execution_slots(), 73);
            let service = trames_shared::executors().unwrap();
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
            service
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
            assert_eq!(count.load(Relaxed), 11);

            let resource = Arc::new(Link::default());
            let mut wait = EmbeddingWait::new().unwrap();
            for _ in 0..2 {
                wait.wake().register_protocol(resource.clone()).unwrap();
            }
            for visits in 2..=3 {
                wait.begin();
                wait.retain([resource.completed.subscribe(wait.signal())]);
                if visits == 3 {
                    resource.input.notify_atomic();
                }
                wait.wait().unwrap();
                // First registration resamples once, subsequent input only once.
                assert_eq!(resource.visits.load(Relaxed), visits);
            }
            resource.closed.store(true, Relaxed);
            resource.changed.notify_atomic();
            let completion = wait.wake();
            wait.begin();
            service
                .submit(Box::new(move || completion.notify()))
                .unwrap();
            wait.wait().unwrap();
            assert_eq!(resource.visits.load(Relaxed), 3);
            assert_eq!(Arc::strong_count(&resource), 1); // retired from protocol registry

            let other = disk::Queue::new();
            other.submit(Work(count.clone()));
            board.shutdown(); // Cancel unstarted work without a device callback.
            other.submit(Work(count.clone())); // Rejection also returns ownership.
            other.shutdown();
            assert_eq!(count.load(Relaxed), 31);
        })
        .unwrap();
}
