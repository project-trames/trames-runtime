// SPDX-License-Identifier: GPL-3.0-or-later
//! Temporary mask ownership follows the accepted wait, even across a
//! worker change. Publish the returned mask under the original task lock.
use super::{AltStack, UNBLOCKABLE};

#[derive(Clone, Copy, Default)]
pub struct IoContext {
    pub mask: u64,
    pub wait_mask: Option<u64>,
    pub wait_generation: u64,
    pub frames: u32,
    pub alt_stack: AltStack,
}

impl IoContext {
    /// A new temporary lease supersedes earlier leases but preserves the
    /// mask from before the outermost interrupted wait.
    pub fn temporary(&mut self, mask: u64) -> u64 {
        self.wait_generation = self.wait_generation.wrapping_add(1);
        self.wait_mask.get_or_insert(self.mask);
        self.mask = mask & !UNBLOCKABLE;
        self.wait_generation
    }
    /// A retained event wait can adopt an already installed temporary mask.
    pub fn adopt_wait(&mut self, mask: u64) -> u64 {
        if self.wait_mask.is_none() {
            self.wait_generation = self.wait_generation.wrapping_add(1);
        }
        let original = *self.wait_mask.get_or_insert(self.mask);
        self.mask = mask & !UNBLOCKABLE;
        original
    }
    pub fn finish_temporary(&mut self, generation: u64) -> Option<u64> {
        if self.wait_generation != generation {
            return None;
        }
        self.restore_wait()
    }
    pub fn restore_wait(&mut self) -> Option<u64> {
        let mask = self.wait_mask.take()?;
        self.wait_generation = self.wait_generation.wrapping_add(1);
        self.mask = mask;
        Some(mask)
    }
    pub fn trace_mask(&mut self, mask: u64) {
        self.wait_generation = self.wait_generation.wrapping_add(1);
        self.wait_mask = None;
        self.mask = mask & !UNBLOCKABLE;
    }
    pub fn commit(&mut self, mask: u64, wait_mask: Option<u64>, frames: u32, alt_stack: AltStack) {
        if self.wait_mask != wait_mask {
            self.wait_generation = self.wait_generation.wrapping_add(1);
        }
        self.mask = mask;
        self.wait_mask = wait_mask;
        self.frames = frames;
        self.alt_stack = alt_stack;
    }
}
