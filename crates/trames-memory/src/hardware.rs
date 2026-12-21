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
    One,
    Multiple,
}

/// Per-task stack policy and the hardware execution epoch. This borrows
/// the original mm; it carries no mapping index or translation cache.
pub struct HardwareFault<'a> {
    pub(super) mm: &'a Mm,
    pub(super) stack_limits: Option<&'a Arc<regions::MemoryPolicy>>,
    pub(super) actors: HardwareActors,
}
impl<'a> HardwareFault<'a> {
    /// An unverified actor can fault normally but cannot claim sole custody.
    pub fn new(mm: &'a Mm, stack_limits: Option<&'a Arc<regions::MemoryPolicy>>) -> Self {
        Self {
            mm,
            stack_limits,
            actors: HardwareActors::Unverified,
        }
    }
    pub fn mm(&self) -> &'a Mm {
        self.mm
    }
}

impl Charge {
    pub(super) fn admit_access(&self, access: Access) -> Result<(), MemoryError> {
        if access == Access::Write {
            self.ensure_write()
        } else {
            self.ensure()
        }
    }
}

impl Mm {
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
                FileAccess::Denied => return Err(MemoryError::InvalidRange),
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
            return HardwareWriteFrame::issue(
                mm,
                self.base,
                self.slot(),
                charge,
                Some(&self.bytes),
                self.bytes.identity,
                grant,
            );
        }
        Ok(HardwareWriteFrame {
            vm: mm.identity,
            base: self.base,
            root: self.slot(),
            storage: self.bytes.identity,
            binding: Weak::new(),
            issued: 0,
            physical: Weak::new(),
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
                || mm.userfaults_active()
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
        let writable = self.writable() && (access == Access::Write || self.provider().is_none());
        let info = self.describe(writable);
        let write = if writable {
            let token = self.token(mm)?;
            token.mark(mm, None)?;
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
    pub(super) fn with_split_custody<T>(
        &self,
        actors: HardwareActors,
        copy: impl FnOnce() -> Result<Option<T>, MemoryError>,
    ) -> Result<Option<T>, MemoryError> {
        if actors == HardwareActors::Unverified {
            return Ok(None);
        }
        if actors == HardwareActors::One {
            return copy();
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
    fn reached(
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
        let page = match self.reached(task, address, access)? {
            PhysicalSource::Ready(page) => page,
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
        if page.can_split && !page.permissions.execute && !self.mm().userfaults_active() {
            let base = page.base;
            let copied = self.with_split_custody(actors, || {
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
                    .prepare_fork_storage(|| {
                        let owner = allocate(Some(&page.bytes.snapshot()))?;
                        let bytes = crate::fork::try_arc(SharedPage::from_hardware(owner.clone()))?;
                        Ok((owner, bytes))
                    })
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
                    page.split_range(split.clone(), || withdraw(base));
                }
                page.bytes = split;
                page.fork_shared = false;
                page.can_split = false;
                Ok(Some(owner))
            })?;
            if let Some(owner) = copied {
                return page.admit(self.mm(), owner, access);
            }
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
        if let Some(epoch) = provider.hardware_write_epoch() {
            Self::Allocation(epoch)
        } else if let Some(page) = bytes.filter(|p| {
            !observes_code
                && !p.observed_code()
                && !p.has_external_revision()
                && provider.hardware_writer_versions()
        }) {
            Self::Versioned(
                page.hardware_writers
                    .get_or_publish(Default::default)
                    .clone(),
                source,
            )
        } else {
            Self::Exact(None, source)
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
    pub(crate) issued: u64,
    pub(crate) physical: Weak<SharedPage>,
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
                mm.write_generation(),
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
            issued,
            grant,
        })
    }
    pub(crate) fn matches(&self, charge: &Arc<Charge>) -> bool {
        !self.needs_publication() || self.binding.as_ptr() == Arc::as_ptr(charge)
    }
    // Called only after the root has reconciled its writable translations.
    // An older grant is still usable if the mm's actual edits missed it.
    pub(crate) fn validate(&self, mm: &Mm) -> Result<(), MemoryError> {
        if self.vm != mm.identity
            || self.binding.strong_count() == 0
            || self.physical.strong_count() == 0
            || (self.issued != mm.write_generation()
                && !mm
                    .hardware_mapping_ranges(self.issued)
                    .is_some_and(|mut ranges| !ranges.any(|r| r.contains(&self.base))))
        {
            return Err(MemoryError::InvalidRange);
        }
        Ok(())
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
        bytes.dirty.store(u64::MAX, Ordering::Relaxed);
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
    /// Compact publication membership, retained only while the executor's
    /// original mapping validation keeps this writable binding current.
    pub fn publication_word(&self) -> Option<(usize, u64)> {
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
        if page.backing.as_ref().is_some_and(|b| b.shared) || self.owner.page_pinned(page) {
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
        if !self.parallel_views_quiescent() {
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
        self.owner.parallel_cache = None;
        if self.owner.mm.tracking_mappings() {
            self.owner.parallel_mappings.insert(base);
        }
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
        if access == Access::Write
            || self.mm().userfaults_active()
            || Memory::end(address, 1).is_err()
        {
            return 0;
        }
        let mut base = address & !(PAGE_SIZE - 1);
        // Pinned and other explicit overrides take precedence even inside
        // a run. Walk their ordered positions once for the whole interval.
        let end = base
            .saturating_add((output.len() as u64).saturating_mul(PAGE_SIZE))
            .min(ADDRESS_LIMIT);
        let Some(index_root) = self.mm().mappings.load() else {
            return 0;
        };
        let mut overrides = index_root.pages.range(base..end).peekable();
        let mut range: Option<crate::anonymous::Range> = None;
        for (index, slot) in output.iter_mut().enumerate() {
            if base >= ADDRESS_LIMIT {
                return index;
            }
            let source = if let Some((_, &root)) = overrides.next_if(|(at, _)| **at == base) {
                // A direct page has no external permission or EOF
                // check. Stop before a provider, even if the resource
                // happened to be resident during an earlier fault.
                let Ok(Some(page)) = index_root.private_slot(root, base) else {
                    return index;
                };
                if !page.charge().resident() {
                    return index;
                }
                page
            } else {
                if range.as_ref().is_none_or(|r| base >= r.end) {
                    range = index_root.lookup(base);
                }
                let Some(page) = range
                    .as_ref()
                    .and_then(|r| crate::anonymous::Physical::existing(base, r))
                else {
                    return index;
                };
                page
            };
            if !source.permissions.allows(access) {
                return index;
            }
            let Some(storage) = source.bytes.existing_live_hardware() else {
                return index;
            };
            let Ok(admission) = source.admit(self.mm(), storage, access) else {
                return index;
            };
            *slot = Some((base, admission));
            base += PAGE_SIZE;
        }
        output.len()
    }
}
