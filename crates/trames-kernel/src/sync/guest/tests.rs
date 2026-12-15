// SPDX-License-Identifier: GPL-3.0-or-later
extern crate std;
use super::*;
use crate::sync::mutex::{Mutex, Park, Wake};
use alloc::sync::Arc;

#[test]
fn nested_guards_defer_and_coalesce_requests_until_an_explicit_boundary() {
    let cpu = Preemption::new();
    let first = SpinLock::new(1);
    let second = SpinLock::new(2);
    cpu.request();
    let outer = first.try_lock(&cpu, 0).unwrap();
    let mut inner = second.try_lock(&cpu, 0).unwrap();
    *inner += *outer;
    cpu.request();
    assert!(!cpu.take_request());
    assert!(first.try_lock(&cpu, 2).is_none());
    // Out-of-order guard drops must not restore the initial preemption state.
    drop(outer);
    assert!(cpu.disabled());
    assert!(!cpu.take_request());
    drop(inner);
    assert!(!cpu.disabled());
    assert!(cpu.take_request());
    assert!(!cpu.take_request());
    assert_eq!(*second.try_lock(&cpu, 0).unwrap(), 3);
}

#[test]
fn a_paused_owner_cannot_trap_a_peer_in_the_acquisition_loop() {
    let holder = Preemption::new();
    let shared = SpinLock::new(0);
    let mut guard = shared.try_lock(&holder, 0).unwrap();
    *guard = 17;
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let peer = Preemption::new();
            peer.request();
            assert!(shared.try_lock(&peer, 16).is_none());
            assert!(!peer.disabled());
            assert!(peer.take_request());
        });
    });
    assert!(holder.disabled());
    drop(guard);
    let peer = Preemption::new();
    assert_eq!(*shared.try_lock(&peer, 0).unwrap(), 17);
}

#[test]
fn queue_offer_cancel_and_resume_never_invoke_work_with_preemption_disabled() {
    static CPU: Preemption = Preemption::new();
    struct Cpu;
    impl SingleCpu for Cpu {
        fn preemption() -> &'static Preemption {
            &CPU
        }
    }
    struct Target(Arc<AtomicUsize>);
    impl Wake for Target {
        fn wake(&self) {
            assert!(!CPU.disabled());
            self.0.fetch_add(1, Relaxed);
        }
    }
    impl Drop for Target {
        fn drop(&mut self) {
            assert!(!CPU.disabled());
        }
    }
    let count = Arc::new(AtomicUsize::new(0));
    let lock = Arc::<Mutex<Local<Cpu>, Target>>::default();
    let enqueue = || {
        let waiter = lock
            .enter(|| Target(count.clone()), || unreachable!())
            .err()
            .unwrap();
        assert_eq!(waiter.commit_park(), Park::Sleep);
        waiter
    };
    let (cancelled, next) = lock
        .enter(
            || unreachable!(),
            || {
                assert!(!CPU.disabled());
                (enqueue(), enqueue())
            },
        )
        .ok()
        .unwrap();
    assert_eq!(count.load(Relaxed), 1);
    drop(cancelled);
    assert_eq!(count.load(Relaxed), 2);
    assert!(next.resume(|| assert!(!CPU.disabled())).is_ok());
    assert!(!CPU.disabled());
}

#[test]
fn idle_latches_early_work_coalesces_kicks_and_recovers_after_spurious_irq() {
    let idle = Idle::new();
    assert!(!idle.notify());
    assert!(!idle.notify());
    assert!(idle.wait(|| panic!("work already pending")));
    assert!(!idle.wait(|| ()));
    assert!(idle.wait(|| {
        assert!(idle.notify());
        assert!(!idle.notify());
    }));
    assert!(!idle.notify());
    assert!(idle.wait(|| panic!("late wake should remain pending")));
}

#[test]
fn idle_cross_cpu_notifies_an_armed_consumer_once() {
    let idle = Idle::new();
    let published = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let (armed, start) = std::sync::mpsc::channel();
        let (kick, irq) = std::sync::mpsc::channel();
        let word = &idle;
        let value = &published;
        scope.spawn(move || {
            start.recv().unwrap();
            value.store(42, Relaxed);
            assert!(word.notify());
            assert!(!word.notify());
            kick.send(()).unwrap();
        });
        assert!(idle.wait(|| {
            armed.send(()).unwrap();
            irq.recv_timeout(core::time::Duration::from_secs(5))
                .unwrap();
        }));
        assert_eq!(published.load(Relaxed), 42);
    });
}
