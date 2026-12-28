// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware aliases retain the same region, atomic and dirty-byte protocol.
use super::*;
use crate::hardware::WriteGrant;

impl Frame {
    // Private copies, including COW of an imported mapping, no longer
    // publish to the provider. Shared mappings need the real allocation.
    fn can_export(&self) -> bool {
        self.direct || !self.target.shared()
    }
    fn private_storage(&self) -> bool {
        self.direct && !self.target.shared()
    }
}

/// Borrow a software frame for deferred, immutable or indirect storage.
/// An original resident keeps its actual owner even through a fork.
enum HardwarePage<'a> {
    Materialized(&'a Frame),
    Resident(crate::anonymous::Physical),
}
impl HardwarePage<'_> {
    fn charge(&self) -> &Charge {
        match self {
            Self::Materialized(frame) => &frame.charge,
            Self::Resident(page) => page.charge(),
        }
    }
    fn mutable(&self) -> Option<&Arc<SharedPage>> {
        match self {
            Self::Materialized(frame) => frame.bytes.mutable(),
            Self::Resident(page) => Some(&page.bytes),
        }
    }
    fn permissions(&self) -> Permissions {
        match self {
            Self::Materialized(frame) => frame.permissions,
            Self::Resident(page) => page.permissions,
        }
    }
    fn writable(&self) -> bool {
        match self {
            Self::Materialized(frame) => {
                frame.permissions.write && frame.charge.write_ready() && frame.admits_write()
            }
            Self::Resident(page) => page.writable(),
        }
    }
    fn describe(&self, writable: bool) -> HardwarePageInfo {
        match self {
            Self::Materialized(frame) => View::describe_hardware(frame, writable),
            Self::Resident(page) => page.describe(writable),
        }
    }
    fn token(&self, view: &View) -> Result<crate::HardwareWriteFrame, MemoryError> {
        match self {
            Self::Materialized(frame) => view.write_token(frame),
            Self::Resident(page) => page.token(view.mm()),
        }
    }
    fn grant(&self, view: &View) -> Result<crate::HardwareWriteFrame, MemoryError> {
        let token = self.token(view)?;
        let observer = matches!(self, Self::Materialized(_)).then_some(&*view.snapshot.dirty_pages);
        token.mark(view.mm(), observer)?;
        Ok(token)
    }
    fn admit(
        &self,
        view: &View,
        owner: Arc<dyn crate::HardwareStorage>,
        access: Access,
    ) -> Result<HardwareAdmission, MemoryError> {
        let frame = match self {
            Self::Materialized(frame) => frame,
            Self::Resident(page) => return page.admit(view.mm(), owner, access),
        };
        // Speculative translations may not acquire a shared write grant.
        let writable = self.writable() && (access == Access::Write || frame.private_storage());
        Ok(HardwareAdmission {
            owner,
            info: self.describe(writable),
            write: writable.then(|| self.grant(view)).transpose()?,
        })
    }
    fn retained(&self) -> Option<(Arc<dyn crate::HardwareStorage>, HardwarePageInfo)> {
        if !self.charge().resident() {
            return None;
        }
        let page = match self {
            Self::Materialized(frame) if frame.error.is_none() && frame.can_export() => frame
                .bytes
                .mutable()
                .or_else(|| frame.bytes.loaded.exported())?,
            Self::Materialized(_) => return None,
            Self::Resident(page) => &page.bytes,
        };
        Some((page.retained_hardware()?, self.describe(self.writable())))
    }
}

impl View {
    /// Only the JIT needs native RAM aliases in addition to software
    /// operands. This never grants exclusive ownership of an mm.
    pub fn enable_fastmem(&mut self) {
        if self.fastmem && self.operands.is_some() {
            return;
        }
        let switching = !self.fastmem;
        self.raw_enabled = false;
        self.private_mode = PrivateMode::Guarded;
        self.fastmem = true;
        self.operands
            .get_or_insert_with(|| translation::ActiveOperands::acquire(&self.snapshot));
        // A spare table can come from an interpreter loan in the same
        // snapshot. Clear after checkout, including on a cold transition.
        if switching {
            self.clear_tlb();
        }
        self.refresh_mappings();
    }

    /// Replaces only the VMA component of a persistent instruction
    /// proof. Keep the mm identity, byte and IC epochs, backing revision,
    /// code generation and all unobserved source checks.
    #[cfg(feature = "native-code")]
    pub fn fastmem_executable_revision(&self) -> u64 {
        self.snapshot.executable_revision
    }

    /// Checked instruction stores by this worker only. The registry epoch
    /// also sees concurrent writers in other address spaces.
    #[cfg(feature = "native-code")]
    pub fn fastmem_code_stores(&self) -> u64 {
        self.code_stores.get()
    }

    pub fn fastmem_write_round(&self) -> u64 {
        self.snapshot.dirty_pages.grant_round()
    }
    pub(super) fn cached_hardware_frame(&self, address: u64) -> Option<&Frame> {
        if !self.fastmem {
            return None;
        }
        let entry = self.operands.as_ref()?.entry(address).get();
        entry
            .matches(address, Translation::VALID)
            .then(|| self.snapshot.frame_token(entry.frame))
    }
    pub(super) fn remember_hardware_frame(&self, address: u64, frame: &Frame) {
        if !self.fastmem || self.operands.is_none() {
            return;
        }
        let permissions = frame.permissions.admitted(frame.admits_write());
        let mut entry = Translation::new(address, frame, permissions, false, 0);
        if frame.charge.write_ready() {
            entry.tag |= Translation::RESIDENT;
        }
        // Same frozen-snapshot ownership and permission bits as frame_slow.
        // Dynamic residency, code and backing versions are read from Frame.
        self.install_translation(entry);
    }
    /// Existing hardware bytes only: no source load, RAM allocation, quota charge
    /// or byte borrow. A fresh executor may prepare metadata for retained pages.
    /// The result preserves this View's permission/EOF model.
    pub fn retained_hardware_page(
        &self,
        address: u64,
    ) -> Option<(Arc<dyn crate::HardwareStorage>, HardwarePageInfo)> {
        if !self.fastmem {
            return None;
        }
        let frame = if let Some(frame) = self.cached_hardware_frame(address) {
            frame
        } else if let Some(frame) = self.snapshot.explicit(address) {
            frame
        } else {
            let page = self.snapshot.anonymous.retained(self.mm(), address)?;
            return HardwarePage::Resident(page).retained();
        };
        let retained = HardwarePage::Materialized(frame).retained()?;
        self.remember_hardware_frame(address, frame);
        Some(retained)
    }
    pub fn hardware_write_frame(
        &self,
        address: u64,
    ) -> Result<crate::HardwareWriteFrame, MemoryError> {
        let page = self.hardware_access(address, Access::Write)?;
        if !page.charge().write_ready() {
            return Err(MemoryError::InvalidRange);
        }
        page.token(self)
    }
    fn write_token(&self, frame: &Frame) -> Result<crate::HardwareWriteFrame, MemoryError> {
        let bytes = frame.bytes.mutable();
        let grant = match &frame.target {
            WriteTarget::Denied(error) => return Err(error.clone()),
            WriteTarget::Shared(source) if frame.direct && !frame.permissions.execute => {
                // Only a real grant consults the original provider. Shared
                // ownership is still protected by the mapping read permit.
                let provider = source.upgrade().ok_or(MemoryError::InvalidRange)?;
                WriteGrant::shared(
                    &*provider,
                    bytes,
                    frame.bytes.executable.load(Ordering::Relaxed),
                    frame.write_source(),
                )
            }
            _ if frame.private_storage() => WriteGrant::Private,
            // Protected code and indirect copy buffers need per-page publication.
            _ => WriteGrant::Exact(
                frame
                    .permissions
                    .execute
                    .then(|| frame.bytes.code_epoch.clone()),
                frame.write_source(),
            ),
        };
        crate::HardwareWriteFrame::issue(
            self.mm(),
            frame.base,
            frame.root_frame,
            &frame.charge,
            bytes,
            frame.bytes.identity,
            grant,
        )
    }
    fn checked_hardware_write_frame(
        &self,
        token: &crate::HardwareWriteFrame,
    ) -> Result<Option<&Frame>, MemoryError> {
        if token.vm != self.mm().identity {
            return Err(MemoryError::InvalidRange);
        }
        if token.root == usize::MAX {
            // A retired token must not instantiate a new resident at a
            // reused address or propagate a dirty bit to a different owner.
            self.snapshot
                .anonymous
                .validate_write(self.mm(), token.base, token.storage)?;
            return Ok(None);
        }
        let frame = if let Some(frame) = self.cached_hardware_frame(token.base) {
            frame
        } else {
            self.snapshot
                .frames
                .get(token.root)
                .ok_or(MemoryError::InvalidRange)?
        };
        if !token.matches(&frame.charge)
            || token.base != frame.base
            || token.storage
                != frame
                    .bytes
                    .mutable()
                    .map_or(frame.bytes.identity, |bytes| bytes.identity)
            || token.root != frame.root_frame
            || !frame.permissions.write
            || !frame.admits_write()
        {
            return Err(MemoryError::InvalidRange);
        }
        if let Some(error) = &frame.error {
            return Err(error.clone());
        }
        match &token.grant {
            WriteGrant::Versioned(writers, _) => {
                let bytes = frame.bytes.mutable().ok_or(MemoryError::InvalidRange)?;
                if !frame.direct
                    || frame.permissions.execute
                    || frame.bytes.executable.load(Ordering::Relaxed)
                    || bytes.observed_code()
                    || bytes.has_external_revision()
                    || !matches!(&frame.target, WriteTarget::Shared(source) if source.strong_count() != 0)
                    || !bytes
                        .hardware_writers
                        .get()
                        .is_some_and(|current| Arc::ptr_eq(current, writers))
                {
                    return Err(MemoryError::InvalidRange);
                }
            }
            _ => {
                // Recheck the current publication destination before touching
                // an external epoch or marking an executable page dirty.
                if !self.write_token(frame)?.grant.same(&token.grant) {
                    return Err(MemoryError::InvalidRange);
                }
            }
        }
        Ok(Some(frame))
    }
    pub fn mark_hardware_frame_write(
        &self,
        token: crate::HardwareWriteFrame,
    ) -> Result<(), MemoryError> {
        match self.checked_hardware_write_frame(&token)? {
            None => self.mm().mark_private_writes(),
            Some(_) => token.mark(self.mm(), Some(&self.snapshot.dirty_pages))?,
        }
        Ok(())
    }
    fn hardware_access(
        &self,
        address: u64,
        access: Access,
    ) -> Result<HardwarePage<'_>, MemoryError> {
        self.frame(address, access).map(HardwarePage::Materialized)
    }

    fn original_hardware_page(
        &self,
        root: &crate::RootRead<'_>,
        address: u64,
        access: Option<Access>,
    ) -> Result<HardwarePage<'_>, MemoryError> {
        use crate::anonymous::FaultPage;
        match root.fault_page(address, access)? {
            Some(FaultPage::Sparse(page)) => Ok(HardwarePage::Resident(page)),
            Some(FaultPage::Explicit(slot, index)) => {
                if !Arc::ptr_eq(self.snapshot.anonymous.index(), &index) {
                    return Err(MemoryError::InvalidRange);
                }
                let base = address & !(PAGE_SIZE - 1);
                if let Some(page) = index.fault_slot(self.mm(), slot, address, access)? {
                    return Ok(HardwarePage::Resident(page));
                }
                // Deferred, immutable and indirect sources still need activation.
                self.snapshot
                    .frames
                    .get(slot)
                    .filter(|frame| frame.base == base)
                    .map(HardwarePage::Materialized)
                    .ok_or(MemoryError::InvalidRange)
            }
            None if access.is_some() => Err(self.missing_access(address)),
            None => Err(MemoryError::Unmapped(address)),
        }
    }

    pub fn hardware_page_info(&self, address: u64) -> Result<HardwarePageInfo, MemoryError> {
        if !address.is_multiple_of(PAGE_SIZE) {
            return Err(MemoryError::InvalidRange);
        }
        let page = if let Some(frame) = self.cached_hardware_frame(address) {
            HardwarePage::Materialized(frame)
        } else {
            let root = self.mm().read_root().map_err(|wait| wait.fault(address))?;
            self.original_hardware_page(&root, address, None)?
        };
        if let HardwarePage::Materialized(frame) = &page {
            if let Some(error) = &frame.error {
                return Err(error.clone());
            }
            if !frame.can_export() {
                return Err(MemoryError::BackingIo(95));
            }
            self.remember_hardware_frame(address, frame);
        }
        Ok(page.describe(page.writable()))
    }
    fn describe_hardware(frame: &Frame, writable: bool) -> HardwarePageInfo {
        HardwarePageInfo {
            permissions: frame.permissions,
            storage_id: if frame.target.fork().is_some() {
                frame
                    .bytes
                    .loaded
                    .get()
                    .map_or(frame.bytes.identity, |p| p.identity)
            } else {
                frame.bytes.identity
            },
            instruction_revision: if frame.permissions.execute {
                (frame.code_revision, frame.bytes.instruction_revision())
            } else {
                (0, 0)
            },
            backing_version: frame.backing_version.load(Ordering::Relaxed),
            exclusive: frame
                .bytes
                .mutable()
                .is_some_and(|page| page.has_hardware_reservations()),
            writable,
        }
    }
    pub fn mark_hardware_write(&self, address: u64) -> Result<(), MemoryError> {
        self.hardware_access(address, Access::Write)?.grant(self)?;
        Ok(())
    }
    /// Export one admitted page from the same storage used by CPU/native/VFS.
    ///
    /// # Safety
    /// Every execution View of this VM uses hardware mode; coordinator mapping
    /// mutation and unpublished byte aliases are excluded until all Views join.
    /// PinnedBuffer actors retain this same SharedPage and its region/hardware gate.
    pub unsafe fn export_hardware_page(
        &self,
        address: u64,
        access: Access,
        allocate: impl FnOnce(Option<&[u8]>) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
    ) -> Result<(Arc<dyn crate::HardwareStorage>, HardwarePageInfo), MemoryError> {
        // SAFETY: inherited frozen-view contract; legacy callers refuse external imports.
        unsafe {
            self.export_hardware_page_with_mapping(address, access, allocate, |_| {
                Err(MemoryError::BackingIo(95))
            })
        }
    }
    /// Import stable file mappings without losing external display aliases.
    ///
    /// # Safety
    /// Same frozen-view contract as export_hardware_page; the importer retains
    /// and aliases the supplied allocation through the HardwareStorage gate.
    pub unsafe fn export_hardware_page_with_mapping(
        &self,
        address: u64,
        access: Access,
        allocate: impl FnOnce(Option<&[u8]>) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
        import: impl FnOnce(
            crate::SharedMapping,
        ) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
    ) -> Result<(Arc<dyn crate::HardwareStorage>, HardwarePageInfo), MemoryError> {
        if !address.is_multiple_of(PAGE_SIZE) {
            return Err(MemoryError::InvalidRange);
        }
        // SAFETY: inherited frozen-view and import contract.
        let admission = unsafe { self.admit_hardware_page(address, access, allocate, import) }?;
        Ok((admission.owner, admission.info))
    }
}

impl View {
    /// Resolve the actual fault byte once. The caller already normalized the
    /// ISA address. Keep the original offset for permission and source faults.
    ///
    /// # Safety
    /// As for export_hardware_page_with_mapping. The caller holds the mapping
    /// read scope and serializes leaf installation with competing faults.
    pub unsafe fn admit_hardware_page(
        &self,
        address: u64,
        access: Access,
        allocate: impl FnOnce(Option<&[u8]>) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
        import: impl FnOnce(
            crate::SharedMapping,
        ) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
    ) -> Result<HardwareAdmission, MemoryError> {
        let source = self.admission_source(address, access)?;
        // SAFETY: inherited hardware admission and storage contract.
        unsafe { self.export_admitted(source, address, access, allocate, import) }
    }

    /// ELF images may place read-only tables in an RX segment. Preserve
    /// current and future byte observers across cold data scans. A hot table or a race
    /// with a new observer uses the normal instruction-proof withdrawal
    /// protocol. Never alias writable code.
    ///
    /// # Safety
    /// Same mapping and storage requirements as `admit_hardware_page`.
    #[cfg(feature = "native-code")]
    pub unsafe fn admit_fastmem_data(
        &self,
        address: u64,
        access: Access,
        allocate: impl FnOnce(Option<&[u8]>) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
        import: impl FnOnce(
            crate::SharedMapping,
        ) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
    ) -> Result<Option<HardwareAdmission>, MemoryError> {
        let source = self.admission_source(address, access)?;
        let permissions = source.permissions();
        if permissions.execute
            && (permissions != Permissions::RX
                || access != Access::Read
                || match &source {
                    // A constant has a separate, immutable instruction identity.
                    HardwarePage::Materialized(frame) if frame.bytes.constant.is_some() => false,
                    // A deferred source gets its first read through load_frame on
                    // the checked path. It has no page to count lookups on yet.
                    _ => source
                        .mutable()
                        .is_none_or(|page| page.defer_executable_data()),
                })
        {
            return Ok(None);
        }
        // SAFETY: inherited hardware admission and storage contract.
        unsafe { self.export_admitted(source, address, access, allocate, import) }.map(Some)
    }

    // Small ordinary CPU operands may use the current grant directly. A
    // software exclusive, ordered operation, translation or host loan still
    // requires the normal Frame and permanently withdraws that grant.
    #[inline]
    pub(super) fn fastmem_operand<T>(
        &self,
        address: u64,
        len: usize,
        access: impl FnOnce(*mut u8) -> T,
    ) -> Option<T> {
        #[cfg(all(
            feature = "native-code",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        if self.fastmem && (1..=64).contains(&len) {
            let base = address & !(PAGE_SIZE - 1);
            let entry = self.operands.as_ref()?.entry(base).get();
            if entry.matches(base, Translation::VALID) || self.snapshot.explicit(base).is_some() {
                return None;
            }
            let mm = self.mm();
            let _permit = mm.read_root().ok()?;
            let index = self.snapshot.anonymous.index();
            if mm.userfaults_active()
                || !mm
                    .mappings
                    .with(|m| m.as_ref().is_some_and(|r| Arc::ptr_eq(r, index)))
            {
                return None;
            }
            let (offset, run) = index
                .inspect_fastmem_range(address, len, |offset, _, run| (offset, run.clone()))?;
            return run.operand(offset, len, access);
        }
        let _ = (address, len, access);
        None
    }

    /// Check an existing write grant during mapping reconciliation. An
    /// active grant has no per-page owners, so avoid a hardware page lookup.
    #[cfg(all(
        feature = "native-code",
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    ))]
    pub fn retains_fastmem_block(&self, base: u64, block: &crate::FastmemBlock) -> bool {
        let index = self.snapshot.anonymous.index();
        self.fastmem
            && block.active()
            && !self.mm().userfaults_active()
            && self
                .mm()
                .mappings
                .with(|r| r.as_ref().is_some_and(|m| Arc::ptr_eq(m, index)))
            && index.retains_fastmem_block(base, block)
    }

    /// Install one contiguous grant for a sequential anonymous write. A
    /// refusal is retryable through normal per-page admission.
    ///
    /// # Safety
    /// The caller holds the original mm mapping read scope and exclusively
    /// owns the fresh, inaccessible reservation interval at arena + request.
    /// It must retire the handle before reusing the interval or the arena.
    #[cfg(all(
        feature = "native-code",
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    ))]
    pub unsafe fn admit_fastmem_block(
        &self,
        fault: u64,
        request: core::ops::Range<u64>,
        arena: usize,
        allocator: &mut crate::FastmemAllocator,
    ) -> Option<(u64, crate::FastmemBlock)> {
        if !self.fastmem
            || crate::host_mapping_granule() != PAGE_SIZE as usize
            || self.mm().userfaults_active()
            || !request.start.is_multiple_of(PAGE_SIZE)
            || !request.end.is_multiple_of(PAGE_SIZE)
            || !request.contains(&fault)
            || (request.start != fault && request.end - PAGE_SIZE != fault)
        {
            return None;
        }
        let index = self.snapshot.anonymous.index();
        if !self
            .mm()
            .mappings
            .with(|r| r.as_ref().is_some_and(|m| Arc::ptr_eq(m, index)))
        {
            return None;
        }
        let grant = index.fastmem_block(fault, request, allocator, |base, run| {
            self.mm().mark_private_writes();
            // SAFETY: the mm now owns and has paid for the complete subset.
            // A concurrent individual transfer permanently disarms this bind.
            unsafe { run.bind(arena + base as usize) }
        })?;
        crate::fault_accounting::fault(false);
        Some(grant)
    }

    fn admission_source(
        &self,
        address: u64,
        access: Access,
    ) -> Result<HardwarePage<'_>, MemoryError> {
        assert!(self.fastmem);
        if !self.mm().mappings.with(|root| {
            root.as_ref()
                .is_some_and(|r| Arc::ptr_eq(r, self.snapshot.anonymous.index()))
        }) {
            return Err(MemoryError::InvalidRange);
        }
        Memory::end(address, 1)?;
        self.hardware_access(address, access)
    }
    unsafe fn export_admitted(
        &self,
        source: HardwarePage<'_>,
        address: u64,
        access: Access,
        allocate: impl FnOnce(Option<&[u8]>) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
        import: impl FnOnce(
            crate::SharedMapping,
        ) -> Result<Arc<dyn crate::HardwareStorage>, MemoryError>,
    ) -> Result<HardwareAdmission, MemoryError> {
        let frame = match &source {
            HardwarePage::Resident(page) => {
                // SAFETY: same read scope and storage contract.
                return unsafe { page.export(self.mm(), access, allocate, import) };
            }
            HardwarePage::Materialized(frame) => frame,
        };
        // Resolve deferred provider bytes even if the charge survived.
        self.load_frame(frame, address)?;
        let charge = &frame.charge;
        charge.admit_access(access)?;
        if !frame.can_export() {
            return Err(MemoryError::BackingIo(95));
        }
        let page = frame.bytes.mutable().unwrap_or_else(|| {
            let Loaded::Constant(export) = &frame.bytes.loaded else {
                unreachable!()
            };
            export.get_or_publish(|| {
                Arc::new(SharedPage::new(
                    frame.bytes.constant.as_ref().expect("constant frame")[..]
                        .try_into()
                        .unwrap(),
                ))
            })
        });
        let withdraw_code_proof = source.permissions().execute
            && source
                .mutable()
                .is_some_and(|page| page.owns_private_storage());
        // SAFETY: inherited storage and leaf installation contract.
        let storage = unsafe {
            self.mm()
                .export_storage(page, charge, withdraw_code_proof, allocate, import)
        }?;
        source.admit(self, storage, access)
    }
}
