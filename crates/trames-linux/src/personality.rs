// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-task Linux execution-domain word. Worker handles observe the original
//! task. A clone (including CLONE_THREAD) inherits an independent value.
use alloc::sync::Arc;
use trames_kernel::task::personality::Personality;
use trames_vfs::Errno;

#[derive(Clone, Default)]
pub struct TaskPersonality(Arc<Personality>);
impl TaskPersonality {
    pub fn call(&self, word: u64) -> Result<u64, Errno> {
        self.0.call(word)
    }
    pub(crate) fn fork(&self) -> Self {
        Self(Arc::new(self.0.fork()))
    }
    pub(crate) fn uname26(&self) -> bool {
        self.0.uname26()
    }
}
