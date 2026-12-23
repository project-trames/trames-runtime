// SPDX-License-Identifier: GPL-3.0-or-later
//! Current Guest copies use the registered hardware address space.
//! Hosted and remote access resolve physical backing under the mm reader.
use super::*;
use crate::anonymous::{FileAccess, Mappings, Physical, PhysicalSource};
use crate::hardware::HardwareActors;
use crate::residency::WriteSource;
use core::sync::atomic::Ordering;

fn offset(address: u64) -> usize {
    (address % PAGE_SIZE) as usize
}
fn left(address: u64) -> usize {
    PAGE_SIZE as usize - offset(address)
}

impl Mappings {
    fn slot_value<T>(&self, slot: usize, f: impl FnOnce(&Page) -> T) -> Result<T, MemoryError> {
        self.slots
            .as_ref()
            .and_then(|slots| slots.inspect(slot, f))
            .ok_or(MemoryError::InvalidRange)
    }
}

impl Physical {
    fn reached_for(&self, mm: &Mm, address: u64, access: Access) -> Result<(), MemoryError> {
        self.check_write(mm, address, access, HardwareActors::Unverified)?;
        if access == Access::Write {
            self.charge().ensure_write()?;
            if let Some((slot, ..)) = self.file_slot() {
                let journal = mm.writes.load().ok_or(MemoryError::InvalidRange)?;
                if slot / 64 >= journal.word_count() {
                    return Err(MemoryError::InvalidRange);
                }
            }
        } else if self
            .provider()
            .is_some_and(|(_, provider, _)| provider.charge_reads())
        {
            self.charge().ensure()?;
        } else {
            self.charge().read_anonymous()?;
        }
        Ok(())
    }

    // On the kernel alias the processor cannot set the user PTE's dirty
    // bit. Record exactly the written fragments on the same physical page.
    fn changed_by_kernel(
        &self,
        mm: &Mm,
        guard: &mut parallel::page::Guard<'_>,
        start: usize,
        len: usize,
    ) {
        if len == 0 {
            return;
        }
        self.bytes.changed(guard, start, len);
        if self.permissions.execute {
            mm.invalidate_instructions();
        }
        if let Some(writer) = self.direct_write() {
            writer
                .mark(parallel::page::mask(start, len))
                .expect("pinned file write");
        } else if let Some((slot, charge, access)) = self.file_slot() {
            match access {
                FileAccess::Private => charge.hold_write(&self.bytes, WriteSource::Split),
                FileAccess::Deferred => charge.hold_write(&self.bytes, WriteSource::Deferred),
                FileAccess::Shared => (),
                FileAccess::Denied | FileAccess::Borrowed => unreachable!("denied write"),
            }
            let mask = parallel::page::mask(start, len);
            self.bytes.dirty.fetch_or(mask, Ordering::Relaxed);
            mm.writes.load().expect("admitted write").mark(slot, false);
        } else {
            // A kernel store into canonical RAM or imported data has
            // already advanced the shared page and its reservations.
            // The device epoch belongs to writes outside this path.
            mm.mark_private_writes();
        }
    }
}

impl TaskMemory {
    pub(super) fn root(&self, address: u64) -> Result<RootRead<'_>, MemoryError> {
        // Hosted byte access, like Hosted fault installation and the
        // existing software reader, waits for a short concurrent mapping
        // editor. The editor drops its writer before any vCPU barrier.
        // A try-only installer here could inject a synthetic page fault
        // after an unrelated external call had already completed.
        #[cfg(not(target_os = "none"))]
        {
            let _ = address;
            Ok(self.mm().hosted_root())
        }
        #[cfg(target_os = "none")]
        self.mm().read_root().map_err(|wait| wait.fault(address))
    }

    pub(super) fn resolve(
        &self,
        root: &RootRead<'_>,
        at: u64,
        access: Access,
    ) -> Result<PhysicalSource, MemoryError> {
        let mut page = match root.reached(&self.fault(), at, access)? {
            PhysicalSource::Immutable(origin) if access == Access::Write => {
                PhysicalSource::Ready(origin.private(self.mm(), at, |bytes| {
                    crate::fork::try_arc(SharedPage::new(*bytes))
                })?)
            }
            page => page,
        };
        if let PhysicalSource::Ready(p) = &mut page {
            if p.can_split
                && !p.permissions.execute
                && !self.mm().userfault_range(at, at.saturating_add(1))
            {
                if let Some(result) = root.try_exclusive(|| {
                    // An exported allocation can still back a real PTE,
                    // including on a dormant CPU. Only the fault owner or
                    // the joined path can perform that withdrawal.
                    if p.bytes.retained_hardware().is_some() {
                        return Ok(None);
                    }
                    root.copy_private(
                        p,
                        at,
                        |bytes| Ok(((), crate::fork::try_arc(SharedPage::new(*bytes))?)),
                        |_| {},
                    )
                }) {
                    result?;
                }
            } else if access == Access::Write && p.borrowed_file() {
                // No hardware alias may survive a private copy. A real PTE
                // must be revoked by the owning CPU or the joined mm path.
                if let Some(result) = root.try_exclusive(|| {
                    if p.bytes.retained_hardware().is_none() {
                        p.split_file(self.mm())
                    } else {
                        Ok(())
                    }
                }) {
                    result?;
                }
            }
        }
        match &page {
            PhysicalSource::Ready(page) => page.reached_for(self.mm(), at, access),
            PhysicalSource::Immutable(frozen) => frozen.charge.read_anonymous(),
        }
        .map_err(|e| e.at_access(at))?;
        Ok(page)
    }
    pub(super) fn writable(&self, root: &RootRead<'_>, at: u64) -> Result<Physical, MemoryError> {
        match self.resolve(root, at, Access::Write)? {
            PhysicalSource::Ready(page) => Ok(page),
            PhysicalSource::Immutable(_) => Err(MemoryError::InvalidRange),
        }
    }
    fn read_remote(&self, mut at: u64, mut out: &mut [u8]) -> Result<(), MemoryError> {
        let root = self.root(at)?;
        while !out.is_empty() {
            let (bytes, rest) = out.split_at_mut(left(at).min(out.len()));
            let start = offset(at);
            match self.resolve(&root, at, Access::Read)? {
                PhysicalSource::Ready(p) => p
                    .bytes
                    .request_raw(start, bytes.len(), at)?
                    .read_into(start, bytes),
                PhysicalSource::Immutable(f) => {
                    bytes.copy_from_slice(&f.origin[start..start + bytes.len()])
                }
            }
            at += bytes.len() as u64;
            out = rest;
        }
        Ok(())
    }
    // Remote or nonfaultable copy. Resolve all permissions, COW and
    // provider charges once, before taking a byte guard. These grants die
    // with the operation, including on contention or a failed last page.
    fn store_pages(
        &self,
        root: &RootRead<'_>,
        mut at: u64,
        mut input: &[u8],
    ) -> Result<(), MemoryError> {
        let mut pages = Vec::new();
        pages
            .try_reserve_exact((offset(at) + input.len()).div_ceil(PAGE_SIZE as usize))
            .map_err(|_| MemoryError::Limit)?;
        while !input.is_empty() {
            let (part, rest) = input.split_at(left(at).min(input.len()));
            pages.push((self.writable(root, at)?, at, part));
            at += part.len() as u64;
            input = rest;
        }

        // Hosted byte ownership is synchronous. Take only one page at
        // once, in logical order, without a lock order across aliases.
        #[cfg(not(target_os = "none"))]
        for (page, address, part) in &pages {
            let start = offset(*address);
            let mut guard = page.bytes.raw_lock(start, part.len());
            guard.write_from(start, part);
            page.changed_by_kernel(self.mm(), &mut guard.ownership, start, part.len());
        }
        #[cfg(target_os = "none")]
        self.store_remote(&pages)?;
        Ok(())
    }

    #[cfg(any(test, target_os = "none"))]
    fn store_remote(&self, pages: &[(Physical, u64, &[u8])]) -> Result<(), MemoryError> {
        // A Guest guard can return a wait. Reserve the union of regions
        // for each aliased page exactly once. Acquire without blocking,
        // then copy in virtual order, so later aliases win as usual.
        let mut order = Vec::new();
        let mut claims = Vec::new();
        let mut owner = Vec::new();
        order
            .try_reserve_exact(pages.len())
            .map_err(|_| MemoryError::Limit)?;
        claims
            .try_reserve_exact(pages.len())
            .map_err(|_| MemoryError::Limit)?;
        owner
            .try_reserve_exact(pages.len())
            .map_err(|_| MemoryError::Limit)?;
        owner.resize(pages.len(), 0);
        order.extend(0..pages.len());
        let page_id = |i: &usize| Arc::as_ptr(&pages[*i].0.bytes);
        order.sort_unstable_by_key(page_id);
        for aliases in order.chunk_by(|a, b| page_id(a) == page_id(b)) {
            let mut mask = 0;
            for &idx in aliases {
                let (_, address, part) = &pages[idx];
                mask |= parallel::page::mask(offset(*address), part.len());
                owner[idx] = claims.len();
            }
            let (page, at, _) = &pages[aliases[0]];
            claims.push(page.bytes.request_raw_mask(mask, *at)?);
        }
        for ((page, address, part), idx) in pages.iter().zip(owner) {
            let start = offset(*address);
            let guard = &mut claims[idx];
            guard.write_from(start, part);
            page.changed_by_kernel(self.mm(), &mut guard.ownership, start, part.len());
        }
        Ok(())
    }

    fn probe(
        &self,
        root: &RootRead<'_>,
        mut at: u64,
        end: u64,
        access: Access,
    ) -> Result<(), MemoryError> {
        while at < end {
            self.resolve(root, at, access)?;
            at += left(at) as u64;
        }
        Ok(())
    }
    fn observed<T>(
        &self,
        at: u64,
        f: impl FnOnce(&Mappings) -> Result<T, MemoryError>,
    ) -> Result<T, MemoryError> {
        let _loan = self.root(at)?;
        let index = self.mm().mappings.load().ok_or(MemoryError::InvalidRange)?;
        f(&index)
    }
    fn chunk(&self, address: u64, len: usize) -> Result<(u64, usize), MemoryError> {
        let at = self.user_pointer(address);
        Memory::end(at, len as u64)?;
        if len > left(at) {
            return Err(MemoryError::InvalidRange);
        }
        Ok((at, offset(at)))
    }

    fn modify<T>(
        &self,
        address: u64,
        len: usize,
        f: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<T, MemoryError> {
        let (at, start) = self.chunk(address, len)?;
        if len == 0 {
            return Ok(f(&mut []).0);
        }
        let root = self.root(at)?;
        let p = self.writable(&root, at)?;
        let mut guard = p.bytes.request(start, len, at)?;
        let (result, written) = guard.with_write(start, len, f);
        if written {
            p.changed_by_kernel(self.mm(), &mut guard, start, len);
        }
        Ok(result)
    }
}

impl CpuMemory for TaskMemory {
    fn guest_va_limit(&self) -> u64 {
        self.root.va_limit
    }
    fn userfaults_active(&self) -> bool {
        self.mm().userfaults_active()
    }
    fn async_faults_possible(&self) -> bool {
        self.mm().async_faults_possible()
    }
    fn mapped_at_or_after(&self, address: u64) -> bool {
        let at = self.user_pointer(address);
        self.mm()
            .mappings
            .load()
            .is_some_and(|m| m.read().layout.bounds().is_some_and(|(_, end)| at < end))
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
        let work = self.observed(address, |index| {
            let end = Memory::mapping_end(address, len)?;
            let root = index.read().clone();
            crate::anonymous::validate(&root.layout, address, end)?;
            let mut sources = Vec::new();
            for (_, &slot) in index.pages.range(address..end) {
                let object = index.slot_value(slot, |page| {
                    page.backing
                        .as_ref()
                        .filter(|b| b.shared)
                        .map(|b| b.object.clone())
                })?;
                if let Some(object) = object.filter(|obj| obj.sync_required()) {
                    sources.push(object);
                }
            }
            SyncRange::capture(sources.iter().chain(crate::anonymous::shared_sources(
                &root.ranges,
                address,
                end,
            )))
        });
        match work {
            Ok(work) if !work.source_scoped() => None,
            result => Some(result),
        }
    }
    fn validate_mapped(&self, address: u64, len: u64) -> Option<Result<(), MemoryError>> {
        Some(self.observed(address, |index| {
            let end = Memory::mapping_end(address, len)?;
            crate::anonymous::validate(&index.read().layout, address, end)
        }))
    }
    fn resident(&self, address: u64, len: u64) -> Option<Result<Vec<u8>, MemoryError>> {
        Some(self.observed(address, |index| {
            let end = Memory::mapping_end(address, len)?;
            let roots = index.read().clone();
            crate::anonymous::resident(
                &roots.ranges,
                &roots.layout,
                index.pages.range(address..end).map(|(&a, &slot)| (a, slot)),
                address,
                end,
                |base, slot| {
                    let (charge, bytes, provider) = index.slot_value(slot, |p| {
                        (
                            p.charge.clone(),
                            p.bytes.shared().cloned(),
                            p.backing.as_ref().map(|b| b.object.clone()),
                        )
                    })?;
                    if let Some(provider) = provider {
                        if provider.check(base).is_err() {
                            return Ok(0);
                        }
                        if let Some(bytes) = provider.shared_page() {
                            return charge.pte_present(Some(&bytes));
                        }
                    }
                    charge.pte_present(bytes.as_deref())
                },
            )
        }))
    }
    fn proc_address_space(&self) -> Option<u64> {
        Some(self.mm().identity)
    }
    fn proc_read_chunk(&self, address: u64, out: &mut [u8]) -> Option<Result<(), MemoryError>> {
        Some((|| {
            let (at, start) = self.chunk(address, out.len())?;
            if out.is_empty() {
                return Ok(());
            }
            let root = self.root(at)?;
            match self.resolve(&root, at, Access::Read)? {
                PhysicalSource::Ready(p) => {
                    if p.provider().is_some_and(|(_, _, a)| {
                        !matches!(a, FileAccess::Private)
                            || p.bytes.dirty.load(Ordering::Relaxed) == 0
                    }) {
                        return Err(MemoryError::BackingIo(95));
                    }
                    p.bytes
                        .request_raw(start, out.len(), at)?
                        .read_into(start, out)
                }
                PhysicalSource::Immutable(f) => {
                    out.copy_from_slice(&f.origin[start..start + out.len()])
                }
            }
            Ok(())
        })())
    }
    fn shared_futex_key(&self, address: u64) -> Result<Option<(u64, u64, u64)>, MemoryError> {
        let (at, start) = self.chunk(address, 4)?;
        use region_layout::FutexBacking;
        // The immutable VMA publication is the linearization point. No
        // translation or PTE admission is needed to identify an anonymous
        // waiter. The subsequent word access handles its own faults.
        match self.mm().region_layout.read().futex_backing(at)? {
            FutexBacking::Private => return Ok(None),
            FutexBacking::Shmem(id, offset) => return Ok(Some((id, offset, start as u64))),
            FutexBacking::Provider => {}
        }
        // File bounds and arbitrary page vectors can change independently
        // of VMAs. Resolve the actual slot (including a cold linear range)
        // under one current root. Never invoke a provider under a slot lock.
        self.observed(at, |index| {
            let base = at - start as u64;
            let (permissions, mut backing) = if let Some(&slot) = index.pages.get(&base) {
                index.slot_value(slot, |page| (page.permissions, page.backing.clone()))?
            } else {
                let Some(range) = index.lookup(at) else {
                    if index.read().layout.at(at) == Some(Permissions::NONE) {
                        return Err(MemoryError::Permission {
                            address: at,
                            access: Access::Read,
                        });
                    }
                    return Err(MemoryError::Unmapped(at));
                };
                let page = &range.template.page;
                (page.permissions, page.backing.clone())
            };
            if !permissions.read {
                return Err(MemoryError::Permission {
                    address: at,
                    access: Access::Read,
                });
            }
            let Some(b) = backing.as_mut() else {
                return Ok(None);
            };
            b.try_resolve(base).map_err(|e| e.at_access(at))?;
            b.object.check(base).map_err(|e| e.at_access(at))?;
            Ok(if b.shared {
                b.object
                    .futex_key()
                    .map(|(id, offset)| (id, offset, start as u64))
            } else {
                None
            })
        })
    }
    fn read(&self, address: u64, out: &mut [u8]) -> Result<(), MemoryError> {
        let at = self.user_pointer(address);
        Memory::end(at, out.len() as u64)?;
        if out.is_empty() {
            return Ok(());
        }
        #[cfg(target_os = "none")]
        if let Some(state) = self.mm().state.as_ref().filter(|_| {
            !self
                .mm()
                .userfault_range(at, at.saturating_add(out.len() as u64))
        }) {
            if state.read_current(&self.guest_fault(), at, out)? {
                return Ok(());
            }
        }
        self.read_remote(at, out)
    }
    fn write(&mut self, address: u64, input: &[u8]) -> Result<(), MemoryError> {
        let at = self.user_pointer(address);
        Memory::end(at, input.len() as u64)?;
        if input.is_empty() {
            return Ok(());
        }
        #[cfg(target_os = "none")]
        if let Some(state) = self.mm().state.as_ref().filter(|_| {
            !self
                .mm()
                .userfault_range(at, at.saturating_add(input.len() as u64))
        }) {
            if state.write_current(&self.guest_fault(), at, input)? {
                return Ok(());
            }
        }
        let root = self.root(at)?;
        if input.len() > left(at) {
            return self.store_pages(&root, at, input);
        }
        let start = offset(at);
        let p = self.writable(&root, at)?;
        let mut guard = p.bytes.request_raw(start, input.len(), at)?;
        guard.write_from(start, input);
        p.changed_by_kernel(self.mm(), &mut guard.ownership, start, input.len());
        Ok(())
    }
    fn pin_buffer_rw(
        &mut self,
        address: u64,
        length: usize,
    ) -> Option<Result<PinnedBuffer, MemoryError>> {
        Some(self.pin_resident(address, length))
    }
    fn check(&self, address: u64, len: usize, access: Access) -> Result<(), MemoryError> {
        let at = self.user_pointer(address);
        Memory::end(at, len as u64)?;
        if len == 0 {
            return Ok(());
        }
        self.probe(&self.root(at)?, at, at + len as u64, access)
    }
    fn check_translation(&self, address: u64) -> Result<(), MemoryError> {
        let at = self.user_pointer(address);
        Memory::end(at, 1)?;
        self.observed(at, |index| {
            index
                .read()
                .layout
                .at(at)
                .map(|_| ())
                .ok_or(MemoryError::Unmapped(at))
        })
    }
    fn invalidate_instruction_cache(&mut self) {
        self.mm().invalidate_instructions()
    }
    fn fetch_u32(&self, address: u64) -> Result<u32, MemoryError> {
        if !address.is_multiple_of(4) {
            return Err(MemoryError::Alignment(address));
        }
        self.root(address)?
            .fetch_instruction(&self.fault(), address)
    }
    fn instruction_identity(&self) -> (u64, u64, u64) {
        (
            self.root.image.0,
            self.root.image.1,
            self.mm().ic_epoch.load(Ordering::Acquire),
        )
    }
    fn instruction_page_identity(&self, address: u64) -> Result<(u64, u64, u64), MemoryError> {
        if !address.is_multiple_of(4) {
            return Err(MemoryError::Alignment(address));
        }
        Memory::end(address, 4)?;
        let root = self.root(address)?;
        let epoch = self.mm().ic_epoch.load(Ordering::Acquire);
        let (id, rev) = match self.resolve(&root, address, Access::Execute)? {
            PhysicalSource::Ready(p) => (
                p.bytes.identity,
                p.code_revision.wrapping_add(p.bytes.revision()),
            ),
            PhysicalSource::Immutable(f) => (Arc::as_ptr(&f.origin) as u64, f.code_revision),
        };
        Ok((self.root.image.0, id, rev.wrapping_add(epoch)))
    }
    fn cpu_read_chunk<T>(
        &self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        let (at, start) = self.chunk(address, len)?;
        if len == 0 {
            return Ok((operation(&[]), false));
        }
        let root = self.root(at)?;
        let result = match self.resolve(&root, at, Access::Read)? {
            PhysicalSource::Ready(p) => {
                let guard = p.bytes.request(start, len, at)?;
                guard.with_read(start, len, operation)
            }
            PhysicalSource::Immutable(f) => operation(&f.origin[start..start + len]),
        };
        Ok((result, false))
    }
    fn cpu_write_chunk<T>(
        &mut self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        self.modify(address, len, |dst| ((operation(dst), false), true))
    }
    fn cpu_store_chunk<T>(
        &mut self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        self.cpu_write_chunk(address, len, operation)
    }
    fn atomic_op(
        &mut self,
        address: u64,
        len: usize,
        operation: AtomicOp,
    ) -> Result<u128, MemoryError> {
        if !matches!(len, 1 | 2 | 4 | 8 | 16) {
            return Err(MemoryError::InvalidRange);
        }
        let (at, start) = self.chunk(address, len)?;
        if !at.is_multiple_of(len as u64) {
            return Err(MemoryError::Alignment(address));
        }
        #[cfg(target_os = "none")]
        if let Some(state) = self
            .mm()
            .state
            .as_ref()
            .filter(|_| !self.mm().userfault_range(at, at.saturating_add(len as u64)))
        {
            if let Some(old) = state.atomic_current(&self.guest_fault(), at, len, operation)? {
                return Ok(old);
            }
        }
        let root = self.root(at)?;
        let p = self.writable(&root, at)?;
        if !p.permissions.read {
            return Err(MemoryError::Permission {
                address: at,
                access: Access::Read,
            });
        }
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        if cfg!(target_arch = "aarch64") || len <= 8 {
            let mut guard = p.bytes.request_raw(start, len, at)?;
            let (result, written) = guard.atomic(start, len, operation);
            if written {
                p.changed_by_kernel(self.mm(), &mut guard.ownership, start, len);
            }
            return Ok(result);
        }
        self.update_word(&p, at, len, |bytes| {
            let mut value = [0; 16];
            value[..len].copy_from_slice(bytes);
            let old = u128::from_le_bytes(value);
            let (new, written) = operation.apply(old, len);
            if written {
                bytes.copy_from_slice(&new.to_le_bytes()[..len]);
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
        let (at, _) = self.chunk(address, len)?;
        if len == 0 || len > 16 {
            return Err(MemoryError::InvalidRange);
        }
        let root = self.root(at)?;
        let p = self.writable(&root, at)?;
        if !p.permissions.read {
            return Err(MemoryError::Permission {
                address: at,
                access: Access::Read,
            });
        }
        self.update_word(&p, at, len, update)
    }
    fn exclusive_read(&mut self, address: u64, out: &mut [u8]) -> Result<u128, MemoryError> {
        let (at, start) = self.chunk(address, out.len())?;
        if out.is_empty() || out.len() > 16 - start % 16 {
            return Err(MemoryError::InvalidRange);
        }
        let root = self.root(at)?;
        match self.resolve(&root, at, Access::Read)? {
            PhysicalSource::Ready(p) => {
                let guard = p.bytes.request(start, out.len(), at)?;
                guard.with_read(start, out.len(), |src| out.copy_from_slice(src));
                Ok((p.bytes.identity as u128) << 64 | guard.reservation(start / 16) as u128)
            }
            PhysicalSource::Immutable(f) => {
                out.copy_from_slice(&f.origin[start..start + out.len()]);
                // A first write must replace an immutable origin and
                // therefore cannot retain a reservation to it.
                Ok(0)
            }
        }
    }
    fn exclusive_write(
        &mut self,
        address: u64,
        input: &[u8],
        token: Option<u128>,
    ) -> Result<bool, MemoryError> {
        let (at, start) = self.chunk(address, input.len())?;
        if input.is_empty() || input.len() > 16 - start % 16 {
            return Err(MemoryError::InvalidRange);
        }
        let root = self.root(at)?;
        let p = self.writable(&root, at)?;
        let mut guard = p.bytes.request(start, input.len(), at)?;
        if token != Some((p.bytes.identity as u128) << 64 | guard.reservation(start / 16) as u128) {
            return Ok(false);
        }
        guard.with_write(start, input.len(), |dst| dst.copy_from_slice(input));
        p.changed_by_kernel(self.mm(), &mut guard, start, input.len());
        Ok(true)
    }
    fn fence(&self, order: Ordering) {
        core::sync::atomic::fence(order)
    }
}

impl TaskMemory {
    fn update_word<T>(
        &self,
        p: &Physical,
        at: u64,
        len: usize,
        update: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<T, MemoryError> {
        let start = offset(at);
        let mut guard = p.bytes.request(start, len, at)?;
        let (result, written) = guard.staged_atomic(start, len, update);
        if written {
            p.changed_by_kernel(self.mm(), &mut guard, start, len);
        }
        Ok(result)
    }
    fn native_range(
        &self,
        address: u64,
        len: usize,
        write: bool,
    ) -> Result<bool, NativeAccessError> {
        let mut at = self.user_pointer(address);
        Memory::end(at, len as u64)?;
        if len == 0 {
            return Ok(true);
        }
        let root = self.root(at)?;
        let index = self.mm().mappings.load().ok_or(MemoryError::InvalidRange)?;
        let end = at + len as u64;
        while at < end {
            let access = if write { Access::Write } else { Access::Read };
            let page = self.resolve(&root, at, access)?;
            if let Some(&slot) = index.pages.get(&(at - offset(at) as u64)) {
                if !index.slot_value(slot, |p| {
                    if write {
                        p.native_one_shot()
                    } else {
                        p.native_retryable()
                    }
                })? {
                    return Ok(false);
                }
            } else if !matches!(page,PhysicalSource::Ready(p) if p.permissions.write) {
                return Ok(false);
            }
            at += left(at) as u64;
        }
        Ok(true)
    }
}

impl NativeMemory for TaskMemory {
    fn native_writable_range(&self, address: u64, len: usize) -> Result<bool, NativeAccessError> {
        self.native_range(address, len, false)
    }
    fn native_output_range(&self, address: u64, len: usize) -> Result<bool, NativeAccessError> {
        self.native_range(address, len, true)
    }
    fn native_read(&self, address: u64, out: &mut [u8]) -> Result<(), NativeAccessError> {
        self.read(address, out).map_err(Into::into)
    }
    fn with_read_chunk<T>(
        &self,
        address: u64,
        len: usize,
        op: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, bool), NativeAccessError> {
        self.cpu_read_chunk(address, len, op).map_err(Into::into)
    }
    fn with_read_pair<T>(
        &self,
        left: u64,
        right: u64,
        len: usize,
        op: impl FnOnce(&[u8], &[u8]) -> T,
    ) -> Result<(T, bool, bool), NativeAccessError> {
        self.chunk(left, len)?;
        self.chunk(right, len)?;
        // The two VAs can be the same region of the same physical page.
        // Release the first loan before taking the second.
        let mut first = vec![0; len];
        self.read(left, &mut first)?;
        let (value, direct) = self.cpu_read_chunk(right, len, |second| op(&first, second))?;
        Ok((value, false, direct))
    }
    fn fill_with(
        &mut self,
        address: u64,
        len: usize,
        mut fill: impl FnMut(&mut [u8]),
    ) -> Result<Transfer, NativeAccessError> {
        self.check(address, len, Access::Write)?;
        let mut at = self.user_pointer(address);
        let mut rest = len;
        while rest != 0 {
            let n = left(at).min(rest);
            self.cpu_store_chunk(at, n, &mut fill)?;
            rest -= n;
            at += n as u64;
        }
        Ok(Transfer {
            buffered_write: len as u64,
            ..Transfer::default()
        })
    }
    fn copy_with(
        &mut self,
        destination: u64,
        source: u64,
        len: usize,
        mut copy: impl FnMut(&mut [u8], &[u8]),
    ) -> Result<Transfer, NativeAccessError> {
        self.check(source, len, Access::Read)?;
        self.check(destination, len, Access::Write)?;
        // The fast raw route belongs to software instruction backends.
        // Independent virtual ranges may alias in arbitrary page order.
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(len)
            .map_err(|_| NativeAccessError::Checkpoint)?;
        bytes.resize(len, 0);
        self.read(source, &mut bytes)?;
        let mut at = self.user_pointer(destination);
        let mut src = &bytes[..];
        while !src.is_empty() {
            let n = left(at).min(src.len());
            self.cpu_store_chunk(at, n, |dst| copy(dst, &src[..n]))?;
            src = &src[n..];
            at += n as u64;
        }
        Ok(Transfer {
            buffered_read: len as u64,
            buffered_write: len as u64,
            ..Transfer::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_attachments_share_physical_bytes_and_retire_without_a_projection() {
        let mut mem = Memory::unprojected(16 * PAGE_SIZE as usize);
        mem.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut a = mem.task_memory().unwrap();
        let mut b = mem.task_memory().unwrap();
        assert!(core::ptr::eq(a.mm(), b.mm()));
        assert!(!mem.owner.has_arena() && !mem.owner.projected());
        a.write(0x1ffc, b"abcd").unwrap();
        assert!(a.write(0x1ffe, b"fail").is_err());
        assert_eq!(b.read_array::<4>(0x1ffc).unwrap(), *b"abcd");
        assert_eq!(
            b.atomic_update(0x1ffc, 4, |bytes| {
                let old = bytes[0];
                bytes[0] = b'x';
                (old, true)
            })
            .unwrap(),
            b'a'
        );
        assert_eq!(a.read_array::<4>(0x1ffc).unwrap(), *b"xbcd");
        drop(a);
        assert!(!mem.tasks_idle());
        drop(b);
        assert!(mem.tasks_idle());
        assert_eq!(mem.read_array::<4>(0x1ffc).unwrap(), *b"xbcd");
    }

    #[test]
    fn hosted_byte_access_does_not_turn_a_short_mapping_edit_into_a_page_fault() {
        use std::sync::mpsc;
        let mut mem = Memory::default();
        mem.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut task = mem.task_memory().unwrap();
        task.check(0x1000, 4, Access::Write).unwrap();
        let gate = task.mm().admission.clone();
        let writer = gate.try_write().unwrap();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            tx.send(()).unwrap();
            let result = task.write(0x1000, b"once");
            drop(tx);
            result
        });
        rx.recv().unwrap();
        // A transient Pending is observable immediately with the old
        // try-only path. Release the edit before joining the caller.
        assert!(matches!(
            rx.recv_timeout(core::time::Duration::from_millis(30)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        drop(writer);
        worker.join().unwrap().unwrap();
        assert_eq!(mem.read_array::<4>(0x1000).unwrap(), *b"once");
    }

    #[test]
    fn a_wait_on_a_later_region_leaves_the_whole_output_untouched() {
        let p = PAGE_SIZE;
        let mut mem = Memory::default();
        mem.map(p, p * 2, Permissions::RW).unwrap();
        let mut task = mem.task_memory().unwrap();
        let at = 2 * p - 4;
        task.write(at, b"original").unwrap();
        let root = task.root(at).unwrap_or_else(|_| panic!("live root"));
        let pages = [
            (task.writable(&root, at).unwrap(), at, &b"next"[..]),
            (task.writable(&root, 2 * p).unwrap(), 2 * p, &b"word"[..]),
        ];
        // Hold the second page in acquisition order, independently of
        // allocator order. The first provisional guard must be released.
        let i = usize::from(Arc::as_ptr(&pages[0].0.bytes) < Arc::as_ptr(&pages[1].0.bytes));
        let (held, address, _) = &pages[i];
        let busy = held.bytes.raw_lock(offset(*address), 4);
        let Err(MemoryError::Pending(fault)) = task.store_remote(&pages) else {
            panic!("a busy fragment must yield before any store")
        };
        assert!(!fault.wait.ready());
        let other = &pages[1 - i];
        drop(
            other
                .0
                .bytes
                .request_raw_mask(parallel::page::mask(offset(other.1), 4), other.1)
                .unwrap(),
        );
        drop(busy);
        assert!(fault.wait.ready());
        assert_eq!(task.read_array::<8>(at).unwrap(), *b"original");
        task.store_remote(&pages).unwrap();
        assert_eq!(task.read_array::<8>(at).unwrap(), *b"nextword");
    }

    #[test]
    fn a_cross_page_store_coalesces_aliases_and_preserves_virtual_order() {
        let p = PAGE_SIZE;
        let mut mem = Memory::default();
        mem.map_shared_anonymous(p, p, Permissions::RW, false)
            .unwrap();
        mem.alias_shared_mapping(p, 2 * p, p).unwrap();
        let mut task = mem.task_memory().unwrap();
        let mut input = alloc::vec![b'a'; p as usize + 4];
        input[p as usize..].copy_from_slice(b"last");
        task.write(p, &input).unwrap();
        assert_eq!(task.read_array::<5>(p).unwrap(), *b"lasta");
        let root = task.root(p).unwrap_or_else(|_| panic!("live root"));
        let pages = [
            (task.writable(&root, p).unwrap(), p, &b"first"[..]),
            (task.writable(&root, 2 * p).unwrap(), 2 * p, &b"tail"[..]),
        ];
        assert!(Arc::ptr_eq(&pages[0].0.bytes, &pages[1].0.bytes));
        task.store_remote(&pages).unwrap();
        assert_eq!(task.read_array::<5>(2 * p).unwrap(), *b"tailt");
    }

    #[test]
    fn shared_keys_follow_the_extent_without_materializing_sparse_pages() {
        let p = PAGE_SIZE;
        let (base, alias, len) = (1 << 36, 1 << 38, 1 << 35);
        let mut mem = Memory::default();
        mem.map_shared_anonymous(base, len, Permissions::RW, false)
            .unwrap();
        mem.unmap(base, p).unwrap();
        mem.alias_shared_mapping(base + p, alias, len).unwrap();
        let mut child = mem.clone();
        let pos = base + len - p + 12;
        let peer = alias + len - 2 * p + 12;
        let task = mem.task_memory().unwrap();
        let other = child.task_memory().unwrap();
        let before = mem.resident_bytes();
        let key = task.shared_futex_key(pos).unwrap().unwrap();
        assert_eq!((key.1, key.2), (len - p, 12));
        assert_eq!(other.shared_futex_key(peer), Ok(Some(key)));
        assert_eq!(task.shared_futex_key(peer), Ok(Some(key)));
        assert_ne!(other.shared_futex_key(peer - p), Ok(Some(key)));
        assert!(matches!(
            task.shared_futex_key(peer + p),
            Err(MemoryError::Bus(_))
        ));
        assert_eq!(before, mem.resident_bytes());
        assert!(mem.owner.pages.is_empty());
        drop((task, other));
        assert_eq!(mem.shared_futex_key(peer), Ok(Some(key)));
        child
            .map_shared_anonymous(alias + len - 2 * p, p, Permissions::RW, true)
            .unwrap();
        let other = child.task_memory().unwrap();
        assert_ne!(other.shared_futex_key(peer), Ok(Some(key)));
        assert_eq!(other.shared_futex_key(pos), Ok(Some(key)));
        drop(other);
        child.protect(base + len - p, p, Permissions::NONE).unwrap();
        let other = child.task_memory().unwrap();
        assert!(matches!(
            other.shared_futex_key(pos),
            Err(MemoryError::Permission { .. })
        ));
    }

    #[test]
    fn shared_keys_preserve_non_linear_named_pages_and_private_fallback() {
        let p = PAGE_SIZE;
        let mut mem = Memory::default();
        let store = SharedAnonymousPages::default();
        let pages = store.mapping(2);
        mem.map_backed(p, pages.clone(), true, Permissions::RW, false)
            .unwrap();
        mem.map_backed(
            4 * p,
            pages.into_iter().rev().collect(),
            true,
            Permissions::RW,
            false,
        )
        .unwrap();
        mem.map(7 * p, p, Permissions::RW).unwrap();
        let expected = mem.shared_futex_key(p + 8).unwrap().unwrap();
        let task = mem.task_memory().unwrap();
        assert_eq!(task.shared_futex_key(p + 8), Ok(Some(expected)));
        assert_ne!(task.shared_futex_key(4 * p + 8), Ok(Some(expected)));
        assert_eq!(task.shared_futex_key(5 * p + 8), Ok(Some(expected)));
        assert_eq!(task.shared_futex_key(7 * p + 8), Ok(None));
        assert_eq!(
            task.shared_futex_key(9 * p),
            Err(MemoryError::Unmapped(9 * p))
        );
    }

    #[test]
    fn task_pins_follow_anonymous_bytes_through_fork_and_replacement() {
        let mut mem = Memory::unprojected(16 * PAGE_SIZE as usize);
        mem.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        let mut task = mem.task_memory().unwrap();
        task.write(0x1ffe, b"abcd").unwrap();
        let pin = task.pin_buffer_rw(0x1ffe, 4).unwrap().unwrap();
        drop(task);
        let child = mem.try_fork().unwrap();
        pin.write(0, b"efgh").unwrap();
        assert_eq!(child.read_array::<4>(0x1ffe).unwrap(), *b"abcd");
        assert_eq!(mem.read_array::<4>(0x1ffe).unwrap(), *b"efgh");
        mem.unmap(0x1000, 2 * PAGE_SIZE).unwrap();
        mem.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        pin.write(0, b"last").unwrap();
        assert_eq!(mem.read_array::<4>(0x1ffe).unwrap(), [0; 4]);
        drop(mem);
        assert_eq!(pin.read(0, 4).unwrap(), b"last");
    }
}
