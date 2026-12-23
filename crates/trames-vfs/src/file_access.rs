// SPDX-License-Identifier: GPL-3.0-or-later
//! File data operations need the retained inode, the caller's credentials and
//! size policy. The short borrow below never crosses a wait. A path operation
//! can supply those same fields without moving or projecting its namespace.
use super::*;
use core::sync::atomic::AtomicBool;

#[derive(Clone, Copy)]
pub(super) struct DataAccess<'a> {
    pub fs: &'a FsHandle,
    pub credentials: &'a Credentials,
    pub file_size_limit: &'a FileSizeLimit,
    pub file_size_signal: &'a Cell<bool>,
    pub exclusive: bool,
    pub task: Option<&'a Vfs>,
    deferred: Option<&'a AtomicBool>,
}

impl Vfs {
    pub(super) fn file_access(&self) -> DataAccess<'_> {
        DataAccess {
            fs: &self.fs,
            credentials: &self.credentials,
            file_size_limit: &self.file_size_limit,
            file_size_signal: &self.file_size_signal,
            exclusive: self.query.as_ref().is_none_or(|q| q.file_layout_exclusive),
            deferred: self.query.as_ref().map(|q| &*q.deferred),
            task: Some(self),
        }
    }
}

impl DataAccess<'_> {
    pub fn defer<T>(&self) -> Result<T> {
        if let Some(flag) = self.deferred {
            flag.store(true, Ordering::Relaxed);
        }
        Err(Errno(95))
    }
    pub fn deferred(&self) -> bool {
        self.deferred
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }
    pub fn retain(self) -> DataResources {
        DataResources {
            fs: self.fs.clone(),
            credentials: self.credentials.clone(),
            limit: self.file_size_limit.clone(),
        }
    }
}

pub(super) struct DataResources {
    pub(super) fs: FsHandle,
    credentials: Credentials,
    limit: FileSizeLimit,
}
impl DataResources {
    pub fn limit(&self) -> u64 {
        self.limit.get()
    }
    pub fn run<T>(
        &self,
        exclusive: bool,
        operation: impl FnOnce(DataAccess<'_>) -> T,
    ) -> Option<(T, bool)> {
        let signal = Cell::new(false);
        let deferred = AtomicBool::new(false);
        let result = operation(DataAccess {
            fs: &self.fs,
            credentials: &self.credentials,
            file_size_limit: &self.limit,
            file_size_signal: &signal,
            exclusive,
            task: None,
            deferred: Some(&deferred),
        });
        (!deferred.into_inner()).then_some((result, signal.get()))
    }
}
