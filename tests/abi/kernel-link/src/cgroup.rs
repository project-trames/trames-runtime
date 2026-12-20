// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise the VFS controller with resident waits and no host lock or clock.
pub(crate) use super::cgroup_io::limited as io_limited;
use super::{arena, cgroup_io::*, resource_io, Errno, PREEMPT};
use alloc::sync::Arc;
use trames_shared::{time::Instant, IoSignal, IoWake, ResourcePending};

pub fn check() {
    struct Task;
    impl IoWake for Task {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            assert!(!PREEMPT.disabled());
        }
    }
    let root = Group::new(None);
    let child = Group::new(Some(&root));
    let sibling = Group::new(Some(&root));
    let target = Arc::new(Target::default());
    assert!(target.set(child.clone()));
    let _live: Scope = target.scope();
    let accepted = Context::capture();
    let detached = Group::new(Some(&root));
    let weak = detached.reference();
    let issued = detached
        .admit_with_clock(1, false, || unreachable!())
        .ok()
        .unwrap();
    drop(detached);
    assert!(weak.live());
    drop(issued);
    assert!(!weak.live());
    let before = arena::remaining();
    assert!(!limited());
    child
        .admit_with_clock(10, true, || unreachable!())
        .ok()
        .unwrap()
        .complete(10);
    assert_eq!(before, arena::remaining());
    child.set_max("253:1 wbps=1000 wiops=1").unwrap();
    assert!(limited());
    let task: Arc<dyn IoWake> = Arc::new(Task);
    let signal = IoSignal::new(9, Arc::downgrade(&task));
    let mut parked = None;
    let first = child
        .admit_with_clock(80, true, || {
            // Contend after claiming a different ancestor. The sibling must
            // still get its full quota, even while the first owner is active.
            assert!(!PREEMPT.disabled());
            root.set_max("253:1 rbps=1000").unwrap();
            let err = admit(100, false).err().unwrap();
            let wait = ResourcePending::from_io(&err).unwrap();
            assert!(!wait.ready() && wait.deadline().is_none());
            let subscription = wait.subscribe(&signal);
            let scope = resource_io::Scope::enter();
            assert_eq!(child.set_max("253:1 wiops=max"), Err(Errno(11)));
            let config = scope.finish().unwrap().wait;
            assert!(!config.ready() && child.format_max().contains("wiops=1"));
            assert!(target.set(sibling.clone()));
            complete(admit(100, false).unwrap(), Ok(100)).unwrap();
            assert!(!signal.ready());
            parked = Some((wait, config, subscription));
            Instant::now()
        })
        .ok()
        .unwrap();
    let (wait, config, _subscription) = parked.unwrap();
    assert!(signal.ready() && wait.ready() && config.ready());
    let _original = accepted.enter();
    drop(first);
    complete(admit(100, true).unwrap(), Ok(40)).unwrap();
    let err = admit(60, true).err().unwrap();
    let credit = ResourcePending::from_io(&err).unwrap();
    assert!(!credit.ready() && credit.deadline().unwrap() > Instant::now());
    child.set_max("253:1 wiops=max").unwrap();
    assert!(credit.ready());
    complete(admit(60, true).unwrap(), Ok(60)).unwrap();
    assert!(child
        .format_stat()
        .contains("rbytes=0 wbytes=110 rios=0 wios=3"));
    assert!(root
        .format_stat()
        .contains("rbytes=100 wbytes=110 rios=1 wios=3"));
    child.retire_state();
    child.notify();
    assert_eq!(child.set_max("253:1 wbps=10"), Err(Errno(19)));
    complete(admit(1, true).unwrap(), Ok(1)).unwrap();
    assert!(root.format_stat().contains("wbytes=111"));
    assert!(child.format_stat().contains("wbytes=110"));
}
