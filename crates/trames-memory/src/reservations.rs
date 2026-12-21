// SPDX-License-Identifier: GPL-3.0-or-later
//! Anonymous inaccessible ranges: virtual ownership without page allocations.
use super::*;
impl Memory {
    pub fn virtual_bytes(&self) -> u64 {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().virtual_bytes();
        }
        self.owner.mm.region_layout.read().index.bytes()
    }
    pub fn validate_mapped(&self, address: u64, len: u64) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().validate_mapped(address, len);
        }
        let end = Self::mapping_end(address, len)?;
        self.check_mapped_range(address, end)
    }
    pub fn is_reserved(&self, address: u64, len: u64) -> bool {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().is_reserved(address, len);
        }
        Self::mapping_end(address, len).is_ok_and(|end| self.reservation(address, end))
    }
    pub(super) fn reservation(&self, start: u64, end: u64) -> bool {
        !self.owner.anonymous.overlaps(start, end)
            && self.owner.pages.range(start..end).next().is_none()
            && self
                .owner
                .mm
                .region_layout
                .read()
                .index
                .covers_with(start..end, |p| p == Permissions::NONE)
    }
    // Called only after validating coverage. Within a mapped interval the
    // holes in the union of explicit pages and templates are reservations.
    // A denied backed page keeps its bytes. Never walk one slot per guard.
    pub(super) fn unbacked_intervals(
        &self,
        start: u64,
        end: u64,
    ) -> impl Iterator<Item = (u64, u64)> + '_ {
        let mut pages = self
            .owner
            .pages
            .range(start..end)
            .map(|(&a, _)| (a, a + PAGE_SIZE))
            .peekable();
        let mut ranges = self
            .owner
            .anonymous
            .overlapping(start, end)
            .map(|(a, r)| (a, r.end))
            .peekable();
        let mut at = start;
        core::iter::from_fn(move || {
            while at < end {
                let (base, stop) = match (pages.peek(), ranges.peek()) {
                    (Some(p), Some(r)) if p.0 < r.0 => pages.next(),
                    (Some(_), None) => pages.next(),
                    _ => ranges.next(),
                }
                .unwrap_or((end, end));
                let lo = at;
                at = at.max(stop);
                if lo < base {
                    return Some((lo, base));
                }
            }
            None
        })
    }
    pub fn admits_growth(&self, limit: u64, len: u64, replace: Option<u64>) -> bool {
        if limit == u64::MAX || len == 0 {
            return true;
        }
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().admits_growth(limit, len, replace);
        }
        self.owner
            .mm
            .region_layout
            .read()
            .admits_growth(limit, len, replace)
    }
    pub(super) fn missing_page(&self, address: u64, access: Access) -> MemoryError {
        if self.owner.mm.region_layout.read().index.at(address) == Some(Permissions::NONE) {
            MemoryError::Permission { address, access }
        } else {
            MemoryError::Unmapped(address)
        }
    }
    pub(super) fn check_mapped_range(&self, start: u64, end: u64) -> Result<(), MemoryError> {
        anonymous::validate(&self.owner.mm.region_layout.read().index, start, end)
    }
    /// Reserve private anonymous PROT_NONE addresses, including guard ranges.
    /// Commit through protect(); committed bytes retain the normal memory cap.
    pub fn reserve(&mut self, address: u64, len: u64, fixed: bool) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().reserve(address, len, fixed);
        }
        let end = Self::mapping_end(address, len)?;
        if !fixed && !self.is_free(address, len) {
            return Err(MemoryError::Overlap(address));
        }
        self.admit_region(address, end, Some(Permissions::NONE), None)?;
        if fixed {
            self.unmap_inner(address, end)?;
        }
        self.install_reservation(address, end)
    }
    pub(super) fn install_reservation(
        &mut self,
        address: u64,
        end: u64,
    ) -> Result<(), MemoryError> {
        // Only the layout changes. A fixed replacement has already
        // registered the withdrawal of any previous backing.
        self.owner.edits.sparse = true;
        self.owner.revision = self.owner.revision.wrapping_add(1);
        self.advance_mapping_revision(address, end, Some(Permissions::NONE));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn metadata_budget_and_commit_failures_preserve_reservations() {
        let mut m = Memory::new(PAGE_SIZE as usize);
        const LIMIT: u64 = 4;
        let policy = MapCount::default();
        policy.set(LIMIT as u32);
        m.bind_map_count(policy);
        for i in 0..LIMIT {
            let start = i * 4 * PAGE_SIZE;
            m.reserve(start, 3 * PAGE_SIZE, false).unwrap();
        }
        let before = m.instruction_identity();
        assert_eq!(m.unmap(PAGE_SIZE, PAGE_SIZE), Err(MemoryError::Limit));
        assert_eq!(
            m.protect(PAGE_SIZE, PAGE_SIZE, Permissions::RW),
            Err(MemoryError::Limit)
        );
        assert_eq!(m.instruction_identity(), before);
        assert_eq!(m.mapped_bytes(), 0);
        assert!(m.is_reserved(0, 3 * PAGE_SIZE));
        assert_eq!(
            m.reserve(LIMIT * 4 * PAGE_SIZE, PAGE_SIZE, false),
            Err(MemoryError::Limit)
        );
        m.unmap(0, 3 * PAGE_SIZE).unwrap();
        m.reserve(LIMIT * 4 * PAGE_SIZE, PAGE_SIZE, false).unwrap();
    }
    #[test]
    fn large_reservation_commit_split_fork_share_and_failed_commit_are_atomic() {
        let mut m = Memory::new(2 * PAGE_SIZE as usize);
        let start = 0x10000;
        let len = (16_u64 << 30) + PAGE_SIZE;
        m.reserve(start, len, false).unwrap();
        assert_eq!(m.mapped_bytes(), 0);
        assert!(!m.is_free(start + PAGE_SIZE, PAGE_SIZE));
        assert_eq!(m.find_free(start, PAGE_SIZE), Some(start + len));
        assert_eq!(m.highest_mapped_end(), start + len);
        assert_eq!(
            m.read_array::<1>(start),
            Err(MemoryError::Permission {
                address: start,
                access: Access::Read
            })
        );
        assert_eq!(
            m.fetch_u32(start),
            Err(MemoryError::Permission {
                address: start,
                access: Access::Execute
            })
        );
        m.protect(start, len, Permissions::RW).unwrap();
        assert_eq!(m.mapped_bytes(), len as usize);
        assert_eq!(m.resident_bytes(), 0);
        m.unmap(start, len).unwrap();
        m.reserve(start, len, false).unwrap();
        m.protect(start + PAGE_SIZE, PAGE_SIZE, Permissions::RW)
            .unwrap();
        assert_eq!(m.read_u64(start + PAGE_SIZE).unwrap(), 0);
        m.write_array(start + PAGE_SIZE, 42u64.to_le_bytes())
            .unwrap();
        let mut child = m.clone();
        child.protect(start, PAGE_SIZE, Permissions::RW).unwrap();
        child
            .write_array(start + PAGE_SIZE, 99u64.to_le_bytes())
            .unwrap();
        assert_eq!(m.read_u64(start + PAGE_SIZE).unwrap(), 42);
        let mut thread = m.share();
        thread.protect(start, PAGE_SIZE, Permissions::RW).unwrap();
        assert_eq!(m.read_u64(start).unwrap(), 0);
        thread.unmap(start + 2 * PAGE_SIZE, PAGE_SIZE).unwrap();
        assert!(m.is_free(start + 2 * PAGE_SIZE, PAGE_SIZE));
        assert!(!m.is_free(start + 3 * PAGE_SIZE, PAGE_SIZE));
        thread.reserve(start + PAGE_SIZE, PAGE_SIZE, true).unwrap();
        assert_eq!(m.mapped_bytes(), PAGE_SIZE as usize);
        thread
            .protect(start + PAGE_SIZE, PAGE_SIZE, Permissions::RX)
            .unwrap();
        assert_eq!(m.fetch_u32(start + PAGE_SIZE).unwrap(), 0);
        thread.unmap(start, len).unwrap();
        assert_eq!(m.mapped_bytes(), 0);
        assert!(m.regions().is_empty());
    }

    #[test]
    fn reservations_and_denied_pages_keep_distinct_ownership_through_mixed_edits() {
        assert_eq!(
            core::mem::size_of::<anonymous::Range>(),
            2 * core::mem::size_of::<u64>()
        );
        const P: u64 = PAGE_SIZE;
        const B: u64 = 0x400000;
        let mut mm = Memory::default();
        for i in [0, 2, 4, 1, 3] {
            mm.reserve(B + i * P, P, false).unwrap();
        }
        assert!(mm.owner.anonymous.ranges.is_empty());
        assert_eq!(mm.regions().len(), 1);
        mm.protect(B + P, 3 * P, Permissions::NONE).unwrap();
        assert!(mm.is_reserved(B, 5 * P));
        assert_eq!(mm.mapped_bytes(), 0);
        assert!(mm.owner.anonymous.ranges.is_empty());
        assert_eq!(mm.regions().len(), 1);
        mm.protect(B + P, P, Permissions::RW).unwrap();
        mm.write_array(B + P, 42u64.to_le_bytes()).unwrap();
        mm.protect(B + 3 * P, P, Permissions::RW).unwrap();
        mm.write_array(B + 3 * P, 84u64.to_le_bytes()).unwrap();
        mm.protect(B, 5 * P, Permissions::NONE).unwrap();
        assert_eq!(mm.regions(), [(B, B + 5 * P, Permissions::NONE)]);
        assert_eq!(mm.mapped_bytes(), 2 * P as usize);
        assert!(mm.is_reserved(B, P));
        assert!(!mm.is_reserved(B + P, P));
        assert_eq!(mm.resident(B, 5 * P).unwrap(), [0, 1, 0, 1, 0]);
        let mut child = mm.try_fork().unwrap();
        child.discard(B, 3 * P).unwrap();
        assert!(child.is_reserved(B, P));
        assert!(child.is_reserved(B + 2 * P, P));
        child.protect(B, 5 * P, Permissions::RW).unwrap();
        assert_eq!(child.read_u64(B + P), Ok(0));
        assert_eq!(child.read_u64(B + 3 * P), Ok(84));
        mm.protect(B, 5 * P, Permissions::RW).unwrap();
        assert_eq!(mm.read_u64(B + P), Ok(42));
        mm.reserve(B, 5 * P, true).unwrap();
        assert!(mm.owner.anonymous.ranges.is_empty());
        assert_eq!(mm.regions().len(), 1);
        mm.remap(B + P, 2 * P, B + 8 * P, 3 * P, false).unwrap();
        assert!(mm.is_reserved(B + 8 * P, 3 * P));
        assert_eq!(
            mm.validate_mapped(B, 5 * P),
            Err(MemoryError::Unmapped(B + P))
        );
        assert_eq!(mm.find_free(B, 2 * P), Some(B + P));
        mm.reserve(B + P, 2 * P, false).unwrap();
        mm.protect(B, 5 * P, Permissions::RW).unwrap();
        assert_eq!(mm.read_u64(B + P), Ok(0));
    }

    #[test]
    fn guard_replacements_match_an_independent_page_model_across_fork_and_join() {
        const B: u64 = 0x600000;
        const P: u64 = PAGE_SIZE;
        let mut memory = Memory::default();
        let mut registry = parallel::Registry::default();
        let mut expected = [false; 64];
        let mut seed = 53u32;
        for i in 0..1024 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let a = (seed >> 26) as usize;
            let b = (a + 1 + ((seed >> 16) & 15) as usize).min(expected.len());
            let start = B + a as u64 * P;
            let len = (b - a) as u64 * P;
            let reserve = seed & 8 != 0;
            if reserve {
                memory.reserve(start, len, true).unwrap();
            } else {
                memory.unmap(start, len).unwrap();
            }
            expected[a..b].fill(reserve);
            if i % 7 == 0 || i == 1023 {
                let child = memory.try_fork().unwrap();
                let view = memory.parallel_view(&mut registry).unwrap();
                assert_eq!(
                    view.mm()
                        .read_root()
                        .ok()
                        .unwrap()
                        .next_mapped_range(B, B + 64 * P),
                    None
                );
                for (index, &present) in expected.iter().enumerate() {
                    let at = B + index as u64 * P;
                    assert_eq!(child.is_reserved(at, P), present);
                    assert_eq!(memory.is_free(at, P), !present);
                    let error = if present {
                        MemoryError::Permission {
                            address: at,
                            access: Access::Read,
                        }
                    } else {
                        MemoryError::Unmapped(at)
                    };
                    assert_eq!(view.read_u64(at), Err(error));
                }
                drop(view);
                memory.publish_joined().unwrap();
                assert_eq!(memory.mapped_bytes(), 0);
                assert_eq!(memory.resident_bytes(), 0);
            }
        }
    }
}
