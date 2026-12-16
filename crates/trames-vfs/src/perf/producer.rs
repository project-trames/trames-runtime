// SPDX-License-Identifier: GPL-3.0-or-later
//! Concurrent producers reserve disjoint ring ranges. Only cursor arithmetic
//! runs under the slot. Copies, guest publication words and record formatting
//! may enter memory providers and must be outside it.
use alloc::vec::Vec;
use trames_shared::state::Slot;

#[derive(Default)]
pub(super) struct Producer(Slot<State>);
#[derive(Default)]
struct State {
    head: u64,
    published: u64,
    writers: usize,
    publishing: bool,
    ready: Option<Commit>,
    lost: u64,
    samples: u64,
    wakeup: u64,
    wakes: u64,
    paused: bool,
}
struct Commit {
    head: u64,
    wakes: u64,
}
pub(super) struct Record {
    pub(super) size: usize,
    pub(super) len: usize,
    pub(super) watermark: u64,
    pub(super) samples: Option<u64>,
}
enum Decision {
    Prefix,
    Lost,
    Write(u64, u64),
}
impl State {
    fn reserve(&mut self, record: &Record, prefix: Option<usize>, tail: Option<u64>) -> Decision {
        let mut needed = record.len;
        if !self.paused && self.lost != 0 {
            let Some(len) = prefix else {
                return Decision::Prefix;
            };
            needed += len;
        }
        let in_flight = self.head.wrapping_sub(self.published) as usize;
        // Even an overwrite mapping must never wrap onto a concurrent copy.
        // For a writable mapping leave one byte between head and user tail.
        let full = tail.is_some_and(|tail| {
            let unread = self.head.wrapping_sub(tail) as usize;
            needed > (record.size - 1).saturating_sub(unread)
        });
        if self.paused || full || needed > record.size - in_flight {
            self.lost = self.lost.saturating_add(1);
            return Decision::Lost;
        }
        let at = self.head;
        self.head = at.wrapping_add(needed as u64);
        self.writers += 1;
        let mut wake = self.head.wrapping_sub(self.wakeup) > record.watermark;
        if wake {
            self.wakeup = self.wakeup.wrapping_add(record.watermark);
        }
        if let Some(every) = record.samples {
            self.samples = self.samples.saturating_add(1);
            if self.samples >= every {
                self.samples -= every;
                wake = true;
            }
        }
        self.wakes = self.wakes.wrapping_add(u64::from(wake));
        Decision::Write(at, core::mem::take(&mut self.lost))
    }
    fn finish(&mut self) -> Option<Commit> {
        self.writers -= 1;
        if self.writers != 0 {
            return None;
        }
        // All reservations up to head have finished copying. A publisher
        // can be inside the data_head store, so hand off the next watermark
        // instead of racing its store or waiting for its vCPU.
        let mut commit = Commit {
            head: self.head,
            wakes: core::mem::take(&mut self.wakes),
        };
        if self.publishing {
            if let Some(earlier) = self.ready.take() {
                commit.wakes = commit.wakes.wrapping_add(earlier.wakes);
            }
            self.ready = Some(commit);
            None
        } else {
            self.publishing = true;
            Some(commit)
        }
    }
}
impl Producer {
    pub(super) fn pause(&self, paused: bool) {
        self.0.with(|state| state.paused = paused);
    }
    /// None means this attempt lost a record. Some(true) asks this caller
    /// to wake waiters for one or more fully published records.
    pub(super) fn submit(
        &self,
        record: Record,
        tail: impl Fn() -> Option<u64>,
        build: impl FnOnce() -> Vec<u8>,
        copy: impl FnOnce(u64, &[u8]),
        mut publish: impl FnMut(u64, u64),
    ) -> Option<bool> {
        let attempt = |prefix| {
            let tail = tail();
            self.0.with(|state| state.reserve(&record, prefix, tail))
        };
        let mut prefix = Vec::new();
        let mut decision = attempt(None);
        if matches!(decision, Decision::Prefix) {
            prefix = build();
            decision = attempt(Some(prefix.len()));
        }
        let Decision::Write(at, lost) = decision else {
            return None;
        };
        if lost == 0 {
            prefix.clear();
        } else {
            prefix[16..24].copy_from_slice(&lost.to_le_bytes());
        }
        copy(at, &prefix);
        let mut completed = self.0.with(State::finish);
        let mut wake = false;
        while let Some(commit) = completed {
            publish(commit.head, commit.wakes);
            wake |= commit.wakes != 0;
            completed = self.0.with(|state| {
                state.published = commit.head;
                let next = state.ready.take();
                state.publishing = next.is_some();
                next
            });
        }
        Some(wake)
    }
}
