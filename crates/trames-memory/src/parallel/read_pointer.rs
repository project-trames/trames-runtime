// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold qualification for software reads of initialized epoch-private bytes.
//! Protected CPU aliases and scoped native operands retain their old address.
use super::*;
impl View {
    /// Paid software RAM retains the original exact byte-region guard. Reading
    /// its canonical bytes avoids a second CPU-alias dTLB and external call.
    #[inline(always)]
    pub(super) fn software_read_entry<const N: usize>(
        &self,
        entry: Translation,
        offset: usize,
    ) -> Option<[u8; N]> {
        let mask = Translation::SOFTWARE_READ | Translation::RESIDENT;
        if entry.tag & mask != mask {
            return None;
        }
        let frame = self.snapshot.frame_token(entry.frame);
        // SOFTWARE_READ is filled only after original permission/error checks
        // and excludes backed-read obligations. No repeated policy check here.
        frame.bytes.mutable()?;
        let guard = self.frame_guard(frame, offset, N);
        // SAFETY: operand_translation checked permissions, caller checked the
        // page bounds, and this original guard owns every touched byte region.
        unsafe { guard.software_read_array(offset) }
    }
    #[cold]
    #[inline(never)]
    pub(super) fn qualify_private_read(&self, mut entry: Translation) -> Translation {
        let checked = (self.private_mode as u64) << Translation::CHECK_SHIFT;
        let frame = self.snapshot.frame_token(entry.frame);
        if !self.snapshot.fast_reads
            || self.hardware_mode
            || self.userfaults_active()
            || frame.backed
            || frame.error.is_some()
            || self.private_mode as u8 & frame.private_access == 0
        {
            entry.tag |= checked;
        } else if let Some(storage) = frame.bytes.mutable() {
            // Untouched/zero bytes can materialize later through an original
            // checked writer. Do not cache a negative result for that state.
            if frame.charge.resident() && !storage.unmaterialized_zero() {
                // SAFETY: same private_access/epoch contract as interpreter_page;
                // initialized Heap/Mapped/OnceLock bytes cannot relocate while
                // this View is live. Hardware transfers require quiescence.
                if let Some(pointer) = unsafe { storage.private_raw_base(false) } {
                    entry.read_data = pointer as usize;
                    entry.tag |= (frame.private_access as u64) << Translation::READ_SHIFT;
                }
                entry.tag |= checked;
            }
        } else {
            entry.tag |= checked;
        }
        self.translations.entry(frame.base).set(entry);
        entry
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const BASE: u64 = 0x4000_0000;
    fn memory() -> Memory {
        let mut m = Memory::default();
        m.map(BASE, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        m
    }
    #[test]
    fn initialized_private_read_keeps_the_protected_alias_separate() {
        let mut m = memory();
        m.write_array(BASE, 73u64.to_le_bytes()).unwrap();
        let mut registry = Registry::default();
        let mut v = m.parallel_view(&mut registry).unwrap();
        // SAFETY: only execution owner; source remains idle until v drops.
        assert!(unsafe { v.try_exclusive_private() });
        let alias = v.operand_translation(BASE, Access::Read).unwrap().cpu;
        assert_eq!(v.read_array::<8>(BASE), Ok(73u64.to_le_bytes()));
        let entry = v.translations.entry(BASE).get();
        assert_eq!(entry.cpu, alias);
        if v.snapshot.fast_reads {
            assert_ne!(entry.read_data, 0);
        }
        // SAFETY: same live page-contained row; Guarded must decline before
        // touching any private pointer, even if the row was filled privately.
        assert_eq!(
            unsafe { entry.private_read::<8>(PrivateMode::Guarded, 0) },
            None
        );
        v.enable_hardware();
        let retired = v.translations.entry(BASE).get();
        assert_eq!(retired.read_data, 0);
        assert_eq!(retired.tag, 0);
    }
    #[test]
    fn first_zero_read_does_not_pin_a_pre_materialization_address() {
        let mut m = memory();
        let mut registry = Registry::default();
        let mut v = m.parallel_view(&mut registry).unwrap();
        // SAFETY: sole View and idle source; no native or external byte owner.
        assert!(unsafe { v.try_exclusive_private() });
        assert_eq!(v.read_array::<8>(BASE), Ok([0; 8]));
        assert_eq!(v.translations.entry(BASE).get().read_data, 0);
        v.write_array(BASE, [29; 8]).unwrap();
        assert_eq!(v.read_array::<8>(BASE), Ok([29; 8]));
        if v.snapshot.fast_reads {
            assert_ne!(v.translations.entry(BASE).get().read_data, 0);
        }
    }
    #[test]
    fn readonly_peers_preserve_unaligned_and_page_crossing_reads() {
        let mut m = memory();
        let bytes: Vec<u8> = (0..2 * PAGE_SIZE).map(|i| i as u8).collect();
        m.write(BASE, &bytes).unwrap();
        m.protect(BASE, 2 * PAGE_SIZE, Permissions::R).unwrap();
        let mut registry = Registry::default();
        let mut a = m.parallel_view(&mut registry).unwrap();
        let mut b = a.clone();
        // SAFETY: complete idle-source VM execution set, immutable permissions.
        assert!(unsafe { View::try_private_epoch(&mut [&mut a, &mut b]) });
        for v in [&a, &b] {
            assert_eq!(v.read_array::<16>(BASE + 3).unwrap(), bytes[3..19]);
            let at = PAGE_SIZE as usize - 7;
            assert_eq!(
                v.read_array::<16>(BASE + at as u64).unwrap(),
                bytes[at..at + 16]
            );
            if v.snapshot.fast_reads {
                assert_ne!(v.translations.entry(BASE).get().read_data, 0);
            }
        }
        assert!(a.write_array(BASE, [0; 8]).is_err());
    }
    #[test]
    fn joined_permission_change_discards_recycled_private_pointer() {
        let mut m = memory();
        m.write_array(BASE, [41; 8]).unwrap();
        let mut registry = Registry::default();
        let mut v = m.parallel_view(&mut registry).unwrap();
        // SAFETY: sole View, no source access until it has been dropped.
        assert!(unsafe { v.try_exclusive_private() });
        assert_eq!(v.read_array::<8>(BASE), Ok([41; 8]));
        drop(v);
        m.commit_parallel().unwrap();
        m.protect(BASE, PAGE_SIZE, Permissions::NONE).unwrap();
        let mut v = m.parallel_view(&mut registry).unwrap();
        // SAFETY: same quiescent sole-owner admission after the mapping change.
        assert!(unsafe { v.try_exclusive_private() });
        assert!(matches!(
            v.read_array::<8>(BASE),
            Err(MemoryError::Permission {
                access: Access::Read,
                ..
            })
        ));
        assert_eq!(v.translations.entry(BASE).get().read_data, 0);
    }
    #[test]
    fn a_joined_cow_replacement_cannot_reuse_the_old_read_pointer() {
        let mut m = memory();
        m.write_array(BASE, [41; 8]).unwrap();
        let mut registry = Registry::default();
        let mut v = m.parallel_view(&mut registry).unwrap();
        // SAFETY: sole owner, source/fork remain idle until the View is gone.
        assert!(unsafe { v.try_exclusive_private() });
        assert_eq!(v.read_array::<8>(BASE), Ok([41; 8]));
        drop(v);
        m.commit_parallel().unwrap();
        let child = m.try_fork().unwrap();
        m.write_array(BASE, [73; 8]).unwrap();
        let mut v = m.parallel_view(&mut registry).unwrap();
        // SAFETY: parent's detached physical page is private to this sole View.
        assert!(unsafe { v.try_exclusive_private() });
        assert_eq!(v.read_array::<8>(BASE), Ok([73; 8]));
        assert_eq!(child.read_array::<8>(BASE), Ok([41; 8]));
    }
    #[test]
    fn cold_hardware_transfer_retires_software_read_addresses() {
        #[repr(align(4096))]
        struct Storage(std::cell::UnsafeCell<[u8; PAGE_SIZE as usize]>);
        // SAFETY: isolated test; the original page gate owns every host access.
        unsafe impl Sync for Storage {}
        unsafe impl crate::HardwareStorage for Storage {
            fn pointer(&self) -> *mut u8 {
                self.0.get().cast()
            }
            fn physical_address(&self) -> u64 {
                0x200000
            }
            fn begin_host_access(&self) {}
            fn end_host_access(&self) {}
        }
        let mut m = memory();
        m.write_array(BASE, [41; 8]).unwrap();
        let mut registry = Registry::default();
        let mut v = m.parallel_view(&mut registry).unwrap();
        // SAFETY: sole execution owner, no concurrent source access.
        assert!(unsafe { v.try_exclusive_private() });
        assert_eq!(v.read_array::<8>(BASE), Ok([41; 8]));
        drop(v);
        m.prepare_hardware().unwrap();
        // Check retirement before changing registry mode: a new Snapshot
        // must not accidentally hide a stale software read address.
        let v = m.parallel_view(&mut registry).unwrap();
        assert_eq!(v.translations.entry(BASE).get().read_data, 0);
        drop(v);
        registry.use_hardware();
        let mut v = m.parallel_view(&mut registry).unwrap();
        v.enable_hardware();
        let storage = Arc::new(Storage(std::cell::UnsafeCell::new([0; PAGE_SIZE as usize])));
        // SAFETY: software Snapshot/CPU aliases retired; the sole execution
        // View uses hardware mode. No native actors run in this test.
        unsafe {
            v.export_hardware_page(BASE, Access::Write, |bytes| {
                crate::raw::copy(
                    bytes.unwrap().as_ptr(),
                    storage.pointer(),
                    PAGE_SIZE as usize,
                );
                Ok(storage.clone())
            })
            .unwrap();
            crate::raw::copy([73u8; 8].as_ptr(), storage.pointer(), 8);
        }
        assert_eq!(v.read_array::<8>(BASE), Ok([73; 8]));
        drop(v);
        let v = m.parallel_view(&mut registry).unwrap();
        assert_eq!(v.read_array::<8>(BASE), Ok([73; 8]));
    }
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn software_read_address_does_not_enlarge_coordinator_rows() {
        assert_eq!(std::mem::size_of::<crate::Translation>(), 24);
        assert_eq!(std::mem::size_of::<translation::Entry>(), 32);
    }
}

#[cfg(all(test, feature = "native-code"))]
mod striped_admission_tests {
    use super::*;
    #[test]
    fn complete_idle_epoch_selects_one_backend_before_any_worker_runs() {
        let mut m = Memory::default();
        m.map(0x40000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut a = m.parallel_view(&mut Registry::default()).unwrap();
        a.write_array(0x40000, [42; 8]).unwrap();
        let mut b = a.clone();
        // SAFETY: complete execution set is idle; no source or foreign actor.
        assert!(unsafe { View::try_private_epoch(&mut [&mut a, &mut b]) });
        let mut cpu = a.cpu_slice();
        // SAFETY: scoped CPU loan owns the original snapshot metadata.
        let page = unsafe { cpu.cpu_native_shared_page(0x40000, true) }.unwrap();
        assert_eq!(page.stripes.is_null(), !crate::acceleration::fast_paths());
        drop(cpu);
        a.atomic_update(0x40000, 8, |b| {
            b.fill(73);
            ((), true)
        })
        .unwrap();
        assert_eq!(b.read_array::<8>(0x40000), Ok([73; 8]));
    }

    #[test]
    fn write_first_page_after_admission_promotes_at_the_next_idle_handoff() {
        let mut m = Memory::default();
        m.map_anonymous_live(0x40000, PAGE_SIZE).unwrap();
        let mut registry = Registry::default();
        let mut a = m.parallel_view(&mut registry).unwrap();
        let mut b = a.clone();
        assert_eq!(
            a.snapshot.frames.len(),
            0,
            "exercise cold sparse Frame publication"
        );
        let snapshot = Arc::as_ptr(&a.snapshot);
        // SAFETY: complete idle set; source is idle for every admitted epoch.
        assert!(unsafe { View::try_private_epoch(&mut [&mut a, &mut b]) });
        a.write_array(0x40000, [73; 8]).unwrap();
        {
            let mut cpu = a.cpu_slice();
            // SAFETY: metadata used only inside this CPU loan.
            assert!(unsafe { cpu.cpu_native_shared_page(0x40000, true) }
                .unwrap()
                .stripes
                .is_null());
        }
        drop((a, b));
        let mut a = m.parallel_view(&mut registry).unwrap();
        assert_eq!(
            Arc::as_ptr(&a.snapshot),
            snapshot,
            "exercise the same cached Snapshot"
        );
        let mut b = a.clone();
        // SAFETY: complete idle set after both previous actors dropped.
        assert!(unsafe { View::try_private_epoch(&mut [&mut a, &mut b]) });
        {
            let mut cpu = a.cpu_slice();
            // SAFETY: metadata used only inside this CPU loan.
            let page = unsafe { cpu.cpu_native_shared_page(0x40000, true) }.unwrap();
            assert_eq!(page.stripes.is_null(), !crate::acceleration::fast_paths());
        }
        assert_eq!(b.read_array::<8>(0x40000), Ok([73; 8]));
    }
}
