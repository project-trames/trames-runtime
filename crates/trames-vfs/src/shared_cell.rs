// SPDX-License-Identifier: GPL-3.0-or-later
//! Object-local state; no lock spans unrelated CPU or native execution.
use trames_shared::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
// Inode metadata, pseudo-node indexing and cgroup membership may change
// concurrently during independent CPU turns. The synchronous metadata
// transaction must end before notifying a task or leaving the executor.
// File contents and filesystem operations retain their own admission.
#[derive(Default)]
pub(super) struct MetadataCell<T>(trames_shared::sync::ControlRwLock<T>);
impl<T> MetadataCell<T> {
    pub fn new(value: T) -> Self {
        Self(trames_shared::sync::ControlRwLock::new(value))
    }
    pub fn borrow(&self) -> RwLockReadGuard<'_, T> {
        self.0.read().unwrap()
    }
    pub fn borrow_mut(&self) -> RwLockWriteGuard<'_, T> {
        self.0.write().unwrap()
    }
    pub fn try_borrow(&self) -> Option<RwLockReadGuard<'_, T>> {
        match self.0.try_read() {
            Ok(guard) => Some(guard),
            #[cfg(not(target_os = "none"))]
            Err(std::sync::TryLockError::Poisoned(error)) => panic!("{error}"),
            Err(_) => None,
        }
    }
}

#[derive(Default)]
pub(super) struct SharedCell<T>(RwLock<T>);
impl<T> SharedCell<T> {
    pub fn new(value: T) -> Self {
        Self(RwLock::new(value))
    }
    #[track_caller]
    pub fn borrow(&self) -> RwLockReadGuard<'_, T> {
        self.0.read().unwrap()
    }
    pub fn try_borrow(&self) -> Option<RwLockReadGuard<'_, T>> {
        match self.0.try_read() {
            Ok(guard) => Some(guard),
            #[cfg(not(target_os = "none"))]
            Err(std::sync::TryLockError::Poisoned(error)) => panic!("{error}"),
            Err(_) => None,
        }
    }
    #[track_caller]
    pub fn borrow_mut(&self) -> RwLockWriteGuard<'_, T> {
        self.0.write().unwrap()
    }
}
