// SPDX-License-Identifier: GPL-3.0-or-later
//! Preflight the final layout, never intermediate holes in a fixed replacement.
//! A split counts virtual areas, independently of page descriptors and RSS.
use super::*;
use proc_maps::{Mapping, Mappings};
type Edit = (u64, u64, Option<Permissions>);

impl Memory {
    /// Set the VMA policy for this mm and its future children. Lowering a
    /// ceiling does not revoke existing mappings or prevent releasing them.
    pub fn bind_map_count(&mut self, count: MapCount) {
        if let Some(mm) = &self.shared {
            return mm.borrow_mut().bind_map_count(count);
        }
        self.max_map_count = Some(count);
    }

    pub(super) fn admit_region(
        &self,
        start: u64,
        end: u64,
        permissions: Option<Permissions>,
        origin: Option<&Mapping>,
    ) -> Result<(), MemoryError> {
        self.admit_regions(&[(start, end, permissions)], 1, |origins| {
            origins.remove(start, end);
            if let Some(mapping) = origin {
                origins.insert(start, mapping.clone());
            }
        })
    }

    pub(super) fn admit_protection(
        &self,
        start: u64,
        end: u64,
        p: Permissions,
    ) -> Result<(), MemoryError> {
        self.admit_regions(&[(start, end, Some(p))], 0, |_| {})
    }

    pub(super) fn admit_move(
        &self,
        old: u64,
        old_end: u64,
        new: u64,
        new_end: u64,
        p: Permissions,
    ) -> Result<(), MemoryError> {
        let source = (old, old_end, None);
        let target = (new, new_end, Some(p));
        let mut edits = [source, target];
        let n = if old == new {
            edits[0] = target;
            if new_end < old_end {
                edits[1] = (new_end, old_end, None);
                2
            } else {
                1
            }
        } else {
            if new < old {
                edits.swap(0, 1);
            }
            2
        };
        self.admit_regions(&edits[..n], 2, |origins| {
            let moved = origins.moved(old, old_end - old, new, new_end - new);
            origins.remove(old, old_end);
            origins.remove(new, new_end);
            origins.extend(moved);
        })
    }

    pub(super) fn admit_regions(
        &self,
        edits: &[Edit],
        extra_origins: usize,
        edit_origins: impl FnOnce(&mut Mappings),
    ) -> Result<(), MemoryError> {
        let limit = self
            .max_map_count
            .as_ref()
            .map_or(MapCount::DEFAULT, MapCount::get) as usize;
        let layout = self.region_layout.read();
        let index = &layout.index;
        // Two boundaries per edit or new origin. Remapping an existing
        // metadata run can duplicate both boundary fragments.
        let upper =
            index.count() + 2 * (layout.origins.spans().len() + 2 * edits.len() + extra_origins);
        if upper <= limit {
            return Ok(());
        }
        let mut origins = layout.origins.clone();
        edit_origins(&mut origins);
        // Count each origin boundary strictly inside a rights run once.
        // A file/name boundary coincident with a protection change is already
        // counted by the permission index. No walk of guest pages is needed.
        let extra = |origins: &Mappings, changes: &[Edit]| {
            let at = |address| {
                changes
                    .iter()
                    .find(|&&(a, b, _)| a <= address && address < b)
                    .map_or_else(|| index.at(address), |e| e.2)
            };
            let mut previous = None;
            let mut n = 0;
            for &(base, ref m) in origins.spans() {
                for edge in [base, m.end] {
                    if edge > 0
                        && previous != Some(edge)
                        && at(edge).is_some_and(|p| Some(p) == at(edge - 1))
                    {
                        n += 1;
                    }
                    previous = Some(edge);
                }
            }
            n
        };
        let projected = index.projected_count(edits) + extra(&origins, edits);
        if projected <= limit || projected <= index.count() + extra(&layout.origins, &[]) {
            Ok(())
        } else {
            Err(MemoryError::Limit)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const P: u64 = PAGE_SIZE;
    #[test]
    fn full_mm_replacements_and_adjacent_moves_use_the_final_layout() {
        let mut mm = Memory::default();
        let cap = MapCount::default();
        mm.bind_map_count(cap.clone());
        cap.set(2);
        mm.reserve(P, 3 * P, false).unwrap();
        mm.reserve(5 * P, P, false).unwrap();
        mm.reserve(2 * P, P, true).unwrap();
        mm.reserve(4 * P, P, false).unwrap();
        assert!(mm.is_reserved(P, 5 * P));
        mm.map(8 * P, 3 * P, Permissions::RW).unwrap();
        mm.write(9 * P, b"A").unwrap();
        let previous = mm.regions();
        let revision = mm.revision();
        assert_eq!(
            mm.map_fixed(9 * P, P, Permissions::R),
            Err(MemoryError::Limit)
        );
        assert_eq!(
            mm.remap(8 * P, 3 * P, 2 * P, P, true),
            Err(MemoryError::Limit)
        );
        assert_eq!(
            mm.remap(2 * P, P, 12 * P, P, false),
            Err(MemoryError::Limit)
        );
        assert_eq!(mm.regions(), previous);
        assert_eq!(mm.revision(), revision);
        assert_eq!(mm.read_array::<1>(9 * P).unwrap(), *b"A");
        mm.remap(8 * P, 3 * P, 11 * P, 3 * P, false).unwrap();
        assert_eq!(mm.read_array::<1>(12 * P).unwrap(), *b"A");
        mm.remap(P, 5 * P, 6 * P, 5 * P, false).unwrap();
        mm.remap(6 * P, 5 * P, 6 * P, 3 * P, false).unwrap();
        assert!(mm.is_reserved(6 * P, 3 * P));
        assert_eq!(mm.virtual_bytes(), 6 * P);
        let mut child = mm.clone();
        cap.set(1);
        assert_eq!(child.map_anonymous_live(20 * P, P), Err(MemoryError::Limit));
        child.unmap(6 * P, 3 * P).unwrap();
        assert!(mm.is_reserved(6 * P, 3 * P));
        cap.set(3);
        mm.map_anonymous_live(20 * P, P).unwrap();
        child.map_anonymous_live(20 * P, P).unwrap();
    }
    #[test]
    fn names_and_shared_origins_split_equal_permissions_only_once() {
        let mut mm = Memory::default();
        let cap = MapCount::default();
        mm.bind_map_count(cap.clone());
        cap.set(2);
        mm.map(P, 3 * P, Permissions::RW).unwrap();
        let name = Some(Arc::<[u8]>::from(&b"cache"[..]));
        assert_eq!(
            mm.name_anonymous(2 * P, P, name.clone()),
            Err(MemoryError::Limit)
        );
        mm.map_shared_anonymous(4 * P, P, Permissions::RW, false)
            .unwrap();
        assert_eq!(
            mm.map_shared_anonymous(5 * P, P, Permissions::RW, false),
            Err(MemoryError::Limit)
        );
        mm.protect(4 * P, P, Permissions::R).unwrap();
        mm.unmap(4 * P, P).unwrap();
        cap.set(3);
        mm.name_anonymous(2 * P, P, name).unwrap();
        mm.protect(2 * P, P, Permissions::R).unwrap();
        assert_eq!(mm.reserve(10 * P, P, false), Err(MemoryError::Limit));
        mm.name_anonymous(2 * P, P, None).unwrap();
        mm.protect(2 * P, P, Permissions::RW).unwrap();
        mm.reserve(10 * P, P, false).unwrap();
    }
    #[test]
    fn more_than_65536_guards_use_incremental_publication() {
        let mut mm = Memory::default();
        let mut registry = parallel::Registry::default();
        for i in 0..65537 {
            mm.reserve((i * 4 + 1) * P, 3 * P, false).unwrap();
            if i % 1024 == 0 {
                let view = mm.parallel_view(&mut registry).unwrap();
                assert!(matches!(
                    view.read_array::<1>((i * 4 + 1) * P),
                    Err(MemoryError::Permission { .. })
                ));
                drop(view);
                mm.commit_parallel().unwrap();
            }
        }
        assert_eq!(mm.virtual_bytes(), 65537 * 3 * P);
        assert_eq!(mm.resident_bytes(), 0);
        mm.unmap(2 * P, P).unwrap();
        mm.protect(6 * P, P, Permissions::RW).unwrap();
        let view = mm.parallel_view(&mut registry).unwrap();
        assert_eq!(
            view.read_array::<1>(2 * P),
            Err(MemoryError::Unmapped(2 * P))
        );
        assert_eq!(view.read_array::<1>(6 * P), Ok([0]));
        assert!(matches!(
            view.read_array::<1>(7 * P),
            Err(MemoryError::Permission { .. })
        ));
        assert!(registry.metrics.incremental_updates >= 64);
    }
}
