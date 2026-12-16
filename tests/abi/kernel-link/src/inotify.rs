// SPDX-License-Identifier: GPL-3.0-or-later
//! Verify path-copy admission, retention and retirement on the guest allocator.
use super::{Errno, Result, PREEMPT};
use alloc::sync::Arc;
use core::cell::RefCell;
use trames_kernel::files::{
    credentials::namespace::quota::{Accounts, Kind, Limits},
    inotify as fs,
};
use trames_shared::state::Catalog;
#[path = "../../../../crates/trames-vfs/src/inotify/index.rs"]
mod index;
use index::Index;

struct Mark;
impl Drop for Mark {
    fn drop(&mut self) {
        assert!(!PREEMPT.disabled());
    }
}

pub(super) fn probe() {
    let limits = Arc::new(Limits::<RefCell<Accounts>>::initial(8));
    limits.initialize_watches(2 << 30, 4096);
    assert_eq!(limits.max_for(Kind::InotifyWatches), 5242 * 4096 / 1296);
    limits.set_for(Kind::InotifyWatches, 1);
    let owner = limits.charge_for(Kind::InotifyInstances, 42, None).unwrap();
    let charge = owner.related(Kind::InotifyWatches).unwrap();
    let state = Catalog::new(Index::new(2));
    let first = Ok(Arc::new(Mark));
    let (wd, mark) = state.edit(|q| q.add(42, fs::CREATE, &first)).unwrap();
    assert_eq!(wd, 1);
    let error = Err(Errno(owner.related(Kind::InotifyWatches).err().unwrap()));
    assert_eq!(
        state.edit(|q| q.add(43, fs::CREATE, &error)).err(),
        Some(Errno(28))
    );
    let (_, alias) = state
        .edit(|q| q.add(42, fs::MODIFY | fs::MASK_ADD | fs::ONESHOT, &error))
        .unwrap();
    assert!(Arc::ptr_eq(&mark, &alias));
    state.with_snapshot(|snapshot| {
        assert!(snapshot.matches(wd, &mark));
        let retired = state.edit(|q| {
            assert!(!q.events.send(wd, fs::CREATE, 0, b"file", false));
            q.detach(wd)
        });
        assert!(Arc::ptr_eq(&mark, &retired.unwrap()));
        drop(charge);
        assert!(owner.related(Kind::InotifyWatches).is_ok());
        assert!(snapshot.matches(wd, &mark));
        assert_eq!(snapshot.events.available(), 0);
        assert!(!state.inspect(|q| q.matches(wd, &mark)));
    });
    assert_eq!(state.edit(|q| q.events.read(48)).unwrap().len(), 48);
    let (new, _) = state
        .edit(|q| q.add(42, fs::OPEN, &Ok(Arc::new(Mark))))
        .unwrap();
    assert_ne!(wd, new);
    assert!(!state.inspect(|q| q.matches(new, &mark)));
    assert_eq!(state.edit(|q| q.close()).len(), 1);
}
