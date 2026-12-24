#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(missing_docs)]
//! A heap without a bootstrap allocator. Supply a [`SegmentSource`], share
//! an [`Arena`], and keep one [`Local`] per execution context.
//!
//! Small allocations use leased slices. Larger requests use contiguous
//! pages or go directly to the source. All nonzero Rust [`Layout`]s are
//! accepted subject to backing availability and the arena limit.
//!
//! [`Layout`]: core::alloc::Layout

use core::sync::atomic as atomics;

mod arena;
mod cache;
mod class;
mod directory;
#[cfg(feature = "bench-internals")]
#[doc(hidden)]
pub mod inspect;
mod pages;
mod protocol;
mod run;
mod segment;
mod slot;

pub use arena::{Advice, Arena, BufferedLocal, Local, SegmentSource};
pub use cache::{CachedSource, RegionAdvisor};
pub use run::PageRun;

/// Size and alignment of the backing allocation for pooled requests.
pub const SEGMENT_SIZE: usize = 2 * 1024 * 1024;
/// One small-object lease. Slice zero is reserved for metadata.
pub const SLICE_SIZE: usize = 32 * 1024;
/// Logical granularity of medium allocations, independent of OS page size.
pub const PAGE_SIZE: usize = 4096;
