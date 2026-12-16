// SPDX-License-Identifier: GPL-3.0-or-later
//! Original per-thread comm bytes. Only actual updates/observers synchronize.
use alloc::sync::Arc;
use trames_shared::prelude::*;
use trames_shared::state::Slot;

#[derive(Clone, Default)]
pub struct TaskName(Arc<Slot<[u8; 16]>>);
impl core::fmt::Debug for TaskName {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("TaskName").field(&self.bytes()).finish()
    }
}
impl TaskName {
    pub fn set(&self, bytes: &[u8]) {
        let mut value = [0; 16];
        let count = bytes.len().min(15);
        value[..count].copy_from_slice(&bytes[..count]);
        self.0.replace(value);
    }
    pub fn bytes(&self) -> [u8; 16] {
        self.0.get()
    }
    pub fn get(&self) -> Vec<u8> {
        let value = self.bytes();
        value[..value.iter().position(|b| *b == 0).unwrap_or(15)].to_vec()
    }
    /// Linux clone/fork inherits comm's value, including CLONE_THREAD/CLONE_VM;
    /// a new task never shares future name changes with its creator.
    pub fn fork(&self) -> Self {
        Self(Arc::new(Slot::new(self.bytes())))
    }
}
