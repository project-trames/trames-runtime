// SPDX-License-Identifier: GPL-3.0-or-later
//! Hot View access, checked CPU operands and bounded native admission.
use super::*;

// One ownership selector for canonical reads and cached page metadata.
#[inline]
fn page_access_guard<const REQUEST: bool>(
    private: PrivateMode,
    raw: bool,
    read: bool,
    bytes: &ConcurrentPage,
    private_access: u8,
    offset: usize,
    len: usize,
) -> Result<page::Guard<'_>, MemoryError> {
    let storage = bytes.mutable().expect("mutable page");
    let mode = private as u8 & private_access;
    Ok(
        if read
            && raw
            && private_access & PrivateMode::Exclusive as u8 != 0
            && storage.supports_raw_read()
        {
            unsafe { storage.raw_read_borrow(offset, len) }
        } else if mode != 0 {
            // SAFETY: original admitted exclusive/immutable ownership and frame bits.
            unsafe { storage.unlocked(offset, len, mode == PrivateMode::ReadOnly as u8) }
        } else if raw
            && private_access & PrivateMode::Exclusive as u8 != 0
            && storage.supports_raw()
        {
            unsafe { storage.raw_borrow(offset, len) }
        } else if REQUEST {
            storage.request(offset, len, 0)?
        } else {
            storage.lock(offset, len)
        },
    )
}

#[cfg(feature = "interpreter-stats")]
mod read_stats {
    use core::cell::Cell;
    struct Counters([Cell<u64>; 16]);
    impl Drop for Counters {
        fn drop(&mut self) {
            trames_shared::eprintln!("interpreter-read-routes constant={} raw={} private={} locked_file={} locked_zero={} locked_ram={} other={}",
                self.0[0].get(), self.0[1].get(), self.0[2].get(), self.0[3].get(), self.0[4].get(), self.0[5].get(), self.0[6].get());
            trames_shared::eprintln!("interpreter-read-declines no_epoch={} ownership={} backing={} zero={} monitored={} unprepared={} geometry={}", self.0[7].get(),self.0[8].get(),self.0[9].get(),self.0[10].get(),self.0[11].get(),self.0[12].get(),self.0[13].get());
            trames_shared::eprintln!(
                "interpreter-read-pinned hits={} zero_hits={}",
                self.0[14].get(),
                self.0[15].get()
            );
        }
    }
    trames_shared::thread_local! { static COUNTERS: Counters = Counters(core::array::from_fn(|_| Cell::new(0))); }
    pub(super) fn note(slot: usize) {
        COUNTERS.with(|c| c.0[slot].set(c.0[slot].get() + 1));
    }
}
impl InterpreterRead {
    /// Copy a reached operand without repeating translation or immutable checks.
    /// False leaves the output untouched and requires a canonical checked read.
    /// # Safety
    /// The exporting View must be live in its original admitted scope. The
    /// operand must lie completely in this page. No callback or exclusive may
    /// intervene without ending/revalidating the accessor, as for raw CPU loans.
    #[inline]
    pub unsafe fn copy(self, offset: usize, out: &mut [u8]) -> bool {
        unsafe {
            self.with_read(offset, out.len(), |pointer| {
                crate::raw::copy(pointer, out.as_mut_ptr(), out.len());
            })
        }
        .is_some()
    }
    /// Read a reached operand directly within its original checked access boundary.
    /// None never invokes the operation and requires a canonical checked read.
    /// # Safety
    /// The same View/scope and in-page bounds as `copy` must remain live. The
    /// operation may only read the supplied extent with raw guest-memory loads;
    /// it must not re-enter guest memory, mutate it, or use the pointer after
    /// returning. No Rust reference to concurrently modified bytes may be made.
    #[inline]
    pub unsafe fn with_read<T>(
        self,
        offset: usize,
        len: usize,
        operation: impl FnOnce(*const u8) -> T,
    ) -> Option<T> {
        debug_assert!(offset <= PAGE_SIZE as usize && len <= PAGE_SIZE as usize - offset);
        let frame = unsafe { self.frame.as_ref() };
        if frame.backed && !frame.charge.read_ready() {
            return None;
        }
        if !frame.backed {
            frame.charge.read_anonymous().ok()?;
        }
        if let Some(reader) = self.direct_read {
            // SAFETY: this exporting View owns the descriptor chain and Frame.
            // Exact raw observations can race guarded guest writers; they cannot
            // alter a host borrow or its bounds/metadata. See ordinary-reads.md.
            let storage = frame.bytes.mutable().expect("leased mutable storage");
            let zero = storage.zero_read_pointer();
            if let Some(pointer) = zero.or_else(|| unsafe { reader.as_ref() }.pointer(storage)) {
                #[cfg(feature = "interpreter-stats")]
                read_stats::note(if zero.is_some() { 15 } else { 14 });
                return Some(operation(pointer.wrapping_add(offset)));
            }
        }
        #[cfg(feature = "interpreter-stats")]
        {
            let slot = if frame.bytes.constant.is_some() {
                0
            } else if let Some(storage) = frame.bytes.mutable() {
                if self.raw
                    && frame.private_access & PrivateMode::Exclusive as u8 != 0
                    && storage.supports_raw()
                {
                    1
                } else if self.mode as u8 & frame.private_access != 0 {
                    2
                } else if frame.backed {
                    3
                } else if storage.unmaterialized_zero() {
                    4
                } else {
                    5
                }
            } else {
                6
            };
            if slot == 5 || slot == 4 {
                let page = frame.bytes.mutable().unwrap();
                let reason = if !self.raw {
                    7
                } else if frame.private_access & PrivateMode::Exclusive as u8 == 0 {
                    8
                } else if frame.has_backing {
                    9
                } else if page.unmaterialized_zero() {
                    10
                } else if page.has_reservations() {
                    11
                } else if !page.raw_compatible() {
                    12
                } else {
                    13
                };
                read_stats::note(reason);
            }
            read_stats::note(slot);
        }
        if let Some(bytes) = &frame.bytes.constant {
            Some(operation(bytes.as_ptr().wrapping_add(offset)))
        } else {
            let guard = page_access_guard::<true>(
                self.mode,
                self.raw,
                true,
                &frame.bytes,
                frame.private_access,
                offset,
                len,
            )
            .ok()?;
            Some(operation(guard.read_pointer(offset, len)))
        }
    }
}

impl View {
    fn atomic_update_guarded<const STAGED: bool, T>(
        &mut self,
        address: u64,
        len: usize,
        update: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<T, MemoryError> {
        let address = address & 0x00ffffffffffffff;
        let (frame, offset) = self.reached(address, len, Access::Write)?;
        if len == 0 || len > 16 {
            return Err(MemoryError::InvalidRange);
        }
        if !frame.permissions.read {
            return Err(MemoryError::Permission {
                address,
                access: Access::Read,
            });
        }
        let mut guard = self.request_guard(frame, offset, len, false)?;
        self.ensure_resident(frame, address)?;
        let (value, write) = if STAGED {
            guard.staged_atomic(offset, len, update)
        } else {
            // Native ordered atomics must operate on the actual canonical
            // address. Ordering an instruction on a temporary is insufficient.
            update(guard.write(offset, len))
        };
        if write {
            self.changed(frame, &mut guard, offset, len)
        }
        Ok(value)
    }
    #[inline]
    pub(super) fn page_guard<'a>(
        &self,
        bytes: &'a ConcurrentPage,
        private_access: u8,
        offset: usize,
        len: usize,
    ) -> page::Guard<'a> {
        page_access_guard::<false>(
            self.private_mode,
            self.raw_enabled,
            false,
            bytes,
            private_access,
            offset,
            len,
        )
        .expect("synchronous page guard")
    }
    #[inline]
    pub(super) fn page_read_guard<'a>(
        &self,
        bytes: &'a ConcurrentPage,
        private_access: u8,
        offset: usize,
        len: usize,
    ) -> page::Guard<'a> {
        page_access_guard::<false>(
            self.private_mode,
            self.raw_enabled,
            true,
            bytes,
            private_access,
            offset,
            len,
        )
        .expect("synchronous page guard")
    }
    // Request admission before invoking any operand callback. A failed
    // attempt carries the original virtual alias rather than a page offset.
    #[inline]
    pub(super) fn request_guard<'a>(
        &self,
        frame: &'a Frame,
        offset: usize,
        len: usize,
        read: bool,
    ) -> Result<page::Guard<'a>, MemoryError> {
        page_access_guard::<true>(
            self.private_mode,
            self.raw_enabled,
            read,
            &frame.bytes,
            frame.private_access,
            offset,
            len,
        )
        .map_err(|e| e.at_access(frame.base + offset as u64))
    }
    #[inline]
    pub(super) fn frame_read_guard<'a>(
        &self,
        frame: &'a Frame,
        offset: usize,
        len: usize,
    ) -> page::Guard<'a> {
        self.page_read_guard(&frame.bytes, frame.private_access, offset, len)
    }
    #[inline]
    pub(super) fn page_guard_pair<'a>(
        &self,
        bytes: &'a ConcurrentPage,
        private_access: u8,
        a: usize,
        b: usize,
        len: usize,
        request: Option<u64>,
    ) -> Result<page::Guard<'a>, MemoryError> {
        let storage = bytes.mutable().expect("mutable page");
        let mode = self.private_mode as u8 & private_access;
        Ok(if mode != 0 {
            // SAFETY: same epoch/physical ownership proof for both subranges.
            unsafe { storage.unlocked_pair(a, b, len, mode == PrivateMode::ReadOnly as u8) }
        } else if self.raw_enabled
            && private_access & PrivateMode::Exclusive as u8 != 0
            && storage.supports_raw()
        {
            unsafe { storage.raw_borrow(a.min(b), a.abs_diff(b) + len) }
        } else if let Some(at) = request {
            storage.request_pair(a, b, len, at)?
        } else {
            storage.lock_pair(a, b, len)
        })
    }
    #[inline]
    pub(super) fn frame_guard<'a>(
        &self,
        frame: &'a Frame,
        offset: usize,
        len: usize,
    ) -> page::Guard<'a> {
        self.page_guard(&frame.bytes, frame.private_access, offset, len)
    }
    #[inline]
    pub(super) fn frame(&self, address: u64, access: Access) -> Result<&Frame, MemoryError> {
        let base = address & !(PAGE_SIZE - 1);
        let Some(operands) = &self.operands else {
            return self.resolve_frame(address, access);
        };
        let cached = operands.entry(base).get();
        if cached.matches(base, Translation::access_bit(access)) {
            // SAFETY: explicit frame slabs are stable. Anonymous row owners and
            // live publication retirement retain their exact Frame until this
            // View revokes old entries at its mutable access-scope boundary.
            return Ok(self.snapshot.frame_token(cached.frame));
        }
        self.frame_slow(address, access)
    }
    #[cold]
    #[inline(never)]
    pub(super) fn frame_slow(&self, address: u64, access: Access) -> Result<&Frame, MemoryError> {
        self.resolve_frame(address, access)
    }
    // An actual access can race a live discard while the original borrow
    // is still admitted. Keep the admitted object until the same boundary
    // that acknowledges the mapping edit. No permission or alias cache.
    fn anonymous_access(
        &self,
        address: u64,
        access: Access,
    ) -> Result<Option<&Frame>, MemoryError> {
        if self.operands.is_some() {
            return Ok(self
                .snapshot
                .anonymous_frame(self.mm(), address, access)?
                .map(|f| self.pin_frame(f)));
        }
        let key = Pin::Anonymous(address & !(PAGE_SIZE - 1));
        let admitted = self.scoped_frames.borrow().get(&key).map(Arc::as_ptr);
        let pointer = if let Some(pointer) = admitted {
            pointer
        } else {
            let Some(frame) = self.snapshot.anonymous_frame(self.mm(), address, access)? else {
                return Ok(None);
            };
            // COW can change the physical owner without changing the VMA.
            // Keep a read loan by allocation, never by the reusable address.
            if frame.pending_fork() {
                return Ok(Some(self.pin_frame(frame)));
            }
            // A provider may have reentered. Always take the pointer from
            // the retained object, even if another loan won the insertion.
            Arc::as_ptr(self.scoped_frames.borrow_mut().entry(key).or_insert(frame))
        };
        // SAFETY: the map retains its Arc until mutable scope completion.
        // Neither resolution nor a nested access removes an existing loan.
        let frame = unsafe { &*pointer };
        if !frame.permissions.allows(access) {
            return Err(MemoryError::Permission { address, access });
        }
        if admitted.is_some() {
            self.mm().check_userfault(address, access)?;
        }
        Ok(Some(frame))
    }

    // The mapping authority is identical for a software miss and a kernel
    // access on a physical mapping. Only the former publishes an operand.
    fn resolve_frame(&self, address: u64, access: Access) -> Result<&Frame, MemoryError> {
        let base = address & !(PAGE_SIZE - 1);
        let Some(frame) = self.snapshot.explicit(base) else {
            if let Some(frame) = self.anonymous_access(address, access)? {
                if frame.pending_fork() {
                    return self.explicit_access(frame, address, access);
                }
                if self.operands.is_none() {
                    return Ok(frame);
                }
                let mut entry = Translation::new(
                    base,
                    frame,
                    frame.permissions,
                    false,
                    frame.lazy_cpu_address(),
                );
                if frame.charge.write_ready() {
                    entry.tag |= Translation::RESIDENT;
                }
                if frame.bytes.mutable().is_some_and(|page| page.is_striped()) {
                    entry.tag |= Translation::STRIPED;
                }
                if self.snapshot.fast_reads() && !self.fastmem && !frame.backed {
                    entry.tag |= Translation::SOFTWARE_READ;
                }
                self.install_translation(entry);
                return Ok(frame);
            }
            return Err(self.missing_access(address));
        };
        self.explicit_access(frame, address, access)
    }

    pub(super) fn missing_access(&self, address: u64) -> MemoryError {
        match &self.stack_limits {
            Some(policy) => self.mm().stack_fault(address, policy),
            None => MemoryError::Unmapped(address),
        }
    }

    pub(super) fn explicit_access<'a>(
        &'a self,
        frame: &'a Frame,
        address: u64,
        access: Access,
    ) -> Result<&'a Frame, MemoryError> {
        let base = address & !(PAGE_SIZE - 1);
        if !frame.permissions.allows(access) {
            return Err(MemoryError::Permission { address, access });
        }
        if let Some(error) = &frame.error {
            return Err(error.clone().at_access(address));
        }
        if access == Access::Write {
            if let Some(error) = frame.target.error() {
                return Err(error.clone().at_access(address));
            }
        }
        self.mm().check_userfault(address, access)?;
        if access == Access::Write && frame.pending_fork() {
            // The task owns its pressure/cgroup context here. On failure
            // leave the original physical sharing and translations intact.
            frame.charge.ensure_write()?;
            return Err(self.mm().request_fork_write(address, &frame.charge));
        }
        let Some(operands) = &self.operands else {
            return Ok(frame);
        };
        let permissions = frame.permissions.admitted(frame.admits_write());
        // Slots reserve fixed 256-element chunks; a live Snapshot never moves
        // this Frame. Existing pointer tokens already cover anonymous Frames.
        let mut entry = Translation::new(
            base,
            frame,
            permissions,
            false,
            if self.fastmem {
                0
            } else {
                self.snapshot
                    .interpreter
                    .as_ref()
                    .map_or(0, |i| i.mmu.page_alias(&operands.loans.aliases, base))
            },
        );
        if frame.charge.write_ready() {
            entry.tag |= Translation::RESIDENT;
        }
        if frame.bytes.mutable().is_some_and(|page| page.is_striped()) {
            entry.tag |= Translation::STRIPED;
        }
        if self.snapshot.fast_reads() && !self.fastmem && !frame.backed {
            entry.tag |= Translation::SOFTWARE_READ;
        }
        self.install_translation(entry);
        Ok(frame)
    }
    #[inline]
    pub(super) fn reached(
        &self,
        address: u64,
        len: usize,
        access: Access,
    ) -> Result<(&Frame, usize), MemoryError> {
        Memory::end(address, len as u64)?;
        let offset = (address % PAGE_SIZE) as usize;
        if len > PAGE_SIZE as usize - offset {
            return Err(MemoryError::InvalidRange);
        }
        let frame = self.frame(address, access)?;
        self.load_frame(frame, address)?;
        if frame.backed {
            frame.charge.ensure()?;
        }
        if access != Access::Write && !frame.backed {
            frame.charge.read_anonymous()?;
        }
        Ok((frame, offset))
    }
    #[inline]
    pub(super) fn read_fragment(
        &self,
        frame: &Frame,
        offset: usize,
        out: &mut [u8],
    ) -> Result<(), MemoryError> {
        if let Some(bytes) = &frame.bytes.constant {
            out.copy_from_slice(&bytes[offset..offset + out.len()]);
        } else {
            if self.fastmem {
                frame
                    .bytes
                    .mutable()
                    .expect("hardware page")
                    .request_raw(offset, out.len(), frame.base + offset as u64)?
                    .read_into(offset, out);
            } else {
                let guard = self.request_guard(frame, offset, out.len(), true)?;
                guard.copy_read_into(offset, out);
            }
        }
        Ok(())
    }
    #[inline]
    pub(super) fn changed(
        &self,
        frame: &Frame,
        state: &mut page::Guard<'_>,
        offset: usize,
        len: usize,
    ) {
        frame.bytes.changed(
            state,
            offset,
            len,
            frame.has_backing || self.snapshot.fastmem() || self.fastmem,
            #[cfg(feature = "native-code")]
            &self.code_stores,
        );
        if len != 0 && frame.root_frame == usize::MAX {
            self.mm().mark_private_writes();
        }
        if len != 0 && frame.root_frame != usize::MAX {
            frame.hold_write();
            self.snapshot
                .dirty_pages
                .mark(frame.root_frame, state.is_exclusive());
        }
    }
    #[inline]
    pub(super) fn native_write_published(&self, frame: &Frame) -> bool {
        !frame.permissions.execute
            && frame.bytes.dirty() == u64::MAX
            && frame
                .bytes
                .mutable()
                .is_some_and(|page| !page.has_reservations())
            && if frame.root_frame == usize::MAX {
                self.mm().private_writes_pending()
            } else {
                self.snapshot.dirty_pages.has_fragments(frame.root_frame)
            }
    }
    pub(super) fn load_frame(&self, frame: &Frame, address: u64) -> Result<(), MemoryError> {
        if frame.backed && frame.bytes.source().is_some() && frame.bytes.loaded.get().is_none() {
            frame.charge.check_available()?;
        }
        frame.bytes.load().map_err(|e| e.at_access(address))
    }
    pub(super) fn ensure_resident(&self, frame: &Frame, address: u64) -> Result<(), MemoryError> {
        // Fork can revoke write admission on a retained immutable View. Recheck
        // the same relaxed page state before reusing its paid translation.
        let Some(operands) = &self.operands else {
            self.load_frame(frame, address)?;
            return frame.charge.ensure_write();
        };
        let mut entry = operands.entry(frame.base).get();
        if entry.matches(frame.base, Translation::RESIDENT) && frame.charge.write_ready() {
            return Ok(());
        }
        self.load_frame(frame, address)?;
        frame.charge.ensure_write()?;
        if entry.matches(frame.base, Translation::VALID) {
            entry.tag |= Translation::RESIDENT;
            self.install_translation(entry);
        }
        Ok(())
    }
    /// Mapping/EOF validation is complete before this private transport helper.
    pub(super) fn copy_read(&self, mut address: u64, out: &mut [u8]) -> Result<(), MemoryError> {
        let mut done = 0;
        while done < out.len() {
            let frame = self.frame(address, Access::Read)?;
            self.load_frame(frame, address)?;
            if frame.backed {
                frame.charge.ensure()?;
            } else {
                frame.charge.read_anonymous()?;
            }
            let offset = (address % PAGE_SIZE) as usize;
            let len = (out.len() - done).min(PAGE_SIZE as usize - offset);
            self.read_fragment(frame, offset, &mut out[done..done + len])?;
            done += len;
            address += len as u64;
        }
        Ok(())
    }
    /// The CPU and native transport share page translation, permissions and
    /// byte access. Native callers add only their backing-checkpoint admission.
    /// The single-page path reaches the frame once; cross-page reads validate
    /// every frame before exposing any bytes to either caller.
    #[inline]
    pub(super) fn read_checked<E: From<MemoryError>>(
        &self,
        address: u64,
        out: &mut [u8],
        admit: impl Fn(&Frame) -> Result<(), E>,
    ) -> Result<(), E> {
        let address = address & 0x00ffffffffffffff;
        if out.is_empty() {
            Memory::end(address, 0)?;
            return Ok(());
        }
        if out.len() <= (PAGE_SIZE - address % PAGE_SIZE) as usize {
            let (frame, offset) = self.reached(address, out.len(), Access::Read)?;
            admit(frame)?;
            self.read_fragment(frame, offset, out)?;
            return Ok(());
        }
        Memory::end(address, out.len() as u64)?;
        let mut admission_error = None;
        for at in
            (address & !(PAGE_SIZE - 1)..address + out.len() as u64).step_by(PAGE_SIZE as usize)
        {
            // An earlier live-backing checkpoint must not hide a later CPU
            // permission/EOF fault. Admission is reported after CPU validation.
            let result = admit(self.frame(at.max(address), Access::Read)?);
            if admission_error.is_none() {
                admission_error = result.err();
            }
        }
        if let Some(error) = admission_error {
            return Err(error);
        }
        self.copy_read(address, out)?;
        Ok(())
    }
    pub(super) fn write_fragment(
        &self,
        frame: &Frame,
        offset: usize,
        input: &[u8],
    ) -> Result<(), MemoryError> {
        self.ensure_resident(frame, frame.base + offset as u64)?;
        self.write_resident_fragment(frame, offset, input, true)
    }
    #[inline]
    pub(super) fn write_resident_fragment(
        &self,
        frame: &Frame,
        offset: usize,
        input: &[u8],
        can_defer: bool,
    ) -> Result<(), MemoryError> {
        if !input.is_empty() && self.raw_frame(frame) {
            let mut entry = self.operands().entry(frame.base).get();
            if entry.matches(frame.base, Translation::VALID) {
                if entry.tag & Translation::CANONICAL == 0 {
                    entry = self.qualify_software_read(entry, offset, input.len());
                }
                if entry.cpu & Translation::RAW != 0 {
                    self.grant_raw_write(frame, entry);
                    unsafe {
                        crate::raw::copy(
                            input.as_ptr(),
                            (entry.read_data as *mut u8).add(offset),
                            input.len(),
                        );
                    }
                    return Ok(());
                }
            }
        }
        if self.fastmem {
            let page = frame.bytes.mutable().expect("hardware page");
            let mut raw = if can_defer {
                page.request_raw(offset, input.len(), frame.base + offset as u64)?
            } else {
                page.raw_lock(offset, input.len())
            };
            raw.write_from(offset, input);
            self.changed(frame, &mut raw.ownership, offset, input.len());
        } else {
            let mut guard = if can_defer {
                self.request_guard(frame, offset, input.len(), false)?
            } else {
                self.frame_guard(frame, offset, input.len())
            };
            guard.copy_write_from(offset, input);
            self.changed(frame, &mut guard, offset, input.len());
        }
        Ok(())
    }
}

impl View {
    pub(crate) fn with_exclusive_read<T>(
        &mut self,
        address: u64,
        len: usize,
        _acquire: bool,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, u128, bool), MemoryError> {
        let address = address & 0x00ffffffffffffff;
        let (frame, offset) = self.reached(address, len, Access::Read)?;
        if let Some(bytes) = &frame.bytes.constant {
            return Ok((
                operation(&bytes[offset..offset + len]),
                (frame.bytes.identity as u128) << 64,
                true,
            ));
        }
        if let Some(interpreter) = &self.snapshot.interpreter {
            if frame
                .bytes
                .mutable()
                .is_some_and(|page| page.raw_compatible() && !page.has_reservations())
            {
                // A legacy software monitor on a non-raw View must invalidate
                // raw selection at the next complete idle admission.
                let epoch = self
                    .snapshot
                    .translations()
                    .tlb_epoch
                    .load(Ordering::Relaxed);
                interpreter
                    .striped_tlb_epoch
                    .store(epoch.wrapping_sub(1), Ordering::Relaxed);
            }
        }
        let guard = self.request_guard(frame, offset, len, false)?;
        let value = guard.with_read(offset, len, operation);
        Ok((
            value,
            (frame.bytes.identity as u128) << 64 | guard.reservation(offset / 16) as u128,
            true,
        ))
    }
    pub(crate) fn with_exclusive_write(
        &mut self,
        address: u64,
        len: usize,
        token: Option<u128>,
        _release: bool,
        operation: impl FnOnce(&mut [u8]) -> bool,
    ) -> Result<(bool, bool), MemoryError> {
        if token.is_none() {
            return Ok((false, true));
        }
        let address = address & 0x00ffffffffffffff;
        let (frame, offset) = self.reached(address, len, Access::Write)?;
        let mut guard = self.request_guard(frame, offset, len, false)?;
        if token
            != Some((frame.bytes.identity as u128) << 64 | guard.reservation(offset / 16) as u128)
        {
            return Ok((false, true));
        }
        self.ensure_resident(frame, address)?;
        if !guard.with_write(offset, len, operation) {
            return Ok((false, true));
        }
        self.changed(frame, &mut guard, offset, len);
        Ok((true, true))
    }
}

impl CpuMemory for View {
    fn refresh_mappings(&mut self) {
        View::refresh_mappings(self);
    }
    fn interpreter_mapping_epoch(&self) -> Option<u64> {
        self.software_mapping_edits().then(|| {
            self.snapshot
                .translations()
                .tlb_epoch
                .load(Ordering::Acquire)
        })
    }
    fn refresh_interpreter_mappings(
        &mut self,
        previous: u64,
        invalidate: impl FnOnce(Option<&[core::ops::Range<u64>]>),
    ) -> u64 {
        // Never acknowledge an edit that arrived during invalidation. A
        // newer publication retains its owners until the next CPU boundary.
        let Some(epoch) = self.mapping_epoch_for_entry() else {
            // A caller switching away from software execution must discard
            // every previous capability, even if its last epoch was zero.
            invalidate(None);
            self.scoped_frames.get_mut().clear();
            return 0;
        };
        let changes = self.snapshot.translations().mapping.since(previous, epoch);
        invalidate(changes.as_deref());
        self.refresh_to(epoch);
        epoch
    }
    fn request_mapping_completion(&mut self) -> Option<alloc::sync::Arc<crate::PageWait>> {
        View::request_mapping_completion(self)
    }
    #[cfg(not(target_os = "none"))]
    fn finish_mapping_edit(&mut self) {
        View::finish_mapping_edit(self);
    }
    fn guest_va_limit(&self) -> u64 {
        self.snapshot.va_limit
    }
    fn data_page_identity(&mut self, address: u64) -> Option<(u64, u64, u64)> {
        if self.operands.is_none() || self.fastmem || self.userfaults_active() {
            return None;
        }
        let frame = self
            .frame(address & 0x00ff_ffff_ffff_ffff, Access::Read)
            .ok()?;
        if frame.backed || frame.error.is_some() || frame.bytes.source().is_some() {
            return None;
        }
        self.retire_raw_page(frame.base);
        frame.bytes.mutable()?.data_token()
    }
    fn interpreter_stable(&self) -> bool {
        self.operands.is_some() && !self.fastmem && !self.userfaults_active()
    }

    fn interpreter_available(&self) -> bool {
        self.private_mode != PrivateMode::Guarded && !self.fastmem && !self.userfaults_active()
    }

    fn interpreter_scope(&self) -> Option<crate::InterpreterScope> {
        // Stable private/raw RAM survives the admitted lifetime and, for live
        // providers, the CPU's bounded mapping-epoch reconciliation.
        // Raw loans exclude read-charged backings and unstable writable zeros;
        // metadata readers keep their live accounting/guards. Clones and new
        // cohort admissions revoke both kinds of cached access.
        self.interpreter_available()
            .then(|| self.operands().loans.scope)
            .flatten()
    }

    unsafe fn interpreter_read(&mut self, address: u64) -> Option<crate::InterpreterRead> {
        if self.operands.is_none() || self.fastmem || self.userfaults_active() {
            return None;
        }
        let frame = self
            .frame(address & 0x00ff_ffff_ffff_ffff, Access::Read)
            .ok()?;
        if frame.error.is_some()
            || (frame.backed && !frame.charge.read_ready())
            || (frame.bytes.constant.is_none() && frame.bytes.mutable().is_none())
        {
            return None;
        }
        let already_unlocked = self.private_mode as u8 & frame.private_access != 0
            || (self.raw_enabled
                && frame.private_access & PrivateMode::Exclusive as u8 != 0
                && frame
                    .bytes
                    .mutable()
                    .is_some_and(|storage| storage.supports_raw()));
        let direct_read = if !self.fastmem && !already_unlocked {
            frame.bytes.mutable().map(|storage| {
                let key = Arc::as_ptr(storage) as usize;
                let mut leases = self.operands().loans.read_leases.borrow_mut();
                let reader = leases.entry((frame.base, key)).or_default();
                core::ptr::NonNull::from(reader.as_ref())
            })
        } else {
            None
        };
        // A prior canonical read resolved source/EOF errors and loaded this
        // immutable snapshot's page. Keep its frame, not a relocatable byte loan.
        // This also covers shared guarded RAM and writable zero pages: each
        // copy acquires the original guard and resolves current storage again.
        Some(InterpreterRead {
            frame: core::ptr::NonNull::from(frame),
            mode: self.private_mode,
            raw: self.raw_enabled,
            direct_read,
        })
    }

    unsafe fn interpreter_page(
        &mut self,
        address: u64,
        write: bool,
    ) -> Option<crate::InterpreterPage> {
        if self.operands.is_none() || self.fastmem || self.userfaults_active() {
            return None;
        }
        let base = address & 0x00ff_ffff_ffff_f000;
        let frame = self
            .frame(base, if write { Access::Write } else { Access::Read })
            .ok()?;
        if frame.backed
            || frame.error.is_some()
            || (!write && !frame.permissions.read)
            || (write
                && (!frame.permissions.write
                    || frame.permissions.execute
                    || !frame.admits_write()
                    || !frame.charge.write_ready()
                    || self.mm().account.pressure_possible()
                    || crate::CgroupMemoryTarget::active()
                    || (self.private_mode != PrivateMode::Exclusive && !(self.raw_frame(frame)))))
        {
            return None;
        }
        let mut stable = true;
        let pointer = if let Some(bytes) = &frame.bytes.constant {
            if write {
                return None;
            }
            bytes.as_ptr().cast_mut()
        } else {
            if self.private_mode as u8 & frame.private_access == 0 && !(self.raw_frame(frame)) {
                return None;
            }
            let storage = frame.bytes.mutable()?;
            if write {
                if !self.native_write_published(frame) {
                    let mut guard = self
                        .request_guard(frame, 0, PAGE_SIZE as usize, false)
                        .ok()?;
                    self.changed(frame, &mut guard, 0, PAGE_SIZE as usize);
                    // Materialize zero storage inside the canonical private guard.
                    guard.copy_write_from(0, &[]);
                }
            } else {
                frame.charge.read_anonymous().ok()?;
                // A writable zero page currently points at static ZERO. A
                // checked store can materialize different bytes even when its
                // later write export is declined (for example under pressure).
                stable = !frame.permissions.write || !storage.unmaterialized_zero();
            }
            unsafe { storage.private_raw_base(write) }?
        };
        Some(crate::InterpreterPage {
            base,
            read: if frame.permissions.read {
                pointer.cast_const()
            } else {
                core::ptr::null()
            },
            write: if write {
                pointer
            } else {
                core::ptr::null_mut()
            },
            stable,
            writer: if write {
                frame.bytes.mutable()?.writer()
            } else {
                crate::PageWriter::NONE
            },
        })
    }

    #[cfg(feature = "native-code")]
    fn cpu_exclusive_read<T>(
        &mut self,
        address: u64,
        len: usize,
        acquire: bool,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, u128, bool), MemoryError> {
        let ((value, aligned), token, direct) =
            self.with_exclusive_read(address, len, acquire, |bytes| {
                crate::native_exclusive::read(bytes, acquire, operation)
            })?;
        Ok((value, token, direct && aligned))
    }
    #[cfg(feature = "native-code")]
    fn cpu_exclusive_write(
        &mut self,
        address: u64,
        len: usize,
        token: Option<u128>,
        release: bool,
        operation: impl FnOnce(&mut [u8]) -> bool,
    ) -> Result<(bool, bool), MemoryError> {
        let mut aligned = true;
        let (written, direct) =
            self.with_exclusive_write(address, len, token, release, |bytes| {
                let (result, is_aligned) =
                    crate::native_exclusive::write(bytes, release, operation);
                aligned = is_aligned;
                result
            })?;
        Ok((written, direct && aligned))
    }

    #[cfg(feature = "native-code")]
    fn cpu_atomic_chunk<T>(
        &mut self,
        address: u64,
        len: usize,
        _release: bool,
        _acquire: bool,
        operation: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<(T, bool), MemoryError> {
        self.atomic_update_guarded::<false, _>(address, len, |bytes| {
            let (value, written) = operation(bytes);
            ((value, true), written)
        })
    }
    #[cfg(feature = "native-code")]
    fn cpu_hardware_ordering(&self) -> bool {
        true
    }
    #[cfg(feature = "native-code")]
    fn cpu_acquire_chunk<T>(
        &self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        #[cfg(target_arch = "aarch64")]
        if self.fastmem {
            if !crate::ordered::valid(len) {
                return Err(MemoryError::InvalidRange);
            }
            let address = self.user_pointer(address);
            if !address.is_multiple_of(len as u64) {
                return Err(MemoryError::Alignment(address));
            }
            let (frame, offset) = self.reached(address, len, Access::Read)?;
            if let Some(page) = frame.bytes.mutable() {
                let guard = page.request_raw(offset, len, address)?;
                let value = guard.acquire(offset, len);
                let mut bytes = crate::ordered::Operand([0; 8]);
                bytes.0[..len].copy_from_slice(&value.to_le_bytes()[..len]);
                return Ok((operation(&bytes.0[..len]), true));
            }
        }
        if self.raw_concurrent(address) {
            let mut bytes = crate::ordered::Operand([0; 8]);
            self.read(address, &mut bytes.0[..len])?;
            self.fence(Ordering::Acquire);
            return Ok((operation(&bytes.0[..len]), false));
        }
        if !crate::ordered::valid(len) {
            return Err(MemoryError::InvalidRange);
        }
        let ((result, aligned), direct) =
            self.cpu_read_chunk(address, len, |bytes| crate::ordered::read(bytes, operation))?;
        Ok((result, direct && aligned))
    }
    #[cfg(feature = "native-code")]
    fn cpu_release_chunk<T>(
        &mut self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        #[cfg(target_arch = "aarch64")]
        if self.fastmem {
            if !crate::ordered::valid(len) {
                return Err(MemoryError::InvalidRange);
            }
            let address = self.user_pointer(address);
            if !address.is_multiple_of(len as u64) {
                return Err(MemoryError::Alignment(address));
            }
            let (frame, offset) = self.reached(address, len, Access::Write)?;
            self.ensure_resident(frame, address)?;
            if let Some(page) = frame.bytes.mutable() {
                let mut bytes = crate::ordered::Operand([0; 8]);
                let result = operation(&mut bytes.0[..len]);
                let mut guard = page.request_raw(offset, len, address)?;
                guard.release(offset, len, u64::from_le_bytes(bytes.0));
                self.changed(frame, &mut guard.ownership, offset, len);
                return Ok((result, true));
            }
        }
        if self.raw_concurrent(address) {
            if !crate::ordered::valid(len) {
                return Err(MemoryError::InvalidRange);
            }
            let mut bytes = crate::ordered::Operand([0; 8]);
            let value = operation(&mut bytes.0[..len]);
            self.fence(Ordering::Release);
            self.write(address, &bytes.0[..len])?;
            return Ok((value, false));
        }
        if !crate::ordered::valid(len) {
            return Err(MemoryError::InvalidRange);
        }
        let ((result, aligned), direct) = self.cpu_store_chunk(address, len, |bytes| {
            crate::ordered::write(bytes, operation)
        })?;
        Ok((result, direct && aligned))
    }
    #[cfg(feature = "native-code")]
    fn cpu_native_available(&self) -> bool {
        self.private_mode != PrivateMode::Guarded
            && !self.fastmem
            // Async file mappings elsewhere do not affect an exported resident
            // private page. cpu_native_page rejects backed/unpaid/error frames;
            // their misses still use the original checked Pending path.
            && !self.mm().account.pressure_possible()
            && !crate::CgroupMemoryTarget::active()
            && !self.userfaults_active()
    }
    #[cfg(feature = "native-code")]
    fn fastmem_view(&mut self) -> Option<&mut super::View> {
        self.fastmem.then_some(self)
    }
    #[cfg(feature = "native-code")]
    fn cpu_native_stable(&self) -> bool {
        self.cpu_native_available() || self.shared_native_available()
    }
    #[cfg(feature = "native-code")]
    fn cpu_native_shared_available(&self) -> bool {
        self.shared_native_available()
    }
    #[cfg(feature = "native-code")]
    unsafe fn cpu_native_shared_page(
        &mut self,
        address: u64,
        write: bool,
    ) -> Option<crate::SharedNativePage> {
        self.shared_native_page(address, write)
    }
    #[cfg(feature = "native-code")]
    unsafe fn cpu_native_shared_batch<T>(
        &mut self,
        ranges: &[crate::NativeBatchRange],
        operation: impl FnOnce(&[usize]) -> T,
    ) -> Option<T> {
        unsafe { self.shared_native_batch(ranges, operation) }
    }
    #[cfg(feature = "native-code")]
    unsafe fn cpu_direct_page(&mut self, address: u64, write: bool) -> Option<crate::DirectPage> {
        if !crate::acceleration::fast_paths() {
            return unsafe { self.cpu_native_page(address, write) }.map(Into::into);
        }
        let page = unsafe { self.interpreter_page(address, write) }?;
        // Writable unmaterialized ZERO is unstable across a later write export.
        // Keep its protected path rather than cache a stale software ZERO bias.
        if !page.stable {
            return unsafe { self.cpu_native_page(address, write) }.map(Into::into);
        }
        Some(page.into())
    }
    #[cfg(feature = "native-code")]
    unsafe fn cpu_direct_span(&mut self, address: u64, len: usize, write: bool) -> Option<usize> {
        if write && self.raw_range(address, len) {
            return None;
        }
        unsafe { crate::cpu_memory::direct_span(self, address, len, !write, write) }
    }
    #[cfg(feature = "native-code")]
    unsafe fn cpu_direct_read_write_span(&mut self, address: u64, len: usize) -> Option<usize> {
        if self.raw_range(address, len) {
            return None;
        }
        unsafe { crate::cpu_memory::direct_span(self, address, len, true, true) }
    }
    #[cfg(feature = "native-code")]
    unsafe fn cpu_native_page(&mut self, address: u64, write: bool) -> Option<crate::NativePage> {
        if !self.cpu_native_available() {
            return None;
        }
        let base = (address & 0x00ff_ffff_ffff_ffff) & !(PAGE_SIZE - 1);
        let entry = self
            .operand_translation(base, if write { Access::Write } else { Access::Read })
            .ok()?;
        let frame = self.snapshot.frame_token(entry.frame);
        // Executable bytes are ordinary readable data when guest R is set.
        // Never export an executable write: it must publish the code epoch at
        // the canonical store boundary before another compiled instruction.
        if (frame.permissions.execute && write)
            || frame.has_backing
            || frame.error.is_some()
            || !frame.charge.write_ready()
            || (frame.bytes.constant.is_none()
                && self.private_mode as u8 & frame.private_access == 0)
        {
            return None;
        }
        let cpu = if entry.cpu != 0 {
            entry.cpu & !3
        } else if frame.root_frame == usize::MAX {
            {
                let guard = self
                    .request_guard(frame, 0, PAGE_SIZE as usize, false)
                    .ok()?;
                guard.prepare_native_zero();
            }
            // Alias installation requires single initialization on Hosted.
            // Bare RAM has no CPU alias and always declines the lazy mapping.
            frame
                .lazy_cpu
                .get_or_publish(|| {
                    self.snapshot
                        .interpreter
                        .as_ref()?
                        .anonymous
                        .cpu_page(frame)
                })
                .as_ref()
                .map_or(0, mmu::LazyPage::address)
        } else {
            0
        };
        if cpu == 0 {
            return None;
        }
        let writable =
            write && frame.permissions.write && self.private_mode == PrivateMode::Exclusive;
        if writable && !self.native_write_published(frame) {
            // Only one actor owns this anonymous page for the frozen epoch.
            // Publish all potentially touched private fragments and invalidate
            // reservations before unguarded scalar stores. An exclusive guest
            // instruction ends this native block/loan before it can reserve.
            let mut guard = self
                .request_guard(frame, 0, PAGE_SIZE as usize, false)
                .ok()?;
            self.changed(frame, &mut guard, 0, PAGE_SIZE as usize);
        }
        Some(crate::NativePage {
            writer: if write {
                frame.bytes.mutable()?.writer()
            } else {
                crate::PageWriter::NONE
            },
            base,
            read: if frame.permissions.read { cpu } else { 0 },
            write: if writable { cpu } else { 0 },
        })
    }
    #[cfg(feature = "native-code")]
    unsafe fn cpu_native_span(&mut self, address: u64, len: usize, write: bool) -> Option<usize> {
        unsafe { crate::cpu_memory::native_span(self, address, len, !write, write) }
    }
    #[cfg(feature = "native-code")]
    unsafe fn cpu_native_read_write_span(&mut self, address: u64, len: usize) -> Option<usize> {
        unsafe { crate::cpu_memory::native_span(self, address, len, true, true) }
    }
    #[cfg(feature = "native-code")]
    unsafe fn cpu_exclusive_page(&mut self, address: u64, len: usize) -> Option<crate::DirectPage> {
        #[cfg(target_arch = "aarch64")]
        if self.raw_concurrent(address) {
            // The frozen raw cohort already permits CPU races on these bytes.
            // Resolve and publish the existing write grant before LR; the
            // closed window then has no helper that can destroy its monitor.
            let (pointer, _) = self.raw_address(address, len, true).ok()?;
            let pointer = pointer?;
            let clean = address & 0x00ff_ffff_ffff_ffff;
            let base = clean & !(PAGE_SIZE - 1);
            let cpu = (pointer as usize) - (clean - base) as usize;
            return Some(crate::DirectPage {
                base,
                read: cpu,
                write: cpu,
                writer: crate::PageWriter::NONE,
            });
        }
        if self.private_mode != PrivateMode::Exclusive || !address.is_multiple_of(len as u64) {
            return None;
        }
        // Same frozen private-epoch proof and publication as scalar aliases.
        // The caller closes the hardware reservation before ending this loan.
        unsafe { self.cpu_native_page(address, true) }.map(Into::into)
    }
    #[inline]
    fn userfaults_active(&self) -> bool {
        self.mm().userfaults_active()
    }
    fn mapped_at_or_after(&self, address: u64) -> bool {
        let address = address & 0x00ff_ffff_ffff_ffff;
        self.snapshot
            .anonymous
            .index()
            .read()
            .layout
            .bounds()
            .is_some_and(|(_, end)| address < end)
    }
    fn async_faults_possible(&self) -> bool {
        self.mm().async_faults_possible()
    }
    fn numa_mode_at(&self, address: u64) -> u32 {
        self.mm().numa_mode_at(address)
    }
    fn range_locked(&self, address: u64, length: u64) -> bool {
        self.mm()
            .locks
            .overlaps(address, address.saturating_add(length))
    }
    fn prepare_sync(&self, address: u64, len: u64) -> Option<Result<SyncRange, MemoryError>> {
        self.prepare_writeback(address, len)
    }
    fn validate_mapped(&self, address: u64, len: u64) -> Option<Result<(), MemoryError>> {
        Some(self.observe_mapped(address, len))
    }
    fn resident(&self, address: u64, len: u64) -> Option<Result<Vec<u8>, MemoryError>> {
        Some(self.observe_resident(address, len))
    }
    fn proc_address_space(&self) -> Option<u64> {
        Some(self.mm().identity)
    }
    fn proc_read_chunk(&self, address: u64, out: &mut [u8]) -> Option<Result<(), MemoryError>> {
        Some((|| {
            let address = address & 0x00ffffffffffffff;
            if out.len() > (PAGE_SIZE - address % PAGE_SIZE) as usize {
                return Err(MemoryError::InvalidRange);
            }
            if out.is_empty() {
                return Ok(());
            }
            let frame = self.frame(address, Access::Read)?;
            if frame.proc_anonymous.load(Ordering::Relaxed)
                || frame.bytes.source().is_some_and(|s| s.private) && frame.bytes.dirty() != 0
            {
                self.ensure_resident(frame, address)?;
                self.read_fragment(frame, (address % PAGE_SIZE) as usize, out)?;
                Ok(())
            } else {
                Err(MemoryError::BackingIo(95))
            }
        })())
    }
    fn shared_futex_key(&self, address: u64) -> Result<Option<(u64, u64, u64)>, MemoryError> {
        let address = address & 0x00ff_ffff_ffff_ffff;
        Memory::end(address, 4)?;
        if 4 > PAGE_SIZE - address % PAGE_SIZE {
            return Err(MemoryError::InvalidRange);
        }
        self.frame(address, Access::Read)?;
        Ok(self
            .snapshot
            .backings
            .futex
            .get(&(address - address % PAGE_SIZE))
            .map(|&(identity, offset)| (identity, offset, address % PAGE_SIZE)))
    }
    fn cpu_read_chunk<T>(
        &self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        if len == 0 {
            return Ok((operation(&[]), true));
        }
        let (frame, offset) = self.reached(address & 0x00ffffffffffffff, len, Access::Read)?;
        let value = if let Some(bytes) = &frame.bytes.constant {
            operation(&bytes[offset..offset + len])
        } else {
            let guard = self.request_guard(frame, offset, len, true)?;
            guard.with_read(offset, len, operation)
        };
        Ok((value, true))
    }
    fn cpu_write_chunk<T>(
        &mut self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        if len == 0 {
            return Ok((operation(&mut []), true));
        }
        let (frame, offset) = self.reached(address & 0x00ffffffffffffff, len, Access::Write)?;
        self.ensure_resident(frame, address)?;
        let mut guard = self.request_guard(frame, offset, len, false)?;
        // Match native/CPU writes: invalidate reservations and code even when
        // the external callback unwinds. No borrow escapes this call.
        self.changed(frame, &mut guard, offset, len);
        Ok((guard.with_write(offset, len, operation), true))
    }
    fn cpu_store_chunk<T>(
        &mut self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        self.cpu_write_chunk(address, len, operation)
    }
    fn check(&self, address: u64, len: usize, access: Access) -> Result<(), MemoryError> {
        let address = address & 0x00ffffffffffffff;
        Memory::end(address, len as u64)?;
        if len == 0
            || (access != Access::Execute && self.fastmem_operand(address, len, |_| ()).is_some())
        {
            return Ok(());
        }
        for at in (address & !(PAGE_SIZE - 1)..address + len as u64).step_by(PAGE_SIZE as usize) {
            let frame = self.frame(at.max(address), access)?;
            if access == Access::Write {
                self.ensure_resident(frame, at.max(address))?;
            }
        }
        Ok(())
    }
    fn invalidate_instruction_cache(&mut self) {
        self.mm().invalidate_instructions();
    }
    fn check_translation(&self, address: u64) -> Result<(), MemoryError> {
        let address = address & 0x00ffffffffffffff;
        Memory::end(address, 1)?;
        if self
            .snapshot
            .anonymous
            .index()
            .read()
            .layout
            .at(address)
            .is_some()
        {
            Ok(())
        } else {
            Err(MemoryError::Unmapped(address))
        }
    }
    #[inline]
    fn read(&self, address: u64, out: &mut [u8]) -> Result<(), MemoryError> {
        let address = address & 0x00ffffffffffffff;
        if self
            .fastmem_operand(address, out.len(), |src| {
                // SAFETY: the complete operand is pinned in one live RW grant.
                unsafe { crate::raw::copy(src, out.as_mut_ptr(), out.len()) }
            })
            .is_some()
        {
            return Ok(());
        }
        self.read_checked(address, out, |_| Ok(()))
    }
    #[inline]
    fn read_array<const N: usize>(&self, address: u64) -> Result<[u8; N], MemoryError> {
        let address = address & 0x00ffffffffffffff;
        let offset = address as usize & (PAGE_SIZE as usize - 1);
        if N != 0 && N <= PAGE_SIZE as usize - offset {
            if let Some(operands) = &self.operands {
                if let Some(bytes) = self.fastmem_operand(address, N, |src| {
                    // SAFETY: the exact scalar stays inside the pinned grant.
                    unsafe { crate::raw::read_array(src) }
                }) {
                    return Ok(bytes);
                }
                return operands.read(self, address, offset);
            }
        }
        let mut bytes = [0; N];
        self.read(address, &mut bytes)?;
        Ok(bytes)
    }
    #[inline]
    fn write_array<const N: usize>(
        &mut self,
        address: u64,
        bytes: [u8; N],
    ) -> Result<(), MemoryError> {
        let address = address & 0x00ffffffffffffff;
        let offset = address as usize & (PAGE_SIZE as usize - 1);
        if N != 0 && N <= PAGE_SIZE as usize - offset {
            if let Some(operands) = &self.operands {
                if self
                    .fastmem_operand(address, N, |dst| {
                        // SAFETY: scalar CPU store into a paid private RW grant.
                        unsafe { crate::raw::write_array(dst, bytes) }
                    })
                    .is_some()
                {
                    return Ok(());
                }
                return operands.write(self, address, offset, bytes);
            }
        }
        self.write(address, &bytes)
    }
    fn write(&mut self, address: u64, input: &[u8]) -> Result<(), MemoryError> {
        let mut address = address & 0x00ffffffffffffff;
        if self
            .fastmem_operand(address, input.len(), |dst| {
                // SAFETY: the entire operand is pinned before writing any byte.
                unsafe { crate::raw::copy(input.as_ptr(), dst, input.len()) }
            })
            .is_some()
        {
            return Ok(());
        }
        if input.is_empty() {
            Memory::end(address, 0)?;
            return Ok(());
        }
        if input.len() <= (PAGE_SIZE - address % PAGE_SIZE) as usize {
            let (frame, offset) = self.reached(address, input.len(), Access::Write)?;
            self.write_fragment(frame, offset, input)?;
            return Ok(());
        }
        self.check(address, input.len(), Access::Write)?;
        for at in
            (address & !(PAGE_SIZE - 1)..address + input.len() as u64).step_by(PAGE_SIZE as usize)
        {
            let frame = self.frame(at.max(address), Access::Write)?;
            self.load_frame(frame, at.max(address))?;
            frame.charge.ensure_write()?;
        }
        let mut done = 0;
        while done < input.len() {
            let frame = self.frame(address, Access::Write)?;
            let offset = (address % PAGE_SIZE) as usize;
            let len = (input.len() - done).min(PAGE_SIZE as usize - offset);
            // All pages already passed write admission. Only the first
            // region can suspend a store with no partial progress cursor.
            self.write_resident_fragment(frame, offset, &input[done..done + len], done == 0)?;
            address += len as u64;
            done += len;
        }
        Ok(())
    }
    fn fetch_u32(&self, address: u64) -> Result<u32, MemoryError> {
        if !address.is_multiple_of(4) {
            return Err(MemoryError::Alignment(address));
        }
        let (frame, offset) = self.reached(address, 4, Access::Execute)?;
        let mut bytes = [0; 4];
        self.read_fragment(frame, offset, &mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }
    fn fetch_instruction_words(
        &self,
        address: u64,
        words: &mut [u32],
    ) -> Result<usize, MemoryError> {
        if words.is_empty() {
            return Ok(0);
        }
        if !address.is_multiple_of(4) {
            return Err(MemoryError::Alignment(address));
        }
        // Resolve/charge/load only the reached page, exactly as fetch_u32 does.
        // A View has normalized even file-backed sources into complete page
        // storage; region contention can still defer this fetch before copying.
        let (frame, offset) = self.reached(address, 4, Access::Execute)?;
        let hardware_bytes = self.fastmem
            && frame
                .bytes
                .mutable()
                .is_some_and(|page| !page.owns_private_storage());
        let count = if frame.permissions.write || hardware_bytes || self.userfaults_active() {
            1
        } else {
            words.len().min((PAGE_SIZE as usize - offset) / 4)
        };
        self.read_fragment(
            frame,
            offset,
            crate::cpu_memory::instruction_bytes(&mut words[..count]),
        )?;
        for word in &mut words[..count] {
            *word = u32::from_le(*word);
        }
        Ok(count)
    }
    fn instruction_words_equal(
        &self,
        mut address: u64,
        mut words: &[u32],
    ) -> Result<bool, MemoryError> {
        if !words.is_empty() && !address.is_multiple_of(4) {
            return Err(MemoryError::Alignment(address));
        }
        // These words already belong to generated code. Unlike speculative
        // decode prefetch this promises no reusable identity for hardware RAM.
        // Hold the original page read/host guard once per compared span: releasing
        // it per word revokes aliases and wakes peer CPUs hundreds of times.
        // Most recorded runs fit in one trace. Don't clear 4 KiB for
        // every short comparison. Coalesced spans still acquire only one
        // guard per reached page, even when they span multiple traces.
        let mut small = [0u32; 64];
        while !words.is_empty() {
            let (frame, offset) = self.reached(address, 4, Access::Execute)?;
            let count = words.len().min((PAGE_SIZE as usize - offset) / 4);
            let mut large;
            let actual = if count <= small.len() {
                &mut small[..count]
            } else {
                large = [0u32; PAGE_SIZE as usize / 4];
                &mut large[..count]
            };
            self.read_fragment(frame, offset, crate::cpu_memory::instruction_bytes(actual))?;
            let expected = &words[..count];
            let equal = if cfg!(target_endian = "little") {
                actual == expected
            } else {
                actual
                    .iter()
                    .zip(expected)
                    .all(|(&a, &b)| u32::from_le(a) == b)
            };
            if !equal {
                return Ok(false);
            }
            address = address.wrapping_add(count as u64 * 4);
            words = &words[count..];
        }
        Ok(true)
    }
    fn instruction_epochs(&self) -> Option<crate::InstructionEpochs<'_>> {
        Some(crate::InstructionEpochs([
            self.snapshot
                .dynamic_code
                .then_some(self.snapshot.anonymous.code_epoch().as_ref()),
            Some(&self.mm().ic_epoch), // address-space-local IC publication
            self.snapshot.external_code.then(backing::external_epoch),
            Some(&self.mm().file_code_epoch),
        ]))
    }
    fn instruction_sharing_identity(&self, address: u64) -> Option<(u64, u64, u64)> {
        self.instruction_proof(address & !3, &mut None)
            .map(|(_, shared)| shared)
    }
    fn instruction_proof(
        &self,
        address: u64,
        slot: &mut Option<usize>,
    ) -> Option<crate::InstructionProof> {
        if self.userfaults_active() || !address.is_multiple_of(4) {
            return None;
        }
        Memory::end(address, 4).ok()?;
        // A published snapshot has exactly one explicit frame per live
        // address. Its stable slot can be removed, reused or belong to an
        // entirely different snapshot on the next call. Check both the page
        // and the original access conditions before borrowing its bytes.
        let base = address & !(PAGE_SIZE - 1);
        let frame = match slot
            .and_then(|i| self.snapshot.frames.get(i))
            .filter(|f| f.base == base)
        {
            Some(frame) => self.explicit_access(frame, address, Access::Execute).ok()?,
            None => {
                let frame = self.frame(address, Access::Execute).ok()?;
                *slot = (frame.root_frame != usize::MAX).then_some(frame.root_frame);
                frame
            }
        };
        if frame.permissions.write {
            return None;
        }
        let (id, observed) = if frame.bytes.constant.is_some() {
            (frame.bytes.identity, 0)
        } else {
            let page = frame.bytes.mutable()?;
            // Read-only is a property of this mapping, not a promise that its
            // storage will never be writable again. Ordinary RW epochs may
            // deliberately omit per-store version RMWs. The existing lazy byte
            // observer sees those writes and retired raw writer grants. It
            // checks private storage under its own guard and declines hardware.
            let (id, observed, _) = page.data_token()?;
            (id, observed)
        };
        let version = frame.bytes.instruction_revision();
        Some((
            (
                self.snapshot.code_identity,
                frame.bytes.identity,
                frame.code_revision.wrapping_add(version),
            ),
            (
                id,
                observed,
                version.wrapping_add(self.mm().ic_epoch.load(Ordering::Acquire)),
            ),
        ))
    }
    fn instruction_identity(&self) -> (u64, u64, u64) {
        (
            self.snapshot.code_identity,
            self.snapshot.code_revision,
            (if self.snapshot.dynamic_code {
                self.snapshot.anonymous.code_epoch().load(Ordering::Acquire)
            } else {
                0
            })
            .wrapping_add(self.mm().ic_epoch.load(Ordering::Acquire))
            .wrapping_add(self.snapshot.backing_revision)
            .wrapping_add(self.mm().file_code_epoch.load(Ordering::Acquire))
            .wrapping_add(if self.snapshot.external_code {
                backing::external_revision()
            } else {
                0
            }),
        )
    }
    fn instruction_page_identity(&self, address: u64) -> Result<(u64, u64, u64), MemoryError> {
        if !address.is_multiple_of(4) {
            return Err(MemoryError::Alignment(address));
        }
        Memory::end(address, 4)?;
        let frame = self.frame(address, Access::Execute)?;
        Ok((
            self.snapshot.code_identity,
            frame.bytes.identity,
            // W^X edits can keep the physical allocation and its byte version:
            // unmonitored ordinary RW writes need no per-store version update.
            // Retain this page's mapping/protection generation as well.
            frame
                .code_revision
                .wrapping_add(frame.bytes.instruction_revision()),
        ))
    }
    fn raw_concurrent(&self, address: u64) -> bool {
        self.frame(address & 0x00ff_ffff_ffff_ffff, Access::Read)
            .ok()
            .is_some_and(|frame| self.raw_atomic_frame(frame))
    }
    fn atomic_op(
        &mut self,
        address: u64,
        len: usize,
        operation: crate::AtomicOp,
    ) -> Result<u128, MemoryError> {
        #[cfg(target_arch = "aarch64")]
        if self.raw_concurrent(address) {
            return self.raw_atomic(address, len, operation);
        }
        if !matches!(len, 1 | 2 | 4 | 8 | 16) {
            return Err(MemoryError::InvalidRange);
        }
        if !address.is_multiple_of(len as u64) {
            return Err(MemoryError::Alignment(address));
        }
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        if self.fastmem && (cfg!(target_arch = "aarch64") || len <= 8) {
            let address = self.user_pointer(address);
            self.check(address, len, Access::Read)?;
            let (frame, offset) = self.reached(address, len, Access::Write)?;
            self.ensure_resident(frame, address)?;
            if let Some(page) = frame.bytes.mutable() {
                let mut guard = page.request_raw(offset, len, address)?;
                let (result, written) = guard.atomic(offset, len, operation);
                if written {
                    self.changed(frame, &mut guard.ownership, offset, len);
                }
                return Ok(result);
            }
        }
        self.atomic_update_guarded::<true, _>(address, len, |bytes| {
            let mut value = [0; 16];
            value[..len].copy_from_slice(bytes);
            let old = u128::from_le_bytes(value);
            let (next, written) = operation.apply(old, len);
            if written {
                bytes.copy_from_slice(&next.to_le_bytes()[..len]);
            }
            (old, written)
        })
    }
    fn atomic_update<T>(
        &mut self,
        address: u64,
        len: usize,
        update: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<T, MemoryError> {
        assert!(
            !self.raw_concurrent(address),
            "opaque atomic callback violates raw epoch admission"
        );
        self.atomic_update_guarded::<true, T>(address, len, update)
    }
    fn exclusive_read(&mut self, address: u64, out: &mut [u8]) -> Result<u128, MemoryError> {
        #[cfg(target_arch = "aarch64")]
        if self.raw_concurrent(address) {
            return self.raw_exclusive_read(address, out);
        }
        self.with_exclusive_read(address, out.len(), false, |bytes| {
            out.copy_from_slice(bytes)
        })
        .map(|(_, token, _)| token)
    }
    fn exclusive_write(
        &mut self,
        address: u64,
        bytes: &[u8],
        token: Option<u128>,
    ) -> Result<bool, MemoryError> {
        #[cfg(target_arch = "aarch64")]
        if self.raw_concurrent(address) {
            return self.raw_exclusive_write(address, bytes, token);
        }
        self.with_exclusive_write(address, bytes.len(), token, false, |out| {
            out.copy_from_slice(bytes);
            true
        })
        .map(|(written, _)| written)
    }
    fn fence(&self, order: Ordering) {
        core::sync::atomic::fence(order)
    }
}
