// SPDX-License-Identifier: GPL-3.0-or-later
//! The graph contains only POSIX requests. Registration and cycle checking
//! form one transaction. Each inspection takes at most one inode at a time.
//! No inode transaction takes the graph lock or performs a wake.
use super::{Error, Ranges, RecordLock, OFD_LOCK_OWNER};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicU8, Ordering::Relaxed};

const PENDING: u8 = 0;
const GRANTED: u8 = 1;
const NO_LOCKS: u8 = 2;
const INVALID: u8 = 3;
const BAD_DESCRIPTOR: u8 = 4;

/// Retained copies refer to one operation. The inode's existing exclusive
/// access serializes retries. This scalar publishes no resource or user data.
pub struct Wait<R> {
    pub resource: R,
    request: RecordLock,
    outcome: AtomicU8,
}

impl<R> Wait<R> {
    pub fn new(resource: R, request: RecordLock) -> Self {
        Self {
            resource,
            request,
            outcome: AtomicU8::new(PENDING),
        }
    }
    pub fn posix(&self) -> bool {
        self.request.owner & OFD_LOCK_OWNER == 0
    }
    pub fn pending(&self) -> bool {
        self.outcome.load(Relaxed) == PENDING
    }
    /// Stage a retry against one inode version. A lost publication race
    /// must not consume the request or publish a grant to a retained clone.
    pub fn prepare(
        &self,
        ranges: &mut Ranges,
        current: impl FnOnce() -> bool,
    ) -> Result<bool, Error> {
        match self.outcome.load(Relaxed) {
            GRANTED => Ok(false),
            NO_LOCKS => Err(Error::NoLocks),
            INVALID => Err(Error::Invalid),
            BAD_DESCRIPTOR => Err(Error::BadDescriptor),
            _ => ranges.set_bound(self.request, current),
        }
    }
    /// Called only by the winner, together with its inode version.
    pub fn commit(&self, result: Result<bool, Error>) {
        let outcome = match result {
            Err(Error::Conflict) => return,
            Err(Error::NoLocks) => NO_LOCKS,
            Err(Error::Invalid) => INVALID,
            Err(Error::BadDescriptor) => BAD_DESCRIPTOR,
            Ok(_) => GRANTED,
            Err(_) => unreachable!("unexpected range update error"),
        };
        self.outcome.store(outcome, Relaxed);
    }
    pub fn holder(&self, ranges: &Ranges) -> Option<u32> {
        if !self.pending() {
            return None;
        }
        ranges
            .conflict(self.request)
            .and_then(|l| u32::try_from(l.owner).ok())
    }
    /// Recheck under the inode lock. An old snapshot may outlive a grant
    /// and the subsequent release or reassignment of that same byte range.
    pub fn holders(&self, ranges: &Ranges, out: &mut Vec<u32>) {
        if self.pending() {
            out.extend(
                ranges
                    .0
                    .iter()
                    .filter(|r| r.conflicts(self.request))
                    .filter_map(|r| u32::try_from(r.owner).ok()),
            );
        }
    }
}

pub struct WaitGraph<R>(BTreeMap<u32, Vec<Weak<Wait<R>>>>);
impl<R> Clone for WaitGraph<R> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<R> Default for WaitGraph<R> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}
impl<R> WaitGraph<R> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn register(
        &mut self,
        wait: &Arc<Wait<R>>,
        mut holders: impl FnMut(&Wait<R>, &mut Vec<u32>),
    ) -> Result<(), Error> {
        if !wait.posix() {
            return Ok(());
        }
        let origin = wait.request.owner as u32;
        let mut pending = Vec::new();
        holders(wait, &mut pending);
        let mut seen = BTreeSet::new();
        while let Some(owner) = pending.pop() {
            if owner == origin {
                return Err(Error::Deadlock);
            }
            if !seen.insert(owner) {
                continue;
            }
            if let Some(edges) = self.0.get(&owner) {
                for edge in edges.iter().filter_map(Weak::upgrade) {
                    if edge.pending() {
                        holders(&edge, &mut pending);
                    }
                }
            }
        }
        self.0.entry(origin).or_default().push(Arc::downgrade(wait));
        Ok(())
    }

    pub fn remove(&mut self, wait: &Arc<Wait<R>>) {
        if !wait.posix() {
            return;
        }
        let owner = wait.request.owner as u32;
        if let Some(edges) = self.0.get_mut(&owner) {
            edges.retain(|edge| {
                edge.strong_count() != 0 && !core::ptr::eq(edge.as_ptr(), Arc::as_ptr(wait))
            });
            if edges.is_empty() {
                self.0.remove(&owner);
            }
        }
    }
}
