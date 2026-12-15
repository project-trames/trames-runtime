// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted object locks and namespace lifetime for the common keyring graph.
use crate::{UserNamespace, Vfs};
pub use keyrings::{KeyOperation, KeyResult};
use std::sync::{Arc, Mutex, MutexGuard};
use trames_kernel_files::keyrings::{self, Cell, Domain};

pub struct Hosted<T>(Mutex<T>);
impl<T> Cell<T> for Hosted<T> {
    type Guard<'a>
        = MutexGuard<'a, T>
    where
        T: 'a;
    fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }
    fn guard(&self) -> Self::Guard<'_> {
        self.0.lock().unwrap()
    }
}
impl<T: Default> Default for Hosted<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}
impl Domain for UserNamespace {
    type Lock<T> = Hosted<T>;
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
