// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold qualification for software reads of initialized epoch-private bytes.
//! Protected CPU aliases and scoped native operands retain their old address.
use super::*;
impl View {
    /// Exact same ownership as frame_guard, without an unnecessary hardware
    /// storage match for a separately qualified canonical RAM pointer.
    /// # Safety
    /// The cached canonical row proves initialized Heap/Mapped/Zero RAM stable
    /// for this Snapshot epoch; hardware/external storage cannot use this call.
    #[inline(always)]
    unsafe fn canonical_guard<'a>(
        &self,
        frame: &'a Frame,
        offset: usize,
        len: usize,
        striped: bool,
    ) -> Option<page::Guard<'a>> {
        // SAFETY: the canonical capability was filled only after mutable RAM
        // qualification and the immutable Snapshot pins that allocation.
        let storage = unsafe { frame.bytes.mutable().unwrap_unchecked() };
        let mode = self.private_mode as u8 & frame.private_access;
        Some(if mode != 0 {
            // SAFETY: unchanged exclusive/immutable admission, same byte mask.
            unsafe { storage.unlocked(offset, len, mode == PrivateMode::ReadOnly as u8) }
        } else {
            // SAFETY: row selection is retired at the same cold backend epoch.
            #[cfg(not(target_os = "none"))]
            {
                unsafe { storage.raw_lock_cached(offset, len, striped) }.ownership
            }
            #[cfg(target_os = "none")]
            {
                let _ = striped;
                storage
                    .request_raw(offset, len, frame.base + offset as u64)
                    .ok()?
                    .ownership
            }
        })
    }
    #[cold]
    #[inline(never)]
    pub(super) fn qualify_software_read(
        &self,
        mut entry: Translation,
        offset: usize,
        len: usize,
    ) -> Translation {
        let frame = self.snapshot.frame_token(entry.frame);
        if frame.bytes.mutable().is_none() {
            if frame.bytes.constant.is_some() {
                entry.tag &= !Translation::SOFTWARE_READ;
            }
        } else {
            // Any owned region excludes a full storage transfer. Do not lock the
            // entire page: a caller may hold another disjoint callback region.
            let Ok(guard) = self.request_guard(frame, offset, len, true) else {
                return entry;
            };
            match guard.software_pointer() {
                page::SoftwarePointer::Ready(pointer) => {
                    entry.read_data = pointer as usize;
                    entry.tag |= Translation::CANONICAL;
                    if self.raw_frame(frame) {
                        entry.cpu |= Translation::RAW;
                    }
                    // A deferred source can publish an already-striped page
                    // after this row was filled with no resident storage.
                    // Cache the loaded page's immutable domain, not that
                    // earlier absence. Qualification holds original ownership.
                    if frame.bytes.mutable().unwrap().is_striped() {
                        entry.tag |= Translation::STRIPED;
                    } else {
                        entry.tag &= !Translation::STRIPED;
                    }
                }
                page::SoftwarePointer::PendingZero => {}
                page::SoftwarePointer::Unsupported => entry.tag &= !Translation::SOFTWARE_READ,
            }
        }
        self.install_translation(entry);
        entry
    }
    /// Canonical software RAM, retaining all original region RMWs/atomics.
    #[inline(always)]
    pub(super) fn software_read_entry<const N: usize>(
        &self,
        mut entry: Translation,
        offset: usize,
    ) -> Option<[u8; N]> {
        let mask = Translation::SOFTWARE_READ | Translation::RESIDENT;
        if entry.tag & mask != mask {
            return None;
        }
        if entry.tag & Translation::CANONICAL == 0 {
            entry = self.qualify_software_read(entry, offset, N);
            if entry.tag & Translation::CANONICAL == 0 {
                return None;
            }
        }
        if entry.cpu & Translation::RAW != 0 && self.raw_enabled {
            return Some(unsafe {
                crate::raw::read_array((entry.read_data as *const u8).add(offset))
            });
        }
        let frame = self.snapshot.frame_token(entry.frame);
        // SAFETY: cold original permission/error checks, page bounds and paid
        // stable pointer. Same original guard excludes all callback references.
        let _guard = unsafe {
            self.canonical_guard(frame, offset, N, entry.tag & Translation::STRIPED != 0)
        }?;
        Some(unsafe { crate::raw::read_array((entry.read_data as *const u8).add(offset)) })
    }
    #[inline(always)]
    pub(super) fn software_write_entry<const N: usize>(
        &self,
        entry: Translation,
        offset: usize,
        bytes: [u8; N],
    ) -> bool {
        let mask = Translation::CANONICAL
            | Translation::RESIDENT
            | Translation::access_bit(Access::Write)
            | Translation::access_bit(Access::Execute);
        if entry.tag & mask != mask & !Translation::access_bit(Access::Execute) {
            return false;
        }
        let frame = self.snapshot.frame_token(entry.frame);
        if entry.cpu & Translation::RAW != 0 && self.raw_enabled {
            if !frame.charge.write_ready() {
                return false;
            }
            self.grant_raw_write(frame, entry);
            unsafe {
                crate::raw::write_array((entry.read_data as *mut u8).add(offset), bytes);
            }
            return true;
        }
        // Retain the original relaxed write-admission check: fork can revoke
        // it on retained Views even though their physical pointer remains live.
        let Some(mut guard) = (unsafe {
            self.canonical_guard(frame, offset, N, entry.tag & Translation::STRIPED != 0)
        }) else {
            return false;
        };
        if !frame.charge.write_ready() {
            return false;
        }
        // SAFETY: same initialized writable range and original byte ownership.
        unsafe { crate::raw::write_array((entry.read_data as *mut u8).add(offset), bytes) };
        self.changed(frame, &mut guard, offset, N);
        true
    }
    #[cold]
    #[inline(never)]
    pub(super) fn qualify_private_read(&self, mut entry: Translation) -> Translation {
        let checked = (self.private_mode as u64) << Translation::CHECK_SHIFT;
        let frame = self.snapshot.frame_token(entry.frame);
        if !self.snapshot.fast_reads()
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
                // initialized heap, mapped or published bytes cannot relocate while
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
        self.install_translation(entry);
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
        let entry = v.operands().entry(BASE).get();
        assert_eq!(entry.cpu, alias);
        if v.snapshot.fast_reads() {
            assert_ne!(entry.read_data, 0);
        }
        // SAFETY: same live page-contained row; Guarded must decline before
        // touching any private pointer, even if the row was filled privately.
        assert_eq!(
            unsafe { entry.private_read::<8>(PrivateMode::Guarded, 0) },
            None
        );
        v.enable_hardware();
        assert!(v.operands.is_none());
        v.enable_fastmem();
        let fresh = v.operands().entry(BASE).get();
        assert_eq!(fresh.read_data, 0);
        assert_eq!(fresh.tag, 0);
    }
    #[test]
    fn first_zero_read_does_not_pin_a_pre_materialization_address() {
        let mut m = memory();
        let mut registry = Registry::default();
        let mut v = m.parallel_view(&mut registry).unwrap();
        // SAFETY: sole View and idle source; no native or external byte owner.
        assert!(unsafe { v.try_exclusive_private() });
        assert_eq!(v.read_array::<8>(BASE), Ok([0; 8]));
        assert_eq!(v.operands().entry(BASE).get().read_data, 0);
        v.write_array(BASE, [29; 8]).unwrap();
        assert_eq!(v.read_array::<8>(BASE), Ok([29; 8]));
        if v.snapshot.fast_reads() {
            assert_ne!(v.operands().entry(BASE).get().read_data, 0);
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
            if v.snapshot.fast_reads() {
                assert_ne!(v.operands().entry(BASE).get().read_data, 0);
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
        assert_eq!(v.operands().entry(BASE).get().read_data, 0);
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
        struct Storage(core::cell::UnsafeCell<[u8; PAGE_SIZE as usize]>);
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
        assert_eq!(v.operands().entry(BASE).get().read_data, 0);
        drop(v);
        registry.use_hardware();
        let mut v = m.parallel_view(&mut registry).unwrap();
        v.enable_hardware();
        let storage = Arc::new(Storage(core::cell::UnsafeCell::new(
            [0; PAGE_SIZE as usize],
        )));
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
            let admitted = v
                .with_mapping_read(|view| {
                    view.admit_hardware_page(
                        BASE + 7,
                        Access::Write,
                        |_| panic!("second allocation"),
                        |_| panic!("second import"),
                    )
                })
                .unwrap();
            assert_eq!(admitted.owner.pointer(), storage.pointer());
            assert_eq!(admitted.info, v.hardware_page_info(BASE).unwrap());
            let token = admitted.write.unwrap();
            assert_eq!(token.base, BASE);
            assert_eq!(token.storage, v.hardware_write_frame(BASE).unwrap().storage);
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
        assert_eq!(core::mem::size_of::<crate::Translation>(), 24);
        assert_eq!(core::mem::size_of::<translation::Entry>(), 32);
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
            a.snapshot.frames.iter().count(),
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

#[cfg(test)]
mod canonical_tests {
    use super::*;
    #[test]
    fn deferred_striped_source_uses_the_loaded_pages_lock_domain() {
        struct Source(Arc<crate::SharedPage>);
        impl crate::PageSource for Source {
            fn load(&self) -> Result<Arc<crate::SharedPage>, MemoryError> {
                Ok(self.0.clone())
            }
        }
        impl crate::PageBacking for Source {
            fn charge_reads(&self) -> bool {
                false
            }
            fn parallel_key(&self) -> Option<(u64, u64)> {
                Some((0x73_2b2, 0))
            }
            fn page_source(&self) -> Option<Arc<dyn crate::PageSource>> {
                Some(Arc::new(Source(self.0.clone())))
            }
            fn check(&self, _: u64) -> Result<(), MemoryError> {
                Ok(())
            }
            fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
                self.0
                    .with_read(offset, out.len(), |bytes| out.copy_from_slice(bytes));
                Ok(())
            }
            fn write(&self, offset: usize, input: &[u8]) -> Result<(), MemoryError> {
                self.0
                    .with_write(offset, input.len(), |bytes| bytes.copy_from_slice(input));
                Ok(())
            }
            fn sync(&self) -> Result<(), MemoryError> {
                Ok(())
            }
            fn version(&self) -> u64 {
                0
            }
            fn writable(&self) -> bool {
                true
            }
            fn next_page(&self, _: u64) -> Result<Arc<dyn crate::PageBacking>, MemoryError> {
                Err(MemoryError::InvalidRange)
            }
        }
        let page = Arc::new(crate::SharedPage::new([73; PAGE_SIZE as usize]));
        // SAFETY: sole unpublished owner, before provider or VM publication.
        unsafe {
            page.prepare_stripes();
        }
        let mut m = Memory::default();
        m.map_backed(
            0x40000,
            vec![Arc::new(Source(page.clone()))],
            true,
            Permissions::RW,
            false,
        )
        .unwrap();
        let mut v = m.parallel_view(&mut Registry::default()).unwrap();
        v.operand_translation(0x40000, Access::Read).unwrap();
        let frame = v.frame(0x40000, Access::Read).unwrap();
        assert!(
            frame.bytes.mutable().is_none(),
            "exercise deferred physical storage"
        );
        v.write_array(0x40000, [73; 8]).unwrap();
        assert_eq!(v.read_array::<8>(0x40000), Ok([73; 8]));
        // Hold raw metadata ownership only, so a hypothetical wrong-domain
        // reader does not race a byte mutation or a Rust guest reference.
        let guard = page.raw_lock(0, 8);
        let (entered, enter) = std::sync::mpsc::channel();
        let (complete, completed) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            entered.send(()).unwrap();
            complete.send(v.read_array::<8>(0x40000)).unwrap();
        });
        enter
            .recv_timeout(core::time::Duration::from_secs(5))
            .unwrap();
        let early = completed
            .recv_timeout(core::time::Duration::from_millis(30))
            .ok();
        let escaped = early.is_some();
        drop(guard);
        let output = early.unwrap_or_else(|| {
            completed
                .recv_timeout(core::time::Duration::from_secs(5))
                .unwrap()
        });
        reader.join().unwrap();
        assert!(
            !escaped,
            "deferred canonical row bypassed the loaded stripe domain"
        );
        assert_eq!(output, Ok([73; 8]));
    }
    #[test]
    fn disjoint_native_callback_can_reenter_a_cold_canonical_read() {
        let (send, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut m = Memory::default();
            m.map(0x40000, PAGE_SIZE, Permissions::RW).unwrap();
            m.write(0x40000, &[73; 128]).unwrap();
            let v = m.parallel_view(&mut Registry::default()).unwrap();
            // The existing callback owns region zero. A cold read of region
            // one must not upgrade qualification to a whole-page acquisition.
            let output = v
                .with_read_chunk(0x40000, 8, |bytes| {
                    assert_eq!(bytes, [73; 8]);
                    v.read_array::<8>(0x40040).unwrap()
                })
                .unwrap();
            send.send(output.0).unwrap();
        });
        assert_eq!(
            receive
                .recv_timeout(core::time::Duration::from_secs(5))
                .unwrap(),
            [73; 8]
        );
        worker.join().unwrap();
    }
    #[test]
    fn cached_shared_read_pointer_preserves_write_permission_and_code_publication() {
        let mut m = Memory::default();
        m.map(0x40000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write_array(0x40000, [41; 16]).unwrap();
        let mut v = m.parallel_view(&mut Registry::default()).unwrap();
        assert_eq!(
            v.read_array::<16>(0x40001),
            Ok([41, 41, 41, 41, 41, 41, 41, 41, 41, 41, 41, 41, 41, 41, 41, 0])
        );
        v.write_array(0x40003, [73; 16]).unwrap();
        assert_eq!(v.read_array::<16>(0x40003), Ok([73; 16]));
        drop(v);
        m.commit_parallel().unwrap();
        m.protect(0x40000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut v = m.parallel_view(&mut Registry::default()).unwrap();
        assert!(v.write_array(0x40000, [0; 4]).is_err());
    }

    #[test]
    fn cached_executable_data_read_does_not_bypass_instruction_publication() {
        let mut m = Memory::default();
        m.map(
            0x40000,
            PAGE_SIZE,
            Permissions {
                read: true,
                write: true,
                execute: true,
            },
        )
        .unwrap();
        m.write_array(0x40000, 0xd503201fu32.to_le_bytes()).unwrap();
        let mut v = m.parallel_view(&mut Registry::default()).unwrap();
        assert_eq!(v.read_array::<4>(0x40000), Ok(0xd503201fu32.to_le_bytes()));
        let before = v.instruction_identity();
        v.write_array(0x40000, 0xd65f03c0u32.to_le_bytes()).unwrap();
        assert_ne!(v.instruction_identity(), before);
        assert_eq!(v.fetch_u32(0x40000), Ok(0xd65f03c0));
    }

    #[test]
    #[cfg(feature = "native-code")]
    fn ordered_native_atomic_callback_keeps_the_actual_canonical_address() {
        let mut m = Memory::default();
        m.map(0x40000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write_array(0x40000, [41; 8]).unwrap();
        let mut v = m.parallel_view(&mut Registry::default()).unwrap();
        let expected = {
            let frame = v.frame(0x40000, Access::Read).unwrap();
            let guard = v.frame_guard(frame, 0, 8);
            match guard.software_pointer() {
                page::SoftwarePointer::Ready(pointer) => pointer as usize,
                _ => panic!("ordinary initialized RAM"),
            }
        };
        // Only address identity is compared, never dereferenced after a loan.
        let (pointer, direct) = v
            .cpu_atomic_chunk(0x40000, 8, true, true, |bytes| {
                let pointer = bytes.as_ptr() as usize;
                bytes.fill(73);
                (pointer, true)
            })
            .unwrap();
        assert!(direct);
        assert_eq!(
            pointer, expected,
            "native ordering must target actual guest RAM"
        );
        assert_eq!(v.read_array::<8>(0x40000), Ok([73; 8]));
    }

    #[test]
    fn cached_active_and_spare_rows_cannot_keep_the_old_lock_domain() {
        for spare in [false, true] {
            let mut m = Memory::default();
            m.map(0x40000, PAGE_SIZE, Permissions::RW).unwrap();
            m.write_array(0x40000, [73; 8]).unwrap();
            let mut registry = Registry::default();
            let mut a = m.parallel_view(&mut registry).unwrap();
            let mut b = a.clone();
            let c = a.clone();
            // Warm canonical rows in both active tables and one spare that
            // will not participate in the upcoming physical backend handoff.
            for v in [&a, &b, &c] {
                assert_eq!(v.read_array::<8>(0x40000), Ok([73; 8]));
            }
            drop(c);
            // SAFETY: complete idle actor set; source is controlled and idle.
            assert!(unsafe { View::try_private_epoch(&mut [&mut a, &mut b]) });
            let (a, b, _parked) = if spare {
                drop((a, b));
                let a = m.parallel_view(&mut registry).unwrap();
                let parked = m.parallel_view(&mut registry).unwrap();
                // LIFO pool: this consumes the earlier spare, not one of the
                // recently retagged active tables. Its old epoch must retire.
                let b = m.parallel_view(&mut registry).unwrap();
                (a, b, Some(parked))
            } else {
                (a, b, None)
            };
            let (locked, held) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel();
            let writer = std::thread::spawn(move || {
                let frame = a.frame(0x40000, Access::Read).unwrap();
                // Metadata/raw ownership only: no guest slice or mutation,
                // including in the hypothetical wrong-domain implementation.
                let guard = frame.bytes.mutable().unwrap().raw_lock(0, 8);
                locked.send(()).unwrap();
                released
                    .recv_timeout(core::time::Duration::from_secs(5))
                    .unwrap();
                drop(guard);
            });
            held.recv_timeout(core::time::Duration::from_secs(5))
                .unwrap();
            let (enter, entered) = std::sync::mpsc::channel();
            let (complete, completed) = std::sync::mpsc::channel();
            let reader = std::thread::spawn(move || {
                enter.send(()).unwrap();
                complete.send(b.read_array::<8>(0x40000)).unwrap();
            });
            entered
                .recv_timeout(core::time::Duration::from_secs(5))
                .unwrap();
            let early = completed
                .recv_timeout(core::time::Duration::from_millis(30))
                .ok();
            let escaped = early.is_some();
            release.send(()).unwrap();
            let output = early.unwrap_or_else(|| {
                completed
                    .recv_timeout(core::time::Duration::from_secs(5))
                    .unwrap()
            });
            writer.join().unwrap();
            reader.join().unwrap();
            assert!(
                !escaped,
                "cached row bypassed the currently owned region, spare={spare}"
            );
            assert_eq!(output, Ok([73; 8]));
        }
    }
}
