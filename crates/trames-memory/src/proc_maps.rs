// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold VMA metadata. Ordinary unnamed private mappings need no extra entry.
use super::region_layout::{Mapping, Mappings, Origin};
use super::*;

impl Mappings {
    pub(super) fn check_vvar_protection(
        &self,
        start: u64,
        end: u64,
        permissions: Permissions,
    ) -> Result<(), MemoryError> {
        if permissions.write || permissions.execute {
            if let Some((base, _)) = self
                .overlap(start, end)
                .find(|(_, mapping)| mapping.origin == Origin::Vvar)
            {
                return Err(MemoryError::Permission {
                    address: start.max(*base),
                    access: if permissions.write {
                        crate::Access::Write
                    } else {
                        crate::Access::Execute
                    },
                });
            }
        }
        Ok(())
    }
}

impl Memory {
    pub fn identify_vdso(&mut self, base: u64) {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().identify_vdso(base);
        }
        self.apply_proc_edits(vec![
            (
                base,
                Mapping {
                    origin: Origin::Vdso,
                    ..Mapping::private(base + PAGE_SIZE)
                },
            ),
            (
                base + PAGE_SIZE,
                Mapping {
                    origin: Origin::Vvar,
                    may_write: false,
                    may_execute: false,
                    ..Mapping::private(base + 2 * PAGE_SIZE)
                },
            ),
        ]);
    }
    /// ARM permits loads through writable mappings. Procfs reports the requested VMA flags.
    pub fn report_write_only(&mut self, start: u64, len: u64, enabled: bool) {
        if let Some(mm) = self.owner.shared() {
            return mm.borrow_mut().report_write_only(start, len, enabled);
        }
        if !enabled
            && self
                .owner
                .mm
                .region_layout
                .read()
                .origins
                .spans()
                .is_empty()
        {
            return;
        }
        let end = start + len;
        let mut edits = Vec::new();
        self.owner
            .mm
            .region_layout
            .read()
            .origins
            .pieces(start, end, |lo, hi, entry| {
                if entry.is_some_and(|(_, m)| m.write_only) != enabled {
                    let mut m = entry
                        .map_or_else(|| Mapping::private(hi), |(base, m)| m.slice(base, lo, hi));
                    m.write_only = enabled;
                    edits.push((lo, m));
                }
            });
        self.apply_proc_edits(edits);
    }
    fn apply_proc_edits(&mut self, edits: Vec<(u64, Mapping)>) {
        if !edits.is_empty() {
            self.publish_layout(|layout| layout.origins.extend(edits));
        }
    }
    /// The initial Linux stack is a distinct VMA even next to another private RW map.
    pub fn map_initial_stack(&mut self, start: u64, length: u64) -> Result<(), MemoryError> {
        if let Some(mm) = self.owner.shared() {
            return mm.borrow_mut().map_initial_stack(start, length);
        }
        let end = Self::mapping_end(start, length)?;
        if !self.is_free(start, length) {
            return Err(MemoryError::Overlap(start));
        }
        self.admit_region(
            start,
            end,
            Some(Permissions::RW),
            Some(&Mapping::stack(start, end)),
        )?;
        self.publish_anonymous(start, end, Permissions::RW, |layout| {
            layout.origins.insert(start, Mapping::stack(start, end))
        });
        Ok(())
    }

    /// Revalidate under original-mm ownership. A concurrent unmap, protection
    /// change, limit exchange or another worker's growth may have won.
    pub fn expand_stack(&mut self, address: u64, soft: u64, space: u64) -> bool {
        if let Some(mm) = self.owner.shared() {
            return mm.borrow_mut().expand_stack(address, soft, space);
        }
        let Some((range, rights)) = self
            .owner
            .mm
            .region_layout
            .read()
            .expansion(address, soft, space)
        else {
            return false;
        };
        // An extension does not consume another VMA. New pages are demand
        // zero and the faulting CPU still performs normal RSS admission.
        self.publish_anonymous(range.start, range.end, rights, |layout| {
            layout.extend_origin(range)
        });
        true
    }
    /// Records file provenance for private pages populated by the ELF loader.
    pub fn record_image_file(
        &mut self,
        start: u64,
        length: u64,
        offset: u64,
        file: MappingFileInfo,
    ) {
        if let Some(mm) = self.owner.shared() {
            return mm
                .borrow_mut()
                .record_image_file(start, length, offset, file);
        }
        let end = start.checked_add(length).expect("validated image range");
        self.publish_layout(|layout| {
            layout.origins.insert(
                start,
                Mapping {
                    offset,
                    origin: Origin::File(file),
                    ..Mapping::private(end)
                },
            )
        });
    }
    /// PR_SET_VMA_ANON_NAME operates on mapping metadata only.
    pub fn name_anonymous(
        &mut self,
        start: u64,
        len: u64,
        name: Option<Arc<[u8]>>,
    ) -> Result<(), MemoryError> {
        if let Some(mm) = self.owner.shared() {
            return mm.borrow_mut().name_anonymous(start, len, name);
        }
        let end = Self::mapping_end(start, len)?;
        let mut cursor = start;
        let mut result = Ok(());
        let mut hole = None;
        let mut edits = Vec::new();
        let layout = self.owner.mm.region_layout.read();
        for (a, b, _) in layout.index.overlapping(start, end) {
            if a >= end {
                break;
            }
            if a > cursor {
                hole.get_or_insert(cursor);
                cursor = a;
            }
            layout.origins.pieces(cursor, b.min(end), |lo, hi, entry| {
                if result.is_err() {
                    return;
                }
                let mut m = match entry {
                    Some((base, m))
                        if matches!(
                            m.origin,
                            Origin::Private | Origin::Stack | Origin::SharedAnon(..)
                        ) =>
                    {
                        m.slice(base, lo, hi)
                    }
                    Some(_) => {
                        result = Err(MemoryError::BackingIo(9));
                        return;
                    }
                    None => Mapping::private(hi),
                };
                if m.name != name {
                    m.name = name.clone();
                    edits.push((lo, m));
                }
            });
            cursor = b.min(end);
            if result.is_err() || cursor == end {
                break;
            }
        }
        drop(layout);
        if !edits.is_empty() {
            self.admit_regions(&[], edits.len() * 2, |origins| {
                for (a, m) in &edits {
                    origins.insert(*a, m.clone());
                }
            })?;
        }
        self.apply_proc_edits(edits);
        result?;
        if let Some(missing) = hole.or_else(|| (cursor != end).then_some(cursor)) {
            return Err(MemoryError::Unmapped(missing));
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn unnamed_removal_does_not_copy_shared_origin_metadata() {
        let mut mappings = Mappings::default();
        mappings.insert(
            0x1000,
            Mapping {
                origin: Origin::Stack,
                ..Mapping::private(0x2000)
            },
        );
        let previous = mappings.spans().clone();
        mappings.remove(0x4000, 0x5000);
        assert!(core::ptr::eq(
            previous.get(&0x1000).unwrap(),
            mappings.spans().get(&0x1000).unwrap()
        ));
        mappings.remove(0, 0x1000);
        assert!(core::ptr::eq(
            previous.get(&0x1000).unwrap(),
            mappings.spans().get(&0x1000).unwrap()
        ));
        mappings.remove(0x1000, 0x2000);
        assert!(mappings.spans().is_empty());
        assert_eq!(previous.len(), 1);
    }

    use super::*;

    #[ignore = "release-only mapping origin index timing"]
    #[test]
    fn retained_provenance_cost() {
        use core::hint::black_box;
        let mut origins = Mappings::default();
        let start = trames_shared::time::Instant::now();
        for i in 0..16384u64 {
            let address = i * 4096;
            origins.insert(
                address,
                Mapping {
                    origin: Origin::SharedAnon(i, None),
                    shared: true,
                    ..Mapping::private(address + 4096)
                },
            );
        }
        let append = start.elapsed();
        assert_eq!(origins.spans().len(), 16384);
        let begin = trames_shared::time::Instant::now();
        for i in 0..400u64 {
            let mut next = black_box(origins.clone());
            let at = (i * 137) % 16384 * 4096;
            next.remove(at, at + 4096);
            assert_eq!(black_box(next.spans().len()), 16383);
        }
        let retained = begin.elapsed();
        let begin = trames_shared::time::Instant::now();
        for i in 0..4096u64 {
            let at = i * 3 * 4096;
            origins.remove(at, at + 4096);
        }
        assert_eq!(black_box(origins.spans().len()), 12288);
        std::println!(
            "16384 origins append {} us, 400 snapshots + removal {} us, 4096 removals {} us",
            append.as_micros(),
            retained.as_micros(),
            begin.elapsed().as_micros()
        );
    }

    fn maps(mm: &Memory) -> String {
        String::from_utf8(mm.memory_report().maps().to_vec()).unwrap()
    }

    #[test]
    fn virtual_data_and_stack_follow_mapping_changes_without_faulting_pages() {
        let mut mm = Memory::default();
        let p = PAGE_SIZE;
        mm.map_initial_stack(p, 2 * p).unwrap();
        mm.map(3 * p, 2 * p, Permissions::RW).unwrap();
        mm.map_shared_anonymous(5 * p, p, Permissions::RW, false)
            .unwrap();
        let report = mm.memory_report();
        let resident = report.resident_bytes();
        assert_eq!(
            report.vm_sizes(),
            VmSizes {
                executable: 0,
                data: 2 * p,
                stack: 2 * p
            }
        );
        assert_eq!(report.resident_bytes(), resident);
        let mut child = mm.clone();
        child.protect(3 * p, p, Permissions::RX).unwrap();
        child.map_fixed(p, p, Permissions::RW).unwrap();
        assert_eq!(
            child.memory_report().vm_sizes(),
            VmSizes {
                executable: p,
                data: 2 * p,
                stack: p
            }
        );
        child.unmap(2 * p, p).unwrap();
        assert_eq!(
            child.memory_report().vm_sizes(),
            VmSizes {
                executable: p,
                data: 2 * p,
                stack: 0
            }
        );
        assert_eq!(
            report.vm_sizes(),
            VmSizes {
                executable: 0,
                data: 2 * p,
                stack: 2 * p
            }
        );
    }

    #[test]
    fn names_follow_aliases_remaps_and_fork_without_changing_memory_access() {
        let mut mm = Memory::default();
        let p = PAGE_SIZE;
        mm.map_shared_anonymous(p, 3 * p, Permissions::RW, false)
            .unwrap();
        mm.name_anonymous(p, p, Some(Arc::from(&b"video"[..])))
            .unwrap();
        mm.report_write_only(p, p, true);
        mm.write_array(p, [8u8]).unwrap();
        assert_eq!(mm.read_array::<1>(p).unwrap(), [8]);
        mm.alias_shared_mapping(p, 8 * p, p).unwrap();
        let mut child = mm.clone();
        child.remap(8 * p, p, 12 * p, p, false).unwrap();
        child.name_anonymous(12 * p, p, None).unwrap();
        assert!(maps(&mm)
            .lines()
            .any(|s| s.starts_with("00008000-00009000 -w-s") && s.ends_with("[anon_shmem:video]")));
        assert!(
            maps(&child)
                .lines()
                .any(|s| s.starts_with("0000c000-0000d000 -w-s")
                    && s.ends_with("/dev/zero (deleted)"))
        );
        mm.map_fixed(p, p, Permissions::R).unwrap();
        assert!(maps(&mm).contains("00001000-00002000 r--p 00000000 00:00 0 \n"));
        assert!(maps(&mm).contains("00002000-00004000 rw-s 00001000"));
    }

    #[test]
    fn names_cross_protection_boundaries_and_apply_on_both_sides_of_a_hole() {
        let mut mm = Memory::default();
        let p = PAGE_SIZE;
        mm.map(p, 5 * p, Permissions::RW).unwrap();
        mm.protect(2 * p, p, Permissions::R).unwrap();
        mm.unmap(3 * p, p).unwrap();
        let name: Arc<[u8]> = Arc::from(&b"buffer"[..]);
        assert_eq!(
            mm.name_anonymous(p, 5 * p, Some(name)),
            Err(MemoryError::Unmapped(3 * p))
        );
        assert_eq!(maps(&mm).matches("[anon:buffer]").count(), 3);
        mm.protect(2 * p, p, Permissions::RW).unwrap();
        assert_eq!(maps(&mm).matches("[anon:buffer]").count(), 2);
        mm.name_anonymous(p, 2 * p, None).unwrap();
        assert_eq!(maps(&mm).matches("[anon:buffer]").count(), 1);
    }
}
