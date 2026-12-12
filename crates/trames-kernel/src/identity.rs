// SPDX-License-Identifier: GPL-3.0-or-later
//! Task number allocation and Linux process/thread selection. Namespace
//! translation stays with the caller that owns the mapping.
use core::sync::atomic::{AtomicU32, Ordering};

/// Session-global task numbers. This is independent of namespace translations
/// and task admission; failed construction may consume an ID, never reuse one.
pub struct Ids(AtomicU32);
impl Default for Ids {
    fn default() -> Self {
        Self(AtomicU32::new(2)) // the initial task already owns ID 1
    }
}
impl Ids {
    pub fn allocate(&self) -> Option<u32> {
        self.0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
                id.checked_add(1).filter(|next| *next < i32::MAX as u32)
            })
            .ok()
    }
    pub fn created(&self) -> u32 {
        self.0.load(Ordering::Relaxed) - 1
    }
    /// Start a restored session's monotonically increasing ID space.
    pub fn from_next(next: u32) -> Self {
        assert!((2..i32::MAX as u32).contains(&next));
        Self(AtomicU32::new(next))
    }
}

/// The pair belongs to one PID namespace. A worker projects it once at
/// dispatch; a cold caller can select the requested global ID before lookup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskIds {
    pub tgid: u32,
    pub tid: u32,
}

impl TaskIds {
    #[inline]
    pub fn project(self, local: impl Fn(u32) -> u32) -> Self {
        let tgid = local(self.tgid);
        let tid = if self.tid == self.tgid {
            tgid
        } else {
            local(self.tid)
        };
        Self { tgid, tid }
    }

    /// Canonical session numbers after ABI decoding and entry policy.
    #[inline]
    pub fn query(self, number: u32) -> Option<u32> {
        match number {
            172 => Some(self.tgid),
            178 => Some(self.tid),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn projected_worker_and_single_lookup_agree() {
        for tid in [81, 92] {
            let ids = TaskIds { tgid: 81, tid };
            let local = |id| id - 80;
            let visible = ids.project(local);
            for call in [172, 178] {
                assert_eq!(visible.query(call), ids.query(call).map(local));
            }
            assert_eq!(visible.query(172), Some(1));
            assert_eq!(visible.query(178), Some(tid - 80));
            assert_eq!(visible.query(173), None); // parent is a live lookup
        }
    }
}
