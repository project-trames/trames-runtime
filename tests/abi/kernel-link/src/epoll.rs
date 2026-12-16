// SPDX-License-Identifier: GPL-3.0-or-later
//! Link the production gate and UID accounting with resident locks.
use alloc::{sync::Arc, vec, vec::Vec};
use trames_kernel::files::{self as trames_kernel_files, Errno};
use trames_shared::{IoSignal, IoSubscription, IoWake, Readiness};
type Result<T> = core::result::Result<T, Errno>;
#[path = "../../../../crates/trames-vfs/src/operation.rs"]
pub(crate) mod operation;
#[path = "../../../../crates/trames-vfs/src/epoll/quota.rs"]
mod quota;

pub fn admission() {
    struct Task;
    impl IoWake for Task {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            assert!(!super::PREEMPT.disabled());
        }
    }
    let gate = Arc::new(operation::Gate::default());
    let permit = gate.try_enter().unwrap();
    let task: Arc<dyn IoWake> = Arc::new(Task);
    let signal = IoSignal::new(1, Arc::downgrade(&task));
    let _subscription = gate.subscribe(&signal);
    assert!(!signal.ready() && gate.try_enter().is_none());
    drop(permit);
    assert!(signal.ready() && gate.ready());
    signal.reset();
    let _late = gate.subscribe(&signal);
    assert!(signal.ready());
    let page = operation::Exclusive::default();
    let before = super::arena::remaining();
    let owner = page.enter().ok().unwrap();
    assert!(page.busy() && page.try_enter().is_none());
    assert_eq!(before, super::arena::remaining());
    let wait = page.enter().err().unwrap();
    let after = super::arena::remaining();
    assert!(Arc::ptr_eq(&wait, &page.enter().err().unwrap()));
    assert_eq!(after, super::arena::remaining());
    signal.reset();
    let _wake = wait.subscribe(&signal);
    assert!(!signal.ready() && !wait.ready());
    drop(owner);
    assert!(!page.busy() && wait.ready() && signal.ready());
    let second = page.try_enter().unwrap();
    assert!(!Arc::ptr_eq(&wait, &page.enter().err().unwrap()));
    drop(second);
    let limits = Arc::new(quota::Limits::default());
    assert!(quota::PATH.ends_with(b"max_user_watches"));
    limits.initialize(25 * 4096 * 10);
    assert_eq!(limits.get(), 222);
    limits.set(1);
    let a = limits.user(1000);
    let b = limits.user(1000);
    let charge = a.charge().unwrap();
    assert!(matches!(b.charge(), Err(Errno(28))));
    let other = limits.user(1001).charge().unwrap();
    drop(charge);
    assert!(b.charge().is_ok());
    drop(other);
}
