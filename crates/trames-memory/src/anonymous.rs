// SPDX-License-Identifier: GPL-3.0-or-later
//! Unreached anonymous addresses own range metadata, not page descriptors.
use super::*;
#[cfg(all(
    feature = "native-code",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
mod fastmem_block;
mod file_range;
use crate::page_fault::Demand;
use alloc::sync::Arc;
use trames_shared::{
    intervals::{Index, Regions},
    state::{Catalog, SingleWriter},
};

// A worker cannot borrow coordinator-owned VFS objects. Retain only the
// generation and virtual address until the existing mm checkpoint. Requests
// coalesce by page and never keep a cancelled waiter or a mapping alive.
pub(super) type Demands = trames_shared::memory::WeakIndex<PageWait>;
const STACK: u64 = 1;
const FORK_WRITE: u64 = 2;
impl Mm {
    pub(super) fn stack_fault(
        &self,
        address: u64,
        limits: &Arc<regions::MemoryPolicy>,
    ) -> MemoryError {
        let (soft, space) = limits.bounds();
        if self
            .region_layout
            .read()
            .expansion(address, soft, space)
            .is_none()
        {
            return MemoryError::Unmapped(address);
        }
        self.request_mapping(
            address,
            Arc::as_ptr(limits) as u64,
            Demand::Stack(limits.clone()),
        )
    }

    pub(super) fn demand(&self, address: u64, mapping: u64) -> MemoryError {
        if let Some(actor) = CgroupMemoryTarget::pressure_task() {
            if let Err(error) = actor.admit_provider() {
                return error.at_access(address);
            }
        }
        self.request_mapping(address, mapping, Demand::Provider)
    }

    pub(super) fn request_fork_write(&self, address: u64, charge: &Arc<Charge>) -> MemoryError {
        // Keeping the weak handle alive prevents reuse of this address
        // as a different charge while any actor can resume the old wait.
        self.request_mapping(
            address,
            Arc::as_ptr(charge) as u64,
            Demand::Fork(Arc::<Charge>::downgrade(charge)),
        )
    }
    fn request_mapping(&self, address: u64, identity: u64, demand: Demand) -> MemoryError {
        let Some(report) = self.service() else {
            return MemoryError::Unmapped(address);
        };
        let requests = report.0.demands.get_or_publish(Default::default);
        if !report.alive() {
            return MemoryError::Unmapped(address);
        }
        // A page-aligned address leaves low bits free for each
        // request namespace. The wait retains the policy, never a task or mm.
        let page = address & !(PAGE_SIZE - 1);
        let kind = match demand {
            Demand::Provider => 0,
            Demand::Stack(_) => STACK,
            Demand::Fork(_) => FORK_WRITE,
        };
        let key = (u128::from(page | kind) << 64) | u128::from(identity);
        let (wait, created) = requests.intern(
            key,
            |wait| !wait.ready(),
            || PageWait::demand(demand.clone()),
        );
        // Retirement may have detached its batch just before installation.
        // A second actor can already hold the same wait.
        if !report.alive() {
            wait.finish();
            return MemoryError::Unmapped(address);
        }
        if created {
            report.wake_reads();
        }
        wait.fault(address)
    }
}
impl MemoryReport {
    pub(super) fn has_demands(&self) -> bool {
        self.0.demands.get().is_some_and(|q| q.slots() != 0)
    }
    pub(super) fn finish_demands(&self, mut memory: Option<&mut Memory>) {
        let Some(requests) = self.0.demands.get() else {
            return;
        };
        for (key, weak) in requests.drain() {
            let Some(wait) = weak.upgrade() else {
                continue;
            };
            if let Some(mm) = memory.as_deref_mut() {
                let base = (key >> 64) as u64 & !(PAGE_SIZE - 1);
                match &wait.mapping {
                    Demand::Fork(_) if wait.ready() => continue,
                    Demand::Fork(charge) => mm.activate_fork_write(base, charge),
                    Demand::Stack(limits) => {
                        let (soft, space) = limits.bounds();
                        mm.expand_stack(base, soft, space);
                    }
                    Demand::Provider => mm.activate_provider(base, key as u64),
                }
            }
            wait.finish();
        }
    }
}

/// A short-lived reference to the actual page. No frame row, software
/// operand entry or per-CPU pin is needed to install a hardware translation.
pub(super) struct Physical {
    pub base: u64,
    pub permissions: Permissions,
    pub code_revision: u64,
    owner: PhysicalOwner,
    pub bytes: Arc<SharedPage>,
    pub fork_shared: bool,
    pub can_split: bool,
}
enum PhysicalOwner {
    Range(Resident),
    Slot(usize, Arc<Charge>),
    File(usize, Arc<Charge>, Arc<dyn PageBacking>, FileAccess),
    Mapped(
        Arc<Page>,
        FileAccess,
        Option<Arc<crate::writeback::FileWrite>>,
    ),
}
#[derive(Clone, Copy)]
pub(super) enum FileAccess {
    // The file cache is still the read owner of a writable private VMA.
    // No writable translation may name these bytes.
    Borrowed,
    Denied,
    Shared,
    Deferred,
    Private,
}
struct FileSlot {
    charge: Arc<Charge>,
    provider: Arc<dyn PageBacking>,
    permissions: Permissions,
    code_revision: u64,
    shared: bool,
    fault: Option<Arc<crate::backing::FileFault>>,
}
// A short loan copies only the references needed to fault. Never call a
// provider, acquire a charge lock or dispose of an owner under Readers.
enum SlotSource {
    Local(PhysicalSource, Option<Arc<dyn PageBacking>>),
    File(FileSlot),
}
pub(super) enum PhysicalSource {
    Ready(Physical),
    Immutable(Frozen),
}
pub(super) struct Frozen {
    pub origin: Arc<PageBytes>,
    pub charge: Arc<Charge>,
    slot: usize,
    base: u64,
    permissions: Permissions,
    pub(super) code_revision: u64,
}
impl Frozen {
    pub(super) fn private(
        self,
        mm: &Mm,
        address: u64,
        copy: impl FnOnce(&[u8; PAGE_SIZE as usize]) -> Result<Arc<SharedPage>, MemoryError>,
    ) -> Result<Physical, MemoryError> {
        let candidate = self
            .charge
            .prepare_fork_storage(|| copy(&self.origin))
            .map_err(|e| e.at_access(address))?;
        let bytes = self
            .charge
            .adopt_origin(mm, self.slot, None, candidate)?
            .ok_or_else(|| mm.request_fork_write(address, &self.charge))?;
        let mut page = self.resident(bytes);
        page.fork_shared = false;
        Ok(page)
    }
    pub(super) fn resident(self, bytes: Arc<SharedPage>) -> Physical {
        Physical {
            base: self.base,
            permissions: self.permissions,
            bytes,
            code_revision: self.code_revision,
            owner: PhysicalOwner::Slot(self.slot, self.charge),
            fork_shared: true,
            can_split: false,
        }
    }
}
impl FileSlot {
    fn resolve(
        self,
        index: &Mappings,
        mm: &Mm,
        slot: usize,
        address: u64,
        access: Option<Access>,
    ) -> Result<Option<Physical>, MemoryError> {
        let base = address & !(PAGE_SIZE - 1);
        self.provider
            .check(base)
            .map_err(|e| e.at_access(address))?;
        let denied = self
            .shared
            .then(|| self.provider.write_fault(base))
            .flatten();
        if access == Some(Access::Write) {
            if let Some(error) = denied {
                return Err(error.at_access(address));
            }
        }
        if let Some(access) = access {
            mm.check_userfault(address, access)?;
        }
        let may_copy = !self.shared && self.permissions.write;
        // Entering a writable VMA for a read does not detach the file.
        // If two first faults race, the winning slot decides the identity.
        // A writer losing to a read must withdraw that read translation.
        let active = self
            .fault
            .as_ref()
            .filter(|file| file.current() || (file.private && self.charge.written().is_some()));
        let private = may_copy && access == Some(Access::Write);
        let resident = if may_copy || active.is_some() {
            None
        } else {
            self.provider.shared_page()
        };
        let (bytes, policy) = if let Some(bytes) = resident {
            (bytes, FileAccess::Shared)
        } else {
            let file = if let Some(active) = active {
                active.clone()
            } else {
                let Some(source) = crate::backing::FileInput::new(&self.provider, self.shared)
                else {
                    return Err(MemoryError::BackingIo(95));
                };
                if access.is_none() {
                    return Ok(None);
                }
                self.install(index, slot, source, private)?
            };
            let bytes = if let Some(bytes) = file.get() {
                bytes
            } else {
                if access.is_none() {
                    return Ok(None);
                }
                if self.provider.charge_reads() {
                    self.charge.check_available()?;
                }
                if file.source.requires_io() {
                    self.charge.major_fault();
                }
                file.load().map_err(|e| e.at_access(address))?
            };
            let target = if file.private {
                FileAccess::Private
            } else if may_copy {
                FileAccess::Borrowed
            } else {
                FileAccess::Deferred
            };
            (bytes.clone(), target)
        };
        let policy = if denied.is_some() {
            FileAccess::Denied
        } else {
            policy
        };
        Ok(Some(Physical {
            base,
            permissions: self.permissions,
            bytes,
            code_revision: self.code_revision,
            owner: PhysicalOwner::File(slot, self.charge, self.provider, policy),
            fork_shared: false,
            can_split: false,
        }))
    }

    fn install(
        &self,
        index: &Mappings,
        slot: usize,
        source: crate::backing::FileInput,
        private: bool,
    ) -> Result<Arc<crate::backing::FileFault>, MemoryError> {
        let next = crate::backing::FileFault::new(source, private);
        // Allocation and source generation queries are outside the slot
        // loan. Do not bind to a different mapping after withdrawal.
        index
            .slots
            .as_ref()
            .and_then(|slots| {
                slots.inspect(slot, |page| {
                    let backing = page.backing.as_ref()?;
                    if backing.private_copy
                        || !Arc::ptr_eq(&page.charge, &self.charge)
                        || !Arc::ptr_eq(&backing.object, &self.provider)
                    {
                        return None;
                    }
                    if backing.install_file_fault(self.fault.as_ref(), &next) {
                        Some(next.clone())
                    } else {
                        backing.file_fault()
                    }
                })
            })
            .flatten()
            .ok_or(MemoryError::InvalidRange)
    }
}

impl Physical {
    pub(super) fn charge(&self) -> &Arc<Charge> {
        match &self.owner {
            PhysicalOwner::Range(page) => page.charge(),
            PhysicalOwner::Mapped(page, ..) => &page.charge,
            PhysicalOwner::Slot(_, charge) | PhysicalOwner::File(_, charge, ..) => charge,
        }
    }
    pub(super) fn slot(&self) -> usize {
        match &self.owner {
            PhysicalOwner::Range(_) | PhysicalOwner::Mapped(..) => usize::MAX,
            PhysicalOwner::Slot(n, _) | PhysicalOwner::File(n, ..) => *n,
        }
    }
    pub(super) fn provider(&self) -> Option<(&Arc<Charge>, &dyn PageBacking, FileAccess)> {
        match &self.owner {
            PhysicalOwner::Mapped(page, access, _) => {
                Some((&page.charge, &*page.backing.as_ref()?.object, *access))
            }
            PhysicalOwner::File(_, charge, provider, access) => {
                Some((charge, &**provider, *access))
            }
            _ => None,
        }
    }
    // Only explicit file bindings have a slot in the joined journal.
    // Linear mappings publish through their physical owner instead.
    pub(super) fn file_slot(&self) -> Option<(usize, &Arc<Charge>, FileAccess)> {
        match &self.owner {
            PhysicalOwner::File(slot, charge, _, access) => Some((*slot, charge, *access)),
            _ => None,
        }
    }
    pub(super) fn direct_write(&self) -> Option<&Arc<crate::writeback::FileWrite>> {
        match &self.owner {
            PhysicalOwner::Mapped(_, FileAccess::Shared, link) => link.as_ref(),
            _ => None,
        }
    }
    pub(super) fn awaiting_fork(&self) -> bool {
        matches!(self.owner, PhysicalOwner::Slot(..)) && self.charge().awaiting_fork()
    }
    pub(super) fn writable(&self) -> bool {
        self.permissions.write
            && !self.fork_shared
            && !matches!(
                self.owner,
                PhysicalOwner::File(_, _, _, FileAccess::Denied | FileAccess::Borrowed)
                    | PhysicalOwner::Mapped(_, FileAccess::Denied | FileAccess::Borrowed, _)
            )
            && self.charge().write_ready()
            && !self.awaiting_fork()
    }
    pub(super) fn borrowed_file(&self) -> bool {
        matches!(
            self.owner,
            PhysicalOwner::File(_, _, _, FileAccess::Borrowed)
                | PhysicalOwner::Mapped(_, FileAccess::Borrowed, _)
        )
    }
    // The caller excludes installations and user readers of an old
    // physical mapping. Validate the source again under this custody. A
    // reader may have released its permit while a different fork won.
    pub(super) fn split_file(&mut self, mm: &Mm) -> Result<(), MemoryError> {
        if let PhysicalOwner::Mapped(page, FileAccess::Borrowed, _) = &self.owner {
            let resident = mm
                .mappings
                .load()
                .and_then(|index| index.lookup(self.base))
                .and_then(|range| range.template.store.lookup(self.base))
                .ok_or(MemoryError::InvalidRange)?;
            self.bytes = resident.detach_file(page, &self.bytes)?;
            self.owner = PhysicalOwner::Range(resident);
            return Ok(());
        }
        let PhysicalOwner::File(slot, charge, _, mode) = &mut self.owner else {
            return Err(MemoryError::InvalidRange);
        };
        let index = mm.mappings.load().ok_or(MemoryError::InvalidRange)?;
        let slots = index.slots.as_ref().ok_or(MemoryError::InvalidRange)?;
        let source = slots
            .inspect(*slot, |p| p.backing.as_ref()?.file_fault())
            .flatten()
            .ok_or(MemoryError::InvalidRange)?;
        let fresh = if source.private {
            source
        } else {
            if !source.get().is_some_and(|b| Arc::ptr_eq(b, &self.bytes)) {
                return Err(MemoryError::InvalidRange);
            }
            let copy = charge.prepare_fork_storage(|| {
                let bytes = crate::fork::try_arc(SharedPage::new(self.bytes.snapshot()))?;
                source.split(bytes)
            })?;
            slots
                .inspect(*slot, |p| {
                    let b = p.backing.as_ref()?;
                    if b.install_file_fault(Some(&source), &copy) {
                        Some(copy.clone())
                    } else {
                        b.file_fault().filter(|f| f.private)
                    }
                })
                .flatten()
                .ok_or(MemoryError::InvalidRange)?
        };
        self.bytes = fresh.get().cloned().ok_or(MemoryError::InvalidRange)?;
        *mode = FileAccess::Private;
        Ok(())
    }
    pub(super) fn split_range(
        &self,
        bytes: Arc<SharedPage>,
        withdraw: impl FnOnce(),
    ) -> Result<(), MemoryError> {
        let PhysicalOwner::Range(resident) = &self.owner else {
            unreachable!()
        };
        resident.split(bytes, withdraw)
    }
    // A direct private page has one original allocation. Do not retain
    // its PageBytes or count translations toward Linux fork ownership.
    fn materialized(page: &Page, slot: usize, base: u64) -> Option<Self> {
        if page.backing.as_ref().is_some_and(|b| !b.private_copy) {
            return None;
        }
        Some(Self {
            base,
            permissions: page.permissions,
            code_revision: page.instruction_revision,
            bytes: page.bytes.shared()?.clone(),
            owner: PhysicalOwner::Slot(slot, page.charge.clone()),
            fork_shared: Arc::strong_count(&page.bytes) > 1,
            can_split: false,
        })
    }
    pub(super) fn new(
        base: u64,
        range: &Range,
        resident: Resident,
        access: Option<Access>,
    ) -> Self {
        let page = &range.template.page;
        let (bytes, shared) = resident.with_anonymous(|bytes, owner| {
            (
                bytes.clone(),
                owner.is_some_and(|p| Arc::strong_count(p) > 1),
            )
        });
        Self {
            bytes,
            fork_shared: shared,
            can_split: shared
                && access == Some(Access::Write)
                && !range.template.store.native_contains(base),
            base,
            permissions: page.permissions,
            code_revision: page.instruction_revision,
            owner: PhysicalOwner::Range(resident),
        }
    }
    // A read fault never pays for a write link or detaches a private
    // mapping. A retained writer can find its original link without
    // allocating a descriptor or turning a read into a write.
    fn file_page(
        mm: &Mm,
        base: u64,
        range: &Range,
        page: Arc<Page>,
        bytes: Arc<SharedPage>,
        access: Option<Access>,
    ) -> Result<Self, MemoryError> {
        let backing = page.backing.as_ref().ok_or(MemoryError::InvalidRange)?;
        let permissions = range.template.page.permissions;
        let writing = backing.shared
            && permissions.write
            && match access {
                Some(kind) => kind == Access::Write,
                // Revalidating a resident page must not confer write access to
                // the read-only data pages of a writable control mapping.
                None => backing.object.write_fault(base).is_none(),
            };
        let mut writer = None;
        let policy = if writing {
            let canonical = match backing.object.write_tracking() {
                WriteTracking::Ram => true,
                WriteTracking::Allocation(_) => !permissions.execute,
                _ => false,
            };
            if !canonical {
                writer = backing.writer(mm, &bytes, access.is_some())?;
            }
            if canonical || writer.is_some() {
                FileAccess::Shared
            } else {
                FileAccess::Denied
            }
        } else if !backing.shared && permissions.write {
            FileAccess::Borrowed
        } else {
            FileAccess::Denied
        };
        Ok(Self {
            base,
            permissions,
            code_revision: range.template.page.instruction_revision,
            bytes,
            owner: PhysicalOwner::Mapped(page, policy, writer),
            fork_shared: false,
            can_split: false,
        })
    }

    // Only a backend that harvests dirty leaves can avoid a future
    // write trap. Failure to reserve the writer must never fail a read.
    pub(super) fn track_read(&mut self, mm: &Mm) {
        let PhysicalOwner::Mapped(page, policy @ FileAccess::Denied, writer) = &mut self.owner
        else {
            return;
        };
        let Some(backing) = &page.backing else { return };
        if !self.permissions.write
            || self.permissions.execute
            || !backing.shared
            || !backing.object.shared_dirty_tracking()
            || backing.object.write_fault(self.base).is_some()
            || self.bytes.observed_code()
            || self.bytes.has_external_revision()
            || mm.userfault_range(self.base, self.base + PAGE_SIZE)
        {
            return;
        }
        if let Ok(Some(link)) = backing.writer(mm, &self.bytes, true) {
            *writer = Some(link);
            *policy = FileAccess::Shared;
        }
    }

    // A neighboring VMA alias may be cold even when the inode is hot.
    // Reuse a published alias or fault already reserved shmem under the
    // original layout lease. Never speculate into a file IO or a sparse hole.
    pub(super) fn file_neighbor(mm: &Mm, base: u64, range: &Range) -> Option<Self> {
        let template = &range.template;
        let backing = template.page.backing.as_ref()?;
        let offset = backing.file_offset(base)?;
        let alias = backing.object.resident_alias(offset);
        if alias.is_none() && !backing.object.prepaid_shmem(offset) {
            return None;
        }
        let layout = backing.object.layout()?;
        let (_, events) = backing.object.mapping_events()?;
        mm.file_mappings
            .admit(mm, &layout, events, base, Some(offset), false)
            .ok()?;
        let Some(alias) = alias else {
            // Recheck after admission. The preflight above did not pin EOF.
            if !backing.object.prepaid_shmem(offset) {
                return None;
            }
            return Self::file_fault(mm, base, range, Access::Read).ok();
        };
        let (_, page) = template
            .store
            .file_owner_with(base, &template.page, Some(alias))
            .ok()?;
        let provider = &page.backing.as_ref()?.object;
        provider.check(base).ok()?;
        let bytes = provider.shared_page()?;
        Self::file_page(mm, base, range, page, bytes, Some(Access::Read)).ok()
    }

    pub(super) fn file_resident(mm: &Mm, base: u64, range: &Range) -> Option<Self> {
        let resident = range.template.store.lookup(base)?;
        let page = resident.descriptor()?;
        let backing = page.backing.as_ref()?;
        if page.mapping != range.template.page.mapping {
            return None;
        }
        if backing.private_copy {
            return backing
                .private_current()
                .then(|| Self::new(base, range, resident, None));
        }
        backing.object.check(base).ok()?;
        let bytes = backing.object.shared_page()?;
        Self::file_page(mm, base, range, page, bytes, None).ok()
    }

    fn file_fault(mm: &Mm, base: u64, range: &Range, access: Access) -> Result<Self, MemoryError> {
        let template = &range.template;
        let store = &template.store;
        let (resident, page) = store.file_owner(base, &template.page)?;
        let backing = page.backing.as_ref().ok_or(MemoryError::InvalidRange)?;
        if access == Access::Write && !backing.shared {
            backing.take_copy_error()?;
        }
        if backing.private_current() {
            return Ok(Self::new(base, range, resident, Some(access)));
        }
        let provider = &backing.object;
        provider.check(base)?;
        if access == Access::Write && backing.shared {
            if let Some(error) = provider.write_fault(base) {
                return Err(error);
            }
        }
        let bytes = if let Some(bytes) = provider.shared_page() {
            bytes
        } else {
            let source = provider
                .page_source()
                .ok_or_else(|| mm.demand(base, page.mapping))?;
            if provider.charge_reads() {
                page.charge.check_available()?;
            }
            if source.requires_io() {
                page.charge.major_fault();
            }
            let bytes = source.load()?;
            provider.check(base)?;
            bytes
        };
        if template.page.permissions.execute {
            provider.watch_instruction_epoch(&mm.ic_epoch);
        }
        Self::file_page(mm, base, range, page, bytes, Some(access))
    }

    // Only return an already published page. Never instantiate a native
    // extent, trigger a provider or allocate a descriptor for speculation.
    pub(super) fn existing(base: u64, range: &Range) -> Option<Self> {
        if range.template.page.backing.is_some() {
            return None;
        }
        let resident = range.template.store.lookup(base)?;
        resident
            .charge()
            .resident()
            .then(|| Self::new(base, range, resident, None))
    }
}

// Shared mappings never detach the file bytes for COW. The file descriptor
// itself owns the per-address residency ticket. Only a mutable owner needs
// an additional slot (private COW, anonymous memory or a schema change).
#[derive(Clone)]
pub(super) enum Resident {
    Shared(Arc<Page>),
    Mutable(Arc<Mutable>),
}
pub(super) struct Mutable {
    pub charge: Arc<Charge>,
    owner: trames_shared::state::Slot<Owner>,
}

// Each mapping owns exactly one reference. Only fork needs a shared
// PageBytes identity. Only an actual Linux Page consumer needs a descriptor.
// A hardware translation or a byte loan retains SharedPage independently.
#[derive(Clone)]
enum Owner {
    Private(Arc<SharedPage>),
    Forked(Arc<PageBytes>),
    Described(Arc<Page>),
}

impl Resident {
    fn new(inner: Mutable) -> Self {
        Self::Mutable(Arc::new(inner))
    }
    fn try_new(inner: Mutable) -> Result<Self, MemoryError> {
        crate::fork::try_arc(inner).map(Self::Mutable)
    }
    fn file(page: Arc<Page>) -> Result<Self, MemoryError> {
        if page.backing.as_ref().is_some_and(|b| b.shared) {
            return Ok(Self::Shared(page));
        }
        Self::try_new(Mutable {
            charge: page.charge.clone(),
            owner: Owner::Described(page).into(),
        })
    }
    pub(super) fn charge(&self) -> &Arc<Charge> {
        match self {
            Self::Shared(page) => &page.charge,
            Self::Mutable(inner) => &inner.charge,
        }
    }
    pub(super) fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Shared(a), Self::Shared(b)) => Arc::ptr_eq(a, b),
            (Self::Mutable(a), Self::Mutable(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
    fn with_owner<R>(&self, f: impl FnOnce(&Owner) -> R) -> R {
        match self {
            Self::Shared(page) => f(&Owner::Described(page.clone())),
            Self::Mutable(inner) => inner.owner.with(|owner| f(owner)),
        }
    }
    fn replace(&self, owner: Owner) -> Owner {
        let Self::Mutable(inner) = self else {
            unreachable!("shared file cannot split")
        };
        inner.owner.replace(owner)
    }

    pub(super) fn owner_count(&self) -> usize {
        self.with_owner(|owner| match owner {
            Owner::Private(_) => 1,
            Owner::Forked(bytes) => Arc::strong_count(bytes),
            Owner::Described(page) => Arc::strong_count(&page.bytes),
        })
    }

    // Only copy scalar state and retain existing references under the gate.
    // A PageBytes identity can have a single COW owner and still be
    // observable through a descriptor. Only Private omits that identity.
    pub(super) fn with_anonymous<T>(
        &self,
        pin: impl FnOnce(&Arc<SharedPage>, Option<&Arc<PageBytes>>) -> T,
    ) -> T {
        self.with_owner(|owner| {
            let bytes = match owner {
                Owner::Private(bytes) => return pin(bytes, None),
                Owner::Forked(bytes) => bytes,
                Owner::Described(page) => &page.bytes,
            };
            pin(bytes.shared().expect("anonymous storage"), Some(bytes))
        })
    }

    pub(super) fn prepare_share(&self) -> Result<(Arc<PageBytes>, Option<Pending>), MemoryError> {
        match self.with_owner(|owner| owner.clone()) {
            Owner::Private(bytes) => {
                let shared = crate::fork::try_arc(PageBytes::Concurrent(bytes))?;
                let parent = Pending {
                    resident: self.clone(),
                    owner: Owner::Forked(shared.clone()),
                };
                Ok((shared, Some(parent)))
            }
            Owner::Forked(bytes) => Ok((bytes, None)),
            Owner::Described(page) => Ok((page.bytes.clone(), None)),
        }
    }

    // A complete mm cohort and exclusive mapping custody exclude competing
    // access. Keep the old COW share until even dormant PTEs are revoked:
    // the last sibling can reuse the physical bytes as soon as we drop it.
    pub(super) fn split(
        &self,
        bytes: Arc<SharedPage>,
        withdraw: impl FnOnce(),
    ) -> Result<(), MemoryError> {
        let next = if let Some(page) = self.descriptor().filter(|p| p.backing.is_some()) {
            let mut copy = (*page).clone();
            copy.bytes = crate::fork::try_arc(PageBytes::Concurrent(bytes))?;
            Owner::Described(crate::fork::try_arc(copy)?)
        } else {
            Owner::Private(bytes)
        };
        let old = self.replace(next);
        withdraw();
        drop(old);
        Ok(())
    }

    // Called with exclusive custody of this mapping, including a joined
    // fault. Keep the file identity for later EOF invalidation and fork.
    fn detach_file(
        &self,
        page: &Arc<Page>,
        bytes: &Arc<SharedPage>,
    ) -> Result<Arc<SharedPage>, MemoryError> {
        let current = self.descriptor().ok_or(MemoryError::InvalidRange)?;
        if !Arc::ptr_eq(page, &current) {
            return current
                .bytes
                .shared()
                .filter(|_| {
                    current
                        .backing
                        .as_ref()
                        .is_some_and(|b| b.private_current())
                })
                .cloned()
                .ok_or(MemoryError::InvalidRange);
        }
        let mut replacement = self.charge().prepare_fork_storage(|| {
            let mut copy = (**page).clone();
            let storage = crate::fork::try_arc(SharedPage::new(bytes.snapshot()))?;
            copy.bytes = crate::fork::try_arc(PageBytes::Concurrent(storage))?;
            crate::fork::try_arc(copy)
        })?;
        let copy = Arc::get_mut(&mut replacement).expect("unpublished COW");
        copy.backing
            .as_mut()
            .expect("private file")
            .detached_copy(self.charge());
        let storage = copy.bytes.shared().unwrap().clone();
        drop(self.replace(Owner::Described(replacement)));
        Ok(storage)
    }

    pub(super) fn descriptor(&self) -> Option<Arc<Page>> {
        self.with_owner(|owner| match owner {
            Owner::Described(page) => Some(page.clone()),
            _ => None,
        })
    }
    #[cfg(test)]
    pub(super) fn private(&self) -> bool {
        self.with_owner(|owner| matches!(owner, Owner::Private(_)))
    }
}

// Publish the parent's ownership only after every child admission succeeds.
pub(super) struct Pending {
    resident: Resident,
    owner: Owner,
}
impl Pending {
    pub(super) fn publish(self) {
        drop(self.resident.replace(self.owner));
    }
}

pub(super) struct Descriptor {
    resident: Resident,
    pub(super) page: Arc<Page>,
    pending: bool,
}
impl Descriptor {
    pub(super) fn into_pending(self) -> Option<Pending> {
        self.pending.then_some(Pending {
            resident: self.resident,
            owner: Owner::Described(self.page),
        })
    }
    fn publish(self) {
        if let Some(owner) = self.into_pending() {
            owner.publish();
        }
    }
}
// An aligned hardware run and every constituent 4 KiB page share one
// publication domain. Table snapshots pin the original owners while
// residency probes or provider callbacks run outside that domain.
#[derive(Clone, Default)]
struct Shard {
    pages: Index<Resident>,
    ranges: Index<NativeRange>,
    shmem: Index<file_range::Span>,
    // Each bit names a power-of-two length refused at this exact base.
    refused: Index<u64>,
    preparing: Index<u64>,
}
#[derive(Clone)]
enum RangeCharge {
    Native(Arc<crate::cgroup_memory::NativeCharge>),
    Paid(Arc<residency::BlockTicket>),
}
impl RangeCharge {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Native(a), Self::Native(b)) => Arc::ptr_eq(a, b),
            (Self::Paid(a), Self::Paid(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}
#[derive(Clone)]
enum RangeStorage {
    Hardware(Arc<dyn crate::HardwareRange>),
    // No physical address or stable pointer until the CPU window has
    // withdrawn its grant. These extents must never reach a hardware PTE.
    #[cfg(all(
        feature = "native-code",
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    ))]
    Fastmem(Arc<crate::fastmem::RunStorage>),
}
impl RangeStorage {
    fn hardware(&self) -> Option<&Arc<dyn crate::HardwareRange>> {
        match self {
            Self::Hardware(range) => Some(range),
            #[cfg(all(
                feature = "native-code",
                target_arch = "aarch64",
                any(target_os = "linux", target_os = "android")
            ))]
            Self::Fastmem(_) => None,
        }
    }
}
#[derive(Clone)]
struct NativeRange {
    storage: RangeStorage,
    charge: RangeCharge,
    cow_epoch: u64,
    // A partial move retains the original provider and native charge.
    // This interval is relative to the allocation, never to the old VA.
    offset: usize,
    len: usize,
}
impl NativeRange {
    fn whole(&self, len: usize, epoch: u64) -> Option<Arc<dyn crate::HardwareRange>> {
        let storage = self.storage.hardware()?;
        (self.offset == 0
            && self.len == len
            && storage.len() == len
            && self.cow_epoch == epoch
            && storage.is_live())
        .then(|| storage.clone())
    }
    fn residency(&self, offset: usize, pages: &mut [u8]) -> Result<(), MemoryError> {
        debug_assert!(offset + pages.len() * PAGE_SIZE as usize <= self.len);
        if matches!(self.charge, RangeCharge::Paid(_)) {
            pages.fill(1);
            return Ok(());
        }
        self.storage
            .hardware()
            .unwrap()
            .residency(self.offset + offset, pages)
    }
    fn populated_pages(&self) -> impl Iterator<Item = usize> + '_ {
        let native = matches!(self.charge, RangeCharge::Native(_));
        let paid = if native { 0 } else { self.len };
        (0..paid).step_by(PAGE_SIZE as usize).chain(
            native
                .then(|| self.storage.hardware().unwrap().populated_pages())
                .into_iter()
                .flatten()
                .filter_map(|at| {
                    let local = at.checked_sub(self.offset)?;
                    (local < self.len && local.is_multiple_of(PAGE_SIZE as usize)).then_some(local)
                }),
        )
    }
}
impl Shard {
    fn covering(&self, address: u64) -> Option<(u64, &NativeRange)> {
        let (&base, range) = self.ranges.range(..=address).next_back()?;
        (address - base < range.len as u64).then_some((base, range))
    }
    // Excise just the requested interval. Prefix and suffix keep the same
    // physical backing, offset and budget until their own retirement.
    fn extract_paid(&mut self, start: u64, lo: u64, hi: u64) -> NativeRange {
        let mut r = self.ranges.remove(&start).expect("charged extent");
        let end = start + r.len as u64;
        debug_assert!(
            matches!(r.charge, RangeCharge::Paid(_)) && start <= lo && lo < hi && hi <= end
        );
        if start < lo {
            self.ranges.insert(
                start,
                NativeRange {
                    len: (lo - start) as usize,
                    ..r.clone()
                },
            );
        }
        if hi < end {
            self.ranges.insert(
                hi,
                NativeRange {
                    offset: r.offset + (hi - start) as usize,
                    len: (end - hi) as usize,
                    ..r.clone()
                },
            );
        }
        r.offset += (lo - start) as usize;
        r.len = (hi - lo) as usize;
        r
    }
    fn preparing(&self, base: u64, len: usize) -> bool {
        self.preparing
            .range(..base + len as u64)
            .next_back()
            .is_some_and(|(_, &end)| end > base)
    }
    fn overlaps(&self, base: u64, len: usize) -> bool {
        self.ranges
            .range(..base + len as u64)
            .next_back()
            .is_some_and(|(&at, r)| at + r.len as u64 > base)
    }
    fn refuse(&mut self, base: u64, len: usize) {
        let bits = self.refused.get(&base).copied().unwrap_or_default();
        self.refused.insert(base, bits | len as u64);
    }
    fn refused(&self, base: u64, len: usize) -> bool {
        self.refused
            .get(&base)
            .is_some_and(|bits| bits & len as u64 != 0)
    }
    fn occupied(&self, base: u64, len: usize) -> bool {
        self.pages.range(base..base + len as u64).next().is_some()
    }
}
type Stripe<T> = trames_shared::Published<Box<Catalog<T>>>;

// Sharding bounds contention, never the number of VMAs or resident pages.
// Looking at an untouched store, including mincore and reclamation, must
// not allocate a stripe directory. Publication owns no resident charge.
#[derive(Default)]
pub(super) struct Shards<T>(trames_shared::Published<Box<[Stripe<T>; 64]>>);
impl<T: Default> Shards<T> {
    fn slots(&self) -> &[Stripe<T>] {
        self.0.get().map_or(&[], |slots| &slots[..])
    }
    pub(super) fn get(&self, key: usize) -> Option<&Catalog<T>> {
        self.0.get()?[key].get().map(Box::as_ref)
    }
    pub(super) fn open(&self, key: usize) -> &Catalog<T> {
        let slots = self
            .0
            .get_or_publish(|| Box::new(core::array::from_fn(|_| Stripe::default())));
        slots[key].get_or_publish(Default::default)
    }
    pub(super) fn populated(&self) -> impl Iterator<Item = &Catalog<T>> {
        self.slots().iter().filter_map(Stripe::get).map(Box::as_ref)
    }
}

pub(super) struct Store {
    shards: Shards<Shard>,
    account: Arc<Account>,
    native: bool,
    coarse: bool,
}
impl Drop for Store {
    fn drop(&mut self) {
        if self.native {
            // Unobserved destruction only updates the lifetime hint.
            let bytes = self
                .shards
                .populated()
                .map(|shard| {
                    shard.inspect(|s| {
                        s.ranges
                            .iter()
                            .filter(|(_, r)| matches!(r.charge, RangeCharge::Native(_)))
                            .map(|(_, r)| r.len)
                            .sum::<usize>()
                    })
                })
                .sum();
            self.account.note_native_retire(bytes);
        }
    }
}
impl Store {
    pub(super) fn new(account: Arc<Account>) -> Arc<Self> {
        Self::try_new(account).expect("anonymous store exhausted")
    }
    pub(super) fn try_new(account: Arc<Account>) -> Result<Arc<Self>, MemoryError> {
        let native = account.native_allowed();
        Self::try_store(account, native)
    }
    fn try_store(account: Arc<Account>, native: bool) -> Result<Arc<Self>, MemoryError> {
        crate::fork::try_arc(Self {
            shards: Default::default(),
            native,
            coarse: native || account.block_allowed(),
            account,
        })
    }
    fn shard(&self, base: u64) -> &Catalog<Shard> {
        self.shards.open(self.stripe(base))
    }
    fn stripe(&self, base: u64) -> usize {
        // All eligible extents are aligned subsets of one hardware chunk.
        // Without coarse admission keep the original page-level striping.
        let index = if self.coarse {
            base / HARDWARE_MAPPING_CHUNK_SIZE
        } else {
            base / PAGE_SIZE
        };
        ((index ^ (index >> 6)) as usize) & 63
    }
    // The shard is the one owner of a reached file page. Resolve the
    // provider outside it. A losing fault uses the winner's charge and
    // storage, even across a truncate followed by a fresh extension.
    pub(super) fn file_owner(
        &self,
        base: u64,
        template: &Page,
    ) -> Result<(Resident, Arc<Page>), MemoryError> {
        self.file_owner_with(base, template, None)
    }
    fn file_owner_with(
        &self,
        base: u64,
        template: &Page,
        alias: Option<Arc<dyn PageBacking>>,
    ) -> Result<(Resident, Arc<Page>), MemoryError> {
        loop {
            let before = self.lookup(base);
            let old = before.as_ref().and_then(|r| r.descriptor());
            if let Some(page) = &old {
                let backing = page.backing.as_ref().ok_or(MemoryError::InvalidRange)?;
                if page.mapping == template.mapping
                    && (!backing.private_copy || backing.private_current())
                {
                    return Ok((before.unwrap(), page.clone()));
                }
            }
            if let Some(actor) = CgroupMemoryTarget::pressure_task() {
                actor.admit_provider()?;
            }
            let mut page = template.clone();
            let backing = page.backing.as_mut().unwrap();
            if let Some(alias) = &alias {
                backing.bind_resident(base, alias.clone());
            } else {
                backing.try_resolve(base)?;
            }
            page.charge = if let Some(old) = old.as_ref().filter(|p| p.mapping == template.mapping)
            {
                old.access_charge().into_owned()
            } else {
                Charge::try_new(&self.account)?
            };
            page.register_backing();
            let page = crate::fork::try_arc(page)?;
            let candidate = Resident::file(page.clone())?;
            let shard = self.shard(base);
            #[cfg(target_os = "none")]
            if before.is_none()
                && shard
                    .try_edit_unique(|s| {
                        if !s.shmem.is_empty() {
                            return None;
                        }
                        s.pages.insert_spare(base, || candidate.clone())
                    })
                    .is_some()
            {
                return Ok((candidate, page));
            }
            if page
                .backing
                .as_ref()
                .is_some_and(|b| b.shared && b.object.shmem().is_some())
            {
                page.charge.prepare_shmem();
            }
            let (won, _) = shard.edit_with_commit(
                |s| {
                    let same = match (s.pages.get(&base), &before) {
                        (Some(current), Some(prior)) => current.same(prior),
                        (None, None) => true,
                        _ => false,
                    };
                    let span = if same {
                        s.pages.insert(base, candidate.clone());
                        s.cut_window(base, base + PAGE_SIZE)
                    } else {
                        None
                    };
                    (same, span)
                },
                |_, (_, span)| {
                    if let Some(span) = span {
                        span.transfer(&page.charge);
                    }
                },
            );
            if won {
                return Ok((candidate, page));
            }
        }
    }
    pub fn get(&self, base: u64) -> Resident {
        self.get_or_create(base, || Arc::new(SharedPage::zero()))
    }
    fn subpage(&self, r: &NativeRange, offset: usize) -> Option<Resident> {
        debug_assert!(offset + PAGE_SIZE as usize <= r.len);
        let offset = r.offset + offset;
        let storage: Arc<dyn crate::HardwareStorage> = match &r.storage {
            RangeStorage::Hardware(range) => Arc::new(RangePage {
                range: range.clone(),
                offset,
                retired: false.into(),
            }),
            #[cfg(all(
                feature = "native-code",
                target_arch = "aarch64",
                any(target_os = "linux", target_os = "android")
            ))]
            RangeStorage::Fastmem(run) => run.page(offset)?,
        };
        Some(Resident::new(Mutable {
            owner: Owner::Private(Arc::new(SharedPage::from_hardware(storage))).into(),
            charge: match &r.charge {
                RangeCharge::Native(c) => Charge::native(&self.account, c, offset),
                RangeCharge::Paid(_) => Charge::new(&self.account),
            },
        }))
    }
    #[cfg(any(feature = "software-execution", test))]
    pub fn get_with_slot(
        &self,
        base: u64,
        slot: impl FnOnce() -> Option<Arc<crate::mmu::Slot>>,
    ) -> Resident {
        self.get_or_create(base, || Arc::new(SharedPage::new_zero(slot())))
    }
    fn get_or_create(&self, base: u64, create: impl FnOnce() -> Arc<SharedPage>) -> Resident {
        let shard = self.shard(base);
        let mut create = Some(create);
        let mut zero = None;
        loop {
            let (existing, range) = shard.inspect(|s| {
                let page = s.pages.get(&base).cloned();
                let range = if page.is_none() && self.coarse {
                    s.covering(base).map(|(start, r)| (start, r.clone()))
                } else {
                    None
                };
                (page, range)
            });
            if let Some(page) = existing {
                return page;
            }
            let prepared = match &range {
                Some((start, r)) => {
                    let Some(page) = self.subpage(r, (base - *start) as usize) else {
                        // Another publication already transferred this slot.
                        continue;
                    };
                    page
                }
                None => zero
                    .get_or_insert_with(|| {
                        Resident::new(Mutable {
                            owner: Owner::Private(create.take().unwrap()()).into(),
                            charge: Charge::new(&self.account),
                        })
                    })
                    .clone(),
            };
            let current = |s: &Shard| {
                !self.coarse
                    || match (s.covering(base), &range) {
                        (None, None) => true,
                        (Some((a, r)), Some((b, old))) => {
                            r.charge.same(&old.charge)
                                && r.offset + (base - a) as usize
                                    == old.offset + (base - *b) as usize
                        }
                        _ => false,
                    }
            };
            if let Some((
                _,
                NativeRange {
                    charge: RangeCharge::Paid(ticket),
                    ..
                },
            )) = &range
            {
                // Losing candidates own no RSS. Only the winning publication
                // changes the ticket, in the same gate as the leaf insertion.
                let installed = shard.edit_with_commit(
                    |s| {
                        if !current(s) || s.pages.contains_key(&base) {
                            return false;
                        }
                        let start = s.covering(base).unwrap().0;
                        s.extract_paid(start, base, base + PAGE_SIZE);
                        s.pages.insert(base, prepared.clone());
                        true
                    },
                    |_, won| {
                        if *won {
                            ticket.transfer(prepared.charge());
                        }
                    },
                );
                if installed {
                    #[cfg(all(
                        feature = "native-code",
                        target_arch = "aarch64",
                        any(target_os = "linux", target_os = "android")
                    ))]
                    if let Some((
                        start,
                        NativeRange {
                            storage: RangeStorage::Fastmem(run),
                            offset,
                            ..
                        },
                    )) = &range
                    {
                        run.release(*offset + (base - *start) as usize, PAGE_SIZE as usize);
                    }
                    return prepared;
                }
                continue;
            }
            #[cfg(target_os = "none")]
            if shard
                .try_edit_unique(|s| {
                    if !current(s) {
                        return None;
                    }
                    s.pages.insert_spare(base, || prepared.clone())
                })
                .is_some()
            {
                return prepared;
            }
            if let Some(winner) = shard.edit(|s| {
                if let Some(page) = s.pages.get(&base) {
                    return Some(page.clone());
                }
                if !current(s) {
                    return None;
                }
                s.pages.insert(base, prepared.clone());
                Some(prepared.clone())
            }) {
                return winner;
            }
        }
    }
    // A new child's store has not yet been published. Ownership and
    // accounting must be complete before the parent can be write protected.
    pub(super) fn inherit(
        &self,
        base: u64,
        bytes: Arc<PageBytes>,
        charge: Arc<Charge>,
    ) -> Result<(), MemoryError> {
        let resident = Resident::try_new(Mutable {
            charge,
            owner: Owner::Forked(bytes).into(),
        })?;
        self.install(base, resident);
        Ok(())
    }
    pub(super) fn inherit_file(&self, base: u64, page: Page) -> Result<(), MemoryError> {
        let resident = Resident::file(crate::fork::try_arc(page)?)?;
        self.install(base, resident);
        Ok(())
    }
    fn install(&self, base: u64, resident: Resident) {
        let shard = self.shard(base);
        #[cfg(target_os = "none")]
        if shard
            .try_edit_unique(|s| s.pages.insert_spare(base, || resident.clone()))
            .is_some()
        {
            return;
        }
        let previous = shard.edit(|s| s.pages.insert(base, resident.clone()));
        debug_assert!(previous.is_none());
    }

    // Staging a new budget must not insert even a cold page in the old
    // native range. Pin the original bytes and prepare a separate ticket.
    fn rebind_page(
        &self,
        base: u64,
        change: &mut residency::Rebind<'_>,
    ) -> Result<Resident, MemoryError> {
        let rebind = |old: Resident, change: &mut residency::Rebind<'_>| {
            let charge = change.charge(old.charge())?;
            if Arc::ptr_eq(&charge, old.charge()) {
                return Ok(old);
            }
            let mut owner = old.with_owner(|owner| owner.clone());
            if let Owner::Described(before) = owner {
                let mut page = (*before).clone();
                page.charge = charge.clone();
                let after = crate::fork::try_arc(page)?;
                if before.backing.is_some() {
                    change.files.try_push((before, after.clone()))?;
                }
                owner = Owner::Described(after);
            }
            Resident::try_new(Mutable {
                charge,
                owner: owner.into(),
            })
        };
        if let Some(old) = self.lookup(base) {
            return rebind(old, change);
        }
        let (start, r) = self
            .shard(base)
            .inspect(|s| s.covering(base).map(|(at, r)| (at, r.clone())))
            .expect("populated native subpage");
        let offset = r.offset + (base - start) as usize;
        let RangeCharge::Native(native) = &r.charge else {
            // Preserve the original charge when changing policy in place.
            return rebind(self.get(base), change);
        };
        let charge = change.subpage(native, offset)?;
        let storage = crate::fork::try_arc(RangePage {
            range: r.storage.hardware().unwrap().clone(),
            offset,
            retired: false.into(),
        })?;
        let bytes = crate::fork::try_arc(SharedPage::from_hardware(storage))?;
        Resident::try_new(Mutable {
            charge,
            owner: Owner::Private(bytes).into(),
        })
    }

    pub fn lookup(&self, base: u64) -> Option<Resident> {
        self.shards
            .get(self.stripe(base))?
            .inspect(|s| s.pages.get(&base).cloned())
    }
    pub fn remove(&self, base: u64) {
        if let Some(shard) = self.shards.get(self.stripe(base)) {
            drop(shard.edit(|s| s.pages.remove(&base)));
        }
    }
    fn snapshots(&self, start: u64, end: u64) -> impl Iterator<Item = Shard> + '_ {
        let slots = self.shards.slots();
        let span = if self.coarse {
            HARDWARE_MAPPING_CHUNK_SIZE
        } else {
            PAGE_SIZE
        };
        let single = end > start && (end - 1) / span == start / span;
        let shards = if single && !slots.is_empty() {
            core::slice::from_ref(&slots[self.stripe(start)])
        } else {
            slots
        };
        shards
            .iter()
            .filter_map(Stripe::get)
            .map(|s| s.inspect(Clone::clone))
    }
    fn collect_populated(&self, out: &mut Vec<u64>) -> Result<(), MemoryError> {
        let first = out.len();
        for shard in self.snapshots(0, ADDRESS_LIMIT) {
            for (&base, page) in shard.pages.range(0..ADDRESS_LIMIT) {
                if page.charge().inherited() {
                    out.try_reserve(1).map_err(|_| MemoryError::Limit)?;
                    out.push(base);
                }
            }
            for (&base, r) in shard.ranges.range(0..ADDRESS_LIMIT) {
                for offset in r.populated_pages() {
                    out.try_reserve(1).map_err(|_| MemoryError::Limit)?;
                    out.push(base + offset as u64);
                }
            }
        }
        if self.native {
            out[first..].sort_unstable();
            // The original address and its native wrapper can both be
            // present. Other stores have already been filtered below.
            let mut next = first;
            for i in first..out.len() {
                if next == first || out[next - 1] != out[i] {
                    out[next] = out[i];
                    next += 1;
                }
            }
            out.truncate(next);
        }
        Ok(())
    }
    /// Native storage owns physical residency even after creating a wrapper.
    pub(super) fn residency(&self, start: u64, pages: &mut [u8]) -> Result<(), MemoryError> {
        let end = start + pages.len() as u64 * PAGE_SIZE;
        pages.fill(0);
        for shard in self.snapshots(start, end) {
            shard.visit_windows(start, end, |at, _, _| {
                pages[((at - start) / PAGE_SIZE) as usize] = 1;
            });
            for (&at, p) in shard.pages.range(start..end) {
                pages[((at - start) / PAGE_SIZE) as usize] = u8::from(p.charge().present());
            }
            let first = shard.covering(start).map_or(start, |(at, _)| at);
            for (&at, r) in shard.ranges.range(first..end) {
                let lo = start.max(at);
                let hi = end.min(at + r.len as u64);
                let indices =
                    ((lo - start) / PAGE_SIZE) as usize..((hi - start) / PAGE_SIZE) as usize;
                r.residency((lo - at) as usize, &mut pages[indices])?;
            }
        }
        Ok(())
    }
    /// Enumerate only present descriptors and admitted hardware extents.
    pub(super) fn visit_resident(
        &self,
        start: u64,
        end: u64,
        mut visit: impl FnMut(u64, Option<&Resident>, Option<(&crate::shmem::Alias, usize)>),
    ) -> Result<(), MemoryError> {
        for shard in self.snapshots(start, end) {
            shard.visit_windows(start, end, |a, r, i| visit(a, None, Some((r, i))));
            for (&base, page) in shard.pages.range(start..end) {
                if page.charge().resident() && shard.covering(base).is_none() {
                    visit(base, Some(page), None);
                }
            }
            let first = shard.covering(start).map_or(start, |(at, _)| at);
            if shard.ranges.is_empty() {
                continue;
            }
            let mut flags = [0u8; (HARDWARE_MAPPING_CHUNK_SIZE / PAGE_SIZE) as usize];
            for (&at, r) in shard.ranges.range(first..end) {
                let mut lo = at.max(start);
                let hi = end.min(at + r.len as u64);
                while lo < hi {
                    let count = flags.len().min(((hi - lo) / PAGE_SIZE) as usize);
                    r.residency((lo - at) as usize, &mut flags[..count])?;
                    for (i, &bit) in flags[..count].iter().enumerate() {
                        if bit & 1 != 0 {
                            let base = lo + i as u64 * PAGE_SIZE;
                            visit(base, shard.pages.get(&base), None);
                        }
                    }
                    lo += count as u64 * PAGE_SIZE;
                }
            }
        }
        Ok(())
    }
    /// The destination is still private to the move. It includes only
    /// previously instantiated descriptors within the retained length.
    pub(super) fn relocate_cache_links(&self) {
        for shard in self.snapshots(0, ADDRESS_LIMIT) {
            for (&base, resident) in shard.pages.iter() {
                resident.charge().relocate_cache(base);
            }
        }
    }
    pub fn native_contains(&self, address: u64) -> bool {
        self.coarse
            && self
                .shards
                .get(self.stripe(address))
                .is_some_and(|shard| shard.inspect(|s| s.covering(address).is_some()))
    }
    pub fn hardware_block_range(
        &self,
        base: u64,
        len: usize,
    ) -> Option<Arc<dyn crate::HardwareRange>> {
        if !self.native || !self.account.native_allowed() {
            return None;
        }
        let range = self
            .shards
            .get(self.stripe(base))?
            .inspect(|s| s.ranges.get(&base).cloned())?;
        if !matches!(range.charge, RangeCharge::Native(_)) {
            return None;
        }
        range.whole(len, self.account.cow_epoch())
    }
    // Keep one extent for sequential hardware writes. A descriptor is
    // needed only when a consumer asks for the identity of a subpage.
    fn charged_block(
        &self,
        base: u64,
        allocate: impl FnOnce() -> Result<Arc<dyn crate::HardwareRange>, MemoryError>,
    ) -> Option<Arc<dyn crate::HardwareRange>> {
        let len = HARDWARE_MAPPING_CHUNK_SIZE as usize;
        if !self.coarse || !self.account.block_allowed() || base < HARDWARE_MAPPING_CHUNK_SIZE {
            return None;
        }
        // Installing the hardware leaf may have parked on a busy page
        // table after admission. Retry the same intact allocation instead
        // of forcing a split into hundreds of individual page faults.
        if let Some(r) = self
            .shards
            .get(self.stripe(base))
            .and_then(|shard| shard.inspect(|s| s.ranges.get(&base).cloned()))
        {
            return r
                .whole(len, self.account.cow_epoch())
                .filter(|_| matches!(r.charge, RangeCharge::Paid(_)));
        }
        // Don't amplify an isolated fault into a 2 MiB commitment. Require
        // sequential activity in this same mapping leading up to the block.
        if !self.shard(base - PAGE_SIZE).inspect(|s| {
            const LEAD: u64 = 16;
            if s.covering(base - PAGE_SIZE).is_some_and(|(start, r)| {
                start <= base - LEAD * PAGE_SIZE && matches!(r.charge, RangeCharge::Paid(_))
            }) {
                return true;
            }
            (1..=LEAD).all(|i| {
                let at = base - i * PAGE_SIZE;
                s.pages.get(&at).is_some_and(|p| p.charge().resident())
                    || s.covering(at)
                        .is_some_and(|(_, r)| matches!(r.charge, RangeCharge::Paid(_)))
            })
        }) {
            return None;
        }
        let shard = self.shard(base);
        let free =
            |s: &Shard| !s.occupied(base, len) && !s.overlaps(base, len) && !s.preparing(base, len);
        if !shard.inspect(free) {
            return None;
        }
        let ticket = crate::residency::BlockTicket::reserve(&self.account, len)?;
        let range = allocate().ok()?;
        if range.len() != len
            || !range.physical_address().is_multiple_of(len as u64)
            || !(range.pointer() as usize).is_multiple_of(PAGE_SIZE as usize)
        {
            return None;
        }
        let candidate = NativeRange {
            storage: RangeStorage::Hardware(range.clone()),
            charge: RangeCharge::Paid(ticket),
            cow_epoch: self.account.cow_epoch(),
            offset: 0,
            len,
        };
        shard
            .edit(|s| {
                if !free(s) {
                    return false;
                }
                s.ranges.insert(base, candidate.clone());
                true
            })
            .then_some(range)
    }
    pub fn export_range(
        &self,
        base: u64,
        len: usize,
        allocate: impl FnOnce() -> Result<Arc<dyn crate::HardwareRange>, MemoryError>,
    ) -> Result<Option<Arc<dyn crate::HardwareRange>>, MemoryError> {
        if !self.native || !self.account.native_allowed() {
            return Ok(None);
        }
        let shard = self.shard(base);
        let state = shard.inspect(Clone::clone);
        if let Some(r) = state.ranges.get(&base) {
            if matches!(r.charge, RangeCharge::Paid(_)) {
                return Ok(None);
            }
            if r.storage.hardware().unwrap().is_live() {
                return Ok(r.whole(len, self.account.cow_epoch()));
            }
            // Preserve reached subpages of a departed VM before retiring its
            // range. Revalidate the owner after calling the provider.
            let pages: Vec<_> = r
                .populated_pages()
                .map(|offset| (base + offset as u64, self.subpage(r, offset).unwrap()))
                .collect();
            let removed = shard.edit(|s| {
                if s.ranges
                    .get(&base)
                    .is_none_or(|live| !live.charge.same(&r.charge))
                {
                    return None;
                }
                for (at, page) in &pages {
                    if !s.pages.contains_key(at) {
                        s.pages.insert(*at, page.clone());
                    }
                }
                s.refuse(base, len);
                s.ranges.remove(&base)
            });
            if removed.is_some() && self.account.note_native_retire(r.len) {
                self.account.peak_bytes();
            }
            return Ok(None);
        }
        if state.refused(base, len) || state.overlaps(base, len) {
            return Ok(None);
        }
        drop(state);
        // An optional block may decline while another allocator is preparing
        // an overlapping run. Ordinary page faults keep making progress.
        let admitted = shard.edit(|s| {
            if s.overlaps(base, len) || s.preparing(base, len) {
                return false;
            }
            if s.occupied(base, len) {
                s.refuse(base, len);
                return false;
            }
            s.preparing.insert(base, base + len as u64);
            true
        });
        if !admitted {
            return Ok(None);
        }
        let mut reservation = Preparation {
            shard,
            base,
            active: true,
        };
        let range = allocate()?;
        if range.len() != len
            || !range.physical_address().is_multiple_of(len as u64)
            || !(range.pointer() as usize).is_multiple_of(PAGE_SIZE as usize)
        {
            return Err(MemoryError::InvalidRange);
        }
        if !self.account.native_allowed() || shard.inspect(|s| s.occupied(base, len)) {
            return Ok(None);
        }
        let candidate = NativeRange {
            storage: RangeStorage::Hardware(range.clone()),
            charge: RangeCharge::Native(self.account.register_native(&range)),
            cow_epoch: self.account.cow_epoch(),
            offset: 0,
            len,
        };
        let installed = shard.edit(|s| {
            s.preparing.remove(&base);
            if s.occupied(base, len) {
                s.refuse(base, len);
                return false;
            }
            s.ranges.insert(base, candidate.clone());
            true
        });
        reservation.active = false;
        if installed {
            Ok(Some(range))
        } else {
            self.account.note_native_retire(len);
            Ok(None)
        }
    }
}

// Unwind, validation failure and provider errors all release the same claim.
struct Preparation<'a> {
    shard: &'a Catalog<Shard>,
    base: u64,
    active: bool,
}
impl Drop for Preparation<'_> {
    fn drop(&mut self) {
        if self.active {
            self.shard.edit(|s| s.preparing.remove(&self.base));
        }
    }
}

struct RangePage {
    range: Arc<dyn crate::HardwareRange>,
    offset: usize,
    retired: core::sync::atomic::AtomicBool,
}
impl Drop for RangePage {
    fn drop(&mut self) {
        if *self.retired.get_mut() {
            self.range.end_host_page(self.offset);
        }
    }
}
// SAFETY: a checked, retained subpage of the canonical complete range. Its
// original hardware gate excludes actors before exposing any Rust byte borrow.
unsafe impl crate::HardwareStorage for RangePage {
    fn page_resident(&self) -> Result<u8, MemoryError> {
        let mut flag = [0];
        self.range.residency(self.offset, &mut flag)?;
        Ok(flag[0])
    }
    fn pointer(&self) -> *mut u8 {
        self.range.pointer().wrapping_add(self.offset)
    }
    fn physical_address(&self) -> u64 {
        self.range.physical_address() + self.offset as u64
    }
    fn is_live(&self) -> bool {
        !self.retired.load(Ordering::Relaxed) && self.range.is_live()
    }
    fn relocatable(&self) -> bool {
        self.range.relocatable_subpages() && self.is_live()
    }
    unsafe fn retire_for_relocation(&self) -> bool {
        if !self.relocatable() {
            return false;
        }
        // The sparse descriptor has been split and COW resolved at the
        // joined mm boundary. Keep this page revoked after the byte guard
        // ends, until even the old translation owners have retired. Other
        // pages in the original native extent remain live.
        self.range.begin_host_page(self.offset);
        self.retired.store(true, Ordering::Relaxed);
        true
    }
    fn begin_host_access(&self) {
        self.range.begin_host_page(self.offset);
    }
    fn end_host_access(&self) {
        self.range.end_host_page(self.offset);
    }
    fn publish_host_write(&self, offset: usize, len: usize) {
        self.range.publish_host_write(self.offset + offset, len);
    }
}

#[derive(Clone)]
pub(super) struct Retirement {
    file: bool,
    moved_end: u64,
    pub start: u64,
    pub end: u64,
    pub store: Arc<Store>,
}

impl Retirement {
    // Once the edited root has been published, the last reference to an
    // entire file store is the retirement itself. Clearing that list drops
    // the original index in one pass. An alias, a split VMA or an old root
    // retains its own strong reference and still needs range detachment.
    pub(super) fn needs_detach(&self) -> bool {
        !self.file
            || (self.moved_end > self.start && self.moved_end < self.end)
            || Arc::strong_count(&self.store) != 1
    }
}

#[derive(Default)]
pub(super) struct Detached {
    pages: Vec<(u64, Resident)>,
    extents: Vec<NativeRange>,
    shmem: Vec<file_range::Span>,
}
impl Detached {
    pub(super) fn release(mut self) {
        // Keep native reclamation contiguous across stripes. No gate is
        // required for the sort or for provider/allocator callbacks.
        for span in self.shmem {
            span.release();
        }
        self.pages.sort_unstable_by_key(|(base, _)| *base);
        for (_, page) in self.pages {
            drop(page);
        }
    }
}

// Only coordinator page numbers and slab indices use this discriminator.
// Parallel translations carry full, unmodified frame addresses instead.
pub(super) const TOKEN: usize = 1usize << (usize::BITS - 1);
#[derive(Clone)]
pub(super) struct Range {
    pub end: u64,
    pub template: Arc<Template>,
}

// Splitting without changing the attributes shares the template. Keep the
// page inline so a backed VMA needs just one allocation for its attributes.
#[derive(Clone)]
pub(super) struct Template {
    pub page: Page,
    pub store: Arc<Store>,
    // An outstanding read may still alias a writer after mprotect. Changing
    // permissions or discarding bytes cannot turn that into an immutable loan.
    pub writable_aliases: bool,
}

impl Template {
    pub(super) fn new(page: Page, mut store: Arc<Store>) -> Self {
        if page
            .backing
            .as_ref()
            .is_some_and(|b| b.shared && b.object.shmem().is_some())
        {
            if let Some(unique) = Arc::get_mut(&mut store) {
                unique.coarse = true;
            }
        }
        Self {
            writable_aliases: page.permissions.write,
            page,
            store,
        }
    }
    fn compatible(&self, other: &Self) -> bool {
        self.writable_aliases == other.writable_aliases
            && self.page.permissions == other.page.permissions
            && self.page.mapping == other.page.mapping
            // A data-only mprotect round trip must not leave one sparse
            // range per protected page. Execute permission always acquires
            // a fresh code revision, so executable neighbors still require
            // the exact same instruction identity.
            && (!self.page.permissions.execute || self.page.instruction_revision == other.page.instruction_revision)
            && Arc::ptr_eq(&self.store, &other.store)
            && match (&self.page.backing, &other.page.backing) {
                (None, None) => true,
                (Some(a), Some(b)) => a.same_origin(b),
                _ => false,
            }
    }
}

// A linear provider owns the sync and close authority for its extent.
// Capture the original open resource once, including across VMA splits,
// without allocating or first-touching unmapped file pages.
pub(super) fn shared_sources(
    ranges: &Index<Range>,
    start: u64,
    end: u64,
) -> impl Iterator<Item = &Arc<dyn PageBacking>> {
    spans(ranges, start, end).filter_map(|(_, r)| {
        let backing = r.template.page.backing.as_ref()?;
        backing.shared.then_some(&backing.object)
    })
}

pub(super) fn spans(
    ranges: &Index<Range>,
    start: u64,
    end: u64,
) -> impl Iterator<Item = (u64, &Range)> {
    let first = ranges
        .range(..start)
        .next_back()
        .filter(|(_, r)| start < r.end);
    first
        .into_iter()
        .chain(ranges.range(start..end))
        .map(|(&a, r)| (a, r))
}

pub(super) fn validate(
    layout: &Regions<Permissions>,
    start: u64,
    end: u64,
) -> Result<(), MemoryError> {
    match layout.first_gap(start..end) {
        Some(at) => Err(MemoryError::Unmapped(at)),
        None => Ok(()),
    }
}

/// Validate and observe the same immutable root. Neither reservations nor
/// untouched memory need an allocated page, even for a mixed mincore request.
pub(super) fn resident<T>(
    ranges: &Index<Range>,
    layout: &Regions<Permissions>,
    pages: impl Iterator<Item = (u64, T)>,
    start: u64,
    end: u64,
    mut explicit: impl FnMut(u64, T) -> Result<u8, MemoryError>,
) -> Result<Vec<u8>, MemoryError> {
    validate(layout, start, end)?;
    let index = |at| ((at - start) / PAGE_SIZE) as usize;
    let mut result = vec![0; index(end)];
    for (base, r) in spans(ranges, start, end) {
        let lo = start.max(base);
        let hi = end.min(r.end);
        r.template
            .store
            .residency(lo, &mut result[index(lo)..index(hi)])?;
    }
    for (base, frame) in pages {
        result[index(base)] = explicit(base, frame)?;
    }
    Ok(result)
}

pub(super) type Layout = SingleWriter<region_layout::RegionLayout>;

/// References to the mm's own immutable roots. The logical layout covers
/// every VMA, including reservations. Only backed ranges have templates.
/// Publish both handles together so a retained reader cannot mix versions.
#[derive(Clone)]
pub(super) struct Roots {
    pub ranges: Index<Range>,
    pub layout: Regions<Permissions>,
}
pub(super) struct Mappings {
    // The ordered index is the original immutable root. Slots change only
    // at a join. A live sparse edit never changes slot membership.
    pub(super) pages: Index<usize>,
    pub(super) slots: Option<Arc<crate::slots::Readers>>,
    // Software actors can subscribe to the same code changes. An mm
    // running without a software cache needs no observer.
    pub(super) code: Option<Arc<core::sync::atomic::AtomicU64>>,
    pub(super) hardware: bool,
    roots: SingleWriter<Roots>,
}
/// A sparse page owns a physical reference. An explicit slot is only
/// an index into the original mapping and is valid under this admission.
pub(super) enum FaultPage {
    Explicit(usize, Arc<Mappings>),
    Sparse(Physical),
}
impl crate::RootRead<'_> {
    pub(super) fn fault_page(
        &self,
        address: u64,
        access: Option<Access>,
    ) -> Result<Option<FaultPage>, MemoryError> {
        let index = self.mm().mappings.load().ok_or(MemoryError::InvalidRange)?;
        let base = address & !(PAGE_SIZE - 1);
        if let Some(&slot) = index.pages.get(&base) {
            return Ok(Some(FaultPage::Explicit(slot, index)));
        }
        let mm = self.mm();
        let Some(range) = index.checked_range(mm, address, access)? else {
            return Ok(None);
        };
        if let Some(backing) = &range.template.page.backing {
            if index.hardware {
                let layout = backing.object.layout().zip(backing.object.mapping_events());
                if layout.is_some() || backing.object.fixed_storage() {
                    let Some(access) = access else {
                        return Ok(Physical::file_resident(mm, base, &range).map(FaultPage::Sparse));
                    };
                    if let Some((layout, (_, events))) = layout {
                        mm.file_mappings
                            .admit(mm, &layout, events, base, backing.file_offset(base), false)
                            .map_err(|e| e.at_access(address))?;
                    }
                    return Physical::file_fault(mm, base, &range, access)
                        .map(|p| Some(FaultPage::Sparse(p)))
                        .map_err(|e| e.at_access(address));
                }
            }
            // A software operand or an unversioned provider must enter
            // its existing storage protocol before granting access.
            return Err(mm.demand(address, range.template.page.mapping));
        }
        Ok(Some(FaultPage::Sparse(Physical::new(
            base,
            &range,
            range.template.store.get(base),
            access,
        ))))
    }
}
impl Mappings {
    pub(super) fn hardware_block_range(
        &self,
        base: u64,
        len: usize,
    ) -> Option<Arc<dyn crate::HardwareRange>> {
        let r = self.lookup(base)?;
        if r.template.page.backing.is_some()
            || base.checked_add(len as u64)? > r.end
            || r.template.page.permissions != Permissions::RW
        {
            return None;
        }
        r.template.store.hardware_block_range(base, len)
    }
    pub(super) fn charged_block(
        &self,
        base: u64,
        allocate: impl FnOnce() -> Result<Arc<dyn crate::HardwareRange>, MemoryError>,
    ) -> Option<Arc<dyn crate::HardwareRange>> {
        let r = self.lookup(base)?;
        if r.template.page.backing.is_some()
            || r.template.page.permissions != Permissions::RW
            || base.checked_add(HARDWARE_MAPPING_CHUNK_SIZE)? > r.end
        {
            return None;
        }
        r.template.store.charged_block(base, allocate)
    }
    pub(super) fn export_range(
        &self,
        base: u64,
        len: usize,
        access: Access,
        allocate: impl FnOnce() -> Result<Arc<dyn crate::HardwareRange>, MemoryError>,
    ) -> Result<Option<Arc<dyn crate::HardwareRange>>, MemoryError> {
        let Some(r) = self.lookup(base) else {
            return Ok(None);
        };
        if r.template.page.backing.is_some()
            || base.checked_add(len as u64).is_none_or(|end| end > r.end)
            || r.template.page.permissions != Permissions::RW
            || access == Access::Execute
        {
            return Ok(None);
        }
        r.template.store.export_range(base, len, allocate)
    }
    // Never consult a provider on speculative neighbor installation.
    pub(super) fn private_slot(
        &self,
        slot: usize,
        base: u64,
    ) -> Result<Option<Physical>, MemoryError> {
        let original = self
            .slots
            .as_ref()
            .and_then(|slots| {
                slots.inspect(slot, |page| {
                    if page.backing.is_some() {
                        None
                    } else {
                        Physical::materialized(page, slot, base)
                    }
                })
            })
            .ok_or(MemoryError::InvalidRange)?;
        Ok(original.map(Self::local_page))
    }
    pub(super) fn fault_slot(
        &self,
        mm: &Mm,
        slot: usize,
        address: u64,
        access: Option<Access>,
    ) -> Result<Option<Physical>, MemoryError> {
        Ok(match self.resolve_slot(mm, slot, address, access)? {
            Some(PhysicalSource::Ready(page)) => Some(page),
            _ => None,
        })
    }
    pub(super) fn resolve_slot(
        &self,
        mm: &Mm,
        slot: usize,
        address: u64,
        access: Option<Access>,
    ) -> Result<Option<PhysicalSource>, MemoryError> {
        let base = address & !(PAGE_SIZE - 1);
        let source = self
            .slots
            .as_ref()
            .and_then(|slots| {
                slots.inspect(slot, |page| {
                    if let Some(backing) = page.backing.as_ref().filter(|b| !b.private_copy) {
                        SlotSource::File(FileSlot {
                            charge: page.charge.clone(),
                            provider: backing.object.clone(),
                            permissions: page.permissions,
                            code_revision: page.instruction_revision,
                            shared: backing.shared,
                            fault: backing.file_fault(),
                        })
                    } else {
                        let provider = page.backing.as_ref().map(|b| b.object.clone());
                        let source = match Physical::materialized(page, slot, base) {
                            Some(page) => PhysicalSource::Ready(page),
                            None => PhysicalSource::Immutable(Frozen {
                                origin: page.bytes.clone(),
                                charge: page.charge.clone(),
                                permissions: page.permissions,
                                code_revision: page.instruction_revision,
                                slot,
                                base,
                            }),
                        };
                        SlotSource::Local(source, provider)
                    }
                })
            })
            .ok_or(MemoryError::InvalidRange)?;
        let allow = |permissions: Permissions| {
            if let Some(access) = access.filter(|&a| !permissions.allows(a)) {
                return Err(MemoryError::Permission { address, access });
            }
            Ok(())
        };
        // Even a detached MAP_PRIVATE page can be beyond EOF. Do these
        // checks before touching physical storage or paying a COW charge.
        let check = |permissions, provider: Option<&Arc<dyn PageBacking>>| {
            allow(permissions)?;
            if let Some(provider) = provider {
                provider.check(base).map_err(|e| e.at_access(address))?;
            }
            if let Some(access) = access {
                mm.check_userfault(address, access)?;
            }
            Ok::<_, MemoryError>(())
        };
        let page = match source {
            SlotSource::Local(PhysicalSource::Ready(resident), provider) => {
                check(resident.permissions, provider.as_ref())?;
                let mut page = Self::local_page(resident);
                page.can_split = access == Some(Access::Write) && page.fork_shared;
                page
            }
            SlotSource::File(file) => {
                allow(file.permissions)?;
                return file
                    .resolve(self, mm, slot, address, access)
                    .map(|page| page.map(PhysicalSource::Ready));
            }
            SlotSource::Local(PhysicalSource::Immutable(frozen), provider) => {
                check(frozen.permissions, provider.as_ref())?;
                // A staged split is authoritative until the original slot
                // adopts it. No previous export or immutable byte may be
                // granted as writable, even after the last sibling exits.
                if let Some((crate::residency::WriteSource::Split, bytes)) = frozen.charge.written()
                {
                    let mut page = frozen.resident(bytes);
                    page.fork_shared = false;
                    page
                } else {
                    let previous = frozen.charge.frozen_page(&frozen.origin);
                    if access == Some(Access::Write)
                        && (previous.is_some()
                            || frozen.permissions.execute
                            || mm.userfault_range(address, address.saturating_add(1)))
                    {
                        frozen
                            .charge
                            .ensure_write()
                            .map_err(|e| e.at_access(address))?;
                        return Err(mm.request_fork_write(address, &frozen.charge));
                    }
                    let Some(bytes) = previous else {
                        return Ok(Some(PhysicalSource::Immutable(frozen)));
                    };
                    frozen.resident(bytes)
                }
            }
        };
        Ok(Some(PhysicalSource::Ready(page)))
    }
    fn local_page(mut page: Physical) -> Physical {
        // The last sibling may release its pre-split bytes after the
        // winner has been published. Inspect only outside the slot loan.
        if let Some((crate::residency::WriteSource::Split, bytes)) = page.charge().written() {
            page.bytes = bytes;
            page.fork_shared = false;
        }
        page
    }
    fn checked_range(
        &self,
        mm: &Mm,
        address: u64,
        access: Option<Access>,
    ) -> Result<Option<Range>, MemoryError> {
        // Retain the stable range under admission, but release the index
        // read guard before a cold provider, allocation or callback.
        let Some(r) = self.resolve(address, access)? else {
            return Ok(None);
        };
        if let Some(access) = access {
            if !r.template.page.permissions.allows(access) {
                return Err(MemoryError::Permission { address, access });
            }
            // An absent user-managed page must remain absent while its
            // handler chooses the contents. Even a cold software miss must
            // not instantiate the physical owner or publish an operand.
            mm.check_userfault(address, access)?;
        }
        Ok(Some(r))
    }

    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn resolve_sparse<T>(
        &self,
        mm: &Mm,
        address: u64,
        access: Option<Access>,
        acquire: impl FnOnce(&Range, u64) -> T,
    ) -> Result<Option<T>, MemoryError> {
        let Some(r) = self.checked_range(mm, address, access)? else {
            return Ok(None);
        };
        if r.template.page.backing.is_some() {
            return Err(mm.demand(address, r.template.page.mapping));
        }
        Ok(Some(acquire(&r, address & !(PAGE_SIZE - 1))))
    }

    pub(super) fn read(&self) -> impl core::ops::Deref<Target = Roots> + '_ {
        self.roots.read()
    }
    pub(super) fn lookup(&self, address: u64) -> Option<Range> {
        covering(&self.read().ranges, address).map(|(_, r)| r.clone())
    }
    pub(super) fn resolve(
        &self,
        address: u64,
        access: Option<Access>,
    ) -> Result<Option<Range>, MemoryError> {
        let roots = self.read();
        if let Some((_, r)) = covering(&roots.ranges, address) {
            return Ok(Some(r.clone()));
        }
        if let Some(access) = access {
            if roots.layout.at(address) == Some(Permissions::NONE) {
                return Err(MemoryError::Permission { address, access });
            }
        }
        Ok(None)
    }
}

pub(super) fn covering(ranges: &Index<Range>, address: u64) -> Option<(u64, &Range)> {
    ranges
        .range(..=address)
        .next_back()
        .filter(|(_, r)| address < r.end)
        .map(|(&a, r)| (a, r))
}

#[derive(Default)]
pub(super) struct Anonymous {
    // The original root owns every immutable range. Observing it costs a
    // single reference, with no per-VMA allocation or execution metadata.
    pub ranges: Index<Range>,
    executable: usize,
}
impl Anonymous {
    fn roots(&self, layout: &Layout) -> Roots {
        Roots {
            ranges: self.ranges.clone(),
            layout: layout.read().index.clone(),
        }
    }
    pub(super) fn refresh(&self, mappings: &Mappings, mm: &Mm) {
        let mut next = self.roots(&mm.region_layout);
        // Last release may call a provider. Drop the previous handles
        // after the publication lock is gone.
        mappings.roots.edit(|old| core::mem::swap(old, &mut next));
    }
    // The caller holds the current slot index. A grant to update sparse
    // ranges on an obsolete software reader does not grant publication.
    pub(super) fn publish(&self, mappings: &Arc<Mappings>, mm: &Mm) {
        self.refresh(mappings, mm);
        drop(mm.mappings.replace(Some(mappings.clone())));
    }
}
impl Original {
    pub(super) fn observe_mappings(
        &self,
        code: Option<Arc<core::sync::atomic::AtomicU64>>,
        hardware: bool,
    ) -> Arc<Mappings> {
        let mappings = Arc::new(Mappings {
            pages: self.pages.clone(),
            slots: (!self.pages.is_empty()).then(Default::default),
            code,
            hardware,
            roots: SingleWriter::new(self.anonymous.roots(&self.mm.region_layout)),
        });
        self.frames.expose(mappings.slots.as_ref());
        drop(self.mm.mappings.replace(Some(mappings.clone())));
        mappings
    }
    pub(super) fn live_mappings(&self) -> Option<Arc<Mappings>> {
        let m = self.mm.mappings.load()?;
        if !m.pages.shares_root(&self.pages) {
            return None;
        }
        let layout = self.mm.region_layout.read().index.clone();
        let current = m.read();
        let same = current.ranges.shares_root(&self.anonymous.ranges)
            && current.layout.shares_root(&layout);
        drop(current);
        same.then_some(m)
    }
}
impl Anonymous {
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn executable(&self) -> bool {
        self.executable != 0
    }

    fn put(&mut self, base: u64, range: Range) {
        #[cfg(test)]
        note_index_visit();
        self.executable += usize::from(range.template.page.permissions.execute);
        assert!(self.ranges.insert(base, range).is_none());
    }
    fn take(&mut self, base: u64) -> Range {
        let old = self.ranges.remove(&base).unwrap();
        self.executable -= usize::from(old.template.page.permissions.execute);
        old
    }
    pub fn containing(&self, address: u64) -> Option<(u64, &Range)> {
        covering(&self.ranges, address)
    }
    pub fn page(&self, address: u64) -> Option<&Page> {
        Some(&self.containing(address)?.1.template.page)
    }
    pub fn overlaps(&self, start: u64, end: u64) -> bool {
        self.ranges
            .range(..end)
            .next_back()
            .is_some_and(|(_, r)| start < r.end)
    }
    pub fn bytes(&self) -> usize {
        self.ranges.iter().map(|(&a, r)| (r.end - a) as usize).sum()
    }
    pub fn remove(&mut self, start: u64, end: u64) {
        self.cut(start, end, |_, _| {});
    }
    /// Hand off the part of each VMA inside [start, end) exactly once.
    /// The original mm keeps both sides, with the same backing.
    fn cut(&mut self, start: u64, end: u64, mut visit: impl FnMut(u64, Range)) {
        if start >= end {
            return;
        }
        let mut edge = self
            .ranges
            .range(..start)
            .next_back()
            .filter(|(_, vma)| start < vma.end)
            .map(|(&base, _)| base);
        while let Some(a) = edge
            .take()
            .or_else(|| self.ranges.range(start..end).next().map(|(&a, _)| a))
        {
            let mut r = self.take(a);
            if a < start {
                let mut left = r.clone();
                left.end = start;
                self.put(a, left);
            }
            if r.end > end {
                self.put(end, r.clone());
                r.end = end;
            }
            visit(a.max(start), r);
        }
    }
    pub(super) fn extract(&mut self, start: u64, end: u64) -> Vec<(u64, Range)> {
        let mut old = Vec::new();
        self.cut(start, end, |base, vma| old.push((base, vma)));
        old
    }
    pub fn insert(&mut self, start: u64, end: u64, page: Page, account: &Arc<Account>) {
        let template = Template::new(page, Store::new(account.clone()));
        self.insert_template(start, end, Arc::new(template));
    }
    pub(super) fn insert_template(
        &mut self,
        mut start: u64,
        mut end: u64,
        mut template: Arc<Template>,
    ) {
        debug_assert!(start < end && !self.overlaps(start, end));
        if let Some((&a, r)) = self.ranges.range(..start).next_back() {
            if r.end == start && r.template.compatible(&template) {
                start = a;
                template = r.template.clone();
                self.take(a);
            }
        }
        if self
            .ranges
            .get(&end)
            .is_some_and(|r| r.template.compatible(&template))
        {
            end = self.take(end).end;
        }
        self.put(start, Range { end, template });
    }
    // Replacing a cached file page does not discard an existing private
    // copy. A later truncate must still find that copy, even in an idle
    // child which has never faulted the inherited page.
    pub(super) fn retire_invalidated(
        &self,
        changes: &[core::ops::Range<u64>],
    ) -> Vec<(u64, Option<u64>)> {
        let mut keep = Vec::new();
        for change in changes {
            for (at, range) in self.overlapping(change.start, change.end) {
                let template = &range.template;
                if template.page.backing.as_ref().is_some_and(|b| b.shared) {
                    template
                        .store
                        .forget_windows(at.max(change.start), range.end.min(change.end));
                    continue;
                }
                if template.page.backing.is_none() {
                    continue;
                }
                let first = at.max(change.start);
                let end = range.end.min(change.end);
                for shard in template.store.snapshots(first, end) {
                    for (&base, resident) in shard.pages.range(first..end) {
                        let Some(page) = resident.descriptor() else {
                            continue;
                        };
                        let Some(b) = page.backing.as_ref().filter(|b| b.private_copy) else {
                            continue;
                        };
                        if b.private_current() {
                            keep.push((base, b.file_offset(base)));
                        } else {
                            resident.charge().retire_mapping();
                            template.store.remove(base);
                        }
                    }
                }
            }
        }
        keep
    }
    /// Count live resident pages directly. The VMA's template charge never
    /// represents the individually faulted pages. Split VMAs can share one
    /// store, so only inspect addresses still covered by each live range.
    pub(super) fn resident_count(&self) -> usize {
        let mut count = 0;
        for (&start, range) in &self.ranges {
            let store = &range.template.store;
            if store.native {
                // A failed native residency query contributes only the pages
                // actually observed. Never allocate a dense VM-sized bitmap.
                let _ = store.visit_resident(start, range.end, |_, _, _| count += 1);
            } else {
                for shard in store.shards.populated() {
                    count += shard.inspect(|s| {
                        // Prepaid extents are fully resident and disjoint
                        // from materialized leaves. Count VMA intersections.
                        let bytes = s
                            .ranges
                            .range(..range.end)
                            .map(|(&at, r)| {
                                (at + r.len as u64)
                                    .min(range.end)
                                    .saturating_sub(at.max(start))
                            })
                            .sum::<u64>();
                        (bytes / PAGE_SIZE) as usize
                            + s.windows(start, range.end)
                                .map(|(_, r)| (r.alias.live() & r.bits()).count_ones() as usize)
                                .sum::<usize>()
                            + s.pages
                                .range(start..range.end)
                                .filter(|(_, p)| p.charge().resident())
                                .count()
                    });
                }
            }
        }
        count
    }
    pub fn populated(&self) -> Vec<u64> {
        let mut pages = self.try_populated().expect("anonymous index exhausted");
        for (&start, range) in &self.ranges {
            for s in range.template.store.snapshots(start, range.end) {
                s.visit_windows(start, range.end, |at, _, _| pages.push(at));
            }
        }
        pages
    }
    pub(super) fn try_populated(&self) -> Result<Vec<u64>, MemoryError> {
        let mut seen = BTreeSet::new();
        let mut pages = Vec::new();
        for range in self.ranges.values() {
            if seen.insert(Arc::as_ptr(&range.template.store) as usize) {
                let first = pages.len();
                range.template.store.collect_populated(&mut pages)?;
                let mut next = first;
                for i in first..pages.len() {
                    if self
                        .containing(pages[i])
                        .is_some_and(|(_, r)| Arc::ptr_eq(&r.template.store, &range.template.store))
                    {
                        pages[next] = pages[i];
                        next += 1;
                    }
                }
                pages.truncate(next);
            }
        }
        Ok(pages)
    }
    pub fn prune(&self, changes: &[Retirement]) {
        self.detach(changes.iter()).release();
    }

    // Only detach original index entries with the mapping writer held.
    // The retiring CPU can release the objects after opening fault admission.
    pub(super) fn detach<'a>(&self, changes: impl Iterator<Item = &'a Retirement>) -> Detached {
        let mut removed = Detached::default();
        let mut sampled_account = None;
        for change in changes {
            #[cfg(test)]
            note_prune_scope();
            let first = change.start & !(HARDWARE_MAPPING_CHUNK_SIZE - 1);
            let retained = |r: &Range| Arc::ptr_eq(&r.template.store, &change.store);
            let partial = self
                .overlapping(change.start, change.end)
                .any(|(_, r)| retained(r));
            for shard in change.store.shards.populated() {
                if !shard.inspect(|s| {
                    s.pages.range(change.start..change.end).next().is_some()
                        || s.ranges.range(first..change.end).next().is_some()
                        || s.windows(change.start, change.end).next().is_some()
                }) {
                    continue;
                }
                // Select and unlink in the same version. A racing publication
                // replays this edit, without releasing anything from its winner.
                let (pages, extents, shmem) = shard.edit(|s| {
                    let mut shmem = Vec::new();
                    if !s.shmem.is_empty() {
                        let mut cursor = change.start;
                        for (at, keep) in self
                            .overlapping(change.start, change.end)
                            .filter(|(_, r)| retained(r))
                        {
                            if at > cursor {
                                s.detach_windows(cursor, at, change.moved_end, &mut shmem);
                            }
                            cursor = keep.end.min(change.end);
                        }
                        if cursor < change.end {
                            s.detach_windows(cursor, change.end, change.moved_end, &mut shmem);
                        }
                    }
                    let mut pages = Vec::new();
                    let mut extents = Vec::new();
                    let keys: Vec<_> = s
                        .pages
                        .range(change.start..change.end)
                        .filter_map(|(&base, _)| {
                            #[cfg(test)]
                            note_prune_visit();
                            (!partial || !self.containing(base).is_some_and(|(_, r)| retained(r)))
                                .then_some(base)
                        })
                        .collect();
                    for base in keys {
                        pages.push((base, s.pages.remove(&base).unwrap()));
                    }
                    let mut cuts = Vec::new();
                    for (&base, r) in s.ranges.range(first..change.end) {
                        let end = base + r.len as u64;
                        if matches!(r.charge, RangeCharge::Native(_)) {
                            if !self
                                .overlapping(base, end)
                                .any(|(_, range)| retained(range))
                            {
                                cuts.push((base, None));
                            }
                            continue;
                        }
                        let mut lo = base.max(change.start);
                        let hi = end.min(change.end);
                        if lo >= hi {
                            continue;
                        }
                        for (at, keep) in self.overlapping(lo, hi).filter(|(_, r)| retained(r)) {
                            if lo < at {
                                cuts.push((base, Some((lo, at))));
                            }
                            lo = keep.end.min(hi);
                        }
                        if lo < hi {
                            cuts.push((base, Some((lo, hi))));
                        }
                    }
                    // Work from the right so every prefix keeps its original key.
                    for (base, cut) in cuts.into_iter().rev() {
                        extents.push(match cut {
                            Some((lo, hi)) => s.extract_paid(base, lo, hi),
                            None => s.ranges.remove(&base).unwrap(),
                        });
                    }
                    (pages, extents, shmem)
                });
                removed.shmem.extend(shmem);
                removed.pages.extend(pages);
                let account = &change.store.account;
                for extent in &extents {
                    if let RangeCharge::Paid(ticket) = &extent.charge {
                        ticket.release(extent.len);
                        #[cfg(all(
                            feature = "native-code",
                            target_arch = "aarch64",
                            any(target_os = "linux", target_os = "android")
                        ))]
                        if let RangeStorage::Fastmem(run) = &extent.storage {
                            run.release(extent.offset, extent.len);
                        }
                    } else if account.note_native_retire(extent.len)
                        && sampled_account != Some(Arc::as_ptr(account))
                    {
                        account.peak_bytes();
                        sampled_account = Some(Arc::as_ptr(account));
                    }
                }
                removed.extents.extend(extents);
            }
        }
        removed
    }
    /// Prepare a private, relocated index before removing either VMA. Move
    /// ownership of the same byte and charge objects. A CPU completing an
    /// access through the old PTE therefore writes the actual moved page.
    /// Holes and untouched ranges require no iteration or resident charge.
    pub(super) fn relocated_store(
        &self,
        old: u64,
        end: u64,
        new: u64,
        account: &Arc<Account>,
    ) -> Result<Arc<Store>, MemoryError> {
        let native = account.native_allowed()
            || self
                .overlapping(old, end)
                .any(|(_, r)| r.template.store.native);
        let mut target = Store::try_store(account.clone(), native)?;
        if self
            .overlapping(old, end)
            .any(|(_, r)| r.template.store.coarse)
        {
            Arc::get_mut(&mut target).unwrap().coarse = true;
        }
        let insert = |address: u64, owner: &Resident| {
            let moved = new + (address - old);
            let prior = target
                .shard(moved)
                .edit(|s| s.pages.insert(moved, owner.clone()));
            debug_assert!(prior.is_none());
        };
        for (base, range) in self.overlapping(old, end) {
            let lo = base.max(old);
            let hi = range.end.min(end);
            for shard in range.template.store.snapshots(lo, hi) {
                for (address, span) in shard.windows(lo, hi) {
                    target.install_window(new + (address - old), span);
                }
                for (&address, owner) in shard.pages.range(lo..hi) {
                    insert(address, owner);
                }
                // Even a cold subpage can still be written through an old
                // translation. Keep the extent sparse and split it only at
                // the destination's hardware stripe boundaries. Partial
                // windows can serve faults but cannot export the whole block.
                let first = shard.covering(lo).map_or(lo, |(start, _)| start);
                for (&start, extent) in shard.ranges.range(first..hi) {
                    let stop = hi.min(start + extent.len as u64);
                    let mut address = lo.max(start);
                    if matches!(extent.charge, RangeCharge::Paid(_)) {
                        // Old and staged roots can coexist or the move can
                        // abort. Share the same leaf charges across that cut.
                        for at in (address..stop).step_by(PAGE_SIZE as usize) {
                            insert(at, &range.template.store.get(at));
                        }
                        continue;
                    }
                    while address < stop {
                        let at = new + (address - old);
                        let room = HARDWARE_MAPPING_CHUNK_SIZE - at % HARDWARE_MAPPING_CHUNK_SIZE;
                        let len = room.min(stop - address) as usize;
                        let part = NativeRange {
                            offset: extent.offset + (address - start) as usize,
                            len,
                            ..extent.clone()
                        };
                        let prior = target.shard(at).edit(|s| s.ranges.insert(at, part.clone()));
                        debug_assert!(prior.is_none());
                        account.retain_native_index(len);
                        address += len as u64;
                    }
                }
            }
        }
        Ok(target)
    }
    pub fn overlapping(&self, start: u64, end: u64) -> impl Iterator<Item = (u64, &Range)> {
        spans(&self.ranges, start, end)
    }
    /// Rebind only stores that change budget, need their native runs
    /// withdrawn or can now issue coarse grants. Split VMAs sharing a store
    /// still share it after the transaction. No execution projection is built.
    pub(super) fn rebind(&self, change: &mut residency::Rebind<'_>) -> Result<Self, MemoryError> {
        let mut ranges = self.ranges.clone();
        let mut replacements = BTreeMap::new();
        let mut pages = Vec::new();
        for (&start, r) in &self.ranges {
            let store = &r.template.store;
            let same = Arc::ptr_eq(&store.account, change.account);
            if same
                && (store.native || !change.native)
                && !store
                    .shards
                    .populated()
                    .any(|shard| shard.inspect(|s| !s.ranges.is_empty()))
            {
                continue;
            }
            // Only a split store needs a transaction-wide association.
            // An unsplit VMA never enters an auxiliary index. Extra readers
            // can only cause a redundant entry, not a missed sibling.
            let shared = Arc::strong_count(&r.template) > 1 || Arc::strong_count(store) > 1;
            let mut template = (*r.template).clone();
            let pending = shared.then(|| replacements.entry(Arc::as_ptr(store)));
            template.store = match pending {
                Some(alloc::collections::btree_map::Entry::Occupied(done)) => {
                    Arc::clone(done.get())
                }
                entry => {
                    let mut replacement = Store::try_store(change.account.clone(), change.native)?;
                    if r.template
                        .page
                        .backing
                        .as_ref()
                        .is_some_and(|b| b.shared && b.object.shmem().is_some())
                    {
                        Arc::get_mut(&mut replacement).unwrap().coarse = true;
                        store.rebind_windows(&replacement)?;
                    }
                    pages.clear();
                    store.collect_populated(&mut pages)?;
                    for &base in &pages {
                        if self
                            .containing(base)
                            .is_some_and(|(_, range)| Arc::ptr_eq(store, &range.template.store))
                        {
                            replacement.install(base, store.rebind_page(base, change)?);
                        }
                    }
                    if let Some(alloc::collections::btree_map::Entry::Vacant(entry)) = entry {
                        entry.insert(replacement.clone());
                    }
                    replacement
                }
            };
            if !same {
                template.page.charge = Charge::try_new(change.account)?;
            }
            ranges.get_mut(&start).unwrap().template = crate::fork::try_arc(template)?;
        }
        Ok(Self {
            ranges,
            executable: self.executable,
        })
    }
    pub(super) fn try_fork(
        &self,
        account: &Arc<Account>,
        view: Option<&pressure::ForkView>,
        layout: &mut region_layout::RegionLayout,
    ) -> Result<Self, MemoryError> {
        let mut child = Self::default();
        for (&a, range) in &self.ranges {
            if let Some(view) = view {
                view.check()?;
            }
            if !range.template.page.inherit_on_fork() {
                // Exclude the VMA at construction. Unmapping a copy would
                // close the parent's device while it is still in use.
                layout.replace(a, range.end, None);
                continue;
            }
            let mut page = range.template.page.clone();
            page.charge = Charge::try_new(account)?;
            child.put(
                a,
                Range {
                    end: range.end,
                    template: crate::fork::try_arc(Template::new(
                        page,
                        Store::try_new(account.clone())?,
                    ))?,
                },
            );
        }
        Ok(child)
    }
}
impl Memory {
    /// Original task/mm custody serializes address selection and insertion.
    /// No previous PTE can name this hole. Keep earlier retirements intact,
    /// including an old mapping at the same VA whose shootdown is in flight.
    /// The caller must only install a sparse VMA, without eager population.
    pub fn insert_sparse_live<T, E>(
        &mut self,
        address: u64,
        len: u64,
        insert: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Option<Result<T, E>> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().insert_sparse_live(address, len, insert);
        }
        if !self.hardware_mappings() || !self.is_free(address, len) {
            return None;
        }
        let root = self.owner.live_mappings()?;
        let pending = self.owner.edits.sparse;
        let ranges = core::mem::take(&mut self.owner.edits.ranges);
        let result = insert(self);
        self.owner.edits.ranges = ranges;
        self.owner.edits.sparse = pending;
        if result.is_ok() {
            debug_assert!(root.pages.shares_root(&self.owner.pages));
            self.owner.anonymous.publish(&root, &self.owner.mm);
        }
        Some(result)
    }

    /// Publish a new RW anonymous range to existing execution Views. No old
    /// address, permission, byte owner, software alias or cached TLB is edited.
    /// As for protect_additive, false requests the original joined operation
    /// before any side effect if the current readers need a different root.
    pub fn map_anonymous_live(&mut self, address: u64, len: u64) -> Result<bool, MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().map_anonymous_live(address, len);
        }
        let end = Self::mapping_end(address, len)?;
        if !self.is_free(address, len) {
            return Err(MemoryError::Overlap(address));
        }
        let observing = self.owner.live_mappings();
        if observing.is_none() && self.has_accessors() {
            return Ok(false);
        }
        self.admit_region(address, end, Some(Permissions::RW), None)?;
        self.invalidate_proc_reads(address, end);
        self.advance_mapping_revision(address, end, Some(Permissions::RW));
        let page = self.anonymous_page(Permissions::RW);
        let original = &mut *self.owner;
        original
            .anonymous
            .insert(address, end, page, &original.mm.account);
        if let Some(reader) = observing {
            original.anonymous.publish(&reader, &original.mm);
        }
        self.note_anonymous_change(address, end);
        self.owner.revision = self.owner.revision.wrapping_add(1);
        self.invalidate_translations();
        Ok(true)
    }
    pub(super) fn note_anonymous_change(&mut self, start: u64, end: u64) {
        self.owner.edits.sparse = true;
        if !self.owner.projected() && !self.owner.mm.tracking_mappings() {
            return;
        }
        if let Some(last) = self.owner.edits.ranges.last_mut() {
            if start >= last.start && start <= last.end {
                last.end = last.end.max(end);
                return;
            }
        }
        self.owner.edits.ranges.push(start..end);
    }
    pub(super) fn retire_anonymous_range(&mut self, start: u64, end: u64) {
        self.retire_anonymous_move(start, end, None);
    }
    pub(super) fn retire_anonymous_move(
        &mut self,
        start: u64,
        end: u64,
        moved: Option<&core::ops::Range<u64>>,
    ) {
        let active = self.has_accessors();
        let original = &mut *self.owner;
        for (base, r) in original.anonymous.overlapping(start, end) {
            let a = base.max(start);
            let b = r.end.min(end);
            if let Some((backing, layout)) = r
                .template
                .page
                .backing
                .as_ref()
                .and_then(|p| Some((p, p.object.layout()?)))
            {
                let mut retired = a;
                if let Some(dest) = moved {
                    let keep = b.min(start + (dest.end - dest.start));
                    if a < keep {
                        if dest.start != start {
                            original.mm.file_mappings.relocate(
                                layout.identity(),
                                a..keep,
                                backing.file_offset(a),
                                dest.start + (a - start),
                            );
                        }
                        retired = keep;
                    }
                }
                if retired < b {
                    original.mm.file_mappings.forget(
                        layout.identity(),
                        retired,
                        b,
                        backing.file_offset(retired),
                        active,
                    );
                    if active {
                        original.retiring_layouts.insert(layout.identity());
                    }
                }
            }
            if let Some(last) = original.anonymous_retired.last_mut() {
                if moved.is_none()
                    && last.moved_end == 0
                    && Arc::ptr_eq(&last.store, &r.template.store)
                    && a >= last.start
                    && a <= last.end
                {
                    last.end = last.end.max(b);
                    continue;
                }
            }
            original.anonymous_retired.push(Retirement {
                file: r.template.page.backing.is_some(),
                moved_end: moved.map_or(0, |dest| (start + (dest.end - dest.start)).min(b)),
                start: a,
                end: b,
                store: r.template.store.clone(),
            });
        }
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn anonymous_index_changes(&self) -> Vec<core::ops::Range<u64>> {
        let mut ranges = self.owner.edits.ranges.clone();
        ranges.extend(self.owner.anonymous_retired.iter().map(|r| r.start..r.end));
        ranges.extend(
            self.owner
                .edits
                .explicit
                .iter()
                .map(|&base| base..base + PAGE_SIZE),
        );
        ranges.sort_unstable_by_key(|r| r.start);
        let mut merged: Vec<core::ops::Range<u64>> = Vec::new();
        for r in ranges {
            if let Some(last) = merged.last_mut() {
                if r.start <= last.end {
                    last.end = last.end.max(r.end);
                    continue;
                }
            }
            merged.push(r);
        }
        merged
    }
    pub(super) fn anonymous_page(&self, permissions: Permissions) -> Page {
        self.mapping_page(permissions, Arc::new(PageBytes::Zero))
    }
    pub(super) fn mapping_page(&self, permissions: Permissions, bytes: Arc<PageBytes>) -> Page {
        Page {
            bytes,
            charge: Charge::new(&self.owner.mm.account),
            permissions,
            instruction_revision: self.owner.code_revision,
            backing: None,
            mapping: self.owner.code_revision,
            data_revision: 0,
            #[cfg(any(feature = "software-execution", test))]
            translation_dirty: false,
        }
    }
    fn activate_fork_write(&mut self, base: u64, binding: &alloc::sync::Weak<dyn Send + Sync>) {
        // A newer fork revokes the paid write. A remap replaces its charge.
        // Neither can inherit the previous request. No execution descriptor
        // is required even when the memory owner has not been projected.
        let matches = |charge: &Arc<Charge>| {
            core::ptr::addr_eq(Arc::as_ptr(charge), binding.as_ptr()) && charge.write_ready()
        };
        if let Some(&index) = self.owner.pages.get(&base) {
            let page = self.owner.frames[index].as_ref().unwrap();
            if !matches(&page.charge) || !page.permissions.write {
                return;
            }
            if let Some(backing) = page.backing.as_ref() {
                if backing.shared {
                    return;
                }
                if !backing.private_current() {
                    // The original slot remains charged and the old read
                    // mapping is revoked even if the subsequent load parks.
                    let Some(old) = backing.file_fault().filter(|f| !f.private) else {
                        return;
                    };
                    let Some(input) = crate::backing::FileInput::new(&backing.object, false) else {
                        return;
                    };
                    let copy = crate::backing::FileFault::new(input, true);
                    if !backing.install_file_fault(Some(&old), &copy) {
                        return;
                    }
                }
            }
            page.charge.finish_joined_fork();
            if self.owner.edits.explicit.insert(base) {
                self.invalidate_translations();
                self.owner.revision = self.owner.revision.wrapping_add(1);
            }
        } else if let Some((_, range)) = self.owner.anonymous.containing(base) {
            let template = &range.template;
            let Some(resident) = template
                .store
                .lookup(base)
                .filter(|r| template.page.permissions.write && matches(r.charge()))
            else {
                return;
            };
            if template.page.backing.is_none() {
                self.materialize_descriptors(base, PAGE_SIZE as usize);
                return;
            }
            let Some(page) = resident.descriptor() else {
                return;
            };
            let Some(backing) = page.backing.as_ref().filter(|b| !b.shared) else {
                return;
            };
            if page.mapping != template.page.mapping || backing.object.check(base).is_err() {
                return;
            }
            // Only a real COW waits for the last reader. No new file IO
            // here. A replaced source is resolved by the retrying fault.
            let split = if backing.private_current() {
                if Arc::strong_count(&page.bytes) == 1 {
                    return;
                }
                let Some(bytes) = page.bytes.shared() else {
                    return;
                };
                resident
                    .charge()
                    .prepare_fork_storage(|| {
                        crate::fork::try_arc(SharedPage::new(bytes.snapshot()))
                    })
                    .and_then(|fresh| resident.split(fresh, || {}))
            } else if !backing.private_copy {
                let Some(bytes) = backing.object.shared_page() else {
                    return;
                };
                resident.detach_file(&page, &bytes).map(drop)
            } else {
                return;
            };
            if let Err(error) = split {
                backing.copy_failed(error);
                return;
            }
            resident.charge().finish_joined_fork();
            self.note_anonymous_change(base, base + PAGE_SIZE);
            self.invalidate_translations();
            self.owner.revision = self.owner.revision.wrapping_add(1);
        }
    }
    /// Resolve isolated misses one at a time. Once an adjacent descriptor
    /// proves a run, prepare a bounded cluster in that direction with one
    /// interval edit. Never cross a split, populate bytes or spend RSS here.
    fn activate_provider(&mut self, base: u64, mapping: u64) {
        let Some((start, range)) = self.owner.anonymous.containing(base) else {
            return;
        };
        if range.template.page.mapping != mapping || range.template.page.backing.is_none() {
            return;
        }
        let adjacent = |addr: &u64| {
            self.owner
                .pages
                .get(addr)
                .and_then(|&i| self.owner.frames[i].as_ref())
                .is_some_and(|p| p.mapping == mapping && p.backing.is_some())
        };
        let forward = base.checked_sub(PAGE_SIZE).as_ref().is_some_and(adjacent);
        let backward = !forward && adjacent(&(base + PAGE_SIZE));
        // Speculative descriptors occupy both the original and worker
        // tables. On a shared physical heap, two adjacent faults alone do
        // not justify resolving a whole run. Grow from *resident* pages
        // traversed in this direction. A speculative neighbour cannot start
        // another wave. Cap the lookback at one leaf of the page table.
        let cluster = if (forward || backward) && self.shares_physical_heap() {
            let leaf = PAGE_SIZE as usize / core::mem::size_of::<Page>();
            let recent = (1..leaf)
                .take_while(|&step| {
                    let delta = step as u64 * PAGE_SIZE;
                    let addr = if forward {
                        base.checked_sub(delta)
                    } else {
                        base.checked_add(delta)
                    };
                    addr.and_then(|at| self.owner.pages.get(&at))
                        .and_then(|&i| self.owner.frames[i].as_ref())
                        .is_some_and(|p| {
                            p.mapping == mapping && p.backing.is_some() && p.charge.resident()
                        })
                })
                .count();
            recent + 1
        } else {
            256
        };
        let store = range.template.store.clone();
        let template = range.template.clone();
        let end = range.end;
        let mut lo = base;
        let mut hi = base + PAGE_SIZE;
        self.invalidate_translations();
        for n in 0..cluster {
            // The task already requested the first page. The mm owner
            // cannot wait for reclaim here, so shed speculative work.
            if n != 0 && self.below_physical_low() {
                break;
            }
            let at = if n == 0 {
                base
            } else if forward && hi < end {
                hi
            } else if backward && lo > start {
                lo - PAGE_SIZE
            } else {
                break;
            };
            let page = if n == 0
                || store.lookup(at).is_some()
                || template
                    .page
                    .backing
                    .as_ref()
                    .is_some_and(|b| b.shared && b.object.shmem().is_some())
            {
                self.take_sparse_page(at)
            } else {
                let mut page = template.page.clone();
                if page.backing.as_mut().unwrap().try_resolve(at).is_err() {
                    break;
                }
                page.charge = Charge::new(&self.owner.mm.account);
                page.register_backing();
                page
            };
            lo = lo.min(at);
            hi = hi.max(at + PAGE_SIZE);
            self.insert_owned_page(at, page);
        }
        self.retire_anonymous_range(lo, hi);
        self.owner.anonymous.remove(lo, hi);
        self.owner.edits.sparse = true;
        self.owner.revision = self.owner.revision.wrapping_add(1);
    }
    pub(super) fn materialize_descriptors(&mut self, address: u64, len: usize) {
        if self.owner.anonymous.ranges.is_empty() || len == 0 {
            return;
        }
        #[cfg(any(feature = "software-execution", test))]
        let base = address & !(PAGE_SIZE - 1);
        #[cfg(any(feature = "software-execution", test))]
        if len <= (PAGE_SIZE - address % PAGE_SIZE) as usize
            && self.cached_translation(base).is_some_and(|entry| {
                entry.matches(base, Translation::VALID) && entry.frame & TOKEN == 0
            })
        {
            return;
        }
        let end = address + len as u64;
        for base in (address & !(PAGE_SIZE - 1)..end).step_by(PAGE_SIZE as usize) {
            if self.owner.anonymous.page(base).is_none() {
                continue;
            }
            let range = self.owner.anonymous.containing(base).unwrap().1;
            let mut page = if range.template.page.backing.is_none()
                && !self.has_accessors()
                && range.template.store.lookup(base).is_none()
                && !range.template.store.native_contains(base)
            {
                let mut page = range.template.page.clone();
                page.charge = Charge::new(&self.owner.mm.account);
                page
            } else {
                self.take_sparse_page(base)
            };
            if !self.has_accessors() {
                let range = self.owner.anonymous.containing(base).unwrap().1;
                range.template.store.remove(base);
                if !page.charge.retains_contents() {
                    page.bytes = Arc::new(PageBytes::Zero);
                }
            }

            self.invalidate_translations();
            self.retire_anonymous_range(base, base + PAGE_SIZE);
            self.owner.anonymous.remove(base, base + PAGE_SIZE);
            self.insert_owned_page(base, page);
            self.owner.edits.sparse = true;
            self.owner.revision = self.owner.revision.wrapping_add(1);
        }
    }
    pub(super) fn insert_owned_page(&mut self, base: u64, page: Page) {
        self.try_insert_owned_page(base, page)
            .expect("page table exhausted")
    }
    pub(super) fn try_insert_owned_page(
        &mut self,
        base: u64,
        page: Page,
    ) -> Result<(), MemoryError> {
        if let Some(&frame) = self.owner.pages.get(&base) {
            self.owner.frames[frame] = Some(page);
        } else {
            let frame = if let Some(frame) = self.owner.free_frames.pop() {
                self.owner.frames[frame] = Some(page);
                frame
            } else {
                self.owner.frames.try_push(Some(page))?;
                self.owner.frames.len() - 1
            };
            self.owner.pages.insert(base, frame);
        }
        if self.owner.projected() || self.owner.mm.tracking_mappings() {
            self.owner.edits.explicit.insert(base);
        }
        Ok(())
    }
    pub(super) fn sparse_page(&self, base: u64) -> &Page {
        let descriptor = self
            .sparse_descriptor(base)
            .expect("sparse descriptor exhausted");
        let pointer = Arc::as_ptr(&descriptor.page);
        descriptor.publish();
        // SAFETY: the live mapping pins the resident and its installed Page.
        // Under &Memory all subsequent accesses find the same descriptor,
        // including fork. Replacement, transfer or pruning of the current
        // owner requires a mapping change under &mut Memory, or complete
        // hardware custody that forbids borrowing the original mm until
        // the entire admitted cohort rejoins.
        unsafe { &*pointer }
    }
    fn take_sparse_page(&mut self, base: u64) -> Page {
        let descriptor = self
            .sparse_descriptor(base)
            .expect("sparse descriptor exhausted");
        Arc::unwrap_or_clone(descriptor.page)
    }
    pub(super) fn sparse_descriptor(&self, base: u64) -> Result<Descriptor, MemoryError> {
        let range = self
            .owner
            .anonymous
            .containing(base)
            .expect("anonymous translation")
            .1;
        let template = &range.template.page;
        // Kernel copies, debugger reads and software CPUs must take the same
        // range bit as an ordinary file fault. Creating an anonymous zero
        // owner here would leave both the interval and a page paying RSS.
        let resident = if template
            .backing
            .as_ref()
            .is_some_and(|b| b.shared && b.object.shmem().is_some())
        {
            range.template.store.file_owner(base, template)?.0
        } else {
            range.template.store.get(base)
        };
        let previous = resident.with_owner(|owner| owner.clone());
        if let Owner::Described(p) = &previous {
            if p.instruction_revision == template.instruction_revision
                && p.permissions == template.permissions
                && p.mapping == template.mapping
            {
                return Ok(Descriptor {
                    resident,
                    page: p.clone(),
                    pending: false,
                });
            }
        }
        // A rights change or move needs a replaceable descriptor. Promote
        // only that slot, retaining the original page through publication.
        let resident = if let Resident::Shared(old) = &resident {
            let promoted = Resident::try_new(Mutable {
                charge: old.charge.clone(),
                owner: Owner::Described(old.clone()).into(),
            })?;
            range.template.store.shard(base).edit(|s| {
                let current = s.pages.get_mut(&base).expect("live file page");
                if current.same(&resident) {
                    *current = promoted.clone();
                }
                current.clone()
            })
        } else {
            resident
        };
        let mut page = template.clone();
        page.charge = resident.charge().clone();
        if let Some(backing) = &mut page.backing {
            if let Owner::Described(old) = &previous {
                if old.mapping == template.mapping {
                    page.bytes = old.bytes.clone();
                    page.backing = old.backing.clone();
                } else {
                    backing.resolve(base);
                    page.register_backing();
                }
            } else {
                backing.resolve(base);
                page.register_backing();
            }
        } else {
            // A new VMA revision may change rights or move this page,
            // but cannot sever an existing COW share.
            page.bytes = match previous {
                Owner::Private(bytes) => crate::fork::try_arc(PageBytes::Concurrent(bytes))?,
                Owner::Forked(bytes) => bytes,
                Owner::Described(page) => page.bytes.clone(),
            };
        }
        Ok(Descriptor {
            resident,
            page: crate::fork::try_arc(page)?,
            pending: true,
        })
    }
    pub(super) fn invalidate_sparse_translations(&mut self) {
        // Readers of a retired generation must not follow a new root.
        // Metadata refresh at the next access preserves physical ownership.
        drop(self.owner.mm.mappings.take());
        self.owner.edits.sparse = true;
        self.invalidate_translations();
    }
}

#[cfg(test)]
trames_shared::thread_local! {
    static PRUNE_VISITS: Cell<usize> = const { Cell::new(0) };
    static INDEX_VISITS: Cell<usize> = const { Cell::new(0) };
    static PRUNE_SCOPES: Cell<usize> = const { Cell::new(0) };
    static REGION_LISTS: Cell<usize> = const { Cell::new(0) };
}
#[cfg(test)]
pub(crate) fn note_prune_visit() {
    PRUNE_VISITS.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
pub(crate) fn note_region_list() {
    REGION_LISTS.with(|count| count.set(count.get() + 1));
}
#[cfg(test)]
pub(crate) fn note_prune_scope() {
    PRUNE_SCOPES.with(|count| count.set(count.get() + 1));
}
#[cfg(test)]
pub(crate) fn note_index_visit() {
    INDEX_VISITS.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    #[test]
    fn pruning_releases_native_owners_in_address_order_outside_shard_locks() {
        #[repr(align(4096))]
        struct Bytes([u8; 4096]);
        struct Probe {
            bytes: Box<core::cell::UnsafeCell<Bytes>>,
            base: u64,
            store: alloc::sync::Weak<Store>,
            retired: Arc<Mutex<Vec<(u64, bool)>>>,
        }
        // SAFETY: retained aligned test bytes; no concurrent byte actor runs.
        unsafe impl Send for Probe {}
        unsafe impl Sync for Probe {}
        unsafe impl crate::HardwareStorage for Probe {
            fn pointer(&self) -> *mut u8 {
                unsafe { core::ptr::addr_of_mut!((*self.bytes.get()).0).cast() }
            }
            fn physical_address(&self) -> u64 {
                self.base
            }
            fn begin_host_access(&self) {}
            fn end_host_access(&self) {}
        }
        impl Drop for Probe {
            fn drop(&mut self) {
                let store = self.store.upgrade().unwrap();
                let unlocked = store
                    .shards
                    .populated()
                    .all(|shard| shard.inspect(|s| s.pages.is_empty()));
                self.retired.lock().unwrap().push((self.base, unlocked));
            }
        }
        let memory = Memory::default();
        let store = Store::new(memory.owner.mm.account.clone());
        let retired = Arc::new(Mutex::new(Vec::new()));
        let expected: Vec<_> = (1..257).map(|i| (i * PAGE_SIZE, true)).collect();
        for &(base, _) in &expected {
            let bytes = SharedPage::from_hardware(Arc::new(Probe {
                bytes: Box::new(core::cell::UnsafeCell::new(Bytes([0; 4096]))),
                base,
                store: Arc::downgrade(&store),
                retired: retired.clone(),
            }));
            let resident = Resident::new(Mutable {
                owner: Owner::Private(Arc::new(bytes)).into(),
                charge: Charge::new(&memory.owner.mm.account),
            });
            store
                .shard(base)
                .edit(|s| s.pages.insert(base, resident.clone()));
        }
        Anonymous::default().prune(&[Retirement {
            file: false,
            moved_end: 0,
            store,
            start: PAGE_SIZE,
            end: 257 * PAGE_SIZE,
        }]);
        assert_eq!(*retired.lock().unwrap(), expected);
    }

    use crate::{parallel::Registry, CpuMemory};

    #[test]
    fn huge_accessible_vmas_keep_sparse_metadata_and_precise_faults() {
        let mut m = Memory::new(2 * PAGE_SIZE as usize);
        let base = 1 << 32;
        let len = 64 << 30;
        m.map(base, len, Permissions::RW).unwrap();
        assert!(m.owner.pages.is_empty());
        assert_eq!(m.owner.anonymous.ranges.len(), 1);
        assert_eq!(m.resident_bytes(), 0);
        let mut registry = Registry::default();
        let view = m.parallel_view(&mut registry).unwrap();
        assert_eq!(registry.metrics.full_rebuild_pages, 0);
        view.check_translation(base + len - 1).unwrap();
        assert_eq!(
            view.check_translation(base + len),
            Err(MemoryError::Unmapped(base + len))
        );
        assert_eq!(view.read_array::<8>(base + len - 8).unwrap(), [0; 8]);
        drop(view);
        m.protect(base + PAGE_SIZE, PAGE_SIZE, Permissions::R)
            .unwrap();
        assert!(matches!(
            m.write_array(base + PAGE_SIZE, [1]),
            Err(MemoryError::Permission { .. })
        ));
        m.write_array(base, [17]).unwrap();
        m.write_array(base + len - 1, [23]).unwrap();
        assert_eq!(m.resident_bytes(), 2 * PAGE_SIZE as usize);
        assert_eq!(
            m.write_array(base + 2 * PAGE_SIZE, [9]),
            Err(MemoryError::Limit)
        );
        m.unmap(base + 2 * PAGE_SIZE, len - 3 * PAGE_SIZE).unwrap();
        assert_eq!(
            m.read_array::<1>(base + 2 * PAGE_SIZE),
            Err(MemoryError::Unmapped(base + 2 * PAGE_SIZE))
        );
        assert_eq!(m.read_array::<1>(base + len - 1).unwrap(), [23]);
    }

    #[test]
    fn sparse_views_share_canonical_bytes_across_snapshot_generations() {
        let mut m = Memory::new(8 * PAGE_SIZE as usize);
        let base = 1 << 32;
        m.map(base, 1 << 30, Permissions::RW).unwrap();
        assert_eq!(m.read_array::<8>(base).unwrap(), [0; 8]);
        let mut registry = Registry::default();
        let mut first = m.parallel_view(&mut registry).unwrap();
        // Refresh before the first write, retaining both generations of ranges.
        backing::backing_changed();
        let mut second = m.parallel_view(&mut registry).unwrap();
        first.write_array(base, 7u64.to_le_bytes()).unwrap();
        assert_eq!(second.read_array::<8>(base).unwrap(), 7u64.to_le_bytes());
        assert_eq!(m.read_array::<8>(base).unwrap(), 7u64.to_le_bytes());
        second
            .atomic_update(base, 8, |b| {
                let n = u64::from_le_bytes(b.try_into().unwrap()) + 1;
                b.copy_from_slice(&n.to_le_bytes());
                ((), true)
            })
            .unwrap();
        assert_eq!(first.read_array::<8>(base).unwrap(), 8u64.to_le_bytes());
        drop(first);
        drop(second);
        m.publish_joined().unwrap();
        assert_eq!(m.read_u64(base).unwrap(), 8);
        assert!(
            m.owner.pages.is_empty(),
            "ordinary handoff must retain the sparse canonical page"
        );
        assert_eq!(m.resident_bytes(), PAGE_SIZE as usize);
        let mut child = m.clone();
        child.write_array(base, 99u64.to_le_bytes()).unwrap();
        assert_eq!(m.read_u64(base).unwrap(), 8);
        assert_eq!(child.read_u64(base).unwrap(), 99);
    }

    #[test]
    fn sparse_fork_keeps_private_bytes_through_parent_protection_changes() {
        let base = 1 << 32;
        let mut outcomes = Vec::new();
        for hardware in [false, true] {
            for worker in [false, true] {
                for protect in [false, true] {
                    let mut parent = if hardware {
                        Memory::unprojected(1 << 26)
                    } else {
                        Memory::default()
                    };
                    parent.map(base, 1 << 30, Permissions::RW).unwrap();
                    let mut registry = Registry::default();
                    if hardware {
                        registry.use_fastmem();
                    }
                    let mut view = parent.parallel_view(&mut registry).unwrap();
                    if hardware {
                        view.enable_fastmem();
                    }
                    view.write_array(base, [17; 8]).unwrap();
                    drop(view);
                    parent.publish_joined().unwrap();
                    assert!(parent.owner.pages.is_empty());
                    let child = parent.try_fork().unwrap();
                    if protect {
                        parent.protect(base, PAGE_SIZE, Permissions::R).unwrap();
                        parent.protect(base, PAGE_SIZE, Permissions::RW).unwrap();
                    }
                    if worker {
                        let mut view = parent.parallel_view(&mut registry).unwrap();
                        if hardware {
                            view.enable_fastmem();
                        }
                        view.write_array(base, [29; 8]).unwrap();
                        drop(view);
                        parent.publish_joined().unwrap();
                    } else {
                        parent.write_array(base, [29; 8]).unwrap();
                    }
                    outcomes.push((
                        hardware,
                        worker,
                        protect,
                        parent.read_array::<1>(base).unwrap()[0],
                        child.read_array::<1>(base).unwrap()[0],
                    ));
                }
            }
        }
        assert!(
            outcomes.iter().all(|row| row.3 == 29 && row.4 == 17),
            "{outcomes:?}"
        );
    }

    fn charged_sparse() -> Memory {
        let base = 1 << 32;
        let mut mm = Memory::unprojected(1 << 26);
        mm.map(base, 1 << 30, Permissions::RW).unwrap();

        let mut writer = mm.task_memory().unwrap();
        for i in 0..64 {
            writer
                .write_array(base + i * 7 * PAGE_SIZE, [i as u8 + 11])
                .unwrap();
        }
        drop(writer);
        mm.publish_joined().unwrap();
        assert!(mm.owner.frames.is_empty() && mm.owner.pages.is_empty());
        mm
    }

    #[test]
    fn sparse_budget_rebind_preserves_the_original_mapping_on_failure_and_cow_on_success() {
        let base = 1 << 32;
        let page = PAGE_SIZE as usize;
        let mut mm = charged_sparse();
        let other = mm.try_fork().unwrap();
        let owner = mm
            .owner
            .anonymous
            .containing(base)
            .unwrap()
            .1
            .template
            .store
            .clone();
        let original = owner.lookup(base).unwrap();
        let old = mm.owner.mm.account.clone();
        let epoch = mm.owner.fork_epoch.get();
        for admitted in [0, 1, 31, 63] {
            assert_eq!(mm.set_total_limit(admitted * page), Err(MemoryError::Limit));
            assert!(mm.owner.frames.is_empty() && mm.owner.pages.is_empty());
            assert!(Arc::ptr_eq(&old, &mm.owner.mm.account));
            assert!(Arc::ptr_eq(
                &owner,
                &mm.owner
                    .anonymous
                    .containing(base)
                    .unwrap()
                    .1
                    .template
                    .store
            ));
            assert!(original.same(&owner.lookup(base).unwrap()));
            assert_eq!(mm.resident_bytes(), 64 * page);
            assert_eq!(mm.owner.fork_epoch.get(), epoch);
            assert_eq!(original.owner_count(), 2);
        }
        drop((original, owner));
        mm.set_total_limit(64 * page).unwrap();
        assert!(mm.owner.frames.is_empty() && mm.owner.pages.is_empty());
        assert_eq!(mm.resident_bytes(), 64 * page);
        assert_eq!(old.resident_bytes(), 0);
        assert_eq!(
            mm.write_array(base + PAGE_SIZE, [33]),
            Err(MemoryError::Limit)
        );
        mm.write_array(base, [99]).unwrap();
        assert_eq!(other.read_array::<1>(base), Ok([11]));
        assert_eq!(mm.read_array::<1>(base), Ok([99]));
        mm.unmap(base, 1 << 30).unwrap();
        assert_eq!(mm.resident_bytes(), 0);
    }

    #[test]
    fn sparse_budget_observers_follow_success_and_stay_on_the_old_budget_on_failure() {
        let mut mm = charged_sparse();
        let page = PAGE_SIZE as usize;
        let report = mm.memory_report();
        let mut other = Memory::unprojected(1 << 26);
        other.set_total_limit(64 * page).unwrap();
        other.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
        other.write_array(0x4000, [1]).unwrap();
        mm.set_total_limit(64 * page).unwrap();
        assert_eq!(report.resident_bytes(), 64 * page);
        assert_eq!(mm.inherit_total_limit(&other), Err(MemoryError::Limit));
        assert_eq!(report.resident_bytes(), 64 * page);
        assert_eq!(other.resident_bytes(), page);
        other.unmap(0x4000, PAGE_SIZE).unwrap();
        mm.inherit_total_limit(&other).unwrap();
        assert_eq!(report.resident_bytes(), 64 * page);
        other.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
        assert_eq!(other.write_array(0x4000, [1]), Err(MemoryError::Limit));
        mm.unmap(1 << 32, 1 << 30).unwrap();
        assert_eq!(report.resident_bytes(), 0);
        assert!(report.peak_resident_bytes() >= 64 * page);
        other.write_array(0x4000, [2]).unwrap();
    }
    #[test]
    fn sparse_budget_exec_inheritance_is_idempotent_for_the_same_aggregate() {
        let budget = 64 * PAGE_SIZE as usize;
        let mut root = Memory::unprojected(1 << 26);
        root.set_total_limit(budget).unwrap();
        let mut parent = root.share();
        let mut mm = charged_sparse();
        let mut shared = mm.share();
        shared.inherit_total_limit(&parent).unwrap();
        assert_eq!(mm.resident_bytes(), budget);
        assert!(!mm.can_fork());
        mm.inherit_total_limit(&root).unwrap();
        shared.inherit_total_limit(&mm).unwrap();
        assert_eq!(shared.resident_bytes(), budget);
        assert_eq!(parent.inherit_total_limit(&shared), Ok(()));
        shared.unmap(1 << 32, 1 << 30).unwrap();
        assert_eq!(mm.resident_bytes(), 0);
        assert!(mm.can_fork());
    }

    #[test]
    fn sparse_budget_split_store_rejoins_after_permission_restore() {
        let base = 1 << 32;
        let mut mm = charged_sparse();
        mm.protect(base + PAGE_SIZE * 7, PAGE_SIZE, Permissions::R)
            .unwrap();
        assert_eq!(mm.owner.anonymous.ranges.len(), 3);
        mm.set_total_limit(64 * PAGE_SIZE as usize).unwrap();
        let first = &mm
            .owner
            .anonymous
            .containing(base)
            .unwrap()
            .1
            .template
            .store;
        assert!(mm
            .owner
            .anonymous
            .ranges
            .iter()
            .all(|(_, r)| Arc::ptr_eq(first, &r.template.store)));
        assert_eq!(mm.read_array::<1>(base + PAGE_SIZE * 7), Ok([12]));
        mm.protect(base + PAGE_SIZE * 7, PAGE_SIZE, Permissions::RW)
            .unwrap();
        assert_eq!(mm.owner.anonymous.ranges.len(), 1);
        assert_eq!(mm.resident_bytes(), 64 * PAGE_SIZE as usize);
        let inner = base + PAGE_SIZE * 7;
        mm.protect(base, 1 << 30, Permissions::RX).unwrap();
        let identity = mm.instruction_page_identity(inner).unwrap();
        mm.protect(inner, PAGE_SIZE, Permissions::RW).unwrap();

        let mut writer = mm.task_memory().unwrap();
        writer.write_array(inner, [87]).unwrap();
        drop(writer);
        mm.publish_joined().unwrap();
        assert!(mm.owner.pages.is_empty());
        mm.protect(inner, PAGE_SIZE, Permissions::RX).unwrap();
        assert_eq!(mm.owner.anonymous.ranges.len(), 3);
        assert_ne!(mm.instruction_page_identity(inner).unwrap(), identity);
        assert_eq!(mm.read_array::<1>(inner), Ok([87]));
        mm.protect(base, 1 << 30, Permissions::RW).unwrap();
        assert_eq!(mm.owner.anonymous.ranges.len(), 1);
    }

    #[test]
    fn sparse_budget_active_worker_does_not_allow_rebinding() {
        let mut mm = charged_sparse();

        let view = mm.task_memory().unwrap();
        assert_eq!(mm.set_total_limit(1 << 20), Err(MemoryError::InvalidRange));
        assert_eq!(
            mm.set_cgroup_controlled(true),
            Err(MemoryError::InvalidRange)
        );
        assert!(!mm.cgroup_controlled());
        assert_eq!(view.read_array::<1>(1 << 32), Ok([11]));
        drop(view);
        mm.publish_joined().unwrap();
        mm.set_total_limit(1 << 20).unwrap();
        mm.set_cgroup_controlled(true).unwrap();
        assert!(mm.cgroup_controlled());
    }

    #[test]
    fn sparse_budget_controls_keep_existing_slots_and_do_not_charge_twice() {
        let base = 1 << 32;
        let mut mm = charged_sparse();
        mm.set_total_limit(64 * PAGE_SIZE as usize).unwrap();
        let slot = mm
            .owner
            .anonymous
            .containing(base)
            .unwrap()
            .1
            .template
            .store
            .lookup(base)
            .unwrap();
        for (cgroup, userfault) in [(true, false), (true, true), (false, true), (false, false)] {
            mm.set_native_control(Some(cgroup), Some(userfault))
                .unwrap();
            assert!(mm.owner.frames.is_empty() && mm.owner.pages.is_empty());
            assert!(slot.same(
                &mm.owner
                    .anonymous
                    .containing(base)
                    .unwrap()
                    .1
                    .template
                    .store
                    .lookup(base)
                    .unwrap()
            ));
            assert_eq!(mm.resident_bytes(), 64 * PAGE_SIZE as usize);
            assert_eq!(mm.read_array::<1>(base + 7 * PAGE_SIZE), Ok([12]));
        }
    }

    #[test]
    fn sparse_cow_reentry_keeps_original_stores_and_only_faults_the_written_page() {
        let base = 1 << 32;
        let fresh = 1 << 34;
        let mut parent = Memory::unprojected(1 << 26);
        parent.map(base, 1 << 30, Permissions::RW).unwrap();
        let registry = Registry::default();
        let mut init = parent.task_memory().unwrap();
        for i in 0..64 {
            init.write_array(base + i * PAGE_SIZE, [i as u8 + 19])
                .unwrap();
        }
        drop(init);
        parent.publish_joined().unwrap();
        let mut child = parent.try_fork().unwrap();
        let mut second = child.try_fork().unwrap();
        for mm in [&mut parent, &mut child, &mut second] {
            mm.memory_report().bind_read_waker(Arc::new(|_| {}));
            mm.map(fresh, PAGE_SIZE, Permissions::RW).unwrap();
            let mut v = mm.task_memory().unwrap();
            assert!(
                mm.owner.pages.is_empty() && mm.owner.frames.is_empty(),
                "eagerly promoted {} pages",
                mm.owner.pages.len()
            );
            assert!(!v.mm().hosted_root().page_info(base).unwrap().writable);
            assert_eq!(v.read_array::<1>(base + PAGE_SIZE).unwrap(), [20]);
            v.write_array(fresh, [9]).unwrap();
            drop(v);
            mm.publish_joined().unwrap();
        }
        let mut reader = parent.task_memory().unwrap();
        let mut writer = reader.clone();
        let before = reader.mm().hosted_root().page_info(base).unwrap();
        // Task existence alone does not hold a mapping read. Keep a real
        // sibling installer active through both writes.
        let peer = reader.clone();
        let admission = peer.mm().hosted_root();
        let Err(MemoryError::Pending(first)) = writer.write_array(base, [221]) else {
            panic!("unguarded writer must rejoin");
        };
        assert!(!reader.mm().hosted_root().page_info(base).unwrap().writable);
        assert_eq!(reader.read_array::<1>(base).unwrap(), [19]);
        let Err(MemoryError::Pending(again)) = reader.write_array(base + 7, [241]) else {
            panic!("duplicate write must coalesce");
        };
        assert!(Arc::ptr_eq(&first.wait, &again.wait));
        assert!(!parent.activate_proc_reads());
        drop(admission);
        drop((reader, writer, peer));
        parent.publish_joined().unwrap();
        assert!(parent.activate_proc_reads() && first.wait.ready());
        let mut next = parent.task_memory().unwrap();
        next.write_array(base, [221]).unwrap();
        assert_ne!(
            before.storage_id,
            next.mm().hosted_root().page_info(base).unwrap().storage_id
        );
        assert!(
            !next
                .mm()
                .hosted_root()
                .page_info(base + PAGE_SIZE)
                .unwrap()
                .writable
        );
        drop(next);
        parent.publish_joined().unwrap();
        assert_eq!(child.read_array::<1>(base).unwrap(), [19]);
        assert_eq!(second.read_array::<1>(base).unwrap(), [19]);
        assert_eq!(parent.read_array::<1>(base).unwrap(), [221]);
        assert_eq!(parent.read_array::<1>(fresh).unwrap(), [9]);
        assert!(parent.owner.pages.len() <= 1, "unrelated pages promoted");
        assert_eq!(registry.metrics.full_rebuild_pages, 0);
    }

    #[test]
    fn sparse_forks_survive_moving_discarding_and_reusing_the_parent_range() {
        let base = 1 << 32;
        let moved = 1 << 34;
        let size = 1 << 30;
        let mut parent = Memory::unprojected(1 << 26);
        parent.map(base, size, Permissions::RW).unwrap();

        let mut view = parent.task_memory().unwrap();
        for i in 0..3 {
            view.write_array(base + i * PAGE_SIZE, [i as u8 + 17])
                .unwrap();
        }
        drop(view);
        parent.publish_joined().unwrap();
        let original = match parent
            .owner
            .anonymous
            .containing(base)
            .unwrap()
            .1
            .template
            .store
            .lookup(base)
            .unwrap()
        {
            Resident::Mutable(slot) => Arc::downgrade(&slot),
            Resident::Shared(_) => panic!("anonymous slot expected"),
        };
        let mut first = parent.try_fork().unwrap();
        parent.remap(base, size, moved, size, false).unwrap();
        assert!(parent.owner.pages.is_empty());
        parent.map(base, size, Permissions::RW).unwrap();
        parent.write_array(base, [31]).unwrap();
        parent.discard(moved + PAGE_SIZE, PAGE_SIZE).unwrap();
        parent.protect(moved, PAGE_SIZE, Permissions::R).unwrap();
        let second = parent.try_fork().unwrap();
        parent.protect(moved, PAGE_SIZE, Permissions::RW).unwrap();
        first.write_array(base + 2 * PAGE_SIZE, [37]).unwrap();
        parent.write_array(moved, [29]).unwrap();
        parent.write_array(moved + PAGE_SIZE, [41]).unwrap();
        assert_eq!(first.read_array::<1>(base).unwrap(), [17]);
        assert_eq!(first.read_array::<1>(base + PAGE_SIZE).unwrap(), [18]);
        assert_eq!(first.read_array::<1>(base + 2 * PAGE_SIZE).unwrap(), [37]);
        assert_eq!(parent.read_array::<1>(base).unwrap(), [31]);
        assert_eq!(parent.read_array::<1>(moved).unwrap(), [29]);
        assert_eq!(parent.read_array::<1>(moved + PAGE_SIZE).unwrap(), [41]);
        assert_eq!(parent.read_array::<1>(moved + 2 * PAGE_SIZE).unwrap(), [19]);
        assert_eq!(second.read_array::<1>(base).unwrap(), [31]);
        assert_eq!(second.read_array::<1>(moved).unwrap(), [17]);
        assert_eq!(second.read_array::<1>(moved + PAGE_SIZE).unwrap(), [0]);
        assert_eq!(second.read_array::<1>(moved + 2 * PAGE_SIZE).unwrap(), [19]);
        drop(parent);
        assert!(original.upgrade().is_none());
        assert_eq!(second.read_array::<1>(moved).unwrap(), [17]);
        assert_eq!(first.read_array::<1>(base).unwrap(), [17]);
    }

    #[test]
    fn sparse_fork_with_retained_writer_copies_only_reached_bytes() {
        let mut m = Memory::default();
        let base = 1 << 32;
        m.map(base, 1 << 30, Permissions::RW).unwrap();
        let mut registry = Registry::default();
        let mut view = m.parallel_view(&mut registry).unwrap();
        view.write_array(base + PAGE_SIZE, [7; 8]).unwrap();
        let mut child = m.clone();
        view.write_array(base + PAGE_SIZE, [9; 8]).unwrap();
        assert_eq!(child.read_array::<8>(base + PAGE_SIZE).unwrap(), [7; 8]);
        child.write_array(base + 3 * PAGE_SIZE, [17]).unwrap();
        assert_eq!(view.read_array::<1>(base + 3 * PAGE_SIZE).unwrap(), [0]);
        drop(view);
        m.publish_joined().unwrap();
        assert_eq!(m.read_array::<8>(base + PAGE_SIZE).unwrap(), [9; 8]);
    }

    #[test]
    fn sparse_shared_views_keep_atomic_updates_and_publish_one_vm_generation() {
        let mut m = Memory::default();
        let base = 1 << 32;
        m.map(base, 1 << 30, Permissions::RW).unwrap();
        let before = m.revision();
        let mut registry = Registry::default();
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut threads = Vec::new();
        for _ in 0..8 {
            let mut view = m.parallel_view(&mut registry).unwrap();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..1024 {
                    view.atomic_update(base, 8, |bytes| {
                        let value = u64::from_le_bytes(bytes.try_into().unwrap()) + 1;
                        bytes.copy_from_slice(&value.to_le_bytes());
                        ((), true)
                    })
                    .unwrap();
                }
            }));
        }
        for thread in threads {
            thread.join().unwrap();
        }
        m.publish_joined().unwrap();
        assert_eq!(m.read_u64(base).unwrap(), 8192);
        assert_ne!(m.revision(), before);
        assert!(m.owner.pages.is_empty());
        assert_eq!(m.resident_bytes(), PAGE_SIZE as usize);
    }

    #[test]
    fn sparse_partial_unmap_releases_only_removed_bytes_and_fork_stays_cow() {
        let mut m = Memory::default();
        let base = 1 << 32;
        m.map(base, 1 << 30, Permissions::RW).unwrap();
        let mut registry = Registry::default();
        let mut view = m.parallel_view(&mut registry).unwrap();
        for page in 0..4 {
            view.write_array(base + page * PAGE_SIZE, [page as u8 + 1])
                .unwrap();
        }
        drop(view);
        m.publish_joined().unwrap();
        assert!(m.owner.pages.is_empty());
        m.unmap(base + PAGE_SIZE, PAGE_SIZE).unwrap();
        assert_eq!(m.resident_bytes(), 3 * PAGE_SIZE as usize);
        let child = m.clone();
        let mut view = m.parallel_view(&mut registry).unwrap();
        view.write_array(base, [17]).unwrap();
        drop(view);
        m.publish_joined().unwrap();
        assert_eq!(m.read_array::<1>(base).unwrap(), [17]);
        assert_eq!(child.read_array::<1>(base).unwrap(), [1]);
        assert_eq!(m.read_array::<1>(base + 2 * PAGE_SIZE).unwrap(), [3]);
    }

    #[test]
    fn local_unmap_prunes_only_changed_addresses_in_large_resident_vmas() {
        let mut m = Memory::default();
        let a = 1 << 32;
        let b = 1 << 34;
        let len = 1 << 20;
        for base in [a, b] {
            m.map(base, len, Permissions::RW).unwrap();
        }
        let mut registry = Registry::default();
        let mut view = m.parallel_view(&mut registry).unwrap();
        for base in [a, b] {
            for page in 0..len / PAGE_SIZE {
                view.write_array(base + page * PAGE_SIZE, [17]).unwrap();
            }
        }
        drop(view);
        m.publish_joined().unwrap();
        assert!(m.owner.pages.is_empty());
        PRUNE_VISITS.set(0);
        m.unmap(a + PAGE_SIZE, PAGE_SIZE).unwrap();
        assert!(
            PRUNE_VISITS.get() <= 2,
            "local release visited {} page entries",
            PRUNE_VISITS.get()
        );
        assert_eq!(m.resident_bytes(), (2 * len - PAGE_SIZE) as usize);
        assert_eq!(m.read_array::<1>(b).unwrap(), [17]);
    }

    #[test]
    fn retained_sparse_generation_publishes_late_writes_and_deferred_retirement() {
        let mut m = Memory::default();
        let base = 1 << 32;
        m.map(base, 1 << 30, Permissions::RW).unwrap();
        let mut registry = Registry::default();
        let mut old = m.parallel_view(&mut registry).unwrap();
        old.write_array(base, [7]).unwrap();
        old.write_array(base + PAGE_SIZE, [9]).unwrap();
        backing::backing_changed();
        drop(m.parallel_view(&mut registry).unwrap());
        m.publish_joined().unwrap();
        let before = m.revision();
        old.write_array(base, [11]).unwrap();
        m.publish_joined().unwrap();
        assert_ne!(m.revision(), before);
        assert_eq!(m.read_array::<1>(base).unwrap(), [11]);
        m.unmap(base + PAGE_SIZE, PAGE_SIZE).unwrap();
        drop(m.parallel_view(&mut registry).unwrap());
        assert_eq!(m.resident_bytes(), 2 * PAGE_SIZE as usize);
        drop(old);
        m.publish_joined().unwrap();
        m.reclaim_unused();
        assert_eq!(m.resident_bytes(), PAGE_SIZE as usize);
        assert_eq!(m.read_array::<1>(base).unwrap(), [11]);
    }

    #[test]
    fn fragmented_vmas_use_direct_retirement_and_incremental_snapshot_updates() {
        let mut m = Memory::default();
        let first = 1 << 32;
        let stride = 1 << 20;
        let len = 128 << 10;
        for index in 0..2000 {
            m.map(first + index * stride, len, Permissions::RW).unwrap();
        }
        let mut registry = Registry::default();
        let mut view = m.parallel_view(&mut registry).unwrap();
        for index in 0..2000 {
            view.write_array(first + index * stride, [17]).unwrap();
        }
        let target = first + 1000 * stride;
        view.write_array(target + PAGE_SIZE, [23]).unwrap();
        drop(view);
        m.publish_joined().unwrap();
        PRUNE_SCOPES.set(0);
        INDEX_VISITS.set(0);
        REGION_LISTS.set(0);
        assert_eq!(
            m.find_free(first + 2000 * stride, len),
            Some(first + 2000 * stride)
        );
        assert_eq!(REGION_LISTS.get(), 0);
        m.unmap(target + PAGE_SIZE, PAGE_SIZE).unwrap();
        assert!(
            PRUNE_SCOPES.get() <= 2,
            "visited {} stores/caches",
            PRUNE_SCOPES.get()
        );
        assert!(
            INDEX_VISITS.get() <= 2,
            "rebuilt {} index ranges",
            INDEX_VISITS.get()
        );
        assert_eq!(m.resident_bytes(), 2000 * PAGE_SIZE as usize);
        PRUNE_SCOPES.set(0);
        INDEX_VISITS.set(0);
        m.protect(target + 2 * PAGE_SIZE, PAGE_SIZE, Permissions::R)
            .unwrap();
        let view = m.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<1>(first).unwrap(), [17]);
        assert_eq!(view.read_array::<1>(target).unwrap(), [17]);
        assert!(PRUNE_SCOPES.get() <= 1);
        assert!(INDEX_VISITS.get() <= 2);
        assert_eq!(REGION_LISTS.get(), 0);
    }

    #[test]
    fn remap_keeps_unreached_peer_store_canonical_across_incremental_updates() {
        let mut m = Memory::default();
        let a = 1 << 32;
        let b = 1 << 34;
        let c = 1 << 36;
        let len = 1 << 30;
        m.map(a, len, Permissions::RW).unwrap();
        m.map(b, len, Permissions::RW).unwrap();
        let mut registry = Registry::default();
        let view = m.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<1>(b).unwrap(), [0]);
        drop(view);
        m.publish_joined().unwrap();
        assert_eq!(m.read_array::<1>(b).unwrap(), [0]);
        m.write_array(a, [7]).unwrap();
        m.remap(a, len, c, len, false).unwrap();
        let mut view = m.parallel_view(&mut registry).unwrap();
        view.write_array(b, [17]).unwrap();
        drop(view);
        m.publish_joined().unwrap();
        assert_eq!(m.read_array::<1>(b).unwrap(), [17]);
        assert_eq!(m.read_array::<1>(c).unwrap(), [7]);
    }

    #[test]
    fn sparse_precharged_zero_fork_cannot_be_modified_by_later_parent_worker() {
        let mut m = Memory::default();
        let base = 1 << 32;
        m.map(base, 1 << 30, Permissions::RW).unwrap();
        m.check(base, 1, Access::Write).unwrap();
        let child = m.clone();
        let mut view = m.parallel_view(&mut Registry::default()).unwrap();
        view.write_array(base, [17]).unwrap();
        assert_eq!(child.read_array::<1>(base).unwrap(), [0]);
    }

    #[test]
    fn sparse_remap_grows_zeroes_and_preserves_mapping_and_fork_isolation() {
        let mut m = Memory::default();
        let base = 1 << 32;
        let new = 1 << 36;
        let len = 1 << 30;
        m.map(base, len, Permissions::RW).unwrap();
        m.write_array(base + len - 8, [42; 8]).unwrap();
        let fork = m.clone();
        m.remap(base, len, new, 2 * len, false).unwrap();
        assert!(m.is_free(base, len));
        assert_eq!(m.read_array::<8>(new + len - 8).unwrap(), [42; 8]);
        assert_eq!(m.read_array::<8>(new + len).unwrap(), [0; 8]);
        m.write_array(new + len - 8, [19; 8]).unwrap();
        assert_eq!(fork.read_array::<8>(base + len - 8).unwrap(), [42; 8]);
        m.remap(new, 2 * len, new, len, false).unwrap();
        assert!(m.is_free(new + len, len));
        m.map(base, len, Permissions::R).unwrap();
        assert!(m.remap(new, len, base, len, false).is_err());
        assert_eq!(m.read_array::<8>(new + len - 8).unwrap(), [19; 8]);
    }

    #[test]
    fn sparse_discard_and_retained_views_release_quota_after_handoff() {
        let mut m = Memory::new(2 * PAGE_SIZE as usize);
        let base = 1 << 32;
        let len = 1 << 30;
        m.map(base, len, Permissions::RW).unwrap();
        let mut registry = Registry::default();
        let mut view = m.parallel_view(&mut registry).unwrap();
        view.write_array(base, [42]).unwrap();
        // Mutation keeps the old View's byte owners alive, as dense pages do.
        m.discard(base, len).unwrap();
        assert_eq!(m.read_array::<1>(base).unwrap(), [0]);
        assert_eq!(view.read_array::<1>(base).unwrap(), [42]);
        drop(view);
        m.publish_joined().unwrap();
        m.reclaim_unused();
        assert_eq!(m.resident_bytes(), 0);
        m.write_array(base + PAGE_SIZE, [7]).unwrap();
        m.write_array(base + 2 * PAGE_SIZE, [8]).unwrap();
        m.discard(base, len).unwrap();
        assert_eq!(m.resident_bytes(), 0);
    }
}

#[cfg(test)]
mod native_tests {
    use super::*;
    use crate::{parallel::Registry, CpuMemory, HardwareRange, HardwareStorage};
    use core::sync::atomic::AtomicUsize;
    struct Native {
        length: usize,
        pointer: usize,
        resident: AtomicUsize,
        queries: AtomicUsize,
        page_in_after_query: core::sync::atomic::AtomicBool,
    }
    impl Native {
        fn new() -> Arc<Self> {
            Self::with_len(HARDWARE_MAPPING_CHUNK_SIZE as usize)
        }
        fn with_len(length: usize) -> Arc<Self> {
            let layout = core::alloc::Layout::from_size_align(length, PAGE_SIZE as usize).unwrap();
            let pointer = unsafe { alloc::alloc::alloc_zeroed(layout) };
            assert!(!pointer.is_null());
            Arc::new(Self {
                length,
                pointer: pointer as usize,
                resident: AtomicUsize::new(0),
                queries: AtomicUsize::new(0),
                page_in_after_query: Default::default(),
            })
        }
    }
    impl Drop for Native {
        fn drop(&mut self) {
            unsafe {
                alloc::alloc::dealloc(
                    self.pointer as *mut _,
                    core::alloc::Layout::from_size_align(self.length, PAGE_SIZE as usize).unwrap(),
                );
            }
        }
    }
    // SAFETY: test hardware stores are explicit raw writes; no concurrent actor.
    unsafe impl HardwareStorage for Native {
        fn pointer(&self) -> *mut u8 {
            self.pointer as *mut u8
        }
        fn physical_address(&self) -> u64 {
            0x200000
        }
        fn begin_host_access(&self) {}
        fn end_host_access(&self) {}
    }
    unsafe impl HardwareRange for Native {
        fn relocatable_subpages(&self) -> bool {
            true
        }
        fn len(&self) -> usize {
            self.length
        }
        fn resident_bytes(&self) -> usize {
            self.queries.fetch_add(1, Ordering::Relaxed);
            if self.page_in_after_query.swap(false, Ordering::Relaxed) {
                return self.resident.swap(PAGE_SIZE as usize, Ordering::Relaxed);
            }
            self.resident.load(Ordering::Relaxed)
        }
        fn residency(&self, offset: usize, pages: &mut [u8]) -> Result<(), MemoryError> {
            for (index, flag) in pages.iter_mut().enumerate() {
                *flag = u8::from(
                    self.resident_bytes() != 0 && offset / PAGE_SIZE as usize + index == 3,
                );
            }
            Ok(())
        }
    }
    fn setup(limit: usize) -> Memory {
        let mut m = Memory::new(limit);
        m.map(0x200000, HARDWARE_MAPPING_CHUNK_SIZE, Permissions::RW)
            .unwrap();
        m.prepare_hardware().unwrap();
        m
    }
    fn fastmem_setup(limit: usize) -> (Memory, Registry) {
        let mut registry = Registry::default();
        registry.use_fastmem();
        (setup(limit), registry)
    }
    #[test]
    fn ordinary_page_can_win_while_extent_provider_runs_and_failed_claims_release() {
        let memory = Memory::default();
        let store = Store::new(memory.owner.mm.account.clone());
        let base = HARDWARE_MAPPING_CHUNK_SIZE;
        let len = base as usize;
        let inner = base + PAGE_SIZE;
        let failed = store.export_range(base, len, || Err(MemoryError::Limit));
        assert!(matches!(failed, Err(MemoryError::Limit)));
        let reached = std::sync::Barrier::new(2);
        let resume = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let exporting = scope.spawn(|| {
                store.export_range(base, len, || {
                    reached.wait();
                    resume.wait();
                    Ok(Native::new())
                })
            });
            reached.wait();
            assert!(store
                .export_range(base, len / 2, || panic!("overlapping allocation"))
                .unwrap()
                .is_none());
            let page = store.get(inner);
            resume.wait();
            assert!(exporting.join().unwrap().unwrap().is_none());
            assert!(page.same(&store.get(inner)));
            assert!(!store.native_contains(inner));
        });
        assert!(store
            .export_range(base, len, || panic!("existing page"))
            .unwrap()
            .is_none());
        assert!(store
            .export_range(base + base, len, || Ok(Native::new()))
            .unwrap()
            .is_some());
        assert!(store.native_contains(base + base + PAGE_SIZE));
    }

    #[test]
    fn coarse_publication_during_a_cold_slot_request_rebinds_the_same_page() {
        let memory = Memory::default();
        let store = Store::new(memory.owner.mm.account.clone());
        let base = HARDWARE_MAPPING_CHUNK_SIZE;
        let native = Native::new();
        let address = base + 3 * PAGE_SIZE;
        let page = store.get_with_slot(address, || {
            assert!(store
                .export_range(base, base as usize, || Ok(native.clone()))
                .unwrap()
                .is_some());
            None
        });
        assert!(page.same(&store.lookup(address).unwrap()));
        assert!(store.native_contains(address));
        native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
        let mut flags = [0u8; 1];
        store.residency(address, &mut flags).unwrap();
        assert_eq!(flags, [1]);
        // SAFETY: there are no other byte actors, the offset lies in the range.
        unsafe {
            native.pointer().add(3 * PAGE_SIZE as usize).write(41);
        }
        let mut byte = [0];
        page.with_anonymous(|bytes, _| bytes.clone())
            .copy_read(0, &mut byte);
        assert_eq!(byte, [41]);
    }
    #[test]
    fn native_extent_admission_respects_existing_owners_and_vma_boundaries() {
        const LEN: u64 = 65536;
        let (mut m, mut r) = fastmem_setup(ADDRESS_LIMIT as usize);
        let v = m.parallel_view(&mut r).unwrap();
        let small = Native::with_len(LEN as usize);
        unsafe {
            v.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_extent(0x21f000, LEN, || Ok(small.clone()))
                .unwrap()
                .unwrap();
            assert!(v
                .mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || panic!())
                .unwrap()
                .is_none());
            assert!(v
                .mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_extent(0x218000, LEN / 2, || panic!())
                .unwrap()
                .is_none());
        }
        assert_eq!(m.resident_bytes(), 0);
        unsafe {
            small
                .pointer()
                .add(3 * PAGE_SIZE as usize)
                .cast::<u64>()
                .write(713);
        }
        small.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
        assert_eq!(v.read_array::<8>(0x213000).unwrap(), 713u64.to_le_bytes());
        drop(v);
        m.publish_joined().unwrap();
        m.protect(0x22f000, PAGE_SIZE, Permissions::R).unwrap();
        m.unmap(0x236000, PAGE_SIZE).unwrap();
        let v = m.parallel_view(&mut r).unwrap();
        for address in [0x220000, 0x230000] {
            assert!(unsafe {
                v.mm()
                    .read_root()
                    .ok()
                    .unwrap()
                    .export_hardware_extent(address, LEN, || panic!())
            }
            .unwrap()
            .is_none());
        }
        drop(v);
        m.publish_joined().unwrap();
        let mut child = m.clone();
        child.write_array(0x213000, 714u64.to_le_bytes()).unwrap();
        assert_eq!(m.read_array::<8>(0x213000).unwrap(), 713u64.to_le_bytes());
        m.unmap(0x210000, LEN).unwrap();
        assert_eq!(
            child.read_array::<8>(0x213000).unwrap(),
            714u64.to_le_bytes()
        );
    }
    #[test]
    fn refused_block_does_not_poison_its_empty_prefix() {
        let (mut m, mut r) = fastmem_setup(ADDRESS_LIMIT as usize);
        let v = m.parallel_view(&mut r).unwrap();
        v.read_array::<8>(0x218000).unwrap();
        unsafe {
            assert!(v
                .mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || panic!())
                .unwrap()
                .is_none());
            assert!(v
                .mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_extent(0x200000, 65536, || Ok(Native::with_len(65536)))
                .unwrap()
                .is_some());
        }
        let (mut m, mut r) = fastmem_setup(65536);
        let v = m.parallel_view(&mut r).unwrap();
        assert!(unsafe {
            v.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_extent(0x200000, 65536, || panic!())
        }
        .unwrap()
        .is_none());
    }
    #[test]
    fn native_peak_ceiling_skips_queries_but_current_and_growth_stay_fresh() {
        let group = crate::MemoryCgroup::new(None);
        let target = Arc::new(crate::CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let _scope = target.scope();
        let mut memory = setup(ADDRESS_LIMIT as usize);
        let native = Native::new();
        let view = memory.task_memory().unwrap();
        unsafe {
            view.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || Ok(native.clone()))
        }
        .unwrap()
        .unwrap();
        drop(view);
        memory.publish_joined().unwrap();
        assert_eq!(memory.peak_resident_bytes(), 0);
        native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
        assert_eq!(memory.peak_resident_bytes(), PAGE_SIZE as usize);
        native.resident.store(native.len(), Ordering::Relaxed);
        assert_eq!(memory.peak_resident_bytes(), native.len());
        let queries = native.queries.load(Ordering::Relaxed);
        for _ in 0..100 {
            assert_eq!(memory.peak_resident_bytes(), native.len());
        }
        assert_eq!(native.queries.load(Ordering::Relaxed), queries);
        native.resident.store(0, Ordering::Relaxed);
        assert_eq!(memory.resident_bytes(), 0);
        assert_eq!(group.current(), 0);
        assert!(native.queries.load(Ordering::Relaxed) >= queries + 2);

        memory
            .map(0x400000, HARDWARE_MAPPING_CHUNK_SIZE, Permissions::RW)
            .unwrap();
        let second = Native::new();
        let view = memory.task_memory().unwrap();
        unsafe {
            view.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x400000, || Ok(second.clone()))
        }
        .unwrap()
        .unwrap();
        drop(view);
        memory.publish_joined().unwrap();
        native.resident.store(native.len(), Ordering::Relaxed);
        second.resident.store(second.len(), Ordering::Relaxed);
        assert_eq!(memory.peak_resident_bytes(), native.len() + second.len());
        assert_eq!(group.current(), native.len() + second.len());
    }
    #[test]
    fn sparse_native_retirement_samples_capacity_without_quadratic_queries() {
        sparse_native_retirement(false);
    }

    #[test]
    fn bulk_sparse_native_retirement_samples_only_once() {
        sparse_native_retirement(true);
    }

    fn sparse_native_retirement(bulk: bool) {
        let mut memory = Memory::new(ADDRESS_LIMIT as usize);
        let length = HARDWARE_MAPPING_CHUNK_SIZE;
        let owners: Vec<_> = (0..128)
            .map(|i| {
                memory
                    .map(0x200000 + i * length, length, Permissions::RW)
                    .unwrap();
                let native = Native::new();
                native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
                native
            })
            .collect();

        memory.prepare_hardware().unwrap();
        let view = memory.task_memory().unwrap();
        for (i, owner) in owners.iter().enumerate() {
            unsafe {
                view.mm()
                    .read_root()
                    .ok()
                    .unwrap()
                    .export_hardware_range(0x200000 + i as u64 * length, || Ok(owner.clone()))
            }
            .unwrap()
            .unwrap();
        }
        drop(view);
        memory.publish_joined().unwrap();
        if bulk {
            memory
                .unmap(0x200000, owners.len() as u64 * length)
                .unwrap();
            memory.publish_joined().unwrap();
        } else {
            for i in 0..owners.len() {
                memory.unmap(0x200000 + i as u64 * length, length).unwrap();
                memory.publish_joined().unwrap();
            }
        }
        assert_eq!(memory.resident_bytes(), 0);
        assert_eq!(
            memory.peak_resident_bytes(),
            owners.len() * PAGE_SIZE as usize
        );
        let queries: usize = owners
            .iter()
            .map(|owner| owner.queries.load(Ordering::Relaxed))
            .sum();
        assert!(
            queries <= if bulk { owners.len() } else { 2 * owners.len() },
            "sparse extents must not rescan every survivor: {queries}"
        );
    }

    #[test]
    fn last_native_extent_samples_unmap_but_not_unobserved_teardown() {
        for unmap in [true, false] {
            let mut memory = setup(ADDRESS_LIMIT as usize);
            let native = Native::new();
            let view = memory.task_memory().unwrap();
            unsafe {
                view.mm()
                    .read_root()
                    .ok()
                    .unwrap()
                    .export_hardware_range(0x200000, || Ok(native.clone()))
            }
            .unwrap()
            .unwrap();
            unsafe {
                native.pointer().cast::<u64>().write(117);
            }
            native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
            drop(view);
            memory.publish_joined().unwrap();
            if unmap {
                memory.unmap(0x200000, HARDWARE_MAPPING_CHUNK_SIZE).unwrap();
                memory.publish_joined().unwrap();
                assert_eq!(memory.peak_resident_bytes(), PAGE_SIZE as usize);
                assert_eq!(memory.resident_bytes(), 0);
            } else {
                let queries = native.queries.load(Ordering::Relaxed);
                drop(memory);
                assert_eq!(native.queries.load(Ordering::Relaxed), queries);
            }
        }
    }

    #[test]
    fn releasing_fully_resident_extents_does_not_rescan_all_survivors() {
        let mut memory = Memory::new(ADDRESS_LIMIT as usize);
        let length = HARDWARE_MAPPING_CHUNK_SIZE;
        let owners: Vec<_> = (0..32)
            .map(|i| {
                memory
                    .map(0x200000 + i * length, length, Permissions::RW)
                    .unwrap();
                let native = Native::new();
                native.resident.store(native.len(), Ordering::Relaxed);
                native
            })
            .collect();

        memory.prepare_hardware().unwrap();
        let view = memory.task_memory().unwrap();
        for (i, owner) in owners.iter().enumerate() {
            unsafe {
                view.mm()
                    .read_root()
                    .ok()
                    .unwrap()
                    .export_hardware_range(0x200000 + i as u64 * length, || Ok(owner.clone()))
            }
            .unwrap()
            .unwrap();
        }
        drop(view);
        memory.publish_joined().unwrap();
        let queries = || {
            owners
                .iter()
                .map(|owner| owner.queries.load(Ordering::Relaxed))
                .sum::<usize>()
        };
        let before = queries();
        for i in 0..owners.len() {
            memory.unmap(0x200000 + i as u64 * length, length).unwrap();
            drop(memory.task_memory().unwrap());
            memory.publish_joined().unwrap();
        }
        assert_eq!(memory.peak_resident_bytes(), owners.len() * length as usize);
        assert_eq!(memory.resident_bytes(), 0);
        assert!(
            queries() - before <= owners.len(),
            "one sample captures the peak before release"
        );
    }
    // A previously exported native extent can still have dormant PTEs.
    // Exercise the real mapping withdrawal and retry, without restoring
    // an old View to perform the copy on the caller's behalf.
    fn write_forked_extent(
        memory: &mut Memory,
        mut task: crate::TaskMemory,
        address: u64,
        value: u8,
    ) {
        let report = memory.memory_report();
        report.bind_read_waker(Arc::new(|_| {}));
        match task.write_array(address, [value]) {
            Ok(()) => {}
            Err(MemoryError::Pending(fault)) => {
                assert_eq!(fault.address, address);
                assert!(report.has_requested_reads());
                drop(task);
                memory.publish_joined().unwrap();
                assert!(memory.activate_proc_reads() && fault.wait.ready());
                let mut resumed = memory.task_memory().unwrap();
                resumed.write_array(address, [value]).unwrap();
            }
            result => panic!("unexpected native COW result {result:?}"),
        }
    }

    fn cold_native_mapping() -> Memory {
        let mut m = setup(ADDRESS_LIMIT as usize);
        let view = m.task_memory().unwrap();
        let native = Native::new();
        // SAFETY: only the stopped actor can access this original backing.
        // Simulate a dirty page which the host paged out: residency returns
        // zero but populated_pages still includes the modified bytes.
        unsafe {
            view.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || Ok(native.clone()))
                .unwrap()
                .unwrap();
            native.pointer().add(3 * PAGE_SIZE as usize).write(73);
        }
        drop(view);
        m.publish_joined().unwrap();
        assert_eq!(m.resident_bytes(), 0);
        m
    }

    #[test]
    fn sparse_budget_reopens_an_untouched_vma_created_at_a_lower_limit() {
        for control in [false, true] {
            let mut mm = setup(16 << 20);
            if control {
                mm.set_cgroup_controlled(true).unwrap();
            }
            mm.set_limit(ADDRESS_LIMIT as usize).unwrap();
            if control {
                let v = mm.task_memory().unwrap();
                assert!(!v.mm().hardware_ranges_enabled());
                drop(v);
                mm.publish_joined().unwrap();
                mm.set_cgroup_controlled(false).unwrap();
            }
            let v = mm.task_memory().unwrap();
            assert!(v.mm().hardware_ranges_enabled());
            // SAFETY: the sole actor supplies an aligned, untouched allocation.
            let block = unsafe {
                v.mm()
                    .read_root()
                    .ok()
                    .unwrap()
                    .export_hardware_range(0x200000, || Ok(Native::new()))
            }
            .unwrap();
            assert!(block.is_some());
            drop(v);
            mm.publish_joined().unwrap();
            assert!(mm.owner.pages.is_empty() && mm.owner.frames.is_empty());
        }
    }

    #[test]
    fn sparse_budget_rechecks_per_page_residency_before_withdrawing_a_native_run() {
        let mut mm = setup(ADDRESS_LIMIT as usize);
        let native = Native::new();
        let v = mm.task_memory().unwrap();
        // SAFETY: this actor is the only user of the aligned range.
        unsafe {
            v.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || Ok(native.clone()))
                .unwrap()
                .unwrap();
            native.pointer().add(3 * PAGE_SIZE as usize).write(97);
        }
        drop(v);
        mm.publish_joined().unwrap();
        native.page_in_after_query.store(true, Ordering::Relaxed);
        assert_eq!(mm.set_limit(0), Err(MemoryError::Limit));
        assert_eq!(mm.limit(), ADDRESS_LIMIT as usize);
        assert_eq!(mm.resident_bytes(), PAGE_SIZE as usize);
        let v = mm.task_memory().unwrap();
        assert!(v
            .mm()
            .read_root()
            .ok()
            .unwrap()
            .hardware_block_range(0x200000)
            .is_some());
        drop(v);
        mm.publish_joined().unwrap();
        mm.set_limit(PAGE_SIZE as usize).unwrap();
        assert_eq!(mm.read_array::<1>(0x203000), Ok([97]));
        assert_eq!(mm.resident_bytes(), PAGE_SIZE as usize);
    }
    #[test]
    fn sparse_budget_native_failed_transfer_leaves_whole_run_and_original_rss() {
        let mut mm = setup(ADDRESS_LIMIT as usize);
        let native = Native::new();
        let v = mm.task_memory().unwrap();
        // SAFETY: the complete actor set is stopped; only this test owns
        // the original bytes. Page three is resident, earlier offsets cold.
        unsafe {
            v.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || Ok(native.clone()))
                .unwrap()
                .unwrap();
            native.pointer().add(3 * PAGE_SIZE as usize).write(85);
        }
        native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
        drop(v);
        mm.publish_joined().unwrap();
        let account = mm.owner.mm.account.clone();
        let store = mm
            .owner
            .anonymous
            .containing(0x200000)
            .unwrap()
            .1
            .template
            .store
            .clone();
        for _ in 0..2 {
            assert_eq!(mm.set_total_limit(0), Err(MemoryError::Limit));
            assert!(Arc::ptr_eq(&mm.owner.mm.account, &account));
            assert_eq!(mm.resident_bytes(), PAGE_SIZE as usize);
            assert!(store.lookup(0x200000).is_none());
            assert!(store.lookup(0x203000).is_none());
            assert!(mm.owner.frames.is_empty() && mm.owner.pages.is_empty());
            let v = mm.task_memory().unwrap();
            assert!(v
                .mm()
                .read_root()
                .ok()
                .unwrap()
                .hardware_block_range(0x200000)
                .is_some());
            drop(v);
            mm.publish_joined().unwrap();
        }
        mm.set_total_limit(PAGE_SIZE as usize).unwrap();
        assert_eq!(mm.resident_bytes(), PAGE_SIZE as usize);
        assert_eq!(mm.read_array::<1>(0x203000), Ok([85]));
        assert_eq!(account.resident_bytes(), 0);
        assert!(mm.owner.frames.is_empty() && mm.owner.pages.is_empty());
    }

    #[test]
    fn sparse_budget_native_revoke_preserves_cold_bytes_without_explicit_slots() {
        for group in [true, false] {
            let mut mm = cold_native_mapping();
            if group {
                mm.set_cgroup_controlled(true).unwrap();
            } else {
                mm.set_total_limit(PAGE_SIZE as usize).unwrap();
            }
            assert!(mm.owner.frames.is_empty() && mm.owner.pages.is_empty());
            assert_eq!(mm.resident_bytes(), 0);
            let v = mm.task_memory().unwrap();
            assert!(v
                .mm()
                .read_root()
                .ok()
                .unwrap()
                .hardware_block_range(0x200000)
                .is_none());
            assert_eq!(v.read_array::<1>(0x203000), Ok([73]));
            assert_eq!(mm.resident_bytes(), PAGE_SIZE as usize);
            drop(v);
            mm.publish_joined().unwrap();
            assert!(mm.owner.frames.is_empty() && mm.owner.pages.is_empty());
        }
    }

    #[test]
    fn cold_native_storage_survives_repeated_fork_before_any_charge() {
        let mut parent = cold_native_mapping();
        let mut child = parent.try_fork().unwrap();
        let grandchild = child.try_fork().unwrap();
        for mm in [&parent, &child, &grandchild] {
            assert_eq!(mm.resident_bytes(), 0);
        }
        assert_eq!(grandchild.read_array::<1>(0x203000), Ok([73]));
        child.write_array(0x203001, [9]).unwrap();
        assert_eq!(child.read_array::<2>(0x203000), Ok([73, 9]));
        assert_eq!(grandchild.read_array::<2>(0x203000), Ok([73, 0]));
        assert_eq!(parent.read_array::<2>(0x203000), Ok([73, 0]));
        parent.write_array(0x203000, [5]).unwrap();
        assert_eq!(child.read_array::<2>(0x203000), Ok([73, 9]));
    }

    #[test]
    fn cold_native_storage_survives_eager_backend_and_retained_writer() {
        for retained in [false, true] {
            let parent = cold_native_mapping();
            let mut child = parent.try_fork().unwrap();
            if retained {
                let view = child.task_memory().unwrap();
                let next = child.try_fork().unwrap();
                assert_eq!(next.read_array::<1>(0x203000), Ok([73]));
                write_forked_extent(&mut child, view, 0x203000, 1);
                assert_eq!(next.read_array::<1>(0x203000), Ok([73]));
            } else {
                let view = child.task_memory().unwrap();
                assert_eq!(view.read_array::<1>(0x203000), Ok([73]));
            }
        }
    }

    #[test]
    fn cold_native_storage_fault_checks_quota_before_exposing_bytes() {
        for backend in 0..3 {
            let mut m = cold_native_mapping();
            m.set_limit(0).unwrap();
            assert_eq!(m.resident_bytes(), 0);
            for budget in [0, PAGE_SIZE as usize] {
                m.set_limit(budget).unwrap();
                let mut out = [91];
                let result = if backend == 0 {
                    m.read(0x203000, &mut out)
                } else {
                    fn check(task: &impl CpuMemory, out: &mut [u8; 1]) -> Result<(), MemoryError> {
                        let result = task.read(0x203000, out);
                        assert_eq!(task.read_array::<1>(0x203000), result.clone().map(|_| *out));
                        result
                    }
                    let read = if backend == 1 {
                        let task = m.parallel_view(&mut Registry::default()).unwrap();
                        check(&task, &mut out)
                    } else {
                        let task = m.task_memory().unwrap();
                        check(&task, &mut out)
                    };
                    m.publish_joined().unwrap();
                    read
                };
                if budget == 0 {
                    assert_eq!(result, Err(MemoryError::Limit));
                    assert_eq!(out, [91]);
                    assert_eq!(m.write_array(0x203001, [2]), Err(MemoryError::Limit));
                } else {
                    assert_eq!(result, Ok(()));
                    assert_eq!(out, [73]);
                    assert_eq!(m.read_array::<2>(0x203000), Ok([73, 0]));
                }
                assert_eq!(m.resident_bytes(), budget);
            }
        }
    }

    #[test]
    fn an_untouched_native_fork_withdraws_the_block_without_inventing_residency() {
        let group = crate::MemoryCgroup::new(None);
        let target = Arc::new(crate::CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let _scope = target.scope();
        let mut memory = setup(ADDRESS_LIMIT as usize);
        let view = memory.task_memory().unwrap();
        unsafe {
            view.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || Ok(Native::new()))
        }
        .unwrap()
        .unwrap();
        drop(view);
        memory.publish_joined().unwrap();
        let child = memory.clone();
        assert_eq!(memory.resident_bytes(), 0);
        assert_eq!(child.resident_bytes(), 0);
        assert_eq!(group.current(), 0);
        let view = memory.task_memory().unwrap();
        assert!(unsafe {
            view.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || panic!("forked zero extent"))
        }
        .unwrap()
        .is_none());
        write_forked_extent(&mut memory, view, 0x203000, 41);
        memory.publish_joined().unwrap();
        assert_eq!(child.read_array::<1>(0x203000).unwrap(), [0]);
        assert_eq!(memory.read_array::<1>(0x203000).unwrap(), [41]);
        drop(child);
        drop(memory);
        assert_eq!(group.current(), 0);
    }

    #[test]
    fn unlimited_cgroup_native_usage_survives_limit_changes_and_migration() {
        let parent = crate::MemoryCgroup::new(None);
        let original = crate::MemoryCgroup::new(Some(parent.clone()));
        let other = crate::MemoryCgroup::new(None);
        let target = Arc::new(crate::CgroupMemoryTarget::default());
        target.set(Some(original.clone()));
        let _scope = target.scope();
        let mut memory = setup(ADDRESS_LIMIT as usize);
        let native = Native::new();
        let view = memory.task_memory().unwrap();
        assert!(view.mm().hardware_ranges_enabled());
        unsafe {
            view.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || Ok(native.clone()))
                .unwrap()
                .unwrap();
            native
                .pointer()
                .add(3 * PAGE_SIZE as usize)
                .cast::<u64>()
                .write(713);
        }
        native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
        assert_eq!(original.current(), PAGE_SIZE as usize);
        assert_eq!(parent.current(), PAGE_SIZE as usize);
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
        assert!(original.format_stat().starts_with("anon 4096\n"));
        target.set(Some(other.clone()));
        assert_eq!(
            other.current(),
            0,
            "migration does not move existing physical bytes"
        );
        parent.set_high(PAGE_SIZE as usize);
        drop(view);
        memory.publish_joined().unwrap();
        memory.set_cgroup_controlled(true).unwrap();
        assert_eq!(
            memory.read_array::<8>(0x203000).unwrap(),
            713u64.to_le_bytes()
        );
        assert_eq!(
            original.current(),
            PAGE_SIZE as usize,
            "native-to-page transfer is counted once"
        );
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
        memory.write_array(0x204000, [42]).unwrap();
        assert_eq!(other.current(), PAGE_SIZE as usize);
        target.set(Some(original.clone()));
        parent.set_high(usize::MAX);
        parent.set_limit(PAGE_SIZE as usize);
        assert_eq!(memory.write_array(0x205000, [42]), Err(MemoryError::Limit));
        parent.set_limit(usize::MAX);
        memory.set_cgroup_controlled(false).unwrap();
        drop(memory);
        assert_eq!(original.current(), 0);
        assert_eq!(parent.current(), 0);
        assert_eq!(other.current(), 0);
    }

    #[test]
    fn unlimited_cgroup_native_fork_keeps_one_physical_charge_until_cow() {
        let group = crate::MemoryCgroup::new(None);
        let other = crate::MemoryCgroup::new(None);
        let target = Arc::new(crate::CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let _scope = target.scope();
        let mut memory = setup(ADDRESS_LIMIT as usize);
        let native = Native::new();
        let view = memory.task_memory().unwrap();
        unsafe {
            view.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || Ok(native.clone()))
                .unwrap()
                .unwrap();
            native
                .pointer()
                .add(3 * PAGE_SIZE as usize)
                .cast::<u64>()
                .write(713);
        }
        native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
        drop(view);
        memory.publish_joined().unwrap();
        let mut child = memory.clone();
        assert_eq!(group.current(), PAGE_SIZE as usize);
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
        assert_eq!(child.resident_bytes(), PAGE_SIZE as usize);
        let view = memory.task_memory().unwrap();
        assert!(unsafe {
            view.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || panic!("post-fork extent"))
        }
        .unwrap()
        .is_none());
        drop(view);
        target.set(Some(other.clone()));
        child.write_array(0x203000, 919u64.to_le_bytes()).unwrap();
        assert_eq!(group.current(), PAGE_SIZE as usize);
        assert_eq!(other.current(), PAGE_SIZE as usize);
        assert_eq!(
            memory.read_array::<8>(0x203000).unwrap(),
            713u64.to_le_bytes()
        );
        drop(memory);
        assert_eq!(group.current(), 0);
        assert_eq!(
            child.read_array::<8>(0x203000).unwrap(),
            919u64.to_le_bytes()
        );
        drop(child);
        assert_eq!(other.current(), 0);
    }

    #[test]
    fn cgroup_policy_preserves_populated_native_bytes_and_charges_only_new_pages() {
        let mut m = setup(ADDRESS_LIMIT as usize);
        let native = Native::new();
        let view = m.task_memory().unwrap();
        let old_version = view.mm().hardware_generation();
        unsafe {
            view.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || Ok(native.clone()))
                .unwrap()
                .unwrap();
            native
                .pointer()
                .add(3 * PAGE_SIZE as usize)
                .cast::<u64>()
                .write(713);
        }
        native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
        let group = crate::MemoryCgroup::new(None);
        let other = crate::MemoryCgroup::new(None);
        group.set_limit(PAGE_SIZE as usize);
        let target = Arc::new(crate::CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let _scope = target.scope();
        assert_eq!(
            m.set_cgroup_controlled(true),
            Err(MemoryError::InvalidRange)
        );
        drop(view);
        m.publish_joined().unwrap();
        m.set_cgroup_controlled(true).unwrap();
        assert_eq!(m.read_array::<8>(0x203000).unwrap(), 713u64.to_le_bytes());
        assert_eq!(
            group.current(),
            0,
            "already populated native granule stays root-owned"
        );
        assert_eq!(m.resident_bytes(), PAGE_SIZE as usize);
        m.write_array(0x204000, [41]).unwrap();
        assert_eq!(group.current(), PAGE_SIZE as usize);
        assert_eq!(m.write_array(0x205000, [42]), Err(MemoryError::Limit));
        target.set(Some(other.clone()));
        m.write_array(0x206000, [43]).unwrap();
        assert_eq!(group.current(), PAGE_SIZE as usize);
        assert_eq!(other.current(), PAGE_SIZE as usize);
        let view = m.task_memory().unwrap();
        assert_ne!(view.mm().hardware_generation(), old_version);
        assert!(!view.mm().hardware_ranges_enabled());
        assert!(unsafe {
            view.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || panic!("controlled coarse export"))
        }
        .unwrap()
        .is_none());
        assert_eq!(
            view.read_array::<8>(0x203000).unwrap(),
            713u64.to_le_bytes()
        );
        drop(view);
        m.publish_joined().unwrap();
        target.set(None);
        m.set_cgroup_controlled(false).unwrap();
        let view = m.task_memory().unwrap();
        assert!(
            view.mm().hardware_ranges_enabled(),
            "root can admit untouched extents again"
        );
        assert_eq!(view.read_array::<1>(0x204000), Ok([41]));
        drop(view);
        drop(m);
        assert_eq!(group.current(), 0);
        assert_eq!(other.current(), 0);
    }
    #[test]
    fn dxg_registration_splits_anonymous_hardware_extent_without_moving_neighbors() {
        let (mut m, mut r) = fastmem_setup(ADDRESS_LIMIT as usize);
        let native = Native::new();
        let v = m.parallel_view(&mut r).unwrap();
        // SAFETY: no concurrent execution. Initialize the original native RAM.
        unsafe {
            v.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || Ok(native.clone()))
                .unwrap()
                .unwrap();
            native.pointer().add(3 * PAGE_SIZE as usize - 1).write(45);
            native.pointer().add(3 * PAGE_SIZE as usize).write(79);
        }
        native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
        drop(v);
        m.publish_joined().unwrap();
        let pin = m.pin_native_rw(0x203000, PAGE_SIZE as usize).unwrap();
        // SAFETY: CPU and device have joined and both owners are retained.
        unsafe {
            assert_eq!(pin.pointer().read_volatile(), 79);
            pin.pointer().write_volatile(81);
            native.pointer().add(3 * PAGE_SIZE as usize - 1).write(46);
        }
        assert_eq!(m.read_array::<2>(0x202fff).unwrap(), [46, 81]);
        drop(pin);
        let v = m.parallel_view(&mut r).unwrap();
        assert_eq!(v.read_array::<2>(0x202fff).unwrap(), [46, 81]);
    }

    #[test]
    fn native_ranges_share_late_bytes_and_never_charge_unreached_addresses() {
        let (mut m, mut r) = fastmem_setup(ADDRESS_LIMIT as usize);
        let native = Native::new();
        let v = m.parallel_view(&mut r).unwrap();
        unsafe {
            v.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || Ok(native.clone()))
                .unwrap()
                .unwrap();
        }
        assert_eq!(m.resident_bytes(), 0);
        unsafe {
            native
                .pointer()
                .add(3 * PAGE_SIZE as usize)
                .cast::<u64>()
                .write(713);
        }
        native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
        assert_eq!(
            CpuMemory::resident(&v, 0x202000, 3 * PAGE_SIZE),
            Some(Ok(vec![0, 1, 0]))
        );
        assert!(m
            .owner
            .anonymous
            .containing(0x203000)
            .unwrap()
            .1
            .template
            .store
            .lookup(0x203000)
            .is_none());
        assert_eq!(v.read_array::<8>(0x203000).unwrap(), 713u64.to_le_bytes());
        assert_eq!(m.resident_bytes(), PAGE_SIZE as usize);
        drop(v);
        m.publish_joined().unwrap();
        assert_eq!(m.resident(0x203000, 2 * PAGE_SIZE).unwrap(), [1, 0]);
        native.resident.store(0, Ordering::Relaxed);
        assert_eq!(m.resident(0x203000, PAGE_SIZE).unwrap(), [0]);
        m.materialize_descriptors(0x203000, 1);
        assert!(m.owner.pages.contains_key(&0x203000));
        assert_eq!(m.resident(0x203000, PAGE_SIZE).unwrap(), [0]);
        let view = m.parallel_view(&mut r).unwrap();
        assert_eq!(
            CpuMemory::resident(&view, 0x203000, PAGE_SIZE),
            Some(Ok(vec![0]))
        );
        drop(view);
        m.publish_joined().unwrap();
        assert_eq!(m.read_array::<8>(0x203000).unwrap(), 713u64.to_le_bytes());
        let mut child = m.clone();
        child.write_array(0x203000, 919u64.to_le_bytes()).unwrap();
        assert_eq!(m.read_array::<8>(0x203000).unwrap(), 713u64.to_le_bytes());
        assert_eq!(
            child.read_array::<8>(0x203000).unwrap(),
            919u64.to_le_bytes()
        );
    }
    #[test]
    fn blocks_track_forks_after_admission_and_withdraw_partial_permissions() {
        let (mut m, mut r) = fastmem_setup(ADDRESS_LIMIT as usize);
        // Exercise the same already-forked account inherited by later mappings.
        m.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write_array(0x10000, [7u8]).unwrap();
        let old_child = m.clone();
        assert_ne!(m.owner.mm.account.cow_epoch(), 0);
        let v = m.parallel_view(&mut r).unwrap();
        assert!(v
            .mm()
            .read_root()
            .ok()
            .unwrap()
            .hardware_block_range(0x200000)
            .is_none());
        unsafe {
            v.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || Ok(Native::new()))
        }
        .unwrap()
        .unwrap();
        assert!(v
            .mm()
            .read_root()
            .ok()
            .unwrap()
            .hardware_block_range(0x201000)
            .is_some());
        drop(v);
        m.protect(0x203000, PAGE_SIZE, Permissions::R).unwrap();
        let v = m.parallel_view(&mut r).unwrap();
        assert!(v
            .mm()
            .read_root()
            .ok()
            .unwrap()
            .hardware_block_range(0x200000)
            .is_none());
        drop(v);
        m.protect(0x203000, PAGE_SIZE, Permissions::RW).unwrap();
        // Uniform VMAs may remain split; inspect the original admitted store to
        // test the COW generation independently of VMA coalescing decisions.
        let store = m
            .owner
            .anonymous
            .containing(0x200000)
            .unwrap()
            .1
            .template
            .store
            .clone();
        assert!(store
            .hardware_block_range(0x200000, HARDWARE_MAPPING_CHUNK_SIZE as usize)
            .is_some());
        m.write_array(0x10000, [9u8]).unwrap();
        let new_child = m.clone();
        assert!(store
            .hardware_block_range(0x200000, HARDWARE_MAPPING_CHUNK_SIZE as usize)
            .is_none());
        assert_eq!(old_child.read_array::<1>(0x10000).unwrap(), [7]);
        assert_eq!(new_child.read_array::<1>(0x10000).unwrap(), [9]);
    }
    #[test]
    fn charged_block_refunds_failure_and_preserves_page_lifetimes() {
        const B: u64 = HARDWARE_MAPPING_CHUNK_SIZE;
        const START: u64 = 2 * B;
        let used = (16 * PAGE_SIZE) as usize;
        let mut m = Memory::new(used + B as usize);
        m.map(B, 3 * B, Permissions::RW).unwrap();
        m.prepare_hardware().unwrap();
        let mut registry = Registry::default();
        registry.use_fastmem();
        {
            let v = m.parallel_view(&mut registry).unwrap();
            let root = v.mm().read_root().ok().unwrap();
            assert!(unsafe {
                root.export_fault_block(START, Access::Write, || panic!("isolated write"))
            }
            .unwrap()
            .is_none());
        }
        m.publish_joined().unwrap();
        {
            let mut v = m.parallel_view(&mut registry).unwrap();
            for i in 1..=16 {
                v.write_array(START - i * PAGE_SIZE, [9]).unwrap();
            }
            let root = v.mm().read_root().ok().unwrap();
            assert!(unsafe {
                root.export_fault_block(START, Access::Write, || Err(MemoryError::Limit))
            }
            .unwrap()
            .is_none());
            let block =
                unsafe { root.export_fault_block(START, Access::Write, || Ok(Native::new())) }
                    .unwrap()
                    .unwrap();
            unsafe {
                block.pointer().add(PAGE_SIZE as usize).write(39);
            }
            assert!(unsafe {
                root.export_fault_block(START + B, Access::Write, || panic!("insufficient quota"))
            }
            .unwrap()
            .is_none());
        }
        m.publish_joined().unwrap();
        assert_eq!(m.resident_bytes(), used + B as usize);
        assert_eq!(m.read_array::<1>(START + PAGE_SIZE).unwrap(), [39]);
        m.unmap(START, PAGE_SIZE).unwrap();
        assert_eq!(m.resident_bytes(), used + B as usize - PAGE_SIZE as usize);
        m.write_array(START + B, [12]).unwrap();
        let mut child = m.try_fork().unwrap();
        child.write_array(START + PAGE_SIZE, [61]).unwrap();
        assert_eq!(m.read_array::<1>(START + PAGE_SIZE).unwrap(), [39]);
        assert_eq!(child.read_array::<1>(START + PAGE_SIZE).unwrap(), [61]);
        m.unmap(B, 3 * B).unwrap();
        assert_eq!(m.resident_bytes(), 0);
    }

    #[test]
    fn prepaid_extents_split_once_and_keep_offsets_across_move_and_fork() {
        const B: u64 = HARDWARE_MAPPING_CHUNK_SIZE;
        const P: u64 = PAGE_SIZE;
        let mut m = Memory::new(10 << 20);
        m.map(B, 3 * B, Permissions::RW).unwrap();
        m.prepare_hardware().unwrap();
        let mut registry = Registry::default();
        registry.use_fastmem();
        {
            let mut v = m.parallel_view(&mut registry).unwrap();
            for i in 1..=16 {
                v.write_array(2 * B - i * P, [9]).unwrap();
            }
            let root = v.mm().read_root().ok().unwrap();
            for at in [2 * B, 3 * B] {
                let block =
                    unsafe { root.export_fault_block(at, Access::Write, || Ok(Native::new())) }
                        .unwrap()
                        .unwrap();
                let retry =
                    unsafe { root.export_charged_block(at, || panic!("reallocated on retry")) }
                        .unwrap();
                assert!(Arc::ptr_eq(&block, &retry));
                unsafe {
                    block.pointer().add((7 * P) as usize).write((at / B) as u8);
                }
            }
        }
        m.publish_joined().unwrap();
        let pages = (16 + 2 * B / P) as usize;
        assert_eq!(m.owner.anonymous.resident_count(), pages);
        {
            let store = &m
                .owner
                .anonymous
                .containing(2 * B)
                .unwrap()
                .1
                .template
                .store;
            for at in [2 * B, 3 * B] {
                assert!(store.shard(at).inspect(|s| !s.occupied(at, B as usize)));
            }
            let at = 2 * B + 7 * P;
            std::thread::scope(|scope| {
                let peers: Vec<_> = (0..8).map(|_| scope.spawn(|| store.get(at))).collect();
                let first = store.get(at);
                for peer in peers {
                    assert!(first.same(&peer.join().unwrap()));
                }
            });
            let mut flags = vec![0; (2 * B / P) as usize];
            store.residency(2 * B, &mut flags).unwrap();
            assert!(flags.iter().all(|&x| x == 1));
        }
        m.unmap(3 * B - 4 * P, 8 * P).unwrap();
        m.remap(3 * B + 6 * P, 2 * P, 8 * B, 2 * P, false).unwrap();
        let used = (pages - 8) * P as usize;
        assert_eq!(m.resident_bytes(), used);
        assert_eq!(m.owner.anonymous.resident_count(), pages - 8);
        assert_eq!(m.read_array::<1>(8 * B + P).unwrap(), [3]);
        m.set_total_limit(used + P as usize).unwrap();
        assert!(matches!(m.try_fork(), Err(MemoryError::Limit)));
        assert_eq!(m.resident_bytes(), used);
        m.set_total_limit(4 * used).unwrap();
        let mut child = m.try_fork().unwrap();
        let sibling = m.try_fork().unwrap();
        let at = 2 * B + 7 * P;
        child.write_array(at, [42]).unwrap();
        assert_eq!(sibling.read_array::<1>(at).unwrap(), [2]);
        assert_eq!(m.read_array::<1>(at).unwrap(), [2]);
        drop((child, sibling));
        m.unmap(B, 8 * B).unwrap();
        assert_eq!(m.resident_bytes(), 0);
    }

    #[test]
    fn native_range_admission_keeps_strict_quotas_and_existing_pages_authoritative() {
        let (mut m, mut r) = fastmem_setup(64 << 20);
        let v = m.parallel_view(&mut r).unwrap();
        assert!(unsafe {
            v.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || {
                    panic!("bounded quota cannot admit untracked hardware stores")
                })
        }
        .unwrap()
        .is_none());
        drop(v);
        let (mut m, mut r) = fastmem_setup(ADDRESS_LIMIT as usize);
        m.write_array(0x203000, 713u64.to_le_bytes()).unwrap();
        let v = m.parallel_view(&mut r).unwrap();
        assert!(unsafe {
            v.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || panic!("never replace reached canonical bytes"))
        }
        .unwrap()
        .is_none());
        assert_eq!(v.read_array::<8>(0x203000).unwrap(), 713u64.to_le_bytes());
    }
    #[test]
    fn native_policy_withdrawal_requires_join_and_invalidates_snapshot_admission() {
        let (mut m, mut r) = fastmem_setup(ADDRESS_LIMIT as usize);
        let v = m.parallel_view(&mut r).unwrap();
        assert!(v.mm().hardware_ranges_enabled());
        assert_eq!(m.set_limit(64 << 20), Err(MemoryError::InvalidRange));
        drop(v);
        m.set_limit(64 << 20).unwrap();
        let v = m.parallel_view(&mut r).unwrap();
        assert!(!v.mm().hardware_ranges_enabled());
        assert!(unsafe {
            v.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || panic!("withdrawn native policy"))
        }
        .unwrap()
        .is_none());
    }

    #[test]
    fn moving_a_cold_subpage_keeps_native_writes_residency_and_neighbors() {
        const BASE: u64 = 0x200000;
        const P: u64 = PAGE_SIZE;
        const OLD: u64 = BASE + 2 * P;
        const NEW: u64 = (1 << 34) - P;
        let (mut m, mut r) = fastmem_setup(ADDRESS_LIMIT as usize);
        let native = Native::new();
        let weak = Arc::downgrade(&native);
        let v = m.parallel_view(&mut r).unwrap();
        unsafe {
            v.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(BASE, || Ok(native.clone()))
                .unwrap()
                .unwrap();
        }
        assert!(m
            .owner
            .anonymous
            .containing(OLD)
            .unwrap()
            .1
            .template
            .store
            .lookup(OLD + P)
            .is_none());
        // Drop the executing view but retain the physical PTE owner. Both
        // subpages move before the first write observed at the old address.
        drop(v);
        m.remap(OLD, 2 * P, NEW, 2 * P, false).unwrap();
        unsafe {
            native
                .pointer()
                .add(3 * P as usize)
                .cast::<u64>()
                .write(713);
        }
        native.resident.store(P as usize, Ordering::Relaxed);
        let moved = m.parallel_view(&mut r).unwrap();
        assert_eq!(
            CpuMemory::resident(&moved, NEW, 2 * P),
            Some(Ok(vec![0, 1]))
        );
        assert_eq!(moved.read_u64(NEW + P), Ok(713));
        assert_eq!(moved.read_u64(OLD), Err(MemoryError::Unmapped(OLD)));
        assert_eq!(moved.read_u64(OLD - P), Ok(0));
        assert_eq!(moved.read_u64(OLD + 2 * P), Ok(0));
        assert_eq!(m.resident_bytes(), P as usize);
        drop((native, moved));
        m.publish_joined().unwrap();
        m.unmap(BASE, HARDWARE_MAPPING_CHUNK_SIZE).unwrap();
        assert!(weak.upgrade().is_some());
        assert_eq!(m.read_array::<8>(NEW + P).unwrap(), 713u64.to_le_bytes());
        m.unmap(NEW, 2 * P).unwrap();
        m.reclaim_unused();
        assert!(weak.upgrade().is_none());
        assert_eq!(m.resident_bytes(), 0);
    }

    #[test]
    fn whole_moves_keep_block_export_but_slices_use_the_original_offsets() {
        const BASE: u64 = 0x200000;
        const P: u64 = PAGE_SIZE;
        const SIZE: u64 = HARDWARE_MAPPING_CHUNK_SIZE;
        const FULL: u64 = 1 << 34;
        const PART: u64 = 1 << 35;
        let (mut m, mut r) = fastmem_setup(ADDRESS_LIMIT as usize);
        let native = Native::new();
        let original: Arc<dyn HardwareRange> = native.clone();
        let v = m.parallel_view(&mut r).unwrap();
        unsafe {
            v.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(BASE, || Ok(original.clone()))
                .unwrap()
                .unwrap();
            native.pointer().add(3 * P as usize).cast::<u64>().write(83);
        }
        native.resident.store(P as usize, Ordering::Relaxed);
        drop(v);
        m.remap(BASE, SIZE, FULL, SIZE, false).unwrap();
        let v = m.parallel_view(&mut r).unwrap();
        assert!(Arc::ptr_eq(
            &original,
            &v.mm()
                .read_root()
                .ok()
                .unwrap()
                .hardware_block_range(FULL)
                .unwrap()
        ));
        assert_eq!(m.resident_bytes(), P as usize);
        drop(v);
        m.remap(FULL + 2 * P, 2 * P, PART, 2 * P, false).unwrap();
        let v = m.parallel_view(&mut r).unwrap();
        assert!(unsafe {
            v.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_extent(PART, 2 * P, || panic!("overlapping extent"))
        }
        .unwrap()
        .is_none());
        assert_eq!(CpuMemory::resident(&v, PART, 2 * P), Some(Ok(vec![0, 1])));
        assert!(m
            .owner
            .anonymous
            .containing(PART)
            .unwrap()
            .1
            .template
            .store
            .lookup(PART + P)
            .is_none());
        assert_eq!(v.read_u64(PART + P), Ok(83));
        drop(v);
        m.publish_joined().unwrap();
        m.unmap(FULL, SIZE).unwrap();
        let mut child = m.clone();
        child.write_array(PART + P, 97u64.to_le_bytes()).unwrap();
        assert_eq!(m.read_u64(PART + P), Ok(83));
        assert_eq!(child.read_u64(PART + P), Ok(97));
    }

    #[test]
    fn native_range_retirement_waits_for_retained_views_and_reuse_is_zero() {
        let (mut m, mut r) = fastmem_setup(ADDRESS_LIMIT as usize);
        let native = Native::new();
        let weak = Arc::downgrade(&native);
        let v = m.parallel_view(&mut r).unwrap();
        unsafe {
            v.mm()
                .read_root()
                .ok()
                .unwrap()
                .export_hardware_range(0x200000, || Ok(native.clone()))
                .unwrap()
                .unwrap();
        }
        unsafe {
            native.pointer().cast::<u64>().write(117);
        }
        native.resident.store(PAGE_SIZE as usize, Ordering::Relaxed);
        drop(native);
        m.unmap(0x200000, HARDWARE_MAPPING_CHUNK_SIZE).unwrap();
        assert!(weak.upgrade().is_some());
        assert_eq!(v.read_array::<8>(0x200000).unwrap(), 117u64.to_le_bytes());
        m.map(0x200000, HARDWARE_MAPPING_CHUNK_SIZE, Permissions::RW)
            .unwrap();
        let fresh = m.parallel_view(&mut r).unwrap();
        assert_eq!(fresh.read_array::<8>(0x200000).unwrap(), [0; 8]);
        drop(fresh);
        drop(v);
        m.publish_joined().unwrap();
        m.reclaim_unused();
        assert!(weak.upgrade().is_none());
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::{parallel::Registry, CpuMemory};
    #[test]
    fn unvisited_vmas_share_the_original_root_without_stripe_directories() {
        let mut m = Memory::default();
        let unit = 1 << 30;
        for i in 1..=1024 {
            m.map(2 * i * unit, unit, Permissions::RW).unwrap();
        }
        assert_eq!(m.owner.anonymous.ranges.len(), 1024);

        let mut view = m.task_memory().unwrap();
        let count = |m: &Memory| {
            m.owner
                .anonymous
                .ranges
                .values()
                .filter(|r| !r.template.store.shards.slots().is_empty())
                .count()
        };
        assert_eq!(m.resident_bytes(), 0);
        assert_eq!(m.owner.anonymous.resident_count(), 0);
        assert!(m.owner.anonymous.try_populated().unwrap().is_empty());
        assert_eq!(count(&m), 0);
        let reader = m.owner.live_mappings().unwrap();
        let old = reader.read().clone();
        assert!(old.ranges.shares_root(&m.owner.anonymous.ranges));
        assert!(old
            .layout
            .shares_root(&m.owner.mm.region_layout.read().index));
        let last = 2049 * unit;
        assert!(m.map_anonymous_live(last, unit).unwrap());
        assert_eq!(old.ranges.len(), 1024);
        assert_eq!(old.layout.count(), 1024);
        assert_eq!(reader.read().ranges.len(), 1025);
        // Same permissions and adjacent addresses coalesce even though
        // the two intervals have independent anonymous stores.
        assert_eq!(reader.read().layout.count(), 1024);
        assert_eq!(old.layout.at(last), None);
        assert_eq!(reader.read().layout.at(last), Some(Permissions::RW));
        assert!(reader
            .read()
            .layout
            .shares_root(&m.owner.mm.region_layout.read().index));
        assert!(reader.read().ranges.shares_root(&m.owner.anonymous.ranges));
        assert_eq!(count(&m), 0);
        view.write_array(last + unit - PAGE_SIZE, [11]).unwrap();
        assert_eq!(count(&m), 1);
        assert_eq!(m.owner.anonymous.resident_count(), 1);
        drop(view);
        m.publish_joined().unwrap();
        assert_eq!(m.read_array::<1>(last + unit - PAGE_SIZE), Ok([11]));
    }

    #[test]
    fn unobserved_change_rejects_live_addition_without_publishing_siblings() {
        let mut m = Memory::default();
        let span = 2 << 20;
        m.map(span, span, Permissions::RW).unwrap();
        m.reserve(6 * span, span, false).unwrap();
        let mut registry = Registry::default();
        let old = m.parallel_view(&mut registry).unwrap();
        m.map(3 * span, span, Permissions::RW).unwrap();
        let before = m.regions();
        assert!(!m.map_anonymous_live(5 * span, span).unwrap());
        assert!(!m.protect_additive(6 * span, span, Permissions::RW).unwrap());
        assert_eq!(m.regions(), before);
        assert!(old.check(3 * span, 1, Access::Read).is_err());
        assert!(old.check(5 * span, 1, Access::Read).is_err());
        drop(old);
        m.publish_joined().unwrap();
        let current = m.parallel_view(&mut registry).unwrap();
        assert!(m.map_anonymous_live(5 * span, span).unwrap());
        assert!(m.protect_additive(6 * span, span, Permissions::RW).unwrap());
        for i in [3, 5, 6] {
            assert!(current.check(i * span, 1, Access::Write).is_ok());
        }
    }

    #[test]
    fn live_anonymous_additions_reach_running_views_without_rebuilding_old_frames() {
        let mut m = Memory::new(2 * PAGE_SIZE as usize);
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut r = Registry::default();
        let mut old = m.parallel_view(&mut r).unwrap();
        old.write_array(0x1000, 7u64.to_le_bytes()).unwrap();
        m.map_anonymous_live(0x200000, HARDWARE_MAPPING_CHUNK_SIZE)
            .unwrap();
        assert_eq!(old.read_array::<8>(0x200000).unwrap(), [0; 8]);
        old.write_array(0x201000, 73u64.to_le_bytes()).unwrap();
        assert_eq!(m.resident_bytes(), 2 * PAGE_SIZE as usize);
        assert_eq!(old.read_array::<8>(0x1000).unwrap(), 7u64.to_le_bytes());
        assert_eq!(
            m.map_anonymous_live(0x201000, PAGE_SIZE),
            Err(MemoryError::Overlap(0x201000))
        );
        assert_eq!(old.write_array(0x202000, [1]), Err(MemoryError::Limit));
        drop(old);
        m.publish_joined().unwrap();
        let fresh = m.parallel_view(&mut r).unwrap();
        assert_eq!(
            fresh.read_array::<8>(0x201000).unwrap(),
            73u64.to_le_bytes()
        );
        drop(fresh);
        assert_eq!(m.read_array::<8>(0x201000).unwrap(), 73u64.to_le_bytes());
    }
    #[test]
    fn live_additions_after_unmapping_a_reservation_reach_refreshed_views() {
        let mut m = Memory::default();
        m.map(0x100000, PAGE_SIZE, Permissions::RW).unwrap();
        m.reserve(0x400000, PAGE_SIZE, false).unwrap();
        let mut r = Registry::default();
        let mut original = m.parallel_view(&mut r).unwrap();
        original.write_array(0x100000, [17]).unwrap();
        drop(original);
        m.publish_joined().unwrap();

        // V8 trims inaccessible reservations before its next malloc. There
        // need not be any anonymous page in the removed address range.
        m.unmap(0x400000, PAGE_SIZE).unwrap();
        let mut refreshed = m.parallel_view(&mut r).unwrap();
        m.map_anonymous_live(0x200000, PAGE_SIZE).unwrap();
        refreshed.write_array(0x200000, [37]).unwrap();
        assert_eq!(refreshed.read_array::<1>(0x100000).unwrap(), [17]);
        drop(refreshed);
        m.publish_joined().unwrap();
        assert_eq!(m.read_array::<1>(0x200000).unwrap(), [37]);
    }

    #[test]
    fn live_range_tokens_survive_other_snapshot_refreshes_and_retirement() {
        let mut m = Memory::default();
        let mut r = Registry::default();
        let mut old = m.parallel_view(&mut r).unwrap();
        m.map_anonymous_live(0x200000, HARDWARE_MAPPING_CHUNK_SIZE)
            .unwrap();
        old.write_array(0x201000, 17u64.to_le_bytes()).unwrap();
        let mut later = m.parallel_view(&mut r).unwrap();
        later.write_array(0x201000, 37u64.to_le_bytes()).unwrap();
        assert_eq!(old.read_array::<8>(0x201000).unwrap(), 37u64.to_le_bytes());
        m.protect(0x201000, PAGE_SIZE, Permissions::R).unwrap();
        let protected = m.parallel_view(&mut r).unwrap();
        assert!(matches!(
            protected.check(0x201000, 1, Access::Write),
            Err(MemoryError::Permission { .. })
        ));
        assert_eq!(old.read_array::<8>(0x201000).unwrap(), 37u64.to_le_bytes());
        drop(protected);
        drop(later);
        drop(old);
        m.publish_joined().unwrap();
        m.unmap(0x200000, HARDWARE_MAPPING_CHUNK_SIZE).unwrap();
        let absent = m.parallel_view(&mut r).unwrap();
        assert_eq!(
            absent.check_translation(0x201000),
            Err(MemoryError::Unmapped(0x201000))
        );
    }
    #[test]
    fn live_additions_keep_one_store_across_concurrent_software_atomics() {
        let mut m = Memory::default();
        let mut r = Registry::default();
        let original = m.parallel_view(&mut r).unwrap();
        m.map_anonymous_live(0x200000, PAGE_SIZE).unwrap();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let mut v = original.clone();
                std::thread::spawn(move || {
                    for _ in 0..200 {
                        loop {
                            let mut bytes = [0; 8];
                            let token = v.exclusive_read(0x200000, &mut bytes).unwrap();
                            let next = u64::from_le_bytes(bytes) + 1;
                            if v.exclusive_write(0x200000, &next.to_le_bytes(), Some(token))
                                .unwrap()
                            {
                                break;
                            }
                        }
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(
            original.read_array::<8>(0x200000).unwrap(),
            1600u64.to_le_bytes()
        );
        drop(original);
        m.publish_joined().unwrap();
        assert_eq!(m.read_array::<8>(0x200000).unwrap(), 1600u64.to_le_bytes());
    }
}
