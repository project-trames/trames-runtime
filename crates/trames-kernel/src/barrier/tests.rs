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
fn seed_survives_early_departure_and_caller_is_excluded() {
    let request = Dispatch::<Queue>::begin();
    let pending = AtomicBool::new(false);
    let mut first = Participants::default();
    assert!(!first.enlist(&request, 0, 0, &pending));
    assert!(first.is_empty() && !pending.load(Relaxed));
    assert!(first.enlist(&request, 1, 0, &pending));
    assert!(pending.load(Relaxed));
    first.retire();
    assert!(!request.0.ready());
    let mut second = Participants::default();
    assert!(second.enlist(&request, 2, 0, &pending));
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
        assert!(peer.enlist(&d, 1, 0, &pending));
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
        assert!(peer.enlist(&dispatch, i + 1, 0, &pending));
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
