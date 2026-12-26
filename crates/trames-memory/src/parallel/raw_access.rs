// SPDX-License-Identifier: GPL-3.0-or-later
//! Cohort-scoped raw RAM. Hot rows carry permission, address and a write grant.
use super::*;
impl View {
    pub(super) fn raw_frame(&self, frame: &Frame) -> bool {
        self.raw_frame_geometry::<false>(frame)
    }
    pub(super) fn raw_atomic_frame(&self, frame: &Frame) -> bool {
        self.raw_frame_geometry::<true>(frame)
    }
    fn raw_frame_geometry<const ATOMIC: bool>(&self, frame: &Frame) -> bool {
        self.raw_enabled
            && frame.private_access & PrivateMode::Exclusive as u8 != 0
            && frame.direct
            && !frame.has_backing
            && !frame.permissions.execute
            && frame.bytes.mutable().is_some_and(|page| {
                if ATOMIC {
                    page.supports_raw_atomic()
                } else {
                    page.supports_raw()
                }
            })
    }
    pub(super) fn retire_raw_page(&self, base: u64) {
        let Some(operands) = &self.operands else {
            return;
        };
        if let Some(writer) = operands.loans.raw_writes.borrow_mut().remove(&base) {
            let row = self.operands().entry(base);
            let mut entry = row.get();
            if entry.matches(base, Translation::VALID) {
                entry.cpu &= !Translation::WRITE_GRANT;
                row.set(entry);
            }
            unsafe {
                writer.end();
            }
        }
    }
    pub(super) fn retire_raw_writes(&self) {
        let Some(operands) = &self.operands else {
            return;
        };
        let writes = core::mem::take(&mut *operands.loans.raw_writes.borrow_mut());
        for (base, writer) in writes {
            let row = self.operands().entry(base);
            let mut entry = row.get();
            if entry.matches(base, Translation::VALID) {
                entry.cpu &= !Translation::WRITE_GRANT;
                row.set(entry);
            }
            unsafe {
                writer.end();
            }
        }
    }
    pub(super) fn grant_raw_write(&self, frame: &Frame, mut entry: Translation) -> Translation {
        if entry.cpu & Translation::WRITE_GRANT == 0 {
            self.operands()
                .loans
                .raw_writes
                .borrow_mut()
                .entry(frame.base)
                .or_insert_with(|| {
                    let storage = frame.bytes.mutable().expect("qualified raw page");
                    let writer = storage.writer();
                    unsafe {
                        writer.begin();
                    }
                    // Existing dirty accounting, once before all stores on this
                    // cached capability. It is never cleared by token observation.
                    let mut guard = unsafe { storage.raw_borrow(0, PAGE_SIZE as usize) };
                    self.changed(frame, &mut guard, 0, PAGE_SIZE as usize);
                    writer
                });
            entry.cpu |= Translation::WRITE_GRANT;
            self.install_translation(entry);
        }
        entry
    }
    #[cfg(feature = "native-code")]
    pub(super) fn raw_range(&self, address: u64, len: usize) -> bool {
        self.raw_enabled
            && len != 0
            && (address & 0x00ff_ffff_ffff_f000
                ..(address & 0x00ff_ffff_ffff_ffff).saturating_add(len as u64))
                .step_by(PAGE_SIZE as usize)
                .any(|base| self.raw_concurrent(base))
    }
    #[cfg(target_arch = "aarch64")]
    pub(super) fn raw_address(
        &self,
        address: u64,
        len: usize,
        write: bool,
    ) -> Result<(Option<*mut u8>, u128), MemoryError> {
        let address = address & 0x00ff_ffff_ffff_ffff;
        if !matches!(len, 1 | 2 | 4 | 8 | 16) {
            return Err(MemoryError::InvalidRange);
        }
        if !address.is_multiple_of(len as u64) {
            return Err(MemoryError::Alignment(address));
        }
        let (frame, offset) = self.reached(
            address,
            len,
            if write { Access::Write } else { Access::Read },
        )?;
        let storage = frame.bytes.mutable().expect("raw physical allocation");
        // The frozen raw cohort excludes code, backing, software monitors and
        // external owners. Actual bytes are prepared before host atomics. LR
        // pre-enrolls a possible SC grant before establishing its host monitor.
        if write {
            self.ensure_resident(frame, address)?;
        }
        let mut pointer = unsafe { storage.private_raw_base(true) };
        if write && pointer.is_none() {
            // Materialize canonical storage before the first host atomic. The
            // old guarded read/modify/write must never overlap a peer that can
            // already see the published allocation and use host RMWs.
            let mut guard = self.request_guard(frame, offset, len, false)?;
            guard.write_pointer(offset, len);
            pointer = unsafe { storage.private_raw_base(true) };
        }
        let token = (frame.bytes.identity as u128) << 64 | address as u128;
        let Some(pointer) = pointer.filter(|p| (*p as usize).is_multiple_of(16)) else {
            // LR on an untouched zero needs no resident allocation and must not
            // install a software monitor in a raw cohort. A later SC can pay
            // for storage, fail once, then retry on the actual host allocation.
            return Ok((None, token));
        };
        if frame.permissions.write {
            let entry = self.operands().entry(frame.base).get();
            self.grant_raw_write(frame, entry);
        }
        Ok((Some(pointer.wrapping_add(offset)), token))
    }
    #[cfg(target_arch = "aarch64")]
    pub(super) fn raw_atomic(
        &mut self,
        address: u64,
        len: usize,
        operation: crate::AtomicOp,
    ) -> Result<u128, MemoryError> {
        self.check(address, len, Access::Read)?;
        let (pointer, _) = self.raw_address(address, len, true)?;
        let Some(pointer) = pointer else {
            // An allocator with unsuitable alignment stays on the guarded
            // backend after materialization; no raw byte capability is exported.
            return self.atomic_op(address, len, operation);
        };
        Ok(unsafe { crate::atomic::hardware::update(pointer, len, operation) }.0)
    }
    #[cfg(target_arch = "aarch64")]
    pub(super) fn raw_exclusive_read(
        &mut self,
        address: u64,
        out: &mut [u8],
    ) -> Result<u128, MemoryError> {
        let (pointer, token) = self.raw_address(address, out.len(), false)?;
        let Some(pointer) = pointer else {
            out.fill(0);
            return Ok(token | (1 << 63));
        };
        let value = unsafe { crate::atomic::hardware::load(pointer, out.len()) };
        out.copy_from_slice(&value.to_le_bytes()[..out.len()]);
        Ok(token)
    }
    #[cfg(target_arch = "aarch64")]
    pub(super) fn raw_exclusive_write(
        &mut self,
        address: u64,
        bytes: &[u8],
        token: Option<u128>,
    ) -> Result<bool, MemoryError> {
        let Some(token) = token else {
            return Ok(false);
        };
        let (pointer, current) = self.raw_address(address, bytes.len(), true)?;
        let Some(pointer) = pointer else {
            return Ok(false);
        };
        if token != current {
            return Ok(false);
        }
        let mut value = [0; 16];
        value[..bytes.len()].copy_from_slice(bytes);
        let stored = unsafe {
            crate::atomic::hardware::store(pointer, bytes.len(), u128::from_le_bytes(value))
        };
        // Even an unrelated guarded operand between LR and SC can issue a
        // host RMW and destroy the local monitor on every retry. Never retry
        // SC here or compare just the value: both would miss guest ABA.
        if !self.raw_checkpoint_requested() {
            if stored {
                self.raw_failures = 0;
            } else {
                self.failed_raw_store(address, (current >> 64) as u64);
            }
        }
        Ok(stored)
    }

    #[cfg(target_arch = "aarch64")]
    const RAW_FAILURE_LIMIT: u8 = 16;

    #[cfg(target_arch = "aarch64")]
    pub(crate) fn raw_checkpoint_requested(&self) -> bool {
        self.raw_failures == Self::RAW_FAILURE_LIMIT
    }

    #[cold]
    #[cfg(target_arch = "aarch64")]
    fn failed_raw_store(&mut self, address: u64, identity: u64) {
        if self.failed_page != identity {
            self.failed_page = identity;
            self.raw_failures = 0;
        }
        self.raw_failures += 1;
        if !self.raw_checkpoint_requested() {
            return;
        }
        let frame = self
            .frame(address & 0x00ff_ffff_ffff_ffff, Access::Write)
            .expect("checked SC frame");
        frame
            .bytes
            .mutable()
            .expect("raw RAM")
            .request_raw_retirement();
        // As for a new software reservation, force the next idle admission
        // to revisit already cached frames as well as new anonymous pages.
        let epoch = self
            .snapshot
            .translations()
            .tlb_epoch
            .load(Ordering::Relaxed);
        self.snapshot
            .interpreter
            .as_ref()
            .expect("raw interpreter")
            .striped_tlb_epoch
            .store(epoch.wrapping_sub(1), Ordering::Relaxed);
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
mod tests {
    use super::*;
    fn zero_source() -> Memory {
        let mut m = Memory::default();
        m.map(0x10000, PAGE_SIZE * 256, Permissions::RW).unwrap();
        m.owner
            .anonymous
            .containing(0x10000)
            .unwrap()
            .1
            .template
            .store
            .get(0x10000);
        m
    }
    #[test]
    fn first_zero_atomic_uses_the_same_backend_before_and_after_storage_publication() {
        let mut m = zero_source();
        let mut registry = Registry::default();
        let mut a = m.parallel_view(&mut registry).unwrap();
        let mut b = a.clone();
        admit(&mut a, &mut b);
        let page = a
            .frame(0x10000, Access::Read)
            .unwrap()
            .bytes
            .mutable()
            .unwrap()
            .clone();
        assert!(page.unmaterialized_zero());
        assert!(
            !page.supports_raw(),
            "no writable byte loan from static zero"
        );
        assert_eq!(m.resident_bytes(), 0);
        assert_eq!(a.atomic_op(0x10000, 8, crate::AtomicOp::Add(1)).unwrap(), 0);
        assert_eq!(b.atomic_op(0x10000, 8, crate::AtomicOp::Add(1)).unwrap(), 1);
        assert!(page.supports_raw());
        let locks = page.acquisitions();
        for _ in 0..1000 {
            a.atomic_op(0x10000, 8, crate::AtomicOp::Add(1)).unwrap();
            b.atomic_op(0x10000, 8, crate::AtomicOp::Add(1)).unwrap();
        }
        assert_eq!(a.read_array::<8>(0x10000).unwrap(), 2002u64.to_le_bytes());
        assert_eq!(
            page.acquisitions(),
            locks,
            "warm host RMWs need no region lock"
        );
    }
    #[test]
    fn exclusive_zero_read_stays_unallocated_and_cannot_cross_to_a_software_monitor() {
        let mut m = zero_source();
        let mut a = m.parallel_view(&mut Default::default()).unwrap();
        let mut b = a.clone();
        admit(&mut a, &mut b);
        let mut out = [0xff; 8];
        let token = a.exclusive_read(0x10000, &mut out).unwrap();
        assert_eq!(out, [0; 8]);
        assert_eq!(m.resident_bytes(), 0);
        b.atomic_op(0x10000, 8, crate::AtomicOp::Add(1)).unwrap();
        assert!(!a
            .exclusive_write(0x10000, &9u64.to_le_bytes(), Some(token))
            .unwrap());
        assert_eq!(a.read_array::<8>(0x10000).unwrap(), 1u64.to_le_bytes());
        let page = a
            .frame(0x10000, Access::Read)
            .unwrap()
            .bytes
            .mutable()
            .unwrap();
        assert!(!page.has_reservations());
    }
    #[test]
    fn first_exclusive_zero_store_can_retry_on_the_real_allocation_without_a_peer_writer() {
        let mut m = zero_source();
        let mut a = m.parallel_view(&mut Default::default()).unwrap();
        let mut b = a.clone();
        admit(&mut a, &mut b);
        let mut out = [0; 8];
        let token = a.exclusive_read(0x10000, &mut out).unwrap();
        assert!(!a
            .exclusive_write(0x10000, &7u64.to_le_bytes(), Some(token))
            .unwrap());
        assert_eq!(m.resident_bytes(), PAGE_SIZE as usize);
        let mut stored = false;
        for _ in 0..1024 {
            let token = a.exclusive_read(0x10000, &mut out).unwrap();
            if a.exclusive_write(0x10000, &7u64.to_le_bytes(), Some(token))
                .unwrap()
            {
                stored = true;
                break;
            }
        }
        assert!(
            stored,
            "first materialization must not prevent LR/SC progress"
        );
        assert_eq!(a.read_array::<8>(0x10000).unwrap(), 7u64.to_le_bytes());
    }
    fn source() -> Memory {
        let mut m = Memory::default();
        m.map(0x10000, PAGE_SIZE * 2, Permissions::RW).unwrap();
        m.write(0x10000, &[0; 8192]).unwrap();
        m
    }
    fn admit(a: &mut View, b: &mut View) {
        a.read_array::<8>(0x10000).unwrap();
        // SAFETY: the complete idle cohort and all roots are controlled here;
        // only typed atomics and raw ordinary access run until both Views drop.
        assert!(unsafe { View::try_shared_raw_epoch(&mut [a, b]) });
        assert!(a.raw_concurrent(0x10000));
    }
    #[test]
    fn ordinary_hits_have_zero_region_or_version_rmw_and_tokens_retire_per_page() {
        let mut m = source();
        let mut registry = Registry::default();
        let mut a = m.parallel_view(&mut registry).unwrap();
        let mut b = m.parallel_view(&mut registry).unwrap();
        admit(&mut a, &mut b);
        a.write_array(0x10000, 1u64.to_le_bytes()).unwrap();
        let frame = a.frame(0x10000, Access::Read).unwrap();
        let page = frame.bytes.mutable().unwrap().clone();
        let version = page.version.load(Ordering::Relaxed);
        let locks = page.acquisitions();
        for value in 2u64..10000 {
            a.write_array(0x10000, value.to_le_bytes()).unwrap();
            assert_eq!(a.read_array::<8>(0x10000).unwrap(), value.to_le_bytes());
        }
        assert_eq!(page.acquisitions(), locks);
        assert_eq!(page.version.load(Ordering::Relaxed), version);
        assert!(
            b.data_page_identity(0x10000).is_none(),
            "the retained writer is not clean"
        );
        assert!(
            b.data_page_identity(0x11000).is_some(),
            "unrelated pages remain observable"
        );
        assert!(a.data_page_identity(0x10000).is_some());
        a.write_array(0x10000, 42u64.to_le_bytes()).unwrap();
        assert!(b.data_page_identity(0x10000).is_none());
        drop((a, b));
        m.publish_joined().unwrap();
        assert_eq!(m.read_array::<8>(0x10000).unwrap(), 42u64.to_le_bytes());
    }
    #[test]
    fn ordinary_stores_racing_typed_rmw_cannot_lose_the_atomic_writeback() {
        let mut m = source();
        let mut registry = Registry::default();
        let mut a = m.parallel_view(&mut registry).unwrap();
        let mut b = m.parallel_view(&mut registry).unwrap();
        admit(&mut a, &mut b);
        for _ in 0..64 {
            a.write_array(0x10000, 0u64.to_le_bytes()).unwrap();
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    barrier.wait();
                    a.write_array(0x10000, 100u64.to_le_bytes()).unwrap();
                });
                scope.spawn(|| {
                    barrier.wait();
                    b.atomic_op(0x10000, 8, crate::AtomicOp::Add(1)).unwrap();
                });
            });
            let value = u64::from_le_bytes(a.read_array(0x10000).unwrap());
            assert!(matches!(value, 100 | 101), "lost typed RMW: {value}");
        }
    }
    #[test]
    fn repeated_monitor_loss_retires_only_the_affected_page_at_admission() {
        use crate::TaskAccess;
        let mut m = source();
        let mut a = m.parallel_view(&mut Default::default()).unwrap();
        let mut b = a.clone();
        a.read_array::<8>(0x11000).unwrap();
        admit(&mut a, &mut b);
        let mut out = [0; 8];
        for _ in 0..View::RAW_FAILURE_LIMIT {
            assert!(!a.needs_memory_checkpoint());
            let token = a.exclusive_read(0x10000, &mut out).unwrap();
            // Make failure deterministic even on machines with no contention.
            unsafe { core::arch::asm!("clrex", options(nostack, preserves_flags)) };
            assert!(!a.exclusive_write(0x10000, &[1; 8], Some(token)).unwrap());
        }
        assert!(a.needs_memory_checkpoint());
        assert!(a.raw_concurrent(0x10000) && b.raw_concurrent(0x10000));
        b.write_array(0x10000, [0; 8]).unwrap();
        // SAFETY: both views are idle, with no loans outside the cohort.
        assert!(unsafe { View::try_shared_raw_epoch(&mut [&mut a, &mut b]) });
        assert!(!a.needs_memory_checkpoint());
        assert!(!a.raw_concurrent(0x10000) && !b.raw_concurrent(0x10000));
        assert!(a.raw_concurrent(0x11000) && b.raw_concurrent(0x11000));
        let token = a.exclusive_read(0x10000, &mut out).unwrap();
        b.write_array(0x10000, [2; 8]).unwrap();
        b.write_array(0x10000, out).unwrap();
        assert!(!a.exclusive_write(0x10000, &[1; 8], Some(token)).unwrap());
        let token = a.exclusive_read(0x10000, &mut out).unwrap();
        assert!(a.exclusive_write(0x10000, &[1; 8], Some(token)).unwrap());
        assert_eq!(b.read_array::<8>(0x10000).unwrap(), [1; 8]);
    }
    #[test]
    fn hardware_exclusives_make_progress_and_reject_same_value_aba() {
        let mut m = source();
        let mut registry = Registry::default();
        let mut a = m.parallel_view(&mut registry).unwrap();
        let mut b = m.parallel_view(&mut registry).unwrap();
        admit(&mut a, &mut b);
        let mut out = [0; 8];
        let mut success = false;
        for _ in 0..1024 {
            let token = a.exclusive_read(0x10000, &mut out).unwrap();
            if a.exclusive_write(0x10000, &7u64.to_le_bytes(), Some(token))
                .unwrap()
            {
                success = true;
                break;
            }
        }
        assert!(
            success,
            "host monitor was destroyed on every checked SC path"
        );
        let token = a.exclusive_read(0x10000, &mut out).unwrap();
        b.write_array(0x10000, 9u64.to_le_bytes()).unwrap();
        b.write_array(0x10000, 7u64.to_le_bytes()).unwrap();
        assert!(!a
            .exclusive_write(0x10000, &8u64.to_le_bytes(), Some(token))
            .unwrap());
    }
    #[test]
    fn recycled_raw_rows_do_not_grant_unadmitted_or_monitored_access() {
        let mut m = source();
        let mut registry = Registry::default();
        let mut a = m.parallel_view(&mut registry).unwrap();
        let mut b = a.clone();
        admit(&mut a, &mut b);
        a.write_array(0x10000, 7u64.to_le_bytes()).unwrap();
        drop((a, b));
        m.publish_joined().unwrap();
        let mut a = m.parallel_view(&mut registry).unwrap();
        let mut b = a.clone();
        assert!(!a.raw_concurrent(0x10000));
        let mut bytes = [0; 8];
        let token = a.exclusive_read(0x10000, &mut bytes).unwrap();
        b.write_array(0x10000, 8u64.to_le_bytes()).unwrap();
        assert!(!a
            .exclusive_write(0x10000, &9u64.to_le_bytes(), Some(token))
            .unwrap());
        assert!(unsafe { View::try_shared_raw_epoch(&mut [&mut a, &mut b]) });
        assert!(
            !a.raw_concurrent(0x10000),
            "software monitor retires old cached raw eligibility"
        );
        b.atomic_op(0x10000, 8, crate::AtomicOp::Add(1)).unwrap();
        assert_eq!(a.read_array::<8>(0x10000).unwrap(), 9u64.to_le_bytes());
    }
    #[test]
    fn raw_overlap_moves_preserve_heads_tails_and_both_directions() {
        let mut m = source();
        let mut registry = Registry::default();
        let mut a = m.parallel_view(&mut registry).unwrap();
        let mut b = a.clone();
        admit(&mut a, &mut b);
        for len in [1, 7, 8, 63, 64, 65, 127, 512] {
            for delta in [1, 7, 63, 64, 65] {
                for reverse in [false, true] {
                    let mut expected: Vec<u8> = (0..1024).map(|i| i as u8).collect();
                    a.write(0x10000, &expected).unwrap();
                    let (source, dest) = if reverse { (delta, 0) } else { (0, delta) };
                    expected.copy_within(source..source + len, dest);
                    let frame = a.frame(0x10000, Access::Write).unwrap();
                    let mut guard = a.frame_guard(frame, 0, 1024);
                    a.changed(frame, &mut guard, 0, 1024);
                    guard.copy_within(source, dest, len);
                    drop(guard);
                    let mut actual = vec![0; 1024];
                    a.read(0x10000, &mut actual).unwrap();
                    assert_eq!(actual, expected);
                }
            }
        }
    }
    #[test]
    fn translation_collision_retires_the_evicted_write_grant() {
        let mut m = Memory::default();
        m.map(0x10000, PAGE_SIZE * 8192, Permissions::RW).unwrap();
        let mut a = m.parallel_view(&mut Registry::default()).unwrap();
        let other = (1..8192)
            .map(|i| 0x10000 + i * PAGE_SIZE)
            .find(|&base| core::ptr::eq(a.operands().entry(0x10000), a.operands().entry(base)))
            .unwrap();
        a.write_array(0x10000, [1u8; 8]).unwrap();
        a.write_array(other, [2u8; 8]).unwrap();
        let mut b = a.clone();
        admit(&mut a, &mut b);
        a.write_array(0x10000, [3u8; 8]).unwrap();
        assert!(b.data_page_identity(0x10000).is_none());
        a.read_array::<8>(other).unwrap();
        assert!(b.data_page_identity(0x10000).is_some());
        assert!(a.operands().loans.raw_writes.borrow().is_empty());
    }
    #[test]
    fn raw_bulk_crosses_pages_without_guest_slices_and_preserves_overlap() {
        unsafe fn copy(dst: *mut u8, src: *const u8, len: usize) {
            unsafe {
                crate::raw::move_bytes(src, dst, len);
            }
        }
        unsafe fn fill(dst: *mut u8, value: u8, len: usize) {
            for i in 0..len {
                unsafe {
                    crate::raw::write_array(dst.add(i), [value]);
                }
            }
        }
        let mut m = Memory::default();
        m.map(0x10000, 4 * PAGE_SIZE, Permissions::RW).unwrap();
        let input: Vec<u8> = (0..16384).map(|i| i as u8).collect();
        m.write(0x10000, &input).unwrap();
        let mut a = m.parallel_view(&mut Registry::default()).unwrap();
        let mut b = a.clone();
        admit(&mut a, &mut b);
        unsafe {
            a.copy_raw_with(0x12000, 0x10000, 6000, copy)
                .unwrap()
                .unwrap();
        }
        let mut out = vec![0; 6000];
        b.read(0x12000, &mut out).unwrap();
        assert_eq!(out, &input[..6000]);
        let mut expected = input[..8192].to_vec();
        expected.copy_within(0..6000, 1);
        unsafe {
            a.copy_raw_with(0x10001, 0x10000, 6000, copy)
                .unwrap()
                .unwrap();
        }
        let mut out = vec![0; 8192];
        b.read(0x10000, &mut out).unwrap();
        assert_eq!(out, expected);
        unsafe {
            a.fill_raw_with(0x10ff0, 73, 48, fill).unwrap();
        }
        b.read(0x10ff0, &mut out[..48]).unwrap();
        assert_eq!(&out[..48], &[73; 48]);
    }
    #[test]
    fn cpu_entry_cannot_inherit_another_tasks_host_reservation() {
        let mut m = source();
        let mut a = m.parallel_view(&mut Registry::default()).unwrap();
        let mut b = a.clone();
        admit(&mut a, &mut b);
        let mut bytes = [0; 8];
        let token = a.exclusive_read(0x10000, &mut bytes).unwrap();
        b.exclusive_read(0x10000, &mut bytes).unwrap();
        a.begin_cpu();
        assert!(!a
            .exclusive_write(0x10000, &1u64.to_le_bytes(), Some(token))
            .unwrap());
    }
}
