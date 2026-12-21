// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold hardware-MMU binding. Virtual mappings, quotas and backing semantics
//! stay in Memory; an executor only retains physical storage for its mappings.
use super::*;
use alloc::sync::Arc;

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
    Exact,
    Versioned(Arc<crate::hardware_writes::PageWriters>),
    Allocation(Arc<core::sync::atomic::AtomicU64>),
}
impl WriteGrant {
    pub(crate) fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Private, Self::Private) | (Self::Exact, Self::Exact) => true,
            (Self::Versioned(a), Self::Versioned(b)) => Arc::ptr_eq(a, b),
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
    pub(crate) grant: WriteGrant,
}
impl HardwareWriteFrame {
    pub(crate) fn matches(&self, charge: &Arc<Charge>) -> bool {
        !self.needs_publication() || self.binding.as_ptr() == Arc::as_ptr(charge)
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
            WriteGrant::Exact | WriteGrant::Versioned(_) => {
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
            WriteGrant::Versioned(writers) => Some(writers),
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
