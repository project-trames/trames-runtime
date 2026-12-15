// SPDX-License-Identifier: GPL-3.0-or-later
//! Live memory observations. Capacity is metadata, never an admission quota.
use alloc::sync::Arc;
mod index;
pub use index::{next_weak_sweep, RetainedIndex, WeakIndex};
pub mod raw;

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

/// Kernel-wide vm.max_map_count policy. Each mm counts its own VMAs.
/// Changing the scalar publishes no other state and revokes no mappings.
#[derive(Clone)]
pub struct MapCount(Arc<core::sync::atomic::AtomicU32>);
impl Default for MapCount {
    fn default() -> Self {
        Self(Arc::new(core::sync::atomic::AtomicU32::new(Self::DEFAULT)))
    }
}
impl MapCount {
    /// Preserve the limit previously advertised by the virtual procfs.
    pub const DEFAULT: u32 = 4_194_304;
    pub fn get(&self) -> u32 {
        self.0.load(core::sync::atomic::Ordering::Relaxed)
    }
    pub fn set(&self, value: u32) {
        self.0.store(value, core::sync::atomic::Ordering::Relaxed)
    }
}

/// Contiguous file or shmem mappings can retain their original page provider.
/// The cutoff only selects a representation. Both have identical admission.
pub const fn sparse_backing(len: u64) -> bool {
    len > 2 * 1024 * 1024
}

/// Canonical pages of a fixed-size object, indexed independently of its
/// virtual mappings. The caller owns synchronization during a cold lookup.
pub struct SparsePages<T> {
    count: u64,
    reached: alloc::collections::BTreeMap<u64, Arc<T>>,
}
impl<T> SparsePages<T> {
    pub fn new(count: u64) -> Self {
        Self {
            count,
            reached: Default::default(),
        }
    }
    pub fn get(&self, index: u64) -> Option<Arc<T>> {
        self.reached.get(&index).cloned()
    }
    pub fn resolve(&mut self, index: u64, create: impl FnOnce() -> T) -> Option<Arc<T>> {
        (index < self.count).then(|| {
            self.reached
                .entry(index)
                .or_insert_with(|| Arc::new(create()))
                .clone()
        })
    }
}
