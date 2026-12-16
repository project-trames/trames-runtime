// SPDX-License-Identifier: GPL-3.0-or-later
//! Object-local state; no lock spans unrelated CPU or native execution.
use trames_shared::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
#[derive(Default)]
pub(super) struct SharedCell<T>(RwLock<T>);
impl<T> SharedCell<T> {
    pub fn new(value: T) -> Self {
        Self(RwLock::new(value))
    }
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
    pub fn borrow_mut(&self) -> RwLockWriteGuard<'_, T> {
        self.0.write().unwrap()
    }
}
