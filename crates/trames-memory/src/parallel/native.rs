// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure native access to resident worker pages; no backing objects cross threads.
use super::*;

#[derive(Clone, Copy)]
enum Gate {
    Write,
    Output,
    Retryable,
    PrivateRead,
    PrivateWrite,
}
impl View {
    #[inline]
    fn native_range(
        &self,
        address: u64,
        len: usize,
        access: Access,
        gate: Gate,
    ) -> Result<bool, NativeAccessError> {
        let address = address & 0x00ffffffffffffff;
        Memory::end(address, len as u64)?;
        if len == 0 {
            return Ok(true);
        }
        let mut defer = false;
        let mut eligible = true;
        for base in (address & !(PAGE_SIZE - 1)..address + len as u64).step_by(PAGE_SIZE as usize) {
            // Validate all permissions/EOF before returning a typed defer, with
            // the exact first fault address, in one mapping traversal.
            let frame = self.frame(base.max(address), access)?;
            if access == Access::Write {
                self.ensure_resident(frame, base.max(address))?;
            }
            defer |= frame.native_live_private.load(Ordering::Relaxed);
            match gate {
                Gate::Write => defer |= !frame.native_one_shot.load(Ordering::Relaxed),
                Gate::Output => eligible &= frame.native_one_shot.load(Ordering::Relaxed),
                Gate::Retryable => eligible &= frame.native_retryable.load(Ordering::Relaxed),
                Gate::PrivateRead | Gate::PrivateWrite => {
                    eligible &= frame.private_access & PrivateMode::Exclusive as u8 != 0;
                    if matches!(gate, Gate::PrivateWrite) {
                        defer |= !frame.native_one_shot.load(Ordering::Relaxed);
                    }
                }
            }
        }
        if defer {
            Err(NativeAccessError::Checkpoint)
        } else {
            Ok(eligible)
        }
    }
    fn all_raw(&self, address: u64, len: usize, access: Access) -> Result<bool, NativeAccessError> {
        let end = Memory::end(address, len as u64)?;
        for base in (address & !(PAGE_SIZE - 1)..end).step_by(PAGE_SIZE as usize) {
            let frame = self.frame(base.max(address), access)?;
            if !self.raw_frame(frame) {
                return Ok(false);
            }
            if access == Access::Write {
                self.ensure_resident(frame, base.max(address))?;
            }
        }
        Ok(true)
    }
    unsafe fn copy_raw_cohort(
        &self,
        destination: u64,
        source: u64,
        len: usize,
        copy: unsafe fn(*mut u8, *const u8, usize),
    ) -> Result<Transfer, NativeAccessError> {
        let backwards = destination > source && destination - source < len as u64;
        let mut left = len;
        while left != 0 {
            let (d, s, n) = if backwards {
                let de = destination + left as u64;
                let se = source + left as u64;
                let n = left
                    .min(((de - 1) % PAGE_SIZE + 1) as usize)
                    .min(((se - 1) % PAGE_SIZE + 1) as usize);
                (de - n as u64, se - n as u64, n)
            } else {
                let d = destination + (len - left) as u64;
                let s = source + (len - left) as u64;
                (
                    d,
                    s,
                    left.min((PAGE_SIZE - d % PAGE_SIZE) as usize)
                        .min((PAGE_SIZE - s % PAGE_SIZE) as usize),
                )
            };
            // Resolve the source first: installing a colliding destination row
            // can retire only an old grant, never the grant for these stores.
            let (sf, si) = self.reached(s, n, Access::Read)?;
            let input = unsafe { sf.bytes.mutable().unwrap().private_raw_base(false) }
                .unwrap()
                .wrapping_add(si);
            let (df, di) = self.reached(d, n, Access::Write)?;
            self.grant_raw_write(df, self.operands().entry(df.base).get());
            let output = unsafe { df.bytes.mutable().unwrap().private_raw_base(true) }
                .unwrap()
                .wrapping_add(di);
            if Arc::ptr_eq(&sf.bytes, &df.bytes) {
                unsafe {
                    crate::raw::move_bytes(input, output, n);
                }
            } else {
                unsafe {
                    copy(output, input, n);
                }
            }
            left -= n;
        }
        Ok(Transfer {
            direct_read: len as u64,
            direct_write: len as u64,
            ..Default::default()
        })
    }
    // Maximal compatible run in one retained host allocation. No fixed byte
    // limit, new lock, or slice spanning distinct guest pages/allocations.
    fn private_run(
        &self,
        address: u64,
        len: usize,
        access: Access,
        backwards: bool,
    ) -> Result<Option<(*mut u8, usize)>, NativeAccessError> {
        let (mut total, mut allocation, mut geometry, mut low) =
            (0usize, core::ptr::null_mut::<u8>(), 0usize, 0usize);
        while total < len {
            let (at, count) = if backwards {
                let end = address + (len - total) as u64;
                let count = (len - total).min(((end - 1) % PAGE_SIZE + 1) as usize);
                (end - count as u64, count)
            } else {
                let at = address + total as u64;
                (at, (len - total).min((PAGE_SIZE - at % PAGE_SIZE) as usize))
            };
            let (frame, offset) = self.reached(at, count, access)?;
            if frame.bytes.mutable().is_none() {
                break;
            }
            let mut guard = if access == Access::Read {
                self.frame_read_guard(frame, offset, count)
            } else {
                self.frame_guard(frame, offset, count)
            };
            let Some((base, size, position)) = guard.private_mapping(offset) else {
                break;
            };
            if total != 0
                && (base != allocation
                    || size != geometry
                    || if backwards {
                        position + count != low
                    } else {
                        position != low + total
                    })
            {
                break;
            }
            if total == 0 {
                allocation = base;
                geometry = size;
                low = position;
            }
            if backwards {
                low = position;
            }
            if access == Access::Write {
                self.changed(frame, &mut guard, offset, count);
            }
            total += count;
        }
        Ok((total != 0).then(|| (allocation.wrapping_add(low), total)))
    }
    // Bound discovery by both actual endpoint allocations before walking any
    // run. A shifted overlapping move can otherwise re-walk a whole source
    // allocation merely to copy the destination's last few boundary bytes.
    fn private_limit(
        &self,
        address: u64,
        len: usize,
        access: Access,
        backwards: bool,
    ) -> Result<usize, NativeAccessError> {
        let at = if backwards {
            address + len as u64 - 1
        } else {
            address
        };
        let (frame, offset) = self.reached(at, 1, access)?;
        let guard = self.frame_guard(frame, offset, 1);
        Ok(guard
            .private_mapping(offset)
            .map_or(0, |(_, size, position)| {
                len.min(if backwards {
                    position + 1
                } else {
                    size - position
                })
            }))
    }
    fn copy_native_impl(
        &mut self,
        destination: u64,
        source: u64,
        len: usize,
        native_only: bool,
        mut copy: impl FnMut(&mut [u8], &[u8]),
    ) -> Result<Option<Transfer>, NativeAccessError> {
        let destination = destination & 0x00ffffffffffffff;
        let source = source & 0x00ffffffffffffff;
        // The cold per-frame uniqueness certificate also proves no physical
        // aliases when peer workers prevent an unlocked private epoch. This
        // skips alias indexing, not the CPU's existing shared-page byte guards.
        let unique_source = self.native_range(source, len, Access::Read, Gate::PrivateRead)?;
        let unique_destination =
            self.native_range(destination, len, Access::Write, Gate::PrivateWrite)?;
        if len == 0 {
            return Ok(Some(Transfer::default()));
        }
        // Virtual overlap is directional. A repeated backing identity at another
        // virtual address instead needs a source snapshot, preserving alias moves.
        let mut aliased = false;
        let from = source & !(PAGE_SIZE - 1);
        let to = destination & !(PAGE_SIZE - 1);
        let single = (source - from).max(destination - to) + len as u64 <= PAGE_SIZE;
        if single {
            if from != to && !(unique_source && unique_destination) {
                aliased = self.frame(from, Access::Read)?.bytes.identity
                    == self.frame(to, Access::Write)?.bytes.identity;
            }
        } else if !(unique_source && unique_destination) {
            let mut identities = trames_shared::collections::HashMap::default();
            if identities
                .try_reserve(len / PAGE_SIZE as usize + 2)
                .is_err()
            {
                return if native_only {
                    Ok(None)
                } else {
                    Err(MemoryError::Limit.into())
                };
            }
            for base in (from..source + len as u64).step_by(PAGE_SIZE as usize) {
                let id = self.frame(base, Access::Read)?.bytes.identity;
                if identities.insert(id, base).is_some() {
                    aliased = true;
                }
            }
            for base in (to..destination + len as u64).step_by(PAGE_SIZE as usize) {
                let id = self.frame(base, Access::Write)?.bytes.identity;
                if identities.get(&id).is_some_and(|s| *s != base) {
                    aliased = true;
                }
            }
        }
        if aliased {
            if native_only {
                return Ok(None);
            }
            let mut input = Vec::new();
            input
                .try_reserve_exact(len)
                .map_err(|_| MemoryError::Limit)?;
            input.resize(len, 0);
            self.read(source, &mut input)?;
            let mut offset = 0;
            while offset < len {
                let at = destination + offset as u64;
                let count = (len - offset).min((PAGE_SIZE - at % PAGE_SIZE) as usize);
                self.write_chunk(at, count, |out| copy(out, &input[offset..offset + count]))?;
                offset += count;
            }
            return Ok(Some(Transfer {
                buffered_read: len as u64,
                direct_write: len as u64,
                ..Transfer::default()
            }));
        }
        let backwards = destination > source && destination < source + len as u64;
        let mut remaining = len;
        while remaining != 0 {
            let (d, s, count) = if backwards {
                let de = destination + remaining as u64;
                let se = source + remaining as u64;
                let count = remaining
                    .min(((de - 1) % PAGE_SIZE + 1) as usize)
                    .min(((se - 1) % PAGE_SIZE + 1) as usize);
                (de - count as u64, se - count as u64, count)
            } else {
                let d = destination + (len - remaining) as u64;
                let s = source + (len - remaining) as u64;
                let count = remaining
                    .min((PAGE_SIZE - d % PAGE_SIZE) as usize)
                    .min((PAGE_SIZE - s % PAGE_SIZE) as usize);
                (d, s, count)
            };
            let (df, di) = self.reached(d, count, Access::Write)?;
            self.ensure_resident(df, d)?;
            let (sf, si) = self.reached(s, count, Access::Read)?;
            let dst = &df.bytes;
            let src = &sf.bytes;
            if Arc::ptr_eq(dst, src) {
                let mut guard =
                    self.page_guard_pair(dst, df.private_access, si, di, count, None)?;
                self.changed(df, &mut guard, di, count);
                guard.copy_within(si, di, count);
            } else if let Some(bytes) = &src.constant {
                self.write_chunk(d, count, |out| copy(out, &bytes[si..si + count]))?;
            } else {
                let (mut dg, sg) = if dst.identity < src.identity {
                    let dg = self.page_guard(dst, df.private_access, di, count);
                    let sg = self.page_guard(src, sf.private_access, si, count);
                    (dg, sg)
                } else {
                    let sg = self.page_guard(src, sf.private_access, si, count);
                    let dg = self.page_guard(dst, df.private_access, di, count);
                    (dg, sg)
                };
                self.changed(df, &mut dg, di, count);
                sg.with_read(si, count, |input| {
                    dg.with_write(di, count, |output| copy(output, input))
                });
            }
            remaining -= count;
        }
        Ok(Some(Transfer {
            direct_read: len as u64,
            direct_write: len as u64,
            ..Transfer::default()
        }))
    }
    fn write_chunk<T>(
        &self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<T, MemoryError> {
        let (frame, offset) = self.reached(address, len, Access::Write)?;
        self.ensure_resident(frame, address)?;
        let mut guard = self.frame_guard(frame, offset, len);
        // Invalidate reservations/code before exposing a mutable slice, including
        // an internal panic. Dirty-fragment commit uses the existing CPU hooks.
        self.changed(frame, &mut guard, offset, len);
        Ok(guard.with_write(offset, len, operation))
    }
}

impl NativeMemory for View {
    fn native_writable_range(&self, address: u64, len: usize) -> Result<bool, NativeAccessError> {
        self.native_range(address, len, Access::Read, Gate::Retryable)
    }
    fn native_output_range(&self, address: u64, len: usize) -> Result<bool, NativeAccessError> {
        self.native_range(address, len, Access::Write, Gate::Output)
    }
    #[inline]
    fn native_read(&self, address: u64, out: &mut [u8]) -> Result<(), NativeAccessError> {
        self.read_checked(address, out, |frame| {
            if frame.native_live_private.load(Ordering::Relaxed) {
                Err(NativeAccessError::Checkpoint)
            } else {
                Ok(())
            }
        })
    }
    #[inline]
    fn native_read_array<const N: usize>(
        &self,
        address: u64,
    ) -> Result<[u8; N], NativeAccessError> {
        // Hardware views contain only ordinary anonymous pages, which cannot
        // require native live-backing admission.
        if let Some(bytes) = self.mmu_read::<N>(address) {
            return Ok(bytes);
        }
        let mut bytes = [0; N];
        self.native_read(address, &mut bytes)?;
        Ok(bytes)
    }
    unsafe fn with_read_pointer<T>(
        &self,
        address: u64,
        len: usize,
        operation: impl FnOnce(*const u8) -> T,
    ) -> Result<(T, bool), NativeAccessError> {
        if len == 0 {
            return Ok((
                operation(core::ptr::NonNull::<u8>::dangling().as_ptr()),
                true,
            ));
        }
        let address = address & 0x00ffffffffffffff;
        let (frame, offset) = self.reached(address, len, Access::Read)?;
        if frame.native_live_private.load(Ordering::Relaxed) {
            return Err(NativeAccessError::Checkpoint);
        }
        let result = if let Some(bytes) = &frame.bytes.constant {
            operation(bytes.as_ptr().wrapping_add(offset))
        } else {
            let guard = self.request_guard(frame, offset, len, true)?;
            operation(guard.read_pointer(offset, len))
        };
        Ok((result, true))
    }
    unsafe fn with_read_pair_pointer<T>(
        &self,
        left: u64,
        right: u64,
        len: usize,
        operation: impl FnOnce(*const u8, *const u8) -> T,
    ) -> Result<(T, bool, bool), NativeAccessError> {
        if len == 0 {
            return Ok((
                operation(
                    core::ptr::NonNull::<u8>::dangling().as_ptr(),
                    core::ptr::NonNull::<u8>::dangling().as_ptr(),
                ),
                true,
                true,
            ));
        }
        let (a, ai) = self.reached(left & 0x00ffffffffffffff, len, Access::Read)?;
        let (b, bi) = self.reached(right & 0x00ffffffffffffff, len, Access::Read)?;
        if a.native_live_private.load(Ordering::Relaxed)
            || b.native_live_private.load(Ordering::Relaxed)
        {
            return Err(NativeAccessError::Checkpoint);
        }
        let ap = a.private_access;
        let (left_frame, right_frame) = (a, b);
        let a = &a.bytes;
        let b = &b.bytes;
        let result = match (&a.constant, &b.constant) {
            (Some(a), Some(b)) => {
                operation(a.as_ptr().wrapping_add(ai), b.as_ptr().wrapping_add(bi))
            }
            (Some(a), None) => {
                let bg = self.request_guard(right_frame, bi, len, true)?;
                operation(a.as_ptr().wrapping_add(ai), bg.read_pointer(bi, len))
            }
            (None, Some(b)) => {
                let ag = self.request_guard(left_frame, ai, len, true)?;
                operation(ag.read_pointer(ai, len), b.as_ptr().wrapping_add(bi))
            }
            (None, None) if Arc::ptr_eq(a, b) => {
                let guard = if self.raw_enabled
                    && ap & PrivateMode::Exclusive as u8 != 0
                    && a.mutable().is_some_and(|p| p.supports_raw())
                {
                    unsafe {
                        a.mutable()
                            .unwrap()
                            .raw_read_borrow(ai.min(bi), ai.abs_diff(bi) + len)
                    }
                } else {
                    self.page_guard_pair(a, ap, ai, bi, len, Some(left & 0x00ffffffffffffff))?
                };
                operation(guard.read_pointer(ai, len), guard.read_pointer(bi, len))
            }
            (None, None) => {
                // Physical identity order applies equally to aliases and opposite
                // direction comparisons; no AB/BA lock inversion is possible.
                let (ag, bg) = if a.identity < b.identity {
                    let ag = self.request_guard(left_frame, ai, len, true)?;
                    let bg = self.request_guard(right_frame, bi, len, true)?;
                    (ag, bg)
                } else {
                    let bg = self.request_guard(right_frame, bi, len, true)?;
                    let ag = self.request_guard(left_frame, ai, len, true)?;
                    (ag, bg)
                };
                operation(ag.read_pointer(ai, len), bg.read_pointer(bi, len))
            }
        };
        Ok((result, true, true))
    }
    fn with_read_chunk<T>(
        &self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, bool), NativeAccessError> {
        if len == 0 {
            return Ok((operation(&[]), true));
        }
        let address = address & 0x00ffffffffffffff;
        let (frame, offset) = self.reached(address, len, Access::Read)?;
        if frame.native_live_private.load(Ordering::Relaxed) {
            return Err(NativeAccessError::Checkpoint);
        }
        let result = if let Some(bytes) = &frame.bytes.constant {
            operation(&bytes[offset..offset + len])
        } else {
            let guard = self.request_guard(frame, offset, len, true)?;
            guard.with_read(offset, len, operation)
        };
        Ok((result, true))
    }
    fn with_read_pair<T>(
        &self,
        left: u64,
        right: u64,
        len: usize,
        operation: impl FnOnce(&[u8], &[u8]) -> T,
    ) -> Result<(T, bool, bool), NativeAccessError> {
        if len == 0 {
            return Ok((operation(&[], &[]), true, true));
        }
        let (a, ai) = self.reached(left & 0x00ffffffffffffff, len, Access::Read)?;
        let (b, bi) = self.reached(right & 0x00ffffffffffffff, len, Access::Read)?;
        if a.native_live_private.load(Ordering::Relaxed)
            || b.native_live_private.load(Ordering::Relaxed)
        {
            return Err(NativeAccessError::Checkpoint);
        }
        let ap = a.private_access;
        let (left_frame, right_frame) = (a, b);
        let a = &a.bytes;
        let b = &b.bytes;
        let result = match (&a.constant, &b.constant) {
            (Some(a), Some(b)) => operation(&a[ai..ai + len], &b[bi..bi + len]),
            (Some(a), None) => {
                let bg = self.request_guard(right_frame, bi, len, true)?;
                bg.with_read(bi, len, |bytes| operation(&a[ai..ai + len], bytes))
            }
            (None, Some(b)) => {
                let ag = self.request_guard(left_frame, ai, len, true)?;
                ag.with_read(ai, len, |bytes| operation(bytes, &b[bi..bi + len]))
            }
            (None, None) if Arc::ptr_eq(a, b) => {
                let guard = if self.raw_enabled
                    && ap & PrivateMode::Exclusive as u8 != 0
                    && a.mutable().is_some_and(|p| p.supports_raw())
                {
                    unsafe {
                        a.mutable()
                            .unwrap()
                            .raw_read_borrow(ai.min(bi), ai.abs_diff(bi) + len)
                    }
                } else {
                    self.page_guard_pair(a, ap, ai, bi, len, Some(left & 0x00ffffffffffffff))?
                };
                guard.with_read(ai, len, |a| guard.with_read(bi, len, |b| operation(a, b)))
            }
            (None, None) => {
                // Physical identity order applies equally to aliases and opposite
                // direction comparisons; no AB/BA lock inversion is possible.
                let (ag, bg) = if a.identity < b.identity {
                    let ag = self.request_guard(left_frame, ai, len, true)?;
                    let bg = self.request_guard(right_frame, bi, len, true)?;
                    (ag, bg)
                } else {
                    let bg = self.request_guard(right_frame, bi, len, true)?;
                    let ag = self.request_guard(left_frame, ai, len, true)?;
                    (ag, bg)
                };
                ag.with_read(ai, len, |a| bg.with_read(bi, len, |b| operation(a, b)))
            }
        };
        Ok((result, true, true))
    }
    unsafe fn copy_raw_with(
        &mut self,
        destination: u64,
        source: u64,
        len: usize,
        copy: unsafe fn(*mut u8, *const u8, usize),
    ) -> Result<Option<Transfer>, NativeAccessError> {
        if len == 0 {
            return Ok(Some(Transfer::default()));
        }
        let destination = destination & 0x00ff_ffff_ffff_ffff;
        let source = source & 0x00ff_ffff_ffff_ffff;
        if self.raw_enabled
            && self.all_raw(source, len, Access::Read)?
            && self.all_raw(destination, len, Access::Write)?
        {
            return unsafe { self.copy_raw_cohort(destination, source, len, copy) }.map(Some);
        }
        // Overlap already has a fast union-guard memmove in the CPU page
        // transport. Keep that path inside this one complete native entry;
        // discovering two overlapping runs costs more than it saves.
        if destination.abs_diff(source) < len as u64 {
            return self.copy_native_impl(destination, source, len, true, |d, s| unsafe {
                copy(d.as_mut_ptr(), s.as_ptr(), d.len());
            });
        }
        let raw = if self.private_mode == PrivateMode::Exclusive {
            let sf = self.frame(source, Access::Read)?;
            let df = self.frame(destination, Access::Write)?;
            if sf.private_access & 1 != 0 && df.private_access & 1 != 0 {
                let read = self.native_range(source, len, Access::Read, Gate::PrivateRead)?;
                let write =
                    self.native_range(destination, len, Access::Write, Gate::PrivateWrite)?;
                read && write
            } else {
                false
            }
        } else {
            false
        };
        if !raw {
            return self.copy_native_impl(destination, source, len, true, |d, s| unsafe {
                copy(d.as_mut_ptr(), s.as_ptr(), d.len());
            });
        }
        let backwards = destination > source && destination - source < len as u64;
        let mut remaining = len;
        while remaining != 0 {
            let offset = if backwards { 0 } else { len - remaining };
            let d = destination + offset as u64;
            let s = source + offset as u64;
            let limit = self
                .private_limit(s, remaining, Access::Read, backwards)?
                .min(self.private_limit(d, remaining, Access::Write, backwards)?);
            if limit == 0 {
                self.copy_with(d, s, remaining, |d, s| unsafe {
                    copy(d.as_mut_ptr(), s.as_ptr(), d.len());
                })?;
                break;
            }
            let source_at = if backwards {
                s + (remaining - limit) as u64
            } else {
                s
            };
            let Some((input, available)) =
                self.private_run(source_at, limit, Access::Read, backwards)?
            else {
                self.copy_with(d, s, remaining, |d, s| unsafe {
                    copy(d.as_mut_ptr(), s.as_ptr(), d.len());
                })?;
                break;
            };
            let dest_at = if backwards {
                d + (remaining - available) as u64
            } else {
                d
            };
            let Some((output, count)) =
                self.private_run(dest_at, available, Access::Write, backwards)?
            else {
                self.copy_with(d, s, remaining, |d, s| unsafe {
                    copy(d.as_mut_ptr(), s.as_ptr(), d.len());
                })?;
                break;
            };
            // SAFETY: the original exclusive-private admission covers every
            // reached frame; both allocation owners remain in this live View.
            // There are no Rust byte slices and callback handles actual overlap.
            let input = if backwards {
                input.wrapping_add(available - count)
            } else {
                input
            };
            unsafe {
                copy(output, input, count);
            }
            remaining -= count;
        }
        Ok(Some(Transfer {
            direct_read: len as u64,
            direct_write: len as u64,
            ..Transfer::default()
        }))
    }
    unsafe fn fill_raw_with(
        &mut self,
        address: u64,
        value: u8,
        len: usize,
        fill: unsafe fn(*mut u8, u8, usize),
    ) -> Result<Transfer, NativeAccessError> {
        let address = address & 0x00ff_ffff_ffff_ffff;
        if self.raw_enabled && self.all_raw(address, len, Access::Write)? {
            let mut done = 0;
            while done < len {
                let at = address + done as u64;
                let n = (len - done).min((PAGE_SIZE - at % PAGE_SIZE) as usize);
                let (frame, offset) = self.reached(at, n, Access::Write)?;
                self.grant_raw_write(frame, self.operands().entry(frame.base).get());
                let output = unsafe { frame.bytes.mutable().unwrap().private_raw_base(true) }
                    .unwrap()
                    .wrapping_add(offset);
                unsafe {
                    fill(output, value, n);
                }
                done += n;
            }
            return Ok(Transfer {
                direct_write: len as u64,
                ..Default::default()
            });
        }
        if self.private_mode != PrivateMode::Exclusive {
            return self.fill_with(address, len, |d| unsafe {
                fill(d.as_mut_ptr(), value, d.len());
            });
        }
        let address = address & 0x00ff_ffff_ffff_ffff;
        self.native_range(address, len, Access::Write, Gate::Write)?;
        let mut offset = 0;
        while offset < len {
            let at = address + offset as u64;
            let Some((output, count)) = self.private_run(at, len - offset, Access::Write, false)?
            else {
                self.fill_with(at, len - offset, |d| unsafe {
                    fill(d.as_mut_ptr(), value, d.len());
                })?;
                break;
            };
            unsafe {
                fill(output, value, count);
            }
            offset += count;
        }
        Ok(Transfer {
            direct_write: len as u64,
            ..Transfer::default()
        })
    }
    fn fill_with(
        &mut self,
        address: u64,
        len: usize,
        mut fill: impl FnMut(&mut [u8]),
    ) -> Result<Transfer, NativeAccessError> {
        let address = address & 0x00ffffffffffffff;
        self.native_range(address, len, Access::Write, Gate::Write)?;
        let mut offset = 0;
        while offset < len {
            let at = address + offset as u64;
            let count = (len - offset).min((PAGE_SIZE - at % PAGE_SIZE) as usize);
            self.write_chunk(at, count, &mut fill)?;
            offset += count;
        }
        Ok(Transfer {
            direct_write: len as u64,
            ..Transfer::default()
        })
    }
    fn copy_with(
        &mut self,
        destination: u64,
        source: u64,
        len: usize,
        copy: impl FnMut(&mut [u8], &[u8]),
    ) -> Result<Transfer, NativeAccessError> {
        Ok(self
            .copy_native_impl(destination, source, len, false, copy)?
            .expect("ordinary worker copy"))
    }
}

#[cfg(feature = "bench-internals")]
impl View {
    /// Untimed qualification of the exact production private_run path.
    /// Read-only discovery avoids changing dirty/version state.
    pub fn benchmark_private_runs(
        &self,
        address: u64,
        len: usize,
    ) -> Result<(usize, usize, usize), NativeAccessError> {
        if self.private_mode != PrivateMode::Exclusive {
            return Ok((0, 0, 0));
        }
        let (mut done, mut bytes, mut runs, mut longest) = (0, 0, 0, 0);
        while done < len {
            let at = address + done as u64;
            if let Some((_, count)) = self.private_run(at, len - done, Access::Read, false)? {
                bytes += count;
                runs += 1;
                longest = longest.max(count);
                done += count;
            } else {
                done += (len - done).min((PAGE_SIZE - at % PAGE_SIZE) as usize);
            }
        }
        Ok((bytes, runs, longest))
    }
}

#[cfg(test)]
#[path = "native/tests.rs"]
mod tests;
