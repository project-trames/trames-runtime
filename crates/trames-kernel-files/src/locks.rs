// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux advisory locks. Serialize each inode separately. Callers deliver
//! notifications after releasing the object, and retain the original OFD
//! for blocked operations. Only POSIX wait registration needs the graph.
use crate::status::{fd_can_read, fd_can_write};
use alloc::{collections::BTreeSet, vec::Vec};
pub mod abi;
mod wait;
pub use wait::{Wait, WaitGraph};
#[cfg(test)]
mod tests;

pub const OFD_LOCK_OWNER: u64 = 1 << 63;
const MAX_RANGES: usize = 1024;
const READ: u16 = 0;
const WRITE: u16 = 1;
const UNLOCK: u16 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Overflow,
    Conflict,
    NoLocks,
    Deadlock,
}

/// Nonempty half-open range. The Linux inclusive end OFFSET_MAX is
/// represented by u64::MAX, including when specified by a finite length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordLock {
    pub kind: u16,
    pub start: u64,
    pub end: u64,
    pub owner: u64,
}
impl RecordLock {
    pub fn normalize(
        kind: u16,
        start: i64,
        length: i64,
        base: u64,
        owner: u32,
    ) -> Result<Self, Error> {
        if kind > UNLOCK {
            return Err(Error::Invalid);
        }
        // Check the origin before applying a backwards length. A negative
        // length cannot rescue an unrepresentable SEEK_CUR or SEEK_END.
        let origin = base as i128 + start as i128;
        if origin < 0 {
            return Err(Error::Invalid);
        }
        if origin > i64::MAX as i128 {
            return Err(Error::Overflow);
        }
        let limit = i64::MAX as i128 + 1;
        let (low, high) = match length {
            0 => (origin, limit),
            ..=-1 => (origin + length as i128, origin),
            _ => (origin, origin + length as i128),
        };
        if low < 0 {
            return Err(Error::Invalid);
        }
        if high > limit {
            return Err(Error::Overflow);
        }
        Ok(Self {
            kind,
            start: low as u64,
            end: if high == limit { u64::MAX } else { high as u64 },
            owner: owner.into(),
        })
    }

    pub fn permitted(self, flags: u32) -> bool {
        match self.kind {
            READ => fd_can_read(flags),
            WRITE => fd_can_write(flags),
            UNLOCK => true,
            _ => false,
        }
    }
    fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }
    fn conflicts(self, request: Self) -> bool {
        self.owner != request.owner
            && request.kind != UNLOCK
            && (request.kind == WRITE || self.kind == WRITE)
            && self.overlaps(request)
    }
}

/// Sorted by owner then start. A single owner's intervals never overlap,
/// and adjacent intervals with the same mode are always coalesced.
#[derive(Default)]
pub struct Ranges(Vec<RecordLock>);
impl Ranges {
    pub fn as_slice(&self) -> &[RecordLock] {
        &self.0
    }
    pub fn release(&mut self, owner: u64) -> bool {
        let first = self.0.partition_point(|r| r.owner < owner);
        let last = self.0.partition_point(|r| r.owner <= owner);
        if first == last {
            return false;
        }
        self.0.drain(first..last);
        true
    }
    pub fn conflict(&self, request: RecordLock) -> Option<RecordLock> {
        self.0
            .iter()
            .filter(|r| r.conflicts(request))
            .min_by_key(|r| r.start)
            .copied()
    }

    /// Conflict check and update are one inode transaction. Return true if
    /// releasing or downgrading a range may have made a waiter runnable.
    pub fn set(&mut self, mut request: RecordLock) -> Result<bool, Error> {
        if request.kind > UNLOCK || request.start >= request.end {
            return Err(Error::Invalid);
        }
        if request.kind != UNLOCK && self.0.iter().any(|r| r.conflicts(request)) {
            return Err(Error::Conflict);
        }
        // Include touching neighbours only for same-mode coalescing.
        let first = self.0.partition_point(|r| {
            r.owner < request.owner
                || r.owner == request.owner
                    && (r.end < request.start || r.end == request.start && r.kind != request.kind)
        });
        let last = self.0.partition_point(|r| {
            r.owner < request.owner
                || r.owner == request.owner
                    && (r.start < request.end || r.start == request.end && r.kind == request.kind)
        });
        let old = &self.0[first..last];
        if old.is_empty() && request.kind == UNLOCK {
            return Ok(false);
        }
        let wake = old.iter().any(|r| {
            r.overlaps(request)
                && (request.kind == UNLOCK || request.kind == READ && r.kind == WRITE)
        });
        // At most two old fragments survive. Do not rebuild or sort the
        // entire inode, and never partially mutate on ENOLCK.
        let mut replacement = [request; 3];
        let mut n = 0;
        if let Some(left) = old.first().filter(|r| r.start < request.start) {
            if left.kind == request.kind {
                request.start = left.start;
            } else {
                replacement[n] = RecordLock {
                    end: request.start,
                    ..*left
                };
                n += 1;
            }
        }
        let right = old.last().filter(|r| r.end > request.end);
        if let Some(r) = right.filter(|r| r.kind == request.kind) {
            request.end = r.end;
        }
        if request.kind != UNLOCK {
            replacement[n] = request;
            n += 1;
        }
        if let Some(r) = right.filter(|r| r.kind != request.kind) {
            replacement[n] = RecordLock {
                start: request.end,
                ..*r
            };
            n += 1;
        }
        if self.0.len() - old.len() + n > MAX_RANGES {
            return Err(Error::NoLocks);
        }
        self.0.splice(first..last, replacement[..n].iter().copied());
        Ok(wake)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Flock {
    Shared,
    Exclusive,
    Unlock,
}
impl Flock {
    pub fn parse(operation: u32) -> Result<Self, Error> {
        match operation & !4 {
            1 => Ok(Self::Shared),
            2 => Ok(Self::Exclusive),
            8 => Ok(Self::Unlock),
            _ => Err(Error::Invalid),
        }
    }
}

#[derive(Default)]
pub struct WholeFile {
    readers: BTreeSet<u64>,
    writer: Option<u64>,
}
impl WholeFile {
    pub fn release(&mut self, owner: u64) -> bool {
        if self.writer == Some(owner) {
            self.writer = None;
            true
        } else {
            self.readers.remove(&owner)
        }
    }
    /// Conversions discard the old mode even on conflict. Keep notification
    /// separate from acquisition so failed upgrades can still wake a peer.
    pub fn apply(&mut self, owner: u64, operation: Flock) -> (Result<(), Error>, bool) {
        if operation == Flock::Shared && self.readers.contains(&owner)
            || operation == Flock::Exclusive && self.writer == Some(owner)
        {
            return (Ok(()), false);
        }
        let released = self.release(owner);
        match operation {
            Flock::Unlock => {}
            Flock::Shared if self.writer.is_none() => {
                self.readers.insert(owner);
            }
            Flock::Exclusive if self.writer.is_none() && self.readers.is_empty() => {
                self.writer = Some(owner)
            }
            _ => return (Err(Error::Conflict), released),
        }
        (Ok(()), released)
    }
}
