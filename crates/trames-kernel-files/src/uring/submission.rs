// SPDX-License-Identifier: GPL-3.0-or-later
//! SQ import is speculative until commit. The embedding holds the ring's
//! serialization guard throughout, and can abandon an import for a checkpoint
//! without consuming user slots, ids or links.
use super::*;
use alloc::vec::Vec;

pub struct Submission {
    pub sqe: UringSqe,
    pub sequence: u64,
    pub dependency: Option<(u64, bool)>,
    pub defer_file: bool,
    pub cancelled: bool,
}

impl Submission {
    pub fn entry(&self) -> Entry<'_> {
        Entry {
            sqe: &self.sqe,
            sequence: self.sequence,
            dependency: self.dependency,
            timeout_target: None,
            started: false,
        }
    }
}

pub struct Batch<'a, M> {
    memory: &'a M,
    layout: Layout,
    head: u32,
    next: u64,
    left: u32,
    submitted: u32,
    dropped: bool,
    previous: Option<(u64, bool)>,
    chain_start: usize,
    failed: bool,
    files_changed: bool,
}

impl Queue {
    pub fn batch<'a, M: RingMemory>(
        &self,
        layout: Layout,
        memory: &'a M,
        requested: u32,
    ) -> Batch<'a, M> {
        let available = memory.load_word(4).wrapping_sub(self.head);
        Batch {
            memory,
            layout,
            head: self.head,
            next: self.next,
            left: available.min(layout.entries()).min(requested),
            submitted: 0,
            dropped: false,
            previous: None,
            chain_start: 0,
            failed: false,
            files_changed: false,
        }
    }

    /// A MORE completion must fit in the mapped CQ. Count staged CQEs
    /// ahead of this shot, including completions from concurrent workers.
    /// When full, the terminal CQE can still use ordered overflow storage.
    pub fn shot_fits(&self, layout: Layout, memory: &impl RingMemory) -> bool {
        self.overflow.len() < (layout.cq_entries() - layout.ready(memory, self.tail)) as usize
    }
}

impl<M: RingMemory> Batch<'_, M> {
    /// Try the entire batch first. A real allocation failure may shorten
    /// the prefix, but even a full CQ must allow new cancellation requests.
    pub fn reserve<T>(
        &mut self,
        queue: &mut Queue,
        pending: &mut VecDeque<T>,
        prepared: &mut Vec<T>,
    ) -> Result<()> {
        let running = queue.active.len().saturating_sub(pending.len());
        while self.left != 0 {
            let n = self.left as usize;
            if prepared.try_reserve_exact(n).is_ok()
                && pending.try_reserve(running + n).is_ok()
                && queue.overflow.try_reserve(queue.active.len() + n).is_ok()
            {
                return Ok(());
            }
            self.left /= 2;
            if self.left == 0 {
                return Err(Errno(11));
            }
        }
        Ok(())
    }

    /// A broken SQ array entry consumes one slot and ends this enter,
    /// without creating a request or contributing to the submitted count.
    pub fn take(&mut self) -> Option<Submission> {
        if self.left == 0 {
            return None;
        }
        let slot = self.head;
        self.head = self.head.wrapping_add(1);
        let Some(sqe) = self.layout.sqe(self.memory, slot) else {
            self.dropped = true;
            self.left = 0;
            return None;
        };
        self.left -= 1;
        let dependency = self.previous;
        if dependency.is_none() {
            self.chain_start = self.submitted as usize;
            self.failed = false;
        }
        self.submitted += 1;
        self.next = self.next.wrapping_add(1);
        let sequence = self.next;
        let defer_file = self.files_changed || dependency.is_some() || sqe.flags() & 2 != 0;
        self.files_changed |= sqe.changes_files();
        self.previous = (sqe.flags() & 12 != 0).then_some((sequence, sqe.flags() & 8 != 0));
        Some(Submission {
            sqe,
            sequence,
            dependency,
            defer_file,
            cancelled: self.failed,
        })
    }

    /// A missing source description is an issue error. Only structural
    /// failures cancel earlier members before any part of the chain runs.
    pub fn prepared<R: super::request::Operation>(
        &mut self,
        prior: &mut [R],
        r: &mut R,
        cancelled: bool,
    ) {
        if r.error.is_some_and(|e| e != Errno(9)) {
            for item in &mut prior[self.fail_preparation()] {
                item.error = Some(Errno(125));
            }
        } else if cancelled {
            r.error = Some(Errno(125));
        }
    }

    /// Preparation failed before any member of this chain ran. Cancel
    /// earlier members once, keep importing an open link, and stop on a
    /// failed final member unless the ring requested SUBMIT_ALL.
    pub fn fail_preparation(&mut self) -> core::ops::Range<usize> {
        if self.previous.is_none() && self.layout.flags & SUBMIT_ALL == 0 {
            self.left = 0;
        }
        let end = self.submitted as usize - 1;
        let start = if self.failed { end } else { self.chain_start };
        self.failed = true;
        start..end
    }

    /// Returns the syscall count and whether SQ space was released.
    pub fn commit(self, queue: &mut Queue) -> (u32, bool) {
        queue.head = self.head;
        queue.next = self.next;
        queue.dropped = queue.dropped.wrapping_add(u32::from(self.dropped));
        self.layout.publish(self.memory, queue.head, queue.dropped);
        (self.submitted, self.submitted != 0 || self.dropped)
    }
}
