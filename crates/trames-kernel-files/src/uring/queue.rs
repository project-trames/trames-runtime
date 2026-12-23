// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-ring request ordering. The embedding owns pending, executing and
//! retired resources. Only logical request identities enter these sets.
use super::*;
use alloc::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy)]
pub struct Entry<'a> {
    pub sqe: &'a UringSqe,
    pub sequence: u64,
    pub dependency: Option<(u64, bool)>,
    pub timeout_target: Option<u64>,
    pub started: bool,
}

#[derive(Default)]
pub struct Queue {
    pub head: u32,
    pub tail: u32,
    pub dropped: u32,
    pub next: u64,
    pub active: BTreeSet<u64>,
    drains: BTreeSet<u64>,
    pub dependencies: BTreeMap<u64, usize>,
    pub completed: BTreeMap<u64, bool>,
    pub multishot_cursor: u64,
    pub completion_count: u64,
    pub timeout_completions: u32,
    pub overflow: VecDeque<(u64, i32, u32)>,
}

impl Queue {
    /// Readiness never drains overflow. A reader can issue GETEVENTS
    /// to flush completions after making room through its CQ mapping.
    pub fn poll(&self, layout: Layout, memory: &impl RingMemory, mask: u16) -> (u16, [u64; 2]) {
        use crate::poll_mask::{READ_NORMAL, WRITE_NORMAL};
        let mut ready = 0;
        if mask & READ_NORMAL != 0
            && (!self.overflow.is_empty() || layout.ready(memory, self.tail) != 0)
        {
            ready |= mask & READ_NORMAL;
        }
        if mask & WRITE_NORMAL != 0
            && memory.load_word(4).wrapping_sub(self.head) < layout.entries()
        {
            ready |= mask & WRITE_NORMAL;
        }
        (ready, self.epochs())
    }

    pub fn epochs(&self) -> [u64; 2] {
        [self.tail as u64, self.head as u64]
    }

    /// A retry or subsequent shot must not add another predecessor pin.
    pub fn insert(&mut self, r: Entry<'_>) {
        if !self.active.insert(r.sequence) {
            return;
        }
        if r.sqe.flags() & 2 != 0 {
            self.drains.insert(r.sequence);
        }
        if let Some((parent, _)) = r.dependency {
            *self.dependencies.entry(parent).or_default() += 1;
        }
    }

    pub fn eligible(&self, r: Entry<'_>) -> bool {
        let linked = r.sqe.opcode() == 15;
        // A link timeout alone may bypass its own predecessor. Only
        // the first two keys can influence either test.
        let earlier = |set: &BTreeSet<u64>| {
            set.iter()
                .copied()
                .find(|&id| !linked || r.timeout_target != Some(id))
                .is_some_and(|id| id < r.sequence)
        };
        !earlier(&self.drains)
            && !(r.sqe.flags() & 2 != 0 && earlier(&self.active))
            && (linked
                || r.dependency
                    .is_none_or(|(id, _)| self.completed.contains_key(&id)))
    }

    pub fn cancelled_link(&self, r: Entry<'_>) -> bool {
        r.sqe.opcode() != 15
            && r.dependency
                .is_some_and(|(id, hard)| !hard && self.completed.get(&id) == Some(&false))
    }

    /// Terminal completion retires one sequence. Intermediate completions
    /// advance the CQ and timeout observers but retain all dependencies.
    pub fn post(&mut self, r: Entry<'_>, result: Result<i32>, flags: u32, terminal: Option<bool>) {
        if let Some(success) = terminal {
            self.active.remove(&r.sequence);
            self.drains.remove(&r.sequence);
            if self.dependencies.contains_key(&r.sequence) {
                self.completed.insert(r.sequence, success);
            }
            if let Some((parent, _)) = r.dependency {
                if let Some(count) = self.dependencies.get_mut(&parent) {
                    *count -= 1;
                    if *count == 0 {
                        self.dependencies.remove(&parent);
                        self.completed.remove(&parent);
                    }
                }
            }
        }
        if !matches!(r.sqe.opcode(), 11 | 15) {
            self.completion_count = self.completion_count.saturating_add(1);
        }
        if r.sqe.opcode() == 11 && r.started {
            self.timeout_completions = self.timeout_completions.wrapping_add(1);
        }
        self.overflow.push_back((
            r.sqe.user_data(),
            result.unwrap_or_else(|e| -(e.0 as i32)),
            flags,
        ));
    }

    pub fn flush(&mut self, layout: Layout, memory: &impl RingMemory) -> Result<u64> {
        layout.flush(memory, &mut self.tail, &mut self.overflow)
    }
}

impl UringSqe {
    pub fn successful(&self, result: Result<i32>, requested: u64) -> bool {
        result.is_ok_and(|n| {
            !matches!(self.opcode(), 1 | 2 | 4 | 5 | 22 | 23 | 26 | 27) || n as u64 == requested
        })
    }

    // RECV recycles an unused selection even if a zero-length datagram
    // left the socket queue. Neither EOF nor an empty packet publishes a bid.
    pub fn consumes_buffer(&self, result: Result<i32>) -> bool {
        result != Err(Errno(11)) && (self.opcode() != 27 || matches!(result,Ok(n) if n>0))
    }

    pub fn more(&self, value: i32, shots: u64) -> bool {
        self.multishot()
            && match self.opcode() {
                6 | 13 => value >= 0,
                27 => value > 0,
                11 => {
                    matches!(value, 0 | -62)
                        && (self.timeout_offset() == 0 || shots < u64::from(self.timeout_offset()))
                }
                _ => false,
            }
    }
}

pub struct UringRunning {
    // The issuer owns the request outside the ring gate. Task exit revokes
    // permission to requeue it, but cannot discard an actual I/O result.
    pub(super) task: u32,
    pub(super) exiting: bool,
    pub owner: u64,
    pub key: Option<usize>,
    pub data: u64,
    pub opcode: u8,
}

/// A cancellation uses the retained description identity, never the
/// file now occupying a reused descriptor. Match executing requests with
/// the same predicate as pending requests to distinguish EALREADY/ENOENT.
pub struct Cancel {
    key: Option<usize>,
    data: u64,
    operation: u8,
    flags: u32,
    opcode: u8,
}
impl Cancel {
    pub fn validate(s: &UringSqe) -> Result<()> {
        let flags = s.op_flags();
        match s.opcode() {
            7 | 12 if flags == 0 => Ok(()),
            14 if flags & !63 == 0
                && s.offset() == 0
                && (flags & 4 == 0 || flags & (2 | 32) == 0) =>
            {
                Ok(())
            }
            _ => Err(Errno(22)),
        }
    }
    pub fn decode(s: &UringSqe, key: Option<usize>) -> Result<Self> {
        Self::validate(s)?;
        let flags = s.op_flags();
        Ok(Self {
            key,
            data: s.address(),
            operation: s.opcode(),
            flags,
            opcode: s.length() as u8,
        })
    }
    pub fn all(&self) -> bool {
        self.flags & 5 != 0
    }
    pub fn matches(&self, target: &UringRunning) -> bool {
        // The ring is the cancellation domain. A shared ring may be
        // controlled from a peer mm without touching that mm's user bytes.
        (self.flags & 4 != 0
            || ((self.flags & 2 == 0 || target.key.is_some() && target.key == self.key)
                && (self.flags & 32 == 0 || target.opcode == self.opcode)
                && (self.flags & (2 | 32) != 0 && self.flags & 16 == 0
                    || target.data == self.data)))
            && matches!((self.operation, target.opcode), (14, _) | (7, 6) | (12, 11))
    }
}
