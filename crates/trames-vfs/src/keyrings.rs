// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-object locks and namespace lifetime for the common keyring graph.
use crate::{UserNamespace, Vfs};
use alloc::sync::Arc;
pub use keyrings::{KeyOperation, KeyResult};
use trames_kernel_files::keyrings::{self, Cell, Domain};
use trames_shared::prelude::*;
use trames_shared::sync::{ControlMutex, MutexGuard};

// One mutation may unlink the last key while holding several graph
// guards. Publish bytes immediately, but allow reentrant readiness callbacks
// only after the outermost guard on this worker has been released.
trames_shared::thread_local! {
    static DEPTH: core::cell::Cell<usize> = const {core::cell::Cell::new(0)};
    static PENDING: core::cell::RefCell<Vec<Arc<crate::Readiness>>> = const {core::cell::RefCell::new(Vec::new())};
}
pub(super) fn wake_after_graph(ready: &Arc<crate::Readiness>) {
    if DEPTH.get() == 0 {
        ready.notify_locked();
    } else {
        PENDING.with_borrow_mut(|pending| pending.push(ready.clone()));
    }
}
struct Flush;
impl Drop for Flush {
    fn drop(&mut self) {
        let left = DEPTH.get() - 1;
        DEPTH.set(left);
        if left == 0 {
            let pending = PENDING.take();
            for ready in pending {
                ready.notify_locked();
            }
        }
    }
}
// Field order releases the mutex before Flush can run a callback.
pub struct Guard<'a, T>(MutexGuard<'a, T>, Flush);
impl<T> core::ops::Deref for Guard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}
impl<T> core::ops::DerefMut for Guard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}
// A last reference can disappear during task teardown on any executor.
// These synchronous graph operations cannot return a syscall continuation.
// Only wait for the current owner of the individual record.
pub struct GraphCell<T>(ControlMutex<T>);
impl<T> Cell<T> for GraphCell<T> {
    type Guard<'a>
        = Guard<'a, T>
    where
        T: 'a;
    fn new(value: T) -> Self {
        Self(ControlMutex::new(value))
    }
    fn guard(&self) -> Self::Guard<'_> {
        let guard = self.0.lock().unwrap();
        DEPTH.set(DEPTH.get() + 1);
        Guard(guard, Flush)
    }
}
impl<T: Default> Default for GraphCell<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}
impl Domain for UserNamespace {
    type Lock<T> = GraphCell<T>;
    type Watch = crate::pipe::KeySink;
    fn key_namespace_id(&self) -> u64 {
        self.id()
    }
    fn key_sessions<'a>(&'a self, initial: &'a UserSessions) -> &'a UserSessions {
        UserNamespace::key_sessions(self, initial)
    }
}

pub type KeyRegistry = keyrings::KeyRegistry<UserNamespace>;
pub type KeyLease = keyrings::KeyLease<UserNamespace>;
pub type SessionKeys = keyrings::SessionKeys<UserNamespace>;
pub(super) type UserSessions = keyrings::UserSessions<UserNamespace>;

#[cfg(test)]
use crate::{Credentials, Errno};
#[cfg(test)]
mod links;
#[cfg(test)]
mod quota;

impl Vfs {
    pub fn key_registry(&self) -> Arc<KeyRegistry> {
        self.pseudo.borrow().keys.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_session_retirement_keeps_forked_ring_until_the_last_holder() {
        let keys = KeyRegistry::default();
        keys.set_limit(false, 1);
        let user = Credentials::user(1000, 1000);
        let session = SessionKeys::default();
        let ring = session
            .join(&keys, &user, Some(b"shared".to_vec()))
            .unwrap();
        let retained = session.fork();
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let barrier = &barrier;
                let selection = session.clone();
                let child = session.fork();
                scope.spawn(move || {
                    barrier.wait();
                    selection.retire();
                    child.retire();
                });
            }
        });
        assert_eq!(
            session.join(&keys, &user, Some(b"other".to_vec())),
            Err(Errno(122))
        );
        retained.retire();
        assert_ne!(
            session.join(&keys, &user, Some(b"other".to_vec())).unwrap(),
            ring
        );
    }

    #[test]
    fn quota_charges_real_uid_and_releases_after_last_holder_exits() {
        let keys = KeyRegistry::default();
        keys.set_limit(false, 1);
        let mut c = Credentials::user(1000, 2000);
        c.fsuid = 7;
        c.fsgid = 8;
        let task = SessionKeys::default();
        let name = || Some(b"worker".to_vec());
        let id = task.join(&keys, &c, name()).unwrap();
        let child = task.fork();
        let bytes = match child.access(&keys, &c, -3, KeyOperation::Describe).unwrap() {
            KeyResult::Description(bytes) => bytes,
            _ => unreachable!(),
        };
        assert_eq!(bytes, b"keyring;1000;2000;3f130000;worker\0");
        task.retire();
        assert_eq!(task.join(&keys, &c, name()), Err(Errno(122)));
        child.retire();
        assert_ne!(task.join(&keys, &c, name()).unwrap(), id);
    }

    #[test]
    fn create_replaces_default_and_leaves_inherited_selection_intact() {
        let registry = KeyRegistry::default();
        let user = Credentials::user(1000, 1000);
        let parent = SessionKeys::default();
        let lookup = |task: &SessionKeys, id, create| match task
            .access(&registry, &user, id, KeyOperation::Lookup(create))
            .unwrap()
        {
            KeyResult::Number(value) => value,
            _ => unreachable!(),
        };
        let default = lookup(&parent, -3, false);
        let child = parent.fork();
        let private = lookup(&parent, -3, true);
        assert_ne!(private, default);
        assert_eq!(lookup(&parent, -3, true), private);
        assert_eq!(lookup(&parent, -5, false), default);
        assert_eq!(lookup(&child, -3, false), default);
    }
}
