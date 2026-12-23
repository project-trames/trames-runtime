// SPDX-License-Identifier: GPL-3.0-or-later
//! The same original native allocation supplies mm RSS and cgroup statistics.
//! Registration and conversion happen at extent admission/joined checkpoints;
//! guest loads and stores have no accounting work.
use super::*;

#[derive(Default)]
pub(crate) struct NativeUsage {
    entries: Catalog<Entries>,
    // A conservative ceiling, including transferred offsets and dead entries
    // until the next query. It never understates this index's native RSS.
    // Only admission, index pruning and clear change it, never guest accesses.
    capacity: AtomicUsize,
}

#[derive(Clone, Default)]
struct Entries {
    ranges: trames_shared::intervals::Index<(Weak<NativeCharge>, usize)>,
    capacity: usize,
}

impl NativeUsage {
    fn update<R>(&self, apply: impl Fn(&mut Entries) -> R) -> R {
        self.entries.edit_and_publish(apply, |entries| {
            self.capacity.store(entries.capacity, Relaxed)
        })
    }
    pub(crate) fn register(&self, charge: &Arc<NativeCharge>, bytes: usize) {
        self.update(|entries| {
            let key = Arc::as_ptr(charge) as usize as u64;
            if let Some((_, old)) = entries.ranges.insert(key, (Arc::downgrade(charge), bytes)) {
                entries.capacity -= old;
            }
            entries.capacity += bytes;
        });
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
        let (charges, retired) = self.entries.inspect(|entries| {
            let mut charges = Vec::new();
            let mut retired = Vec::new();
            for (key, (entry, _)) in &entries.ranges {
                if let Some(charge) = entry.upgrade() {
                    charges.push(charge);
                } else {
                    retired.push(*key);
                }
            }
            (charges, retired)
        });
        if !retired.is_empty() {
            let capacity = self.update(|entries| {
                for key in &retired {
                    // A clear and re-registration can recycle the address.
                    if entries
                        .ranges
                        .get(key)
                        .is_some_and(|(old, _)| old.strong_count() == 0)
                    {
                        let (_, bytes) = entries.ranges.remove(key).unwrap();
                        entries.capacity -= bytes;
                    }
                }
                entries.capacity
            });
            if threshold.is_some_and(|limit| capacity <= limit) {
                return None;
            }
        }
        Some(charges.iter().fold(0usize, |sum, charge| {
            sum.saturating_add(charge.resident_bytes())
        }))
    }
    pub(crate) fn has_live(&self) -> bool {
        self.entries.inspect(|entries| {
            entries
                .ranges
                .iter()
                .any(|(_, (entry, _))| entry.strong_count() != 0)
        })
    }
    pub(crate) fn clear(&self) {
        drop(self.update(core::mem::take));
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
    /// The original Charge grants exclusive admission for this transfer.
    /// A resident page arrives with a unique, preallocated root lease.
    /// Rebinding cannot allocate or fail after the first bitmap change.
    pub(crate) fn materialize(
        &self,
        offset: usize,
        mut lease: Option<Arc<PhysicalCharge>>,
    ) -> Option<Arc<PhysicalCharge>> {
        let page = offset / PAGE_SIZE as usize;
        self.materialized[page / 64].fetch_or(1 << (page % 64), Relaxed);
        let target = Arc::get_mut(lease.as_mut()?).expect("unpublished native lease");
        target.0 = self.group.clone();
        let bytes = PAGE_SIZE as usize;
        let mut cursor = self.group.as_deref();
        while let Some(group) = cursor {
            group.current.fetch_add(bytes, Relaxed);
            cursor = group.parent.as_deref();
        }
        if let Some(group) = &self.group {
            group.account_kind(CgroupMemoryKind::Anonymous, bytes, true);
        }
        lease
    }
}
