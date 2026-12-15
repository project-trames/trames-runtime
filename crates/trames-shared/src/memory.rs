// SPDX-License-Identifier: GPL-3.0-or-later
//! Live memory observations. Capacity is metadata, never an admission quota.
use alloc::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryInfo {
    pub total: usize,
    pub free: usize,
    pub available: usize,
}
pub type MemorySource = Arc<dyn Fn() -> MemoryInfo + Send + Sync>;

#[cfg(feature = "hosted")]
#[path = "host_memory.rs"]
mod host;
#[cfg(feature = "hosted")]
pub use host::source as native_source;
