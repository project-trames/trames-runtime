// SPDX-License-Identifier: GPL-3.0-or-later
//! Keep the standard containers and their types at Hosted API boundaries.
//! Use Default for empty tables so both implementations supply their builder.
#[cfg(feature = "hosted")]
pub type HashMap<K, V> = std::collections::HashMap<K, V>;
#[cfg(feature = "hosted")]
pub type HashSet<K> = std::collections::HashSet<K>;

#[cfg(not(feature = "hosted"))]
pub type HashMap<K, V> = hashbrown::HashMap<K, V, crate::hash::RandomState>;
#[cfg(not(feature = "hosted"))]
pub type HashSet<K> = hashbrown::HashSet<K, crate::hash::RandomState>;

pub mod hash_map {
    pub use crate::hash::DefaultHasher;
}

/// Ordered values inside a state::Catalog. Hosted edits in place, Guest
/// retains the tree root and copies only the modified path on publication.
#[cfg(feature = "hosted")]
pub type CatalogMap<K, V> = alloc::collections::BTreeMap<K, V>;
#[cfg(not(feature = "hosted"))]
pub type CatalogMap<K, V> = crate::intervals::Ordered<K, V>;

/// Work that can span an entire mapped file, including under direct reclaim.
/// Hosted has contiguous virtual allocations. Resident queues grow by pages.
#[cfg(feature = "hosted")]
pub type PageQueue<T> = alloc::collections::VecDeque<T>;
#[cfg(any(test, not(feature = "hosted")))]
mod page_queue;
#[cfg(not(feature = "hosted"))]
pub use page_queue::PageQueue;

mod page_slots;
pub use page_slots::{FileIndex, PageSlots};
