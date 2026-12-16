// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-inode transaction admission. Retain a lease or a waiter across
//! daemon requests, never a short gate. Callers deliver wakeups after release.
use core::sync::atomic::{AtomicUsize, Ordering};
use trames_shared::state::Slot;

const WRITER: usize = 1;
const WAITING: usize = 2;
const READER: usize = 4;
#[derive(Default)]
pub(super) struct Admission {
    access: AtomicUsize,
    writers: Slot<usize>,
}
impl Admission {
    pub(super) fn register(&self) {
        self.writers.with(|writers| {
            *writers += 1;
            if *writers == 1 {
                self.access.fetch_or(WAITING, Ordering::Relaxed);
            }
        });
    }
    pub(super) fn unregister(&self) -> bool {
        self.writers.with(|writers| {
            *writers -= 1;
            *writers == 0 && self.access.fetch_and(!WAITING, Ordering::Relaxed) & WRITER == 0
        })
    }
    pub(super) fn release_write(&self) {
        self.access.fetch_and(!WRITER, Ordering::Release);
    }
    pub(super) fn release_read(&self) -> bool {
        self.access.fetch_sub(READER, Ordering::Release) & !WAITING == READER
    }
    pub(super) fn try_write(&self) -> bool {
        self.access
            .try_update(Ordering::Acquire, Ordering::Relaxed, |state| {
                (state & !WAITING == 0).then_some(state | WRITER)
            })
            .is_ok()
    }
    pub(super) fn try_read(&self) -> bool {
        self.access
            .try_update(Ordering::Acquire, Ordering::Relaxed, |state| {
                if state & (WRITER | WAITING) == 0 {
                    state.checked_add(READER)
                } else {
                    None
                }
            })
            .is_ok()
    }
    pub(super) fn writing(&self) -> bool {
        self.access.load(Ordering::Acquire) & WRITER != 0
    }
    pub(super) fn write_ready(&self) -> bool {
        self.access.load(Ordering::Acquire) & !WAITING == 0
    }
    pub(super) fn read_ready(&self) -> bool {
        self.access.load(Ordering::Acquire) & (WRITER | WAITING) == 0
    }
}
