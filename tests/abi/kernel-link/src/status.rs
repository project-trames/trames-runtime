// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise the same publication path without a host executor.
use super::{Errno, Result, PREEMPT};
use alloc::sync::Arc;
use trames_kernel::files::status::{Status, O_ASYNC, O_NOATIME, O_NONBLOCK, O_PATH};
#[path = "../../../../crates/trames-vfs/src/fd_status/update.rs"]
mod update;
use update::{Publication, Request::*};

struct Subscription(u32);
impl Drop for Subscription {
    fn drop(&mut self) {
        assert!(!PREEMPT.disabled());
    }
}
pub(super) fn probe() {
    let status = Publication::new(O_NOATIME);
    let install = |fd| {
        assert!(!PREEMPT.disabled());
        Ok(Some(Arc::new(Subscription(fd))))
    };
    // A concurrent clear while the caller prepares a subscription forces
    // the caller to revalidate the transition, even if it started authorized.
    let denied = status.apply(
        Flags(O_NOATIME | O_ASYNC),
        || {
            assert!(!PREEMPT.disabled());
            Err(Errno(1))
        },
        || {
            status.apply(Flags(0), || unreachable!(), || unreachable!())?;
            install(1)
        },
    );
    assert!(matches!(denied, Err(Errno(1))));
    assert!(status.current().is_none());
    assert_eq!(status.bits.get(), 0);

    // Simulate the other alias winning during registration. The losing
    // candidate and later the winner must both retire outside the slot.
    let installed = status
        .apply(
            Async(true),
            || unreachable!(),
            || {
                status.bits.swap_nonblocking(true).unwrap();
                let first = status.apply(Async(true), || unreachable!(), || install(2))?;
                assert_eq!(first.unwrap().0, 2);
                install(3)
            },
        )
        .unwrap();
    assert!(installed.is_none());
    assert_eq!(status.current().unwrap().0, 2);
    assert_eq!(status.bits.get(), O_ASYNC | O_NONBLOCK);
    status
        .apply(Async(false), || unreachable!(), || unreachable!())
        .unwrap();
    assert_eq!(status.bits.get(), O_NONBLOCK);
    assert!(status.current().is_none());
    assert!(matches!(
        status.apply(Async(true), || unreachable!(), || Ok(None)),
        Err(Errno(25))
    ));
    status
        .apply(Flags(O_NOATIME | O_ASYNC), || Ok(()), || Ok(None))
        .unwrap();
    assert_eq!(status.bits.get(), O_NOATIME);
    let path = Publication::<Subscription>::new(O_PATH);
    assert!(matches!(
        path.apply(Flags(0), || unreachable!(), || unreachable!()),
        Err(Errno(9))
    ));
}
