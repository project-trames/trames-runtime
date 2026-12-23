// SPDX-License-Identifier: GPL-3.0-or-later
extern crate std;
use super::*;
use crate::{
    completion::Local,
    sync::{
        mutex::{Park, Wake},
        Hosted,
    },
};
use core::sync::atomic::Ordering::Relaxed;
use std::thread;

#[derive(Clone, Default)]
struct Counter(Arc<AtomicUsize>);
impl Wake for Counter {
    fn wake(&self) {
        self.0.fetch_add(1, Relaxed);
    }
}
type Queue = Local<Hosted, Counter>;

#[test]
fn linux_registration_and_domain_selection() {
    let reg = AtomicU32::new(0);
    let other = AtomicU32::new(0);
    assert_eq!(prepare(&reg, 0, 0), Ok(Action::Complete(543)));
    assert_eq!(prepare(&reg, 0, 1), Err(22));
    assert_eq!(prepare(&reg, 1 << 31, 0), Err(22));
    assert_eq!(prepare(&reg, 512, 0), Ok(Action::Complete(0)));
    assert_eq!(prepare(&reg, 8, 0), Err(1));
    assert_eq!(
        prepare(&reg, 2, 0),
        Ok(Action::Fence(Scope::RegisteredGlobal))
    );
    for command in [4, 16, 16] {
        assert_eq!(prepare(&reg, command, 0), Ok(Action::Complete(0)));
    }
    assert_eq!(prepare(&reg, 8, 0), Ok(Action::Fence(Scope::Private)));
    assert_eq!(prepare(&reg, 512, 0), Ok(Action::Complete(20)));
    assert!(Scope::Private.includes(3, 3, None));
    assert!(!Scope::Private.includes(3, 4, Some(&reg)));
    assert!(Scope::Global.includes(3, 4, None));
    assert!(Scope::RegisteredGlobal.includes(3, 4, Some(&reg)));
    assert!(!Scope::RegisteredGlobal.includes(3, 4, Some(&other)));
    assert!(!Scope::RegisteredGlobal.includes(3, 4, None));
}

#[test]
fn single_cpu_registration_matrix_and_fork_snapshot() {
    for mask in 0..16 {
        let mm = SingleCpu::default();
        let calls = core::cell::Cell::new(0);
        let call =
            |cmd, flags, cpu| mm.call([cmd, flags, cpu, 0, 0, 0], || calls.set(calls.get() + 1));
        assert_eq!(call(0, 0, 0), Ok(1023));
        let mut reported = 0;
        for (bit, reg) in [4, 16, 64, 256].into_iter().enumerate() {
            if mask & (1 << bit) != 0 {
                assert_eq!(call(reg, 0, 0), Ok(0));
                assert_eq!(call(reg, 0, 0), Ok(0));
                reported |= reg;
            }
        }
        if mask & 12 != 0 {
            reported |= 16
        }
        assert_eq!(call(512, 0, 0), Ok(reported));
        for (cmd, bit) in [(8, 2), (32, 4), (128, 8)] {
            let expected = if mask & bit == 0 { Err(1) } else { Ok(0) };
            assert_eq!(call(cmd, 0, u64::MAX), expected);
            assert_eq!(call(cmd, 1, 0), if cmd == 128 { expected } else { Err(22) });
        }
        assert_eq!(calls.get(), usize::from(mask & 4 != 0));
        let child = mm.fork();
        for reg in [4, 16, 64, 256] {
            assert_eq!(child.call([reg, 0, 0, 0, 0, 0], || panic!()), Ok(0));
        }
        assert_eq!(call(512, 0, 0), Ok(reported));
        assert_eq!(child.call([512, 0, 0, 0, 0, 0], || panic!()), Ok(340));
    }
}

#[test]
fn single_cpu_command_and_cpu_arguments_are_linux_ints() {
    let mm = SingleCpu::default();
    let call = |cmd, flags, cpu| mm.call([cmd, flags, cpu, 0, 0, 0], || panic!());
    for cmd in [0, 1, 2, 3, 4, 8, 16, 32, 64, 128, 256, 512, 1024, u64::MAX] {
        assert_eq!(call(cmd, 2, 0), Err(22));
    }
    for cmd in [3, 5, 96, 384, 1024, u64::MAX] {
        assert_eq!(call(cmd, 0, 0), Err(22));
    }
    assert_eq!(call(512, 0, 0), Ok(0));
    assert_eq!(call(128, 1, 77), Err(1));
    assert_eq!(call(256 + (1 << 32), 1 << 32, 5), Ok(0));
    for cpu in [0, 1, 17, 0x7fffffff, 0x80000000, u64::MAX] {
        assert_eq!(call(128, 1, cpu), Ok(0));
        assert_eq!(call(128, 0, cpu), Ok(0));
    }
    assert_eq!(call(512, 0, 0), Ok(272));
    assert_eq!(call(8, 0, 0), Err(1));
}

#[test]
fn seed_survives_early_departure_and_caller_is_excluded() {
    let request = Dispatch::<Queue>::begin();
    let pending = AtomicBool::new(false);
    let mut first = Participants::default();
    assert!(!first.enlist(&mut request.participant(0, 0), &pending));
    assert!(first.is_empty() && !pending.load(Relaxed));
    assert!(first.enlist(&mut request.participant(1, 0), &pending));
    assert!(pending.load(Relaxed));
    first.retire();
    assert!(!request.0.ready());
    let mut second = Participants::default();
    assert!(second.enlist(&mut request.participant(2, 0), &pending));
    let request = request.publish();
    assert_eq!(request.finish(), None);
    let wakes = Counter::default();
    let wait = request.listen(&wakes).unwrap();
    second.retire();
    assert_eq!(wait.commit_park(), Park::Ready);
    assert_eq!(request.finish(), Some(0));
    assert!(request.listen(&wakes).is_none());
    assert_eq!(wakes.0.load(Relaxed), 0);
}

#[test]
fn two_requests_share_an_execution_return_without_sharing_cancellation() {
    let mut peer = Participants::default();
    let pending = AtomicBool::new(false);
    let mut add = || {
        let d = Dispatch::<Queue>::begin();
        assert!(peer.enlist(&mut d.participant(1, 0), &pending));
        d.publish()
    };
    let a = add();
    let b = add();
    let wakes = Counter::default();
    let cancel = a.listen(&wakes).unwrap();
    let wait = b.listen(&wakes).unwrap();
    assert_eq!(cancel.commit_park(), Park::Sleep);
    assert_eq!(wait.commit_park(), Park::Sleep);
    drop(cancel);
    peer.retire();
    assert_eq!(wakes.0.load(Relaxed), 1);
    assert_eq!(a.finish(), Some(0));
    assert_eq!(b.finish(), Some(0));
}

#[test]
fn simultaneous_returns_publish_all_actor_writes_and_wake_once() {
    #[derive(Clone, Default)]
    struct Observer {
        values: Arc<[AtomicUsize; 4]>,
        count: Arc<AtomicUsize>,
    }
    impl Wake for Observer {
        fn wake(&self) {
            // Observe before joining the actors: only the acknowledgement
            // chain orders the other actors' writes at this point.
            assert_eq!(
                core::array::from_fn(|i| self.values[i].load(Relaxed)),
                [1, 2, 3, 4]
            );
            self.count.fetch_add(1, Relaxed);
        }
    }
    type Queue = Local<Hosted, Observer>;
    let wakes = Observer::default();
    let pending = AtomicBool::new(false);
    let dispatch = Dispatch::<Queue>::begin();
    let peers: [Participants<Queue>; 4] = core::array::from_fn(|i| {
        let mut peer = Participants::default();
        assert!(peer.enlist(&mut dispatch.participant(i + 1, 0), &pending));
        peer
    });
    let request = dispatch.publish();
    let registration = request.listen(&wakes).unwrap();
    assert_eq!(registration.commit_park(), Park::Sleep);
    let sync = std::sync::Barrier::new(4);
    thread::scope(|scope| {
        for (i, (peer, value)) in peers.into_iter().zip(wakes.values.iter()).enumerate() {
            let sync = &sync;
            scope.spawn(move || {
                sync.wait();
                value.store(i + 1, Relaxed);
                peer.retire();
            });
        }
    });
    assert_eq!(wakes.count.load(Relaxed), 1);
    assert_eq!(request.finish(), Some(0));
}
