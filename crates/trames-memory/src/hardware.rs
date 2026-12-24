// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold hardware-MMU binding. Virtual mappings, quotas and backing semantics
//! stay in Memory; an executor only retains physical storage for its mappings.
use super::*;
use crate::residency::WriteSource;
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicU64, Ordering};
use trames_execution::memory::dirty::DirtyPages;

/// One resolved fault. Publish write membership before exposing the new leaf.
pub struct HardwareAdmission {
    pub owner: Arc<dyn HardwareStorage>,
    pub info: HardwarePageInfo,
    pub write: Option<HardwareWriteFrame>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HardwareActors {
    Unverified,
    #[cfg(any(test, target_os = "none"))]
    Verified,
}

/// Per-task stack policy and the hardware execution epoch. This borrows
/// the original mm; it carries no mapping index or translation cache.
pub struct HardwareFault<'a> {
    pub(super) mm: &'a Mm,
    pub(super) stack_limits: Option<&'a Arc<regions::MemoryPolicy>>,
    pub(super) actors: HardwareActors,
    pub(super) dirty_tracking: bool,
}
impl<'a> HardwareFault<'a> {
    /// An unverified actor can fault normally but cannot claim sole custody.
    pub fn new(mm: &'a Mm, stack_limits: Option<&'a Arc<regions::MemoryPolicy>>) -> Self {
        Self {
            mm,
            stack_limits,
            actors: HardwareActors::Unverified,
            dirty_tracking: false,
        }
    }
    /// The installing backend harvests dirty bits before removing PTEs.
    pub fn with_dirty_tracking(mut self, enabled: bool) -> Self {
        self.dirty_tracking = enabled;
        self
    }
    pub fn mm(&self) -> &'a Mm {
        self.mm
    }
}

#[cfg(not(target_os = "none"))]
impl HardwareFault<'_> {
    // A fault can reach this point only after the original charge admitted a
    // private write. Never turn a provider wait, EOF or protection fault into
    // a retry. Revalidate the mapping and charge after releasing its shard.
    pub(super) fn complete_hosted_fork(
        &self,
        fault: &crate::PageFault,
        sole: impl FnOnce() -> bool,
        allocate: impl FnOnce(&[u8]) -> Result<Arc<dyn HardwareStorage>, MemoryError>,
    ) -> Result<bool, MemoryError> {
        use crate::anonymous::{FaultPage, PhysicalSource};
        let crate::page_fault::Demand::Fork(identity) = &fault.wait.mapping else {
            return Ok(false);
        };
        let mm = self.mm();
        let Some(state) = mm
            .state
            .as_ref()
            .filter(|s| s.concurrent_mappings() && !s.software_mappings())
        else {
            return Ok(false);
        };
        let address = fault.address;
        if mm.userfault_range(address, address.saturating_add(1)) {
            return Ok(false);
        }
        let root = mm.hosted_root();
        let mut page = match root.fault_page(address, Some(Access::Write))? {
            Some(FaultPage::Sparse(page)) => page,
            Some(FaultPage::Explicit(slot, index)) => {
                let Some(PhysicalSource::Ready(page)) =
                    index.resolve_slot(mm, slot, address, None)?
                else {
                    return Ok(false);
                };
                page
            }
            None => return Ok(false),
        };
        if !page.permissions.write
            || page.permissions.execute
            || !core::ptr::addr_eq(Arc::as_ptr(page.charge()), identity.as_ptr())
            || !page.charge().write_ready()
        {
            return Ok(false);
        }
        let mut generation = 0;
        let result = root
            .try_exclusive(|| {
                if !sole() {
                    return Ok(false);
                }
                if !page.fork_shared && !page.awaiting_fork() && !page.borrowed_file() {
                    return Ok(page.writable());
                }
                // A native extent is no longer eligible for block installation
                // after fork. Only split its already materialized subpage.
                if page.fork_shared
                    && page.slot() == usize::MAX
                    && !page.can_split
                    && root
                        .hardware_block_range(page.base & !(HARDWARE_MAPPING_CHUNK_SIZE - 1))
                        .is_some()
                {
                    return Ok(false);
                }
                let revoke = state.invalidate_mappings(core::slice::from_ref(
                    &(page.base..page.base + PAGE_SIZE),
                ))?;
                generation = revoke.generation;
                if revoke.wait.is_some() {
                    return Ok(false);
                }
                if page.borrowed_file() {
                    page.split_file(mm)?;
                } else if page.fork_shared && page.charge().exported_origin(&page.bytes) {
                    // A previous read retained its immutable allocation.
                    // Keep that export untouched, even on allocation failure.
                    let owner = allocate(&page.bytes.snapshot())?;
                    let candidate = crate::fork::try_arc(SharedPage::from_hardware(owner))?;
                    return Ok(page
                        .charge()
                        .adopt_origin(mm, page.slot(), Some(&page.bytes), candidate)?
                        .is_some());
                } else if page.fork_shared {
                    root.copy_private(
                        &mut page,
                        address,
                        |source| {
                            let storage = allocate(source)?;
                            let bytes = crate::fork::try_arc(SharedPage::from_hardware(storage))?;
                            Ok(((), bytes))
                        },
                        |_| {},
                    )?;
                } else {
                    page.charge()
                        .fork_storage()?
                        .get_or_publish(|| page.bytes.clone());
                }
                Ok(page.writable())
            })
            .unwrap_or(Ok(false));
        drop(root);
        // Even allocation failure after withdrawal owes a TLB barrier.
        if generation != 0 {
            state.complete_mapping_edit(generation)?;
        }
        if matches!(result, Ok(true)) {
            fault.wait.finish();
        }
        result
    }
}

impl Charge {
    pub(super) fn adopt_origin(
        &self,
        mm: &Mm,
        slot: usize,
        previous: Option<&Arc<SharedPage>>,
        candidate: Arc<SharedPage>,
    ) -> Result<Option<Arc<SharedPage>>, MemoryError> {
        let journal = mm
            .writes
            .load()
            .filter(|j| slot / 64 < j.word_count())
            .ok_or(MemoryError::InvalidRange)?;
        let Some(winner) = self.split_origin(previous, candidate) else {
            return Ok(None);
        };
        winner.dirty.store(u64::MAX, Ordering::Relaxed);
        journal.mark(slot, false);
        Ok(Some(winner))
    }
    pub(super) fn admit_access(&self, access: Access) -> Result<(), MemoryError> {
        if access == Access::Write {
            self.ensure_write()
        } else {
            self.ensure()
        }
    }
}

impl Mm {
    // Only for a root reader or the synchronized publication of an
    // existing hardware grant. No fault, allocation or writable install.
    fn retained(&self, base: u64) -> Option<crate::anonymous::Physical> {
        if !base.is_multiple_of(PAGE_SIZE) {
            return None;
        }
        let index = self.mappings.load()?;
        if let Some(&slot) = index.pages.get(&base) {
            let page = index.fault_slot(self, slot, base, None).ok()??;
            page.charge().resident().then_some(page)
        } else {
            let range = index.lookup(base)?;
            if range.template.page.backing.is_some() {
                crate::anonymous::Physical::file_resident(self, base, &range)
                    .filter(|p| p.charge().resident())
            } else {
                crate::anonymous::Physical::existing(base, &range)
            }
        }
    }

    fn retained_writer(&self, base: u64) -> Result<HardwareWriteFrame, MemoryError> {
        let page = self.retained(base).ok_or(MemoryError::InvalidRange)?;
        if !page.writable() {
            // Preserve the device's Linux error on an explicitly denied
            // write. A read-only file loan has no grant to rebind.
            if let Some((_, provider, crate::anonymous::FileAccess::Denied)) = page.provider() {
                if let Some(error) = provider.write_fault(base) {
                    return Err(error);
                }
            }
            return Err(MemoryError::InvalidRange);
        }
        page.token(self)
    }

    /// Transfer bytes to the hardware storage owner. A first promotion
    /// accounts for the physical grant, including externally imported RAM.
    ///
    /// # Safety
    /// The caller covers installation by the mapping loan. Allocation and
    /// import obey SharedPage::export_hardware_with_mapping.
    pub(super) unsafe fn export_storage(
        &self,
        page: &SharedPage,
        charge: &Charge,
        withdraw_code_proof: bool,
        allocate: impl FnOnce(Option<&[u8]>) -> Result<Arc<dyn HardwareStorage>, MemoryError>,
        import: impl FnOnce(SharedMapping) -> Result<Arc<dyn HardwareStorage>, MemoryError>,
    ) -> Result<Arc<dyn HardwareStorage>, MemoryError> {
        // SAFETY: the installer owns the mapping read scope until PTE
        // publication. The original SharedPage guards every byte actor.
        let storage = if self.hardware_ranges_enabled() {
            unsafe {
                page.export_hardware_with_mapping(
                    |bytes| {
                        charge.promote_native()?;
                        allocate(bytes)
                    },
                    |mapping| {
                        charge.promote_native()?;
                        import(mapping)
                    },
                )
            }?
        } else {
            unsafe { page.export_hardware_with_mapping(allocate, import) }?
        };
        if withdraw_code_proof {
            // HardwareStorage permits host borrows outside the page's ordinary
            // byte observer. Withdraw the old VM-wide instruction proof once;
            // the JIT then checks this unobserved source without rescanning
            // unrelated proven pages on later returns.
            self.ic_epoch.fetch_add(1, Ordering::Release);
        }
        Ok(storage)
    }
}

impl Page {
    // Only original PageBytes owners count for COW. An immutable owner
    // can transfer its existing allocation if the last sibling just left.
    pub(super) fn physical_bytes(
        &mut self,
        defer_cow: bool,
        place: impl FnOnce(PageBytes, bool) -> Arc<SharedPage>,
    ) -> (Arc<SharedPage>, u64) {
        if let Some(shared) = self
            .bytes
            .shared()
            .filter(|_| defer_cow || Arc::strong_count(&self.bytes) == 1 || !self.permissions.write)
        {
            return (shared.clone(), 0);
        }
        let mut copied = 0;
        let old = core::mem::replace(&mut self.bytes, Arc::new(PageBytes::Zero));
        let owned = Arc::try_unwrap(old).unwrap_or_else(|old| {
            if !self.charge.retains_contents() {
                return PageBytes::Zero;
            }
            if !old.is_zero() {
                copied = PAGE_SIZE;
            }
            (*old).clone()
        });
        let resident_zero = owned.is_zero() && self.charge.resident();
        let shared = place(owned, resident_zero);
        self.bytes = Arc::new(PageBytes::Concurrent(shared.clone()));
        (shared, copied)
    }
}

impl crate::anonymous::Physical {
    pub(super) fn describe(&self, writable: bool) -> HardwarePageInfo {
        let bytes = &self.bytes;
        HardwarePageInfo {
            permissions: self.permissions,
            storage_id: bytes.identity,
            instruction_revision: if self.permissions.execute {
                (self.code_revision, bytes.revision())
            } else {
                (0, 0)
            },
            backing_version: self.provider().map_or(0, |(_, p, _)| p.version()),
            exclusive: bytes.has_hardware_reservations(),
            writable,
        }
    }
    pub(super) fn token(&self, mm: &Mm) -> Result<HardwareWriteFrame, MemoryError> {
        if let Some((charge, provider, access)) = self.provider() {
            use crate::anonymous::FileAccess;
            let source = match access {
                FileAccess::Denied | FileAccess::Borrowed => return Err(MemoryError::InvalidRange),
                FileAccess::Private => Some(WriteSource::Split),
                FileAccess::Deferred => Some(WriteSource::Deferred),
                FileAccess::Shared => None,
            };
            let grant = if self.permissions.execute {
                let observer = mm
                    .mappings
                    .with(|m| m.as_ref().and_then(|m| m.code.clone()));
                WriteGrant::Exact(observer, source)
            } else if matches!(access, FileAccess::Private) {
                WriteGrant::Exact(None, source)
            } else {
                WriteGrant::shared(provider, Some(&self.bytes), false, source)
            };
            let mut frame = HardwareWriteFrame::issue(
                mm,
                self.base,
                self.slot(),
                charge,
                Some(&self.bytes),
                self.bytes.identity,
                grant,
            )?;
            frame.direct = self.direct_write().cloned();
            return Ok(frame);
        }
        Ok(HardwareWriteFrame {
            vm: mm.identity,
            base: self.base,
            root: self.slot(),
            storage: self.bytes.identity,
            binding: Weak::new(),
            issued: 0,
            physical: Weak::new(),
            direct: None,
            grant: WriteGrant::Private,
        })
    }
    pub(super) fn check_write(
        &self,
        mm: &Mm,
        address: u64,
        access: Access,
        actors: HardwareActors,
    ) -> Result<(), MemoryError> {
        if access != Access::Write {
            return Ok(());
        }
        if self.borrowed_file() {
            self.charge().ensure_write()?;
            return Err(mm.request_fork_write(address, self.charge()));
        }
        if self.fork_shared {
            if self.slot() != usize::MAX {
                // Keep the joined obligation visible even without a
                // software observer, including if the last sibling exits.
                self.charge().fork_storage()?;
            }
            self.charge().ensure_write()?;
            return Err(mm.request_fork_write(address, self.charge()));
        }
        if self.awaiting_fork() {
            // No sibling mm holds this page, but the same mm may still
            // have a guarded reader. Do not infer custody from refcounts.
            let link = self.charge().fork_storage()?;
            self.charge()
                .ensure_write()
                .map_err(|e| e.at_access(address))?;
            if actors == HardwareActors::Unverified
                || self.permissions.execute
                || mm.userfault_range(address, address.saturating_add(1))
            {
                return Err(mm.request_fork_write(address, self.charge()));
            }
            link.get_or_publish(|| self.bytes.clone());
        }
        Ok(())
    }
    pub(super) fn admit(
        &self,
        mm: &Mm,
        owner: Arc<dyn HardwareStorage>,
        access: Access,
    ) -> Result<HardwareAdmission, MemoryError> {
        // Only the direct, dirty-tracked path may grant shared writes
        // on read. An exact observer racing registration keeps its trap.
        let tracked_read = access == Access::Read && self.direct_write().is_some();
        let writable = self.writable()
            && (access == Access::Write || self.provider().is_none() || tracked_read);
        let info = self.describe(writable);
        let write = if writable {
            let token = self.token(mm)?;
            if tracked_read && !token.tracks_dirty() {
                return Ok(HardwareAdmission {
                    owner,
                    info: self.describe(false),
                    write: None,
                });
            }
            // A sparse versioned file lease has no slot to arm. Only a
            // successful installation can issue stores. The backend retains
            // its grant until dirty harvest or live withdrawal. An untracked
            // backend publishes on capture and on removal before capture.
            if token.direct.is_none() || token.writers().is_none() {
                token.mark(mm, None)?;
            }
            Some(token)
        } else {
            None
        };
        Ok(HardwareAdmission { owner, info, write })
    }
    /// # Safety
    /// Inherit the mm storage contract and retain the root through installation.
    pub(super) unsafe fn export(
        &self,
        mm: &Mm,
        access: Access,
        allocate: impl FnOnce(Option<&[u8]>) -> Result<Arc<dyn HardwareStorage>, MemoryError>,
        import: impl FnOnce(SharedMapping) -> Result<Arc<dyn HardwareStorage>, MemoryError>,
    ) -> Result<HardwareAdmission, MemoryError> {
        let charge = self.charge();
        charge.admit_access(access)?;
        let code = self.permissions.execute && self.bytes.owns_private_storage();
        // SAFETY: inherited read loan and storage contract.
        let storage = unsafe { mm.export_storage(&self.bytes, charge, code, allocate, import) }?;
        self.admit(mm, storage, access)
    }
}

impl RootRead<'_> {
    // Shared publication for a kernel byte loan and a hardware page fault.
    // Callers hold continuous exclusive installation custody and either
    // prove the old bytes never escaped or withdraw every live translation.
    pub(super) fn copy_private<T>(
        &self,
        page: &mut crate::anonymous::Physical,
        address: u64,
        copy: impl FnOnce(&[u8; PAGE_SIZE as usize]) -> Result<(T, Arc<SharedPage>), MemoryError>,
        withdraw: impl FnOnce(u64),
    ) -> Result<Option<T>, MemoryError> {
        let base = page.base;
        // Acquire the original slot's write destination before
        // charging. No error after the split may lose the new page.
        let slot = page.slot();
        let pending = if slot == usize::MAX {
            None
        } else {
            let journal = self
                .mm()
                .writes
                .load()
                .filter(|j| slot / 64 < j.word_count())
                .ok_or(MemoryError::InvalidRange)?;
            Some((page.charge().fork_storage()?, journal))
        };
        let (owner, split) = page
            .charge()
            .prepare_fork_storage(|| copy(&page.bytes.snapshot()))
            .map_err(|error| error.at_access(address))?;
        if let Some((winner, journal)) = pending {
            if winner.set(split.clone()).is_err() {
                // The last sibling went away during allocation. A
                // guarded software store has claimed the sole owner.
                page.bytes = winner.get().unwrap().clone();
                page.fork_shared = false;
                page.can_split = false;
                return Ok(None);
            }
            split.dirty.store(u64::MAX, Ordering::Relaxed);
            page.charge().hold_write(&split, WriteSource::Split);
            journal.mark(slot, false);
            withdraw(base);
        } else {
            page.split_range(split.clone(), || withdraw(base))?;
        }
        page.bytes = split;
        page.fork_shared = false;
        page.can_split = false;
        Ok(Some(owner))
    }

    pub(super) fn with_split_custody<T>(
        &self,
        actors: HardwareActors,
        copy: impl FnOnce() -> Result<Option<T>, MemoryError>,
    ) -> Result<Option<T>, MemoryError> {
        if actors == HardwareActors::Unverified {
            return Ok(None);
        }
        // No other CPU can install an old leaf or reenter a dormant root
        // between publication and withdrawal. A busy reader falls back to
        // the normal mm request before either accounting or allocation.
        self.try_exclusive(|| {
            if self
                .mm()
                .state
                .as_ref()
                .is_some_and(|state| !state.sole_hardware_user())
            {
                return Ok(None);
            }
            copy()
        })
        .unwrap_or(Ok(None))
    }
    pub(super) fn reached(
        &self,
        task: &HardwareFault<'_>,
        address: u64,
        access: Access,
    ) -> Result<crate::anonymous::PhysicalSource, MemoryError> {
        use crate::anonymous::{FaultPage, PhysicalSource};
        if !core::ptr::eq(task.mm, self.mm()) {
            return Err(MemoryError::InvalidRange);
        }
        match self.fault_page(address, Some(access))? {
            Some(FaultPage::Sparse(page)) => Ok(PhysicalSource::Ready(page)),
            Some(FaultPage::Explicit(slot, index)) => index
                .resolve_slot(self.mm(), slot, address, Some(access))?
                .ok_or(MemoryError::InvalidRange),
            None => Err(match task.stack_limits {
                Some(limits) => self.mm().stack_fault(address, limits),
                None => MemoryError::Unmapped(address),
            }),
        }
    }

    /// Inspect a reached executable word under one mapping loan. This is
    /// used for emulated instruction traps; an execute-only PTE suffices.
    /// The caller retains the root while matching the entire instruction.
    pub fn fetch_instruction(
        &self,
        task: &HardwareFault<'_>,
        address: u64,
    ) -> Result<u32, MemoryError> {
        use crate::anonymous::PhysicalSource;
        if !address.is_multiple_of(4) {
            return Err(MemoryError::Alignment(address));
        }
        Memory::end(address, 4)?;
        let offset = (address % PAGE_SIZE) as usize;
        let mut word = [0; 4];
        match self.reached(task, address, Access::Execute)? {
            PhysicalSource::Ready(page) => {
                if page
                    .provider()
                    .is_some_and(|(_, provider, _)| provider.charge_reads())
                {
                    page.charge().ensure()?;
                } else {
                    page.charge().read_anonymous()?;
                }
                page.bytes
                    .request_raw(offset, 4, address)?
                    .read_into(offset, &mut word);
            }
            PhysicalSource::Immutable(frozen) => {
                frozen.charge.read_anonymous()?;
                word.copy_from_slice(&frozen.origin[offset..offset + 4]);
            }
        }
        Ok(u32::from_le_bytes(word))
    }

    /// Resolve the actual byte and install its authorized physical storage.
    /// Neither a software projection nor a table lock is required to fault.
    ///
    /// # Safety
    /// Keep this reader through PTE installation on the faulting CPU.
    /// Register the returned write grant before making a writable leaf
    /// visible. Publish it on exit and harvest it before live withdrawal.
    /// The actor set must cover the same mm through withdrawal. Revoke old
    /// dormant aliases synchronously on split. Allocation and import obey
    /// SharedPage::export_hardware_with_mapping and stay live with the PTE.
    pub unsafe fn resolve_fault(
        &self,
        task: &HardwareFault<'_>,
        address: u64,
        access: Access,
        mut allocate: impl FnMut(Option<&[u8]>) -> Result<Arc<dyn HardwareStorage>, MemoryError>,
        import: impl FnOnce(SharedMapping) -> Result<Arc<dyn HardwareStorage>, MemoryError>,
        withdraw: impl FnOnce(u64),
    ) -> Result<HardwareAdmission, MemoryError> {
        use crate::anonymous::PhysicalSource;
        Memory::end(address, 1)?;
        let mut page = match self.reached(task, address, access)? {
            PhysicalSource::Ready(page) => page,
            PhysicalSource::Immutable(frozen) if access == Access::Write => {
                frozen.private(self.mm(), address, |bytes| {
                    let owner = allocate(Some(bytes))?;
                    crate::fork::try_arc(SharedPage::from_hardware(owner))
                })?
            }
            PhysicalSource::Immutable(frozen) => {
                // Copy this immutable origin directly to the final allocation,
                // without a second staging buffer or a speculative COW.
                frozen.charge.ensure().map_err(|e| e.at_access(address))?;
                let owner = allocate(Some(&frozen.origin[..]))?;
                let bytes = crate::fork::try_arc(SharedPage::from_hardware(owner))?;
                let winner = frozen.charge.publish_frozen(&frozen.origin, bytes)?;
                frozen.resident(winner)
            }
        };
        if task.dirty_tracking && access == Access::Read {
            page.track_read(self.mm());
        }
        // SAFETY: this read and the caller cover both the actual fault
        // and installation; no borrowed page escapes into a wait.
        unsafe {
            self.admit_resident(
                page,
                address,
                access,
                task.actors,
                allocate,
                import,
                withdraw,
            )
        }
    }

    /// Hosted backends rejoin for COW. They cannot revoke a dormant
    /// CPU's leaf synchronously and must never claim exclusive custody.
    ///
    /// # Safety
    /// As for [Self::resolve_fault], with no in-place split or withdrawal.
    #[cfg(not(target_os = "none"))]
    pub unsafe fn resolve_hosted(
        &self,
        task: &HardwareFault<'_>,
        address: u64,
        access: Access,
        allocate: impl FnMut(Option<&[u8]>) -> Result<Arc<dyn HardwareStorage>, MemoryError>,
        import: impl FnOnce(SharedMapping) -> Result<Arc<dyn HardwareStorage>, MemoryError>,
    ) -> Result<HardwareAdmission, MemoryError> {
        let task = HardwareFault::new(task.mm(), task.stack_limits);
        // SAFETY: the supplied unverified actor set always declines a split.
        unsafe { self.resolve_fault(&task, address, access, allocate, import, |_| unreachable!()) }
    }

    /// Install a resident directly from its original mapping.
    /// No software frame is created or retained for this fault.
    ///
    /// # Safety
    /// The physical reference must come from this read, for this access.
    /// A verified actor set covers the whole mm. Revoke dormant aliases
    /// synchronously on split and retain the loan until PTE publication.
    /// Allocation and import obey SharedPage::export_hardware_with_mapping.
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn admit_resident(
        &self,
        mut page: crate::anonymous::Physical,
        address: u64,
        access: Access,
        actors: HardwareActors,
        mut allocate: impl FnMut(Option<&[u8]>) -> Result<Arc<dyn HardwareStorage>, MemoryError>,
        import: impl FnOnce(SharedMapping) -> Result<Arc<dyn HardwareStorage>, MemoryError>,
        withdraw: impl FnOnce(u64),
    ) -> Result<HardwareAdmission, MemoryError> {
        if access == Access::Write
            && page.borrowed_file()
            && !self
                .mm()
                .userfault_range(address, address.saturating_add(1))
        {
            self.with_split_custody(actors, || {
                page.split_file(self.mm())?;
                withdraw(page.base);
                Ok(Some(()))
            })?;
        } else if page.can_split
            && !page.permissions.execute
            && !self
                .mm()
                .userfault_range(address, address.saturating_add(1))
        {
            let copied = self.with_split_custody(actors, || {
                self.copy_private(
                    &mut page,
                    address,
                    |source| {
                        let owner = allocate(Some(source))?;
                        let bytes = crate::fork::try_arc(SharedPage::from_hardware(owner.clone()))?;
                        Ok((owner, bytes))
                    },
                    withdraw,
                )
            })?;
            if let Some(owner) = copied {
                return page.admit(self.mm(), owner, access);
            }
        }
        // An unverified hardware installer may not turn a previously
        // shared leaf writable just because the last sibling disappeared.
        // A guarded kernel byte store never grants a writable PTE.
        if access == Access::Write
            && actors == HardwareActors::Unverified
            && page.provider().is_none()
            && page.slot() != usize::MAX
            && !page.fork_shared
            && page.charge().fork_charge_pending()
        {
            page.charge().fork_storage()?;
        }
        page.check_write(self.mm(), address, access, actors)?;
        // SAFETY: same mapping and admission contract.
        unsafe { page.export(self.mm(), access, allocate, import) }
    }
}

/// Publication schema identity. Dirty commits alone do not change it; replacing
/// or editing frame membership does. Contains no owner of guest RAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HardwarePublication(pub(crate) (u64, u64));
impl HardwarePublication {
    /// Immutable schema token for a backend's once-per-mm preparation check.
    /// This owns no Snapshot or guest storage and cannot extend their lifetime.
    pub fn identity(self) -> (u64, u64) {
        self.0
    }
}

/// One checked publication destination per writable hardware binding.
/// These variants are mutually exclusive, including after a remap.
#[derive(Clone, Debug)]
pub(crate) enum WriteGrant {
    Private,
    Exact(Option<Arc<AtomicU64>>, Option<WriteSource>),
    Versioned(
        Arc<crate::hardware_writes::PageWriters>,
        Option<WriteSource>,
    ),
    Allocation(Arc<core::sync::atomic::AtomicU64>),
}
impl WriteGrant {
    pub(super) fn shared(
        provider: &dyn PageBacking,
        bytes: Option<&Arc<SharedPage>>,
        observes_code: bool,
        source: Option<WriteSource>,
    ) -> Self {
        match provider.write_tracking() {
            WriteTracking::Allocation(epoch) => return Self::Allocation(epoch),
            WriteTracking::Exact => return Self::Exact(None, source),
            WriteTracking::File | WriteTracking::Ram => (),
        }
        match bytes {
            Some(page)
                if !observes_code && !page.observed_code() && !page.has_external_revision() =>
            {
                Self::Versioned(
                    page.hardware_writers
                        .get_or_publish(Default::default)
                        .clone(),
                    source,
                )
            }
            _ => Self::Exact(None, source),
        }
    }
    pub(crate) fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Private, Self::Private) => true,
            (Self::Exact(None, a), Self::Exact(None, b)) => a == b,
            (Self::Exact(Some(a), x), Self::Exact(Some(b), y)) => x == y && Arc::ptr_eq(a, b),
            (Self::Versioned(a, x), Self::Versioned(b, y)) => x == y && Arc::ptr_eq(a, b),
            (Self::Allocation(a), Self::Allocation(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// A checked metadata index. It owns no guest bytes and cannot pin physical RAM.
/// Reuse verifies VM, virtual/physical identity and current frame membership.
#[derive(Clone, Debug)]
pub struct HardwareWriteFrame {
    pub(crate) vm: u64,
    pub(crate) base: u64,
    pub(crate) root: usize,
    pub(crate) storage: u64,
    // One charge per materialized mapping, including distinct aliases of a
    // single physical allocation. A weak handle prevents address reuse of
    // the identity without holding RAM, quota, or the provider alive.
    pub(crate) binding: alloc::sync::Weak<Charge>,
    // A cursor into the actual edit history, including the COW boundary.
    // The dirty publication's slot membership can predate a fork.
    pub(crate) issued: u64,
    pub(crate) physical: Weak<SharedPage>,
    pub(crate) direct: Option<Arc<crate::writeback::FileWrite>>,
    pub(crate) grant: WriteGrant,
}
impl HardwareWriteFrame {
    pub(super) fn issue(
        mm: &Mm,
        base: u64,
        root: usize,
        charge: &Arc<Charge>,
        bytes: Option<&Arc<SharedPage>>,
        identity: u64,
        grant: WriteGrant,
    ) -> Result<Self, MemoryError> {
        let (issued, binding, physical) = if matches!(grant, WriteGrant::Private) {
            (0, Weak::new(), Weak::new())
        } else {
            (
                mm.hardware_generation(),
                Arc::downgrade(charge),
                Arc::downgrade(bytes.ok_or(MemoryError::InvalidRange)?),
            )
        };
        Ok(Self {
            vm: mm.identity,
            base,
            root,
            storage: bytes.map_or(identity, |page| page.identity),
            binding,
            physical,
            direct: None,
            issued,
            grant,
        })
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(crate) fn matches(&self, charge: &Arc<Charge>) -> bool {
        !self.needs_publication() || self.binding.as_ptr() == Arc::as_ptr(charge)
    }
    pub(super) fn same_destination(&self, other: &Self) -> bool {
        self.vm == other.vm
            && self.base == other.base
            && self.root == other.root
            && self.storage == other.storage
            && self.binding.ptr_eq(&other.binding)
            && self.physical.ptr_eq(&other.physical)
            && match (&self.direct, &other.direct) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
            && self.grant.same(&other.grant)
    }
    // The caller has synchronized the translation root and excludes edits.
    // Expiring the interval history cannot revoke a surviving file mapping.
    // Recheck its original slot and exact writable destination in that case.
    pub(crate) fn validate(&self, mm: &Mm) -> Result<(), MemoryError> {
        if self.vm != mm.identity
            || self.binding.strong_count() == 0
            || self.physical.strong_count() == 0
        {
            return Err(MemoryError::InvalidRange);
        }
        if self.issued == mm.hardware_generation() {
            return Ok(());
        }
        match mm.hardware_mapping_delta(self.issued) {
            Ok(mut ranges) => {
                if !ranges.any(|r| r.contains(&self.base)) {
                    return Ok(());
                }
            }
            Err(HardwareMappingReset::HistoryExpired | HardwareMappingReset::OversizedChange) => {
                let current = mm.retained_writer(self.base)?;
                if self.same_destination(&current) {
                    return Ok(());
                }
            }
            Err(_) => {}
        }
        Err(MemoryError::InvalidRange)
    }
    // Never access the data bytes here. The mapping reader and the backend
    // pin cover the store. Only the physical metadata and a pending loan
    // are needed for a later join, independent of the executor projection.
    fn dirty(&self) -> Result<Arc<SharedPage>, MemoryError> {
        let bytes = self.physical.upgrade().ok_or(MemoryError::InvalidRange)?;
        if let WriteGrant::Exact(_, Some(source)) | WriteGrant::Versioned(_, Some(source)) =
            self.grant
        {
            let charge = self.binding.upgrade().ok_or(MemoryError::InvalidRange)?;
            charge.hold_write(&bytes, source);
        }
        if let Some(writer) = &self.direct {
            writer.mark(u64::MAX)?;
        } else if self.root != usize::MAX {
            bytes.dirty.store(u64::MAX, Ordering::Relaxed);
        }
        Ok(bytes)
    }
    pub(crate) fn arm(&self, journal: &DirtyPages, aliased: bool) -> Result<(), MemoryError> {
        if self.writers().is_none() || self.root / 64 >= journal.word_count() {
            return Err(MemoryError::InvalidRange);
        }
        if aliased {
            self.dirty()?;
            journal.mark(self.root, false);
        }
        journal.arm(self.root);
        Ok(())
    }
    fn mark_page(&self) -> Result<(), MemoryError> {
        let bytes = self.dirty()?;
        bytes.version.fetch_add(1, Ordering::Relaxed);
        if let WriteGrant::Exact(Some(epoch), _) = &self.grant {
            epoch.fetch_add(1, Ordering::Release);
        }
        Ok(())
    }
    pub(crate) fn mark_exact(&self) -> Result<(), MemoryError> {
        if !matches!(self.grant, WriteGrant::Exact(..)) {
            return Err(MemoryError::InvalidRange);
        }
        self.mark_page()
    }
    // A software observer can retain its original journal. An admitted
    // hardware writer uses the live one, under the same root as the slot.
    pub(super) fn mark(&self, mm: &Mm, journal: Option<&DirtyPages>) -> Result<(), MemoryError> {
        if let Some(epoch) = self.publication_epoch() {
            epoch.fetch_add(1, Ordering::Relaxed);
        } else if self.needs_publication() {
            if self.direct.is_some() {
                return self.mark_page();
            }
            if self.root != usize::MAX {
                let current;
                let journal = if let Some(journal) = journal {
                    journal
                } else {
                    current = mm.writes.load().ok_or(MemoryError::InvalidRange)?;
                    &*current
                };
                if self.root / 64 >= journal.word_count() {
                    return Err(MemoryError::InvalidRange);
                }
                self.mark_page()?;
                journal.mark(self.root, false);
                return Ok(());
            }
            self.mark_page()?;
        }
        mm.mark_private_writes();
        Ok(())
    }
    /// Canonical private RAM needs no joined provider/instruction publication.
    /// Host code writers publish at the producer; guest code uses IC/DC.
    pub fn needs_publication(&self) -> bool {
        !matches!(self.grant, WriteGrant::Private)
    }
    /// Shared RAM retains only its live writer clock. A persistent
    /// destination is either an explicit slot or a sparse file link.
    pub(crate) fn tracks_dirty(&self) -> bool {
        self.writers().is_some() && (self.root != usize::MAX || self.direct.is_some())
    }
    /// Compact publication membership, retained only while the executor's
    /// original mapping validation keeps this writable binding current.
    pub fn publication_word(&self) -> Option<(usize, u64)> {
        if self.root == usize::MAX {
            return None;
        }
        match self.grant {
            WriteGrant::Exact(..) | WriteGrant::Versioned(..) => {
                Some((self.root / 64, 1 << (self.root % 64)))
            }
            _ => None,
        }
    }
    /// Existing allocation epoch, not byte ownership. Retain membership only
    /// while the executor's original mapping validation keeps this binding live.
    pub fn publication_epoch(&self) -> Option<&Arc<core::sync::atomic::AtomicU64>> {
        match &self.grant {
            WriteGrant::Allocation(epoch) => Some(epoch),
            _ => None,
        }
    }
    pub(crate) fn writers(&self) -> Option<&Arc<crate::hardware_writes::PageWriters>> {
        match &self.grant {
            WriteGrant::Versioned(writers, _) => Some(writers),
            _ => None,
        }
    }
}

pub use trames_execution::memory::HardwarePageInfo;
impl Memory {
    pub fn hardware_page_info(&self, base: u64) -> Result<HardwarePageInfo, MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().hardware_page_info(base);
        }
        if !base.is_multiple_of(PAGE_SIZE) {
            return Err(MemoryError::InvalidRange);
        }
        let page = if let Some(frame) = self.frame(base) {
            self.owner.frames[frame].as_ref().unwrap()
        } else {
            self.owner
                .anonymous
                .page(base)
                .ok_or(MemoryError::Unmapped(base))?;
            self.sparse_page(base)
        };
        page.check_backing(base)?;
        // Shared providers need a common physical export, not a private shadow
        // that silently diverges from file I/O or another VM. Pins remain actors.
        if page.backing.as_ref().is_some_and(|b| b.shared)
            || page.bytes.shared().is_some_and(|bytes| bytes.pinned())
        {
            return Err(MemoryError::BackingIo(95));
        }
        Ok(HardwarePageInfo {
            permissions: page.permissions,
            instruction_revision: (page.instruction_revision, 0),
            storage_id: if page.backing.as_ref().is_some_and(|b| !b.private_current()) {
                0
            } else {
                page.bytes.shared().map_or(0, |b| b.identity)
            },
            backing_version: page
                .backing
                .as_ref()
                .filter(|b| !b.private_current())
                .map_or(0, |b| b.object.version()),
            exclusive: Arc::strong_count(&page.bytes) == 1,
            writable: page.permissions.write
                && page.write_fault(base).is_none()
                && page.charge.write_ready()
                && Arc::strong_count(&page.bytes) == 1
                && page.backing.as_ref().is_none_or(|b| b.private_current()),
        })
    }
    /// Bind a hardware-aligned host allocation to the original guest page.
    /// This is first population/COW, not a second persistent guest RAM copy.
    ///
    /// # Safety
    /// The executor must own all execution of this address space and exclude
    /// external byte actors until it stops. No Rust byte slice may span hardware
    /// execution. Stop/unmap hardware aliases before changing or releasing their
    /// storage; publish hardware writes through finish_hardware_write afterward.
    /// Existing shared Views and pinned buffers are rejected before effects.
    /// `initially_zero` promises untouched zero-filled physical storage; it
    /// avoids copying an anonymous demand-zero page before its first access.
    pub unsafe fn bind_hardware_page(
        &mut self,
        base: u64,
        storage: Arc<SharedPage>,
        write: bool,
        initially_zero: bool,
    ) -> Result<HardwarePageInfo, MemoryError> {
        if let Some(shared) = self.owner.shared() {
            // SAFETY: same original VM ownership contract, with one local borrow.
            return unsafe {
                shared
                    .borrow_mut()
                    .bind_hardware_page(base, storage, write, initially_zero)
            };
        }
        self.hardware_page_info(base)?;
        if !self.tasks_idle() {
            return Err(MemoryError::InvalidRange);
        }
        self.flush_before_edit()?;
        self.materialize_descriptors(base, PAGE_SIZE as usize);
        let frame = self.frame(base).unwrap();
        let page = self.owner.frames[frame].as_mut().unwrap();
        page.refresh_private_backing();
        if write {
            if !page.permissions.write {
                return Err(MemoryError::Permission {
                    address: base,
                    access: Access::Write,
                });
            }
            if let Some(error) = page.write_fault(base) {
                return Err(error);
            }
            page.prepare_source(base)?;
            page.charge.ensure_write()?;
        }
        let same = page
            .bytes
            .shared()
            .is_some_and(|bytes| Arc::ptr_eq(bytes, &storage));
        if write && same && Arc::strong_count(&page.bytes) != 1 {
            return Err(MemoryError::InvalidRange);
        }
        if (!same || page.backing.as_ref().is_some_and(|b| !b.private_copy))
            && !(initially_zero && page.backing.is_none() && page.bytes.is_zero())
        {
            let mut bytes = [0; PAGE_SIZE as usize];
            page.read_bytes(0, &mut bytes)
                .map_err(|e| e.at_access(base))?;
            storage.with_write(0, bytes.len(), |out| out.copy_from_slice(&bytes));
        }
        if write {
            if let Some(backing) = &mut page.backing {
                backing.detached_copy(&page.charge);
            }
        }
        page.bytes = Arc::new(PageBytes::Concurrent(storage));
        self.owner.discard_projection();
        if self.owner.mm.tracking_mappings() {
            self.owner.edits.explicit.insert(base);
        }
        #[cfg(any(feature = "software-execution", test))]
        self.retire_cpu_aliases();
        self.owner.revision = self.owner.revision.wrapping_add(1);
        self.hardware_page_info(base)
    }
    /// Publish a stopped hardware CPU's possibly-written page conservatively.
    ///
    /// # Safety
    /// All hardware stores have stopped and no concurrent byte accessor exists.
    /// `base` must identify a page bound under bind_hardware_page's contract.
    pub unsafe fn finish_hardware_write(&mut self, base: u64) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            // SAFETY: same stopped original VM.
            return unsafe { shared.borrow_mut().finish_hardware_write(base) };
        }
        let frame = self.frame(base).ok_or(MemoryError::Unmapped(base))?;
        let page = self.owner.frames[frame].as_mut().unwrap();
        let bytes = page.bytes.shared().ok_or(MemoryError::InvalidRange)?;
        bytes.with_write(0, PAGE_SIZE as usize, |_| {});
        page.data_revision = page.data_revision.wrapping_add(1);
        if page.permissions.execute {
            self.advance_code_revision();
            self.owner.frames[frame]
                .as_mut()
                .unwrap()
                .instruction_revision = self.owner.code_revision;
        }
        Ok(())
    }
}

impl RootRead<'_> {
    /// Resolve the prefix following a demand fault. Shared mappings can
    /// reuse pages resident through another alias, with independent RSS
    /// and revocation. A miss or pressure ends speculation, never the fault.
    ///
    /// # Safety
    /// Keep this reader and the same dirty-bit contract through installation.
    pub unsafe fn resolve_neighbors(
        &self,
        task: &HardwareFault<'_>,
        fault: u64,
        access: Access,
        output: &mut [Option<(u64, HardwareAdmission)>],
    ) -> usize {
        let base = fault & !(PAGE_SIZE - 1);
        let Some(start) = base.checked_add(PAGE_SIZE) else {
            return 0;
        };
        let Some(index) = self.mm().mappings.load() else {
            return 0;
        };
        if let Some(range) = index
            .lookup(base)
            .filter(|r| r.template.page.backing.is_some())
        {
            let page = &range.template.page;
            if !index.hardware
                || !core::ptr::eq(task.mm, self.mm())
                || !page.permissions.read
                || page.permissions.execute
                || !page.backing.as_ref().is_some_and(|b| b.shared)
                || index.pages.contains_key(&base)
            {
                return 0;
            }
            // Stay in the same aligned 64 KiB file window. A cold shmem
            // descriptor can be attached to its prepaid physical frame here.
            // Do not turn a UFFD demand into a speculative registration.
            if self.mm().userfault_range(base, start) {
                return 0;
            }
            let remaining = 15 - ((base / PAGE_SIZE) as usize & 15);
            let mut count = 0;
            for out in output.iter_mut().take(remaining) {
                let next = start + count as u64 * PAGE_SIZE;
                if next >= range.end
                    || index.pages.contains_key(&next)
                    || self.mm().userfault_range(next, next + PAGE_SIZE)
                {
                    break;
                }
                let Some(mut source) =
                    crate::anonymous::Physical::file_neighbor(self.mm(), next, &range)
                else {
                    break;
                };
                let Some(storage) = source.bytes.existing_live_hardware() else {
                    break;
                };
                if source.charge().ensure().is_err() {
                    break;
                }
                if task.dirty_tracking {
                    source.track_read(self.mm());
                }
                let Ok(grant) = source.admit(self.mm(), storage, Access::Read) else {
                    break;
                };
                *out = Some((next, grant));
                count += 1;
            }
            return count;
        }
        // SAFETY: same reader, storage pins and installation interval.
        unsafe { self.resolve_resident_prefix(start, access, output) }
    }

    /// Pin the already exported prefix of a hardware fault-around window.
    /// One original mapping loan excludes edits for this entire walk.
    /// Each anonymous run ends at its VMA boundary or an explicit slot.
    /// Never allocate, charge, invoke a provider or resolve a COW/UFFD wait.
    ///
    /// # Safety
    /// The caller serializes installation and finishes it inside this loan.
    pub unsafe fn resolve_resident_prefix(
        &self,
        address: u64,
        access: Access,
        output: &mut [Option<(u64, HardwareAdmission)>],
    ) -> usize {
        if access == Access::Write || Memory::end(address, 1).is_err() {
            return 0;
        }
        let base = address & !(PAGE_SIZE - 1);
        let end = base
            .saturating_add((output.len() as u64).saturating_mul(PAGE_SIZE))
            .min(ADDRESS_LIMIT);
        if self.mm().userfault_range(base, end) {
            return 0;
        }
        let mut count = 0;
        self.visit_present(
            base,
            end,
            false,
            |index, slot, base| index.private_slot(slot, base).ok().flatten(),
            |base, source| {
                if !source.permissions.allows(access) {
                    return false;
                }
                let Some(storage) = source.bytes.existing_live_hardware() else {
                    return false;
                };
                let Ok(grant) = source.admit(self.mm(), storage, access) else {
                    return false;
                };
                output[count] = Some((base, grant));
                count += 1;
                true
            },
        );
        count
    }

    // One ordered cursor covers explicit overrides in either direction.
    // Anonymous addresses share a single lookup per VMA. The caller holds
    // this root loan, but no provider, slot or VMA lock spans a callback.
    fn visit_present(
        &self,
        mut start: u64,
        mut end: u64,
        back: bool,
        mut explicit: impl FnMut(
            &crate::anonymous::Mappings,
            usize,
            u64,
        ) -> Option<crate::anonymous::Physical>,
        mut visit: impl FnMut(u64, crate::anonymous::Physical) -> bool,
    ) {
        use crate::anonymous::{covering, Physical, Range};
        if start >= end
            || end > ADDRESS_LIMIT
            || !start.is_multiple_of(PAGE_SIZE)
            || !end.is_multiple_of(PAGE_SIZE)
        {
            return;
        }
        let Some(index) = self.mm().mappings.load() else {
            return;
        };
        let mut cursor = index.pages.range(start..end);
        let mut next = || {
            if back {
                cursor.next_back()
            } else {
                cursor.next()
            }
        };
        let mut override_slot = next();
        let mut run: Option<(u64, Range)> = None;
        while start < end {
            let base = if back { end - PAGE_SIZE } else { start };
            let page = if let Some((_, &slot)) = override_slot.filter(|(at, _)| **at == base) {
                override_slot = next();
                explicit(&index, slot, base)
            } else {
                if run.as_ref().is_none_or(|(a, r)| base < *a || base >= r.end) {
                    run = covering(&index.read().ranges, base).map(|(a, r)| (a, r.clone()));
                }
                run.as_ref().and_then(|(_, r)| Physical::existing(base, r))
            };
            let Some(page) = page else {
                return;
            };
            if !page.charge().resident() || !visit(base, page) {
                return;
            }
            if back {
                end = base;
            } else {
                start += PAGE_SIZE;
            }
        }
    }

    /// Bound the first mapped run without creating a descriptor, reading
    /// a byte or expanding reservations into per-page entries.
    pub fn next_mapped_range(&self, start: u64, end: u64) -> Option<core::ops::Range<u64>> {
        if start >= end {
            return None;
        }
        let index = self.mm().mappings.load()?;
        let sparse = crate::anonymous::spans(&index.read().ranges, start, end)
            .next()
            .map(|(a, r)| a.max(start)..r.end.min(end));
        let mut slots = index.pages.range((start & !(PAGE_SIZE - 1))..end);
        let Some((&base, _)) = slots.next() else {
            return sparse;
        };
        let lo = base.max(start);
        if sparse.as_ref().is_some_and(|r| r.start <= lo) {
            return sparse;
        }
        let mut stop = base + PAGE_SIZE;
        for (&at, _) in slots {
            if at != stop || stop >= end {
                break;
            }
            stop += PAGE_SIZE;
        }
        Some(lo..stop.min(end))
    }
    /// A whole table can be retired on a single negative lookup.
    pub fn has_mapping_in(&self, start: u64, end: u64) -> bool {
        start < end
            && self.mm().mappings.load().is_some_and(|index| {
                index
                    .pages
                    .range((start & !(PAGE_SIZE - 1))..end)
                    .next()
                    .is_some()
                    || crate::anonymous::spans(&index.read().ranges, start, end)
                        .next()
                        .is_some()
            })
    }

    /// Query a resolved physical owner under this mapping loan. Do not
    /// activate a deferred file source or acquire a write lease.
    pub fn page_info(&self, base: u64) -> Result<HardwarePageInfo, MemoryError> {
        use crate::anonymous::FaultPage;
        if !base.is_multiple_of(PAGE_SIZE) {
            return Err(MemoryError::InvalidRange);
        }
        let page = match self.fault_page(base, None)? {
            Some(FaultPage::Sparse(page)) => page,
            Some(FaultPage::Explicit(slot, index)) => index
                .fault_slot(self.mm(), slot, base, None)?
                .ok_or(MemoryError::InvalidRange)?,
            None => return Err(MemoryError::Unmapped(base)),
        };
        Ok(page.describe(page.writable()))
    }

    /// Revalidate a retained PTE. Do not install a missing page or charge it.
    pub fn retained_hardware_page(
        &self,
        base: u64,
    ) -> Option<(Arc<dyn HardwareStorage>, HardwarePageInfo)> {
        let page = self.mm().retained(base)?;
        Some((
            page.bytes.retained_hardware()?,
            page.describe(page.writable()),
        ))
    }

    /// Rebind a surviving writer to the existing physical allocation only.
    pub fn hardware_write_frame(&self, base: u64) -> Result<HardwareWriteFrame, MemoryError> {
        self.mm().retained_writer(base & !(PAGE_SIZE - 1))
    }

    /// Publish a dirty leaf recovered from a backend bitmap. A bitmap may
    /// arrive late, so recheck the actual mapping and publication destination
    /// before touching the current journal, including for private storage.
    pub fn publish_dirty(&self, issued: &HardwareWriteFrame) -> Result<(), MemoryError> {
        let active = self.hardware_write_frame(issued.base)?;
        if !active.same_destination(issued) {
            return Err(MemoryError::InvalidRange);
        }
        active.mark(self.mm(), None)
    }

    /// Stop at the first missing, cold or differently protected neighbor.
    /// No loading, speculative charging, COW or byte borrows are allowed.
    pub fn retained_hardware_neighbors(
        &self,
        start: u64,
        end: u64,
        back: bool,
        permissions: Permissions,
        mut visit: impl FnMut(u64, &Arc<dyn HardwareStorage>, HardwarePageInfo) -> bool,
    ) {
        if self.mm().userfault_range(start, end) {
            return;
        }
        self.visit_present(
            start,
            end,
            back,
            |index, slot, base| index.fault_slot(self.mm(), slot, base, None).ok().flatten(),
            |base, page| {
                if page.permissions != permissions {
                    return false;
                }
                let Some(owner) = page.bytes.existing_live_hardware() else {
                    return false;
                };
                visit(base, &owner, page.describe(page.writable()))
            },
        );
    }
    /// Bind one untouched uniform anonymous chunk without creating its page
    /// graph or touching its bytes. Unlimited host-managed accounting can admit
    /// it, including cgroups without a finite ancestor limit. A returned extent
    /// is uniform private RW and belongs to the current COW epoch, so backends
    /// may install it directly as a block without a second metadata lookup.
    ///
    /// # Safety
    /// Hold this root through leaf installation. A range is unique and the
    /// allocator supplies a fresh initialized demand-zero complete range.
    pub unsafe fn export_hardware_range(
        &self,
        address: u64,
        allocate: impl FnOnce() -> Result<Arc<dyn crate::HardwareRange>, MemoryError>,
    ) -> Result<Option<Arc<dyn crate::HardwareRange>>, MemoryError> {
        // SAFETY: identical admission and ownership contract.
        unsafe {
            self.export_hardware_extent(address, crate::HARDWARE_MAPPING_CHUNK_SIZE, allocate)
        }
    }
    /// Select the accounting mode before calling the platform allocator.
    /// A fixed budget can only admit a fully reserved first-write run.
    ///
    /// # Safety
    /// Same contract as [Self::export_hardware_range].
    pub unsafe fn export_fault_block(
        &self,
        address: u64,
        access: Access,
        allocate: impl FnOnce() -> Result<Arc<dyn crate::HardwareRange>, MemoryError>,
    ) -> Result<Option<Arc<dyn crate::HardwareRange>>, MemoryError> {
        if access == Access::Execute {
            return Ok(None);
        }
        if self.mm().hardware_ranges_enabled() {
            return unsafe { self.export_hardware_range(address, allocate) };
        }
        Ok(if access == Access::Write {
            unsafe { self.export_charged_block(address, allocate) }
        } else {
            None
        })
    }
    /// Propose one fully charged private anonymous block on a sequential
    /// first write. A refusal is always retryable as an ordinary page fault.
    ///
    /// # Safety
    /// Same ownership and installation contract as [Self::export_hardware_range].
    pub unsafe fn export_charged_block(
        &self,
        address: u64,
        allocate: impl FnOnce() -> Result<Arc<dyn crate::HardwareRange>, MemoryError>,
    ) -> Option<Arc<dyn crate::HardwareRange>> {
        let base = address & !(PAGE_SIZE - 1);
        if !base.is_multiple_of(crate::HARDWARE_MAPPING_CHUNK_SIZE) {
            return None;
        }
        let range = self.mm().mappings.load()?.charged_block(base, allocate)?;
        self.mm().mark_private_writes();
        crate::fault_accounting::fault(false);
        Some(range)
    }
    /// Bind an aligned power-of-two run inside one mapping chunk. Backends
    /// may publish separate leaves for this owner, with the same RW/NX rights.
    ///
    /// # Safety
    /// Same as [Self::export_hardware_range]. The allocation covers exactly
    /// `len` demand-zero bytes and remains live until the last leaf retires.
    pub unsafe fn export_hardware_extent(
        &self,
        address: u64,
        len: u64,
        allocate: impl FnOnce() -> Result<Arc<dyn crate::HardwareRange>, MemoryError>,
    ) -> Result<Option<Arc<dyn crate::HardwareRange>>, MemoryError> {
        if !len.is_power_of_two() || len <= PAGE_SIZE || len > crate::HARDWARE_MAPPING_CHUNK_SIZE {
            return Err(MemoryError::InvalidRange);
        }
        let base = address & !(len - 1);
        Memory::end(base, len)?;
        let Some(index) = self.mm().mappings.load() else {
            return Ok(None);
        };
        index.export_range(base, len as usize, Access::Write, allocate)
    }
    /// Retain an already admitted, uniform private RW native extent for an
    /// optional hardware block leaf. This creates/touches no guest page and
    /// refuses bounded, userfault, cgroup and post-admission COW obligations.
    pub fn hardware_block_range(&self, address: u64) -> Option<Arc<dyn crate::HardwareRange>> {
        if !self.mm().hardware_ranges_enabled() {
            return None;
        }
        let len = crate::HARDWARE_MAPPING_CHUNK_SIZE;
        let base = address & !(len - 1);
        self.mm()
            .mappings
            .load()?
            .hardware_block_range(base, len as usize)
    }
}
