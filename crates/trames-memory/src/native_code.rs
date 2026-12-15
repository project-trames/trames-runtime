// SPDX-License-Identifier: GPL-3.0-or-later
//! Native page and batch metadata. Protected operand aliases and
//! fault recovery are available only with the Unix signal adapter.
#[cfg(unix)]
mod host;
#[cfg(unix)]
pub(crate) use host::recovery;
#[cfg(unix)]
pub use host::{NativeCodeFixups, NativeOperand};

/// Protected aliases of the canonical bytes, never kernel/native RW pointers.
/// A zero pointer declines that access. See CpuMemory::cpu_native_page.
pub struct NativePage {
    pub base: u64,
    pub read: usize,
    pub write: usize,
    pub writer: crate::PageWriter,
}

/// Software-bounded private CPU page loan. These pointers may name kernel/heap
/// storage and MUST NOT be supplied to NativeOperand::alias or fault-based
/// variable-length instructions. Callers check page bounds before every access;
/// the cpu_native_page retirement/permission contract otherwise applies.
#[derive(Clone, Copy)]
pub struct DirectPage {
    pub base: u64,
    pub read: usize,
    pub write: usize,
    pub writer: crate::PageWriter,
}
impl From<NativePage> for DirectPage {
    fn from(page: NativePage) -> Self {
        Self {
            base: page.base,
            read: page.read,
            write: page.write,
            writer: page.writer,
        }
    }
}
impl From<crate::InterpreterPage> for DirectPage {
    fn from(page: crate::InterpreterPage) -> Self {
        Self {
            base: page.base,
            read: page.read as usize,
            write: page.write as usize,
            writer: page.writer,
        }
    }
}

/// Frozen-View RAM metadata. Unlike NativePage, bytes require the original
/// 64-byte region ownership for every access; no Rust byte reference is lent.
/// Select the immutable admitted backend: null stripes uses held; otherwise
/// CLZ(single_region_mask) & 7 selects a 128-byte-stride AtomicU64. Multi-region
/// native batches use the provider guards rather than this scalar export.
/// A writer must recheck `unmonitored` after acquiring its region. Initialization
/// of the first software monitor permanently revokes this write fast path.
pub struct SharedNativePage {
    pub base: u64,
    pub read: usize,
    pub write: usize,
    pub writer: crate::PageWriter,
    pub held: *const core::sync::atomic::AtomicU64,
    /// Optional eight 128-byte-stride lock words. CLZ(region_mask) & 7 selects
    /// the word, retaining the original mask; null selects the original held.
    pub stripes: *const core::sync::atomic::AtomicU64,
    pub unmonitored: *const core::sync::atomic::AtomicBool,
    /// Non-executable publication version; advance once more before revoking a
    /// cached write export, after its native stores have finished.
    pub version: *const core::sync::atomic::AtomicU64,
}

/// A bounded interval used by one synchronous, region-owned native batch.
#[derive(Clone, Copy)]
pub struct NativeBatchRange {
    pub address: u64,
    pub length: usize,
    pub read: bool,
    pub write: bool,
}
