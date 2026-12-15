// SPDX-License-Identifier: GPL-3.0-or-later
//! The same original native allocation supplies mm RSS and cgroup statistics.
//! Registration and conversion happen at extent admission/joined checkpoints;
//! guest loads and stores have no accounting work.
use super::*;

#[derive(Default)]
pub(crate) struct NativeUsage {
    entries: parking_lot::Mutex<alloc::collections::BTreeMap<usize, (Weak<NativeCharge>, usize)>>,
    // A conservative ceiling, including transferred offsets and dead entries
    // until the next query. It never understates this index's native RSS.
    // Only admission, index pruning and clear change it, never guest accesses.
    capacity: AtomicUsize,
}

impl NativeUsage {
    pub(crate) fn register(&self, charge: &Arc<NativeCharge>, bytes: usize) {
        let mut entries = self.entries.lock();
        self.capacity.fetch_add(bytes, Relaxed);
        if let Some((_, old)) = entries.insert(
            Arc::as_ptr(charge) as usize,
            (Arc::downgrade(charge), bytes),
        ) {
            self.capacity.fetch_sub(old, Relaxed);
        }
    }
    pub(crate) fn resident_bytes(&self) -> usize {
        self.query(None).unwrap()
    }
    /// None proves that native RSS cannot exceed the supplied threshold.
    /// This can skip a peak update, but never a current/stat residency query.
    pub(crate) fn resident_bytes_above(&self, threshold: usize) -> Option<usize> {
        self.query(Some(threshold))
    }
    fn query(&self, threshold: Option<usize>) -> Option<usize> {
        if threshold.is_some_and(|limit| self.capacity.load(Relaxed) <= limit) {
            return None;
        }
        let charges: Vec<_> = {
            let mut entries = self.entries.lock();
            let mut retired = 0;
            entries.retain(|_, (entry, bytes)| {
                let live = entry.strong_count() != 0;
                if !live {
                    retired += *bytes;
                }
                live
            });
            let capacity = self.capacity.fetch_sub(retired, Relaxed) - retired;
            if threshold.is_some_and(|limit| capacity <= limit) {
                return None;
            }
            entries
                .values()
                .filter_map(|(entry, _)| entry.upgrade())
                .collect()
        };
        Some(charges.iter().fold(0usize, |sum, charge| {
            sum.saturating_add(charge.resident_bytes())
        }))
    }
    pub(crate) fn has_live(&self) -> bool {
        self.entries
            .lock()
            .values()
            .any(|(entry, _)| entry.strong_count() != 0)
    }
    pub(crate) fn clear(&self) {
        let mut entries = self.entries.lock();
        entries.clear();
        self.capacity.store(0, Relaxed);
    }
}

pub(crate) struct NativeCharge {
    range: Weak<dyn crate::HardwareRange>,
    group: Option<Arc<MemoryCgroup>>,
    // Exclude transferred offsets, not a byte count: host residency can change
    // independently after a page has become an ordinary physical lease.
    materialized: Box<[core::sync::atomic::AtomicU64]>,
}
impl NativeCharge {
    pub(crate) fn new(range: &Arc<dyn crate::HardwareRange>) -> Arc<Self> {
        let group = SOURCE.with(|source| {
            source
                .borrow()
                .as_ref()
                .and_then(Binding::resolve)
                .and_then(|(_, group)| group)
        });
        let charge = Arc::new(Self {
            range: Arc::downgrade(range),
            group,
            materialized: (0..range.len().div_ceil(PAGE_SIZE as usize * 64))
                .map(|_| core::sync::atomic::AtomicU64::new(0))
                .collect(),
        });
        let mut cursor = charge.group.as_deref();
        while let Some(group) = cursor {
            group.native.register(&charge, range.len());
            cursor = group.parent.as_deref();
        }
        charge
    }
    fn resident_bytes(&self) -> usize {
        self.range.upgrade().map_or(0, |range| {
            if self.materialized.iter().all(|word| word.load(Relaxed) == 0) {
                return range.resident_bytes();
            }
            let mut pages = vec![0; range.len() / PAGE_SIZE as usize];
            if range.residency(0, &mut pages).is_err() {
                pages.fill(1);
            }
            pages
                .iter()
                .enumerate()
                .filter(|(i, resident)| {
                    **resident != 0
                        && self.materialized[i / 64].load(Relaxed) & (1 << (i % 64)) == 0
                })
                .count()
                * PAGE_SIZE as usize
        })
    }
    pub(crate) fn page_resident(&self, offset: usize) -> Result<bool, MemoryError> {
        let range = self
            .range
            .upgrade()
            .expect("original native page retains its storage");
        let mut resident = [0];
        range.residency(offset, &mut resident)?;
        Ok(resident[0] != 0)
    }
    /// Transfer an already resident granule to its original physical lease.
    /// This is not a new allocation or a migration to the current task's group.
    /// The original Charge's object lock makes each transfer unique.
    pub(crate) fn materialize(&self, offset: usize, resident: bool) -> Option<Arc<PhysicalCharge>> {
        let page = offset / PAGE_SIZE as usize;
        self.materialized[page / 64].fetch_or(1 << (page % 64), Relaxed);
        if !resident {
            return None;
        }
        let bytes = PAGE_SIZE as usize;
        let mut cursor = self.group.as_deref();
        while let Some(group) = cursor {
            group.current.fetch_add(bytes, Relaxed);
            cursor = group.parent.as_deref();
        }
        if let Some(group) = &self.group {
            group.account_kind(CgroupMemoryKind::Anonymous, bytes, true);
        }
        Some(Arc::new(PhysicalCharge(
            self.group.clone(),
            CgroupMemoryKind::Anonymous,
            None,
            AtomicBool::new(false),
        )))
    }
}
