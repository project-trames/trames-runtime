// SPDX-License-Identifier: GPL-3.0-or-later
//! Audited bytes: region locks, or proven exclusive/immutable epoch ownership.
use crate::PAGE_SIZE;
#[cfg(feature = "native-code")]
use core::sync::atomic::AtomicU16;
use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering},
};
use trames_shared::prelude::*;
use trames_shared::{state::Slot as StateSlot, Published};

mod staged;
mod stripes;
mod word;

const REGION: usize = 64;
const PAGE: usize = PAGE_SIZE as usize;
static ZERO: [u8; PAGE] = [0; PAGE];

struct HeapPage {
    // Retire exact signal ownership before the allocation can be freed/reused.
    #[cfg(all(unix, feature = "native-code"))]
    native: Published<crate::mmu::NativeDataRange>,
    bytes: Box<[UnsafeCell<u8>; PAGE]>,
}
impl HeapPage {
    fn new(bytes: Box<[UnsafeCell<u8>; PAGE]>) -> Self {
        Self {
            #[cfg(all(unix, feature = "native-code"))]
            native: Published::new(),
            bytes,
        }
    }
    fn as_ptr(&self) -> *const UnsafeCell<u8> {
        self.bytes.as_ptr()
    }
    #[cfg(all(unix, feature = "native-code"))]
    fn register_native(&self) -> bool {
        if self.native.get().is_none() {
            let Some(range) = crate::mmu::NativeDataRange::new(self.as_ptr() as usize, PAGE) else {
                return false;
            };
            self.native.get_or_publish(|| range);
        }
        true
    }
}

/// Byte cells use a range guard, admitted epoch or pinned ordinary read. The Box
/// stays at one allocation for every guard, byte loan and read descriptor.
struct ZeroPage {
    storage: Published<ZeroBytes>,
    #[cfg(feature = "native-code")]
    slot: Option<alloc::sync::Arc<crate::mmu::Slot>>,
}
enum ZeroBytes {
    Heap(HeapPage),
    #[cfg(feature = "native-code")]
    Mapped(alloc::sync::Arc<crate::mmu::Slot>),
}
impl ZeroBytes {
    fn pointer(&self) -> *const UnsafeCell<u8> {
        match self {
            Self::Heap(bytes) => bytes.as_ptr(),
            #[cfg(feature = "native-code")]
            Self::Mapped(slot) => slot.pointer().cast(),
        }
    }
}
enum Bytes {
    Hardware(alloc::sync::Arc<dyn crate::HardwareStorage>),
    ReadOnlyHardware(alloc::sync::Arc<dyn crate::HardwareStorage>),
    Heap(HeapPage),
    Zero(ZeroPage),
    External {
        pointer: usize,
        _owner: alloc::sync::Arc<dyn Send + Sync>,
        mapping: Option<(usize, usize)>,
    },
    ReadOnlyExternal {
        pointer: usize,
        _owner: alloc::sync::Arc<dyn Send + Sync>,
        mapping: Option<(usize, usize)>,
    },
    #[cfg(any(feature = "software-execution", test))]
    Mapped {
        owner: alloc::sync::Arc<crate::mmu::host::Mapping>,
        offset: usize,
        _lease: Option<alloc::sync::Arc<crate::mmu::Slot>>,
    },
}
impl Bytes {
    fn private_ram(&self) -> bool {
        match self {
            Self::Heap(_) | Self::Zero(_) => true,
            #[cfg(any(feature = "software-execution", test))]
            Self::Mapped { .. } => true,
            _ => false,
        }
    }
    fn write_ptr(&self, unmaterialized: &AtomicBool) -> *mut u8 {
        match self {
            Self::Zero(bytes) => bytes
                .storage
                .get_or_publish(|| {
                    #[cfg(feature = "native-code")]
                    if let Some(slot) = &bytes.slot {
                        // Hosted publication runs this initializer once. On
                        // bare RAM the slot is cleared with exclusive custody
                        // in new_zero, before competing candidates exist.
                        #[cfg(not(target_os = "none"))]
                        slot.initialize_zero();
                        unmaterialized.store(false, Ordering::Relaxed);
                        return ZeroBytes::Mapped(slot.clone());
                    }
                    unmaterialized.store(false, Ordering::Relaxed);
                    ZeroBytes::Heap(HeapPage::new(Box::new(core::array::from_fn(|_| {
                        UnsafeCell::new(0)
                    }))))
                })
                .pointer()
                .cast::<u8>()
                .cast_mut(),
            Self::ReadOnlyHardware(_) | Self::ReadOnlyExternal { .. } => {
                panic!("read-only native resource cannot grant a mutable byte pointer")
            }
            _ => self.as_ptr().cast::<u8>().cast_mut(),
        }
    }
    fn as_ptr(&self) -> *const UnsafeCell<u8> {
        match self {
            Self::Hardware(storage) | Self::ReadOnlyHardware(storage) => storage.pointer().cast(),
            Self::Heap(bytes) => bytes.as_ptr(),
            Self::Zero(bytes) => bytes
                .storage
                .get()
                .map_or(ZERO.as_ptr().cast(), ZeroBytes::pointer),
            Self::External { pointer, .. } | Self::ReadOnlyExternal { pointer, .. } => {
                *pointer as *const UnsafeCell<u8>
            }
            #[cfg(any(feature = "software-execution", test))]
            Self::Mapped { owner, offset, .. } => {
                owner.kernel.as_ptr().wrapping_add(*offset).cast()
            }
        }
    }
}
// Keep read-mostly byte/monitor metadata at least one cache line away from
// held. A relaxed monitor load must not downgrade the contended lock line.
// Explicit layout avoids cache-line alignment expansion; observation adds 16B.
#[repr(C)]
pub struct MutablePage {
    monitored_regions: AtomicU64,
    unmaterialized: AtomicBool,
    unmonitored: AtomicBool,
    pub(crate) cgroup_ready: AtomicBool,
    raw: AtomicU8,
    pub(crate) writers: AtomicU32,
    pub(crate) identity: u64,
    observation: Observation,
    // Published once while every byte/metadata actor is quiescent; never moved
    // or changed afterward. Ordinary accesses need no pointer acquire/barrier.
    stripes: UnsafeCell<Option<Box<stripes::Stripes>>>,
    // Created only by the first ordinary reader of this physical allocation.
    // Cold registration/export take the original regions before this mutex.
    readers: StateSlot<Option<alloc::sync::Arc<ReadDescriptor>>>,
    resource: Published<alloc::sync::Arc<crate::SharedMapping>>,
    external_revision: Option<alloc::sync::Arc<AtomicU64>>,
    bytes: UnsafeCell<Bytes>,
    // Keep cold hardware binding metadata between the scalar read path
    // and the contended region mask without padding every page.
    // Registrations follow the allocation, including sparse residents. Fork
    // consults this count only when choosing whether to share private bytes.
    pub(crate) pins: core::sync::atomic::AtomicUsize,
    pub(crate) hardware_writers: Published<alloc::sync::Arc<crate::hardware_writes::PageWriters>>,
    reservations: Published<Box<ReservationRows>>,
    // Pending 64-byte writes belong to the physical bytes, including
    // aliases held by another address space or a previous executor.
    pub(crate) dirty: AtomicU64,
    pub(crate) version: AtomicU64,
    // Cached file bytes retain their original physical charge owner.
    pub(crate) cgroup: crate::charge_cell::Cell<
        Option<Option<alloc::sync::Arc<crate::cgroup_memory::PhysicalCharge>>>,
    >,
    held: word::Word,
    #[cfg(test)]
    acquisitions: AtomicU64,
}

struct Observation {
    // A concurrent executable alias keeps versioned write grants off
    // this allocation for the lifetime of its instruction observation.
    code_readers: AtomicU32,
    enabled: AtomicBool,
    #[cfg(feature = "native-code")]
    read_faults: AtomicU16,
    dirty: AtomicBool,
    epoch: AtomicU64,
}

struct ReservationRows {
    // Only software exclusive monitors use row overrides. Unmonitored
    // physical pages have no row and pay no per-page bitmap for it.
    written: AtomicU64,
    // A losing constructor must never overwrite a live monitor's base.
    // Publish it with the winning table, then reset under all regions.
    base: AtomicU64,
    values: [UnsafeCell<[u64; 4]>; PAGE / REGION],
    overrides: [UnsafeCell<u8>; PAGE / REGION],
}
// SAFETY: rows are published once, then every row/override uses the same byte
// ownership as MutablePage. Allocating a table never grants byte access.
unsafe impl Sync for ReservationRows {}
// SAFETY: mutating byte accesses are inside a guard for their complete
// region mask, or unsafe admission proves exclusive/immutable private ownership.
// Overlapping locked masks are mutually exclusive; disjoint slices cannot alias.
// Immutable epochs have shared byte references and no byte/row invalidators;
// the first monitor publishes a complete table. Each reservation
// row/override byte otherwise uses the same exclusive byte ownership;
// page-wide epochs/masks are atomic and resets hold every region. No whole-page
// mutable reference escapes a guard. Private allocation geometry is exposed
// only under the existing exclusive/immutable epoch proof. Ordinary raw read
// observations also use ReadDescriptor's pinned allocation protocol; they touch
// only guest bytes through exact-width AArch64 asm, never host ownership or
// reservation metadata. See docs/architecture/ordinary-reads.md for the scoped
// compiler/architecture conditions of observing guarded Rust writers.
unsafe impl Sync for MutablePage {}

// Keep fixed-width interpreter/native accesses visible to the optimizer. The
// same bounds and region checks remain at every original access boundary.
#[inline(always)]
pub(crate) fn mask(offset: usize, len: usize) -> u64 {
    assert!(offset <= PAGE && len <= PAGE - offset);
    if len == 0 {
        return 0;
    }
    let first = offset / REGION;
    let last = (offset + len - 1) / REGION;
    (u64::MAX >> (63 - (last - first))) << first
}

macro_rules! page_publication_word {
    ($load:ident, $store:ident, $ty:ty, $width:literal) => {
        /// Read a protocol publication word without exposing native guest bytes as
        /// Rust references. Ordinary page access does not gain a memory barrier.
        ///
        /// # Safety
        /// The storage address at `offset` is naturally aligned for this word and
        /// `offset + word size <= PAGE_SIZE`. Kernel queue mappings are page-aligned.
        pub unsafe fn $load(&self, offset: usize) -> $ty {
            debug_assert!(offset.is_multiple_of($width) && offset <= PAGE - $width);
            let raw = self.raw_lock(offset, $width);
            // SAFETY: private protocol offsets satisfy the caller's contract;
            // region ownership retains storage and excludes all Rust byte borrows.
            unsafe {
                crate::raw::$load(
                    raw.ownership
                        .page()
                        .storage()
                        .as_ptr()
                        .cast::<u8>()
                        .add(offset),
                )
            }
        }
        /// Publish one protocol word with the original release order and monitor
        /// bookkeeping, without constructing a Rust/LLVM atomic byte reference.
        ///
        /// # Safety
        /// The same alignment/range contract as the corresponding acquire load applies.
        pub unsafe fn $store(&self, offset: usize, value: $ty) {
            debug_assert!(offset.is_multiple_of($width) && offset <= PAGE - $width);
            let mut raw = self.raw_lock(offset, $width);
            self.changed(&mut raw.ownership, offset, $width);
            let page = raw.ownership.page();
            unsafe {
                crate::raw::$store(
                    page.storage().write_ptr(&page.unmaterialized).add(offset),
                    value,
                );
            }
            if let Bytes::Hardware(storage) | Bytes::ReadOnlyHardware(storage) = page.storage() {
                storage.publish_host_write(offset, $width);
            }
        }
    };
}

/// A read-only observation of a stable allocation. The exporting View retains
/// this node and the Frame/SharedPage, not a guest byte reference. Replacement
/// links a successor and transfers the old allocation into the old node before
/// releasing its region lock. No reader counter/RMW is needed on an operand.
pub(crate) struct ReadDescriptor {
    pointer: Option<core::ptr::NonNull<u8>>,
    redirected: core::sync::atomic::AtomicPtr<ReadDescriptor>,
    next: Published<alloc::sync::Arc<ReadDescriptor>>,
    retired: Published<Box<Bytes>>,
}
impl core::fmt::Debug for ReadDescriptor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ReadDescriptor")
            .field("pointer", &self.pointer)
            .finish_non_exhaustive()
    }
}
// SAFETY: immutable geometry, release-published successor ownership, exact reads
// only. Ordinary observers never mutate bytes or monitor/host metadata. Old
// allocations are retained by retired until every exporting View drops its node.
unsafe impl Send for ReadDescriptor {}
unsafe impl Sync for ReadDescriptor {}
impl ReadDescriptor {
    #[cfg(any(feature = "software-execution", test))]
    pub(crate) fn pointer(&self) -> Option<*const u8> {
        let mut node = self;
        while !node.redirected.load(Ordering::Relaxed).is_null() {
            // Only an actual storage replacement needs publication ordering.
            // The exporting lease retains this node and its successor Arc.
            node = unsafe { &*node.redirected.load(Ordering::Acquire) };
        }
        node.pointer.map(|p| p.as_ptr().cast_const())
    }
}
impl MutablePage {
    // Storage changes under all region bits. Metadata access holds its regions;
    // pinned ordinary observers do not borrow this Bytes enum or its ownership.
    fn storage(&self) -> &Bytes {
        // SAFETY: callers hold region ownership (metadata or bytes), or the
        // cold physical-export contract. Hardware actors never modify Bytes.
        unsafe { &*self.bytes.get() }
    }
    /// Software geometry only. The caller proves frozen exclusive/read-only
    /// ownership OR a complete raw cohort with no overlapping Rust references.
    /// No hardware fault boundary or guest byte reference is exported.
    #[cfg(any(feature = "software-execution", test))]
    pub(super) unsafe fn private_raw_base(&self, write: bool) -> Option<*mut u8> {
        match self.storage() {
            Bytes::Heap(bytes) => Some(bytes.as_ptr().cast::<u8>().cast_mut()),
            Bytes::Mapped { owner, offset, .. } => {
                Some(owner.kernel.as_ptr().wrapping_add(*offset))
            }
            Bytes::Zero(zero) => match zero.storage.get() {
                Some(bytes) => Some(bytes.pointer().cast::<u8>().cast_mut()),
                None if !write => Some(ZERO.as_ptr().cast_mut()),
                None => None,
            },
            _ => None,
        }
    }
    pub(crate) fn native_page_resident(&self) -> Result<u8, crate::MemoryError> {
        let storage = {
            let _regions = self.lock_regions(u64::MAX);
            match self.storage() {
                Bytes::Hardware(storage) | Bytes::ReadOnlyHardware(storage) => storage.clone(),
                _ => return Ok(1),
            }
        };
        storage.page_resident()
    }
    // Cold classification; actual unlocked access also requires private epoch
    // admission and proof that no external byte owner retains this page.
    pub(crate) fn owns_private_storage(&self) -> bool {
        let _regions = self.lock_regions(u64::MAX);
        self.storage().private_ram()
    }
    /// Retain a previously exported owner without touching guest bytes, paging
    /// in a source or revoking hardware access. Cold translation reuse only.
    pub(crate) fn retained_hardware(&self) -> Option<alloc::sync::Arc<dyn crate::HardwareStorage>> {
        let _regions = self.lock_regions(u64::MAX);
        match self.storage() {
            Bytes::Hardware(storage) | Bytes::ReadOnlyHardware(storage) if storage.is_live() => {
                Some(storage.clone())
            }
            _ => None,
        }
    }
    /// Export canonical storage once; all future host borrows revoke hardware
    /// access through its granule gate. External GPU pointers are not movable.
    ///
    /// # Safety
    /// No physical/native MMU alias or unpublished accessor may survive this
    /// operation. Other byte actors use region guards or registered pinned
    /// ordinary-read descriptors; the latter retain the replaced allocation.
    pub unsafe fn export_hardware(
        &self,
        allocate: impl FnOnce(
            Option<&[u8]>,
        ) -> Result<
            alloc::sync::Arc<dyn crate::HardwareStorage>,
            crate::MemoryError,
        >,
    ) -> Result<alloc::sync::Arc<dyn crate::HardwareStorage>, crate::MemoryError> {
        // SAFETY: inherited cold export contract; opaque external mappings stay refused.
        unsafe {
            self.export_hardware_with_mapping(allocate, |_| Err(crate::MemoryError::BackingIo(95)))
        }
    }
    /// Return an already-exported live hardware storage handle without
    /// allocating, charging, loading, or mutating the page.
    pub(crate) fn existing_live_hardware(
        &self,
    ) -> Option<alloc::sync::Arc<dyn crate::HardwareStorage>> {
        let _regions = self.lock_regions(u64::MAX);
        if let Bytes::Hardware(storage) | Bytes::ReadOnlyHardware(storage) = self.storage() {
            if storage.is_live() {
                #[cfg(all(
                    feature = "native-code",
                    target_arch = "aarch64",
                    any(target_os = "linux", target_os = "android")
                ))]
                if let Some(native) = storage.fastmem_storage() {
                    if native.has_software_exclusives() {
                        return None;
                    }
                }
                return Some(storage.clone());
            }
        }
        None
    }
    /// Export explicit file mappings through the same region and host-borrow gate.
    ///
    /// # Safety
    /// Same as export_hardware. The importer must retain and alias the supplied
    /// mapping; external raw display readers retain protocol frame leases and
    /// must never turn concurrently writable bytes into Rust references.
    pub unsafe fn export_hardware_with_mapping(
        &self,
        allocate: impl FnOnce(
            Option<&[u8]>,
        ) -> Result<
            alloc::sync::Arc<dyn crate::HardwareStorage>,
            crate::MemoryError,
        >,
        import: impl FnOnce(
            crate::SharedMapping,
        )
            -> Result<alloc::sync::Arc<dyn crate::HardwareStorage>, crate::MemoryError>,
    ) -> Result<alloc::sync::Arc<dyn crate::HardwareStorage>, crate::MemoryError> {
        // Holding the region mask stabilizes the storage enum/owner. Keeping
        // an existing handle does not read guest bytes or create a byte reference.
        let regions = self.lock_regions(u64::MAX);
        if let Bytes::Hardware(storage) | Bytes::ReadOnlyHardware(storage) = self.storage() {
            if storage.is_live() {
                #[cfg(all(
                    feature = "native-code",
                    target_arch = "aarch64",
                    any(target_os = "linux", target_os = "android")
                ))]
                if let Some(native) = storage.fastmem_storage() {
                    if native.has_software_exclusives() {
                        let mut guard = regions.into_bytes();
                        self.invalidate_hardware_reservations(&mut guard);
                        // SAFETY: the full page/host guard excludes new tokens;
                        // its complete monitor reset precedes reactivation.
                        unsafe {
                            native.resume_hardware_after_invalidation();
                        }
                    }
                }
                return Ok(storage.clone());
            }
        }
        // Cold export/rebinding may inspect or copy bytes. Enter exactly the
        // original host-access gate before forming any byte reference.
        let mut guard = regions.into_bytes();
        if let Bytes::Hardware(storage) | Bytes::ReadOnlyHardware(storage) = self.storage() {
            // The former VM is gone permanently. End its host-only gate before
            // moving the bytes into a new VM; the full region lock stays held.
            storage.end_host_access();
            guard.page = guard.page.map_addr(|at| at & !3);
        }
        let mapping = match self.storage() {
            Bytes::External {
                pointer,
                _owner,
                mapping: Some((base, length)),
            }
            | Bytes::ReadOnlyExternal {
                pointer,
                _owner,
                mapping: Some((base, length)),
            } => Some(crate::SharedMapping {
                pages: self
                    .resource
                    .get()
                    .map(|m| m.pages.clone())
                    .unwrap_or_default(),
                #[cfg(any(unix, windows))]
                file_alias: self.resource.get().and_then(|m| m.file_alias.clone()),
                external_revision: self.external_revision.clone(),
                #[cfg(any(test, target_os = "none"))]
                device_ram: self.resource.get().is_some_and(|m| m.device_ram),
                base: *base,
                length: *length,
                offset: pointer - base,
                writable: !matches!(self.storage(), Bytes::ReadOnlyExternal { .. }),
                _owner: _owner.clone(),
            }),
            Bytes::External { mapping: None, .. }
            | Bytes::ReadOnlyExternal { mapping: None, .. } => {
                return Err(crate::MemoryError::BackingIo(95));
            }
            Bytes::Hardware(storage) | Bytes::ReadOnlyHardware(storage) => storage.shared_mapping(),
            _ => None,
        };
        let storage = if let Some(mapping) = mapping {
            let pointer = mapping.pointer();
            let storage = import(mapping)?;
            assert_eq!(
                storage.pointer(),
                pointer,
                "shared hardware import must preserve byte identity"
            );
            storage
        } else {
            if matches!(self.storage(), Bytes::Zero(bytes) if bytes.storage.get().is_none()) {
                allocate(None)?
            } else {
                guard.with_read(0, PAGE, |bytes| allocate(Some(bytes)))?
            }
        };
        assert!(!storage.pointer().is_null());
        #[cfg(all(
            feature = "native-code",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        if storage.fastmem_storage().is_some() {
            // Tokens issued before the first migration must also fail once
            // native stores stop maintaining the software version rows.
            self.invalidate_hardware_reservations(&mut guard);
        }
        // SAFETY: the full byte lock excludes guarded byte actors; the caller
        // has retired MMU aliases. Pinned raw observers retain the old Bytes.
        self.unmaterialized.store(false, Ordering::Relaxed);
        let next = if self.resource.get().is_some_and(|m| !m.writable()) {
            Bytes::ReadOnlyHardware(storage.clone())
        } else {
            Bytes::Hardware(storage.clone())
        };
        // SAFETY: the complete original region/host guard is still held.
        unsafe {
            self.replace_storage(next);
        }
        Ok(storage)
    }

    /// Replace bytes under the complete region/host gate. Ordinary read
    /// descriptors retain their former owner and redirect future observations.
    unsafe fn replace_storage(&self, next: Bytes) {
        // Both publication and replacement hold all region bits. The
        // descriptor slot never spans allocation or retired storage drop.
        let readers = self.readers.load();
        let previous = unsafe { core::mem::replace(&mut *self.bytes.get(), next) };
        if let Some(old) = readers
            .as_ref()
            .filter(|old| old.pointer.is_some())
            .cloned()
        {
            let next = alloc::sync::Arc::new(ReadDescriptor {
                pointer: None,
                redirected: core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()),
                next: Published::new(),
                retired: Published::new(),
            });
            assert!(old.retired.set(Box::new(previous)).is_ok());
            assert!(old.next.set(next.clone()).is_ok());
            old.redirected.store(
                alloc::sync::Arc::as_ptr(&next).cast_mut(),
                Ordering::Release,
            );
            drop(self.readers.replace(Some(next)));
        }
    }

    #[cfg(any(unix, windows))]
    pub(crate) fn file_mapping(&self) -> Option<crate::SharedMapping> {
        self.resource
            .get()
            .filter(|m| m.file_descriptor().is_some())
            .map(|m| (**m).clone())
    }
    #[cfg(any(test, target_os = "none"))]
    pub(crate) fn device_ram(&self) -> Option<&crate::SharedMapping> {
        self.resource.get().filter(|m| m.device_ram).map(|m| &**m)
    }
    pub(crate) fn device_promotable(&self) -> bool {
        let _regions = self.lock_regions(u64::MAX);
        #[cfg(any(unix, windows))]
        if self.file_mapping().is_some() {
            return true;
        }
        match self.storage() {
            Bytes::Heap(_) | Bytes::Zero(_) => true,
            #[cfg(any(feature = "software-execution", test))]
            Bytes::Mapped { .. } => true,
            Bytes::Hardware(storage) => storage.relocatable(),
            _ => false,
        }
    }
    /// First promotion to aliasable device storage. The caller owns the
    /// quiescent original mm and supplies a fresh disjoint initialized RW page.
    /// Existing pins keep this SharedPage identity; future hardware exports use
    /// the new canonical bytes. External or already exported GPU bytes never move.
    pub(crate) unsafe fn promote_device_mapping(
        self: &alloc::sync::Arc<Self>,
        mapping: crate::SharedMapping,
    ) -> Result<crate::SharedMapping, crate::MemoryError> {
        let regions = self.lock_regions(u64::MAX);
        #[cfg(any(unix, windows))]
        if let Some(original) = self.file_mapping() {
            return Ok(original);
        }
        match self.storage() {
            Bytes::Heap(_) | Bytes::Zero(_) => {}
            #[cfg(any(feature = "software-execution", test))]
            Bytes::Mapped { .. } => {}
            Bytes::Hardware(storage) if storage.relocatable() => {}
            _ => return Err(crate::MemoryError::BackingIo(95)),
        }
        assert!(mapping.writable());
        assert!(mapping
            .allocation_offset()
            .checked_add(PAGE)
            .is_some_and(|n| n <= mapping.allocation_len()));
        let mut guard = regions.into_bytes();
        guard.with_read(0, PAGE, |bytes| unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), mapping.pointer(), PAGE);
        });
        if let Bytes::Hardware(storage) = self.storage() {
            // SAFETY: full original host gate and stopped original execution.
            if !unsafe { storage.retire_for_relocation() } {
                return Err(crate::MemoryError::BackingIo(95));
            }
            storage.end_host_access();
            guard.page = guard.page.map_addr(|at| at & !3);
        }
        let resource = alloc::sync::Arc::new(mapping);
        resource
            .pages
            .replace(resource.allocation_offset() as u128, self);
        assert!(self.resource.set(resource.clone()).is_ok());
        self.unmaterialized.store(false, Ordering::Relaxed);
        // SAFETY: byte guards exclude concurrent mutable actors; old raw
        // observations retain their byte owner through replace_storage.
        unsafe {
            self.replace_storage(Bytes::External {
                pointer: resource.pointer() as usize,
                _owner: resource.clone(),
                mapping: Some((resource.base, resource.length)),
            });
        }
        Ok((*resource).clone())
    }

    /// Retain an externally mapped page in the CPU byte domain.
    ///
    /// # Safety
    /// `pointer` denotes a complete initialized RW page owned by `owner` until
    /// its drop. All CPU references/accesses use this SharedPage's guards;
    /// external raw GPU access follows the display protocol's buffer ownership.
    pub unsafe fn from_mapping(pointer: *mut u8, owner: impl Send + Sync + 'static) -> Self {
        assert!(!pointer.is_null());
        Self::with_storage(Bytes::External {
            pointer: pointer as usize,
            _owner: alloc::sync::Arc::new(owner),
            mapping: None,
        })
    }
    /// Retain a complete host resource mapping with explicit allocation geometry.
    ///
    /// # Safety
    /// The allocation is initialized RW storage retained by owner; offset
    /// covers one guest page. CPU accesses use this page's guards. External raw
    /// display/GPU actors obey their API dependencies and create no Rust byte refs.
    pub unsafe fn from_shared_mapping(
        base: *mut u8,
        length: usize,
        offset: usize,
        owner: impl Send + Sync + 'static,
    ) -> Self {
        assert!(!base.is_null());
        assert!(offset.checked_add(PAGE).is_some_and(|end| end <= length));
        Self::with_storage(Bytes::External {
            pointer: base as usize + offset,
            _owner: alloc::sync::Arc::new(owner),
            mapping: Some((base as usize, length)),
        })
    }
    /// # Safety
    /// The mapping retains complete initialized bytes with its declared maximum
    /// access. Read-only resources cannot grant mutable pointers or references;
    /// foreign GPU actors retain their original raw-access synchronization.
    pub unsafe fn from_resource_mapping(mapping: crate::SharedMapping) -> Self {
        let revision = mapping.external_revision.clone();
        let resource = alloc::sync::Arc::new(mapping);
        assert!(resource
            .allocation_offset()
            .checked_add(PAGE)
            .is_some_and(|end| end <= resource.allocation_len()));
        let storage = if resource.writable() {
            Bytes::External {
                pointer: resource.pointer() as usize,
                _owner: resource.clone(),
                mapping: Some((resource.base, resource.length)),
            }
        } else {
            Bytes::ReadOnlyExternal {
                pointer: resource.pointer() as usize,
                _owner: resource.clone(),
                mapping: Some((resource.base, resource.length)),
            }
        };
        let mut page = Self::with_storage(storage);
        page.external_revision = revision;
        assert!(page.resource.set(resource).is_ok());
        page
    }
    /// Move a coordinator allocation into the shared byte domain without copying.
    pub fn from_box(bytes: Box<[u8; PAGE]>) -> Self {
        // SAFETY: UnsafeCell<u8> is transparent, with the same allocation layout.
        // Ownership is transferred; no reference to the old Box survives.
        let bytes = unsafe { Box::from_raw(Box::into_raw(bytes).cast::<[UnsafeCell<u8>; PAGE]>()) };
        Self::with_storage(Bytes::Heap(HeapPage::new(bytes)))
    }
    pub(crate) fn from_hardware(storage: alloc::sync::Arc<dyn crate::HardwareStorage>) -> Self {
        let readonly = storage
            .shared_mapping()
            .is_some_and(|mapping| !mapping.writable());
        Self::with_storage(if readonly {
            Bytes::ReadOnlyHardware(storage)
        } else {
            Bytes::Hardware(storage)
        })
    }
    /// A sibling may release its last PageBytes between inspecting the
    /// owner count and try_unwrap. If unwrap then transfers concurrent
    /// storage, retain its exact physical backing and reservation domain.
    pub(crate) fn from_owned(bytes: crate::mmu::PageBytes) -> alloc::sync::Arc<Self> {
        alloc::sync::Arc::new(match bytes {
            crate::mmu::PageBytes::Zero => Self::zero(),
            crate::mmu::PageBytes::Heap(bytes) => Self::from_box(bytes),
            #[cfg(any(feature = "software-execution", test))]
            crate::mmu::PageBytes::Mapped {
                owner,
                offset,
                _lease,
            } => Self::with_storage(Bytes::Mapped {
                owner,
                offset,
                _lease,
            }),
            crate::mmu::PageBytes::Concurrent(shared) => return shared,
        })
    }
    /// Register after canonical permission/residency checks. Only ordinary raw
    /// observers use this capability; ordered and reference-borrowing operations
    /// retain their original guards. Registration never reads guest payload.
    #[cfg(any(feature = "software-execution", test))]
    pub(crate) fn read_descriptor(&self) -> Option<alloc::sync::Arc<ReadDescriptor>> {
        if !cfg!(target_arch = "aarch64") {
            return None;
        }
        let _regions = self.lock_regions(u64::MAX);
        let pointer = match self.storage() {
            Bytes::Heap(_) => self.storage().as_ptr().cast::<u8>(),
            #[cfg(any(feature = "software-execution", test))]
            Bytes::Mapped { .. } => self.storage().as_ptr().cast::<u8>(),
            Bytes::Zero(zero) => zero.storage.get()?.pointer().cast::<u8>(),
            _ => return None, // hardware gates and opaque external owners
        };
        if let Some(current) = self.readers.load() {
            return Some(current);
        }
        let reader = alloc::sync::Arc::new(ReadDescriptor {
            pointer: core::ptr::NonNull::new(pointer.cast_mut()),
            redirected: core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()),
            next: Published::new(),
            retired: Published::new(),
        });
        assert!(self.readers.replace(Some(reader.clone())).is_none());
        Some(reader)
    }
    /// Scoped access, using the very same region guard as CPU/native workers.
    pub fn with_read<T>(&self, offset: usize, len: usize, f: impl FnOnce(&[u8]) -> T) -> T {
        let guard = self.lock(offset, len);
        guard.external_read(offset, len, f)
    }
    pub fn with_write<T>(&self, offset: usize, len: usize, f: impl FnOnce(&mut [u8]) -> T) -> T {
        let mut guard = self.lock(offset, len);
        self.changed(&mut guard, offset, len);
        guard.external_write(offset, len, f)
    }
    /// Read an allocation before its first publication to concurrent actors.
    ///
    /// # Safety
    /// The caller owns all byte accesses until the callback ends. No concurrent
    /// accessor or exclusive monitor may exist. Publication must invalidate any
    /// cached unpublished capability before another actor can access the page.
    #[inline]
    pub unsafe fn with_unpublished_read<T>(
        &self,
        offset: usize,
        len: usize,
        f: impl FnOnce(&[u8]) -> T,
    ) -> T {
        assert!(offset <= PAGE && len <= PAGE - offset);
        // SAFETY: complete bounded allocation, caller-owned unpublished bytes;
        // this callback is the entire lifetime of the exclusive byte borrow.
        f(unsafe {
            core::slice::from_raw_parts(self.storage().as_ptr().cast::<u8>().add(offset), len)
        })
    }
    /// Write under the unpublished ownership contract above. The provider must
    /// maintain its own byte/version/dirty hooks, as for its original heap page.
    ///
    /// # Safety
    /// Same as with_unpublished_read, with exclusive writable byte ownership.
    #[inline]
    pub unsafe fn with_unpublished_write<T>(
        &self,
        offset: usize,
        len: usize,
        f: impl FnOnce(&mut [u8]) -> T,
    ) -> T {
        assert!(offset <= PAGE && len <= PAGE - offset);
        // SAFETY: no external actor/monitor exists. UnsafeCell permits this
        // bounded mutation, and no slice survives the synchronous callback.
        f(unsafe {
            core::slice::from_raw_parts_mut(
                self.storage().write_ptr(&self.unmaterialized).add(offset),
                len,
            )
        })
    }
    /// Whether this logical zero page still has no allocated byte storage.
    pub fn unmaterialized_zero(&self) -> bool {
        self.unmaterialized.load(Ordering::Relaxed)
    }

    #[inline]
    pub(super) fn has_reservations(&self) -> bool {
        // The byte-region guard owns the first-monitor handoff. A disjoint
        // initializer cannot reserve this writer's bytes; no acquire is needed.
        !self.unmonitored.load(Ordering::Relaxed)
    }
    pub(crate) fn has_hardware_reservations(&self) -> bool {
        #[cfg(all(
            feature = "native-code",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        if let Bytes::Hardware(storage) | Bytes::ReadOnlyHardware(storage) = self.storage() {
            if let Some(native) = storage.fastmem_storage() {
                return native.has_software_exclusives();
            }
        }
        self.has_reservations()
    }
    #[cfg(all(
        feature = "native-code",
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    ))]
    fn invalidate_hardware_reservations(&self, guard: &mut Guard<'_>) {
        if self.has_reservations() {
            let version = self.version.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            guard.invalidate(0, PAGE, version);
        }
    }
    pub(crate) fn changed(&self, guard: &mut Guard<'_>, offset: usize, len: usize) {
        self.observed_write();
        let version = self.version.fetch_add(1, Ordering::Release).wrapping_add(1);
        guard.invalidate(offset, len, version);
    }
    pub(crate) fn observed_write(&self) {
        if self.observation.enabled.load(Ordering::Relaxed) {
            let observation = &self.observation;
            if !observation.dirty.load(Ordering::Relaxed) {
                observation.dirty.store(true, Ordering::Relaxed);
            }
        }
    }
    // Staging is permanent, but a page can stop lending raw pointers. A
    // request leaves every current reader/writer on the same backend until
    // the complete idle cohort invalidates its cached capabilities together.
    #[cfg(any(feature = "software-execution", test))]
    const RAW: u8 = 1;
    #[cfg(any(feature = "software-execution", test))]
    const RETIRING: u8 = 2;
    #[cfg(any(feature = "software-execution", test))]
    const RETIRED: u8 = 3;
    pub(super) fn raw_compatible(&self) -> bool {
        self.raw.load(Ordering::Relaxed) != 0
    }
    #[cfg(all(target_arch = "aarch64", any(feature = "software-execution", test)))]
    pub(super) fn request_raw_retirement(&self) {
        self.raw.store(Self::RETIRING, Ordering::Relaxed);
    }
    // A logical zero is immutable static storage. A first writer may publish a
    // real allocation concurrently; observing the old zero is an ordinary read
    // race, while the static allocation itself can never be relocated/freed.
    #[cfg(any(feature = "software-execution", test))]
    pub(crate) fn zero_read_pointer(&self) -> Option<*const u8> {
        self.unmaterialized_zero().then_some(ZERO.as_ptr())
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn supports_raw_read(&self) -> bool {
        matches!(self.raw.load(Ordering::Relaxed), Self::RAW | Self::RETIRING)
            && !self.has_reservations()
            && self.storage().private_ram()
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn supports_raw(&self) -> bool {
        self.supports_raw_geometry::<false>()
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn supports_raw_atomic(&self) -> bool {
        self.supports_raw_geometry::<true>()
    }
    #[cfg(any(feature = "software-execution", test))]
    fn supports_raw_geometry<const PENDING_ZERO: bool>(&self) -> bool {
        // Byte loans require initialized storage. Typed atomics must select the
        // raw backend even before zero materialization: publishing storage may
        // admit a peer immediately, before the first operation has finished.
        self.supports_raw_read()
            && match self.storage() {
                // The zero hint can change inside the initializer, before its
                // Wait for storage publication. Never qualify the static ZERO
                // fallback as writable raw bytes in that interval.
                Bytes::Zero(zero) => zero.storage.get().map_or(PENDING_ZERO, |bytes| {
                    (bytes.pointer() as usize).is_multiple_of(16)
                }),
                storage => (storage.as_ptr() as usize).is_multiple_of(16),
            }
    }
    /// All byte actors are idle and no legacy atomic callback can execute in
    /// this admitted epoch. Permanent staging prevents future guest references.
    #[cfg(any(feature = "software-execution", test))]
    pub(super) unsafe fn prepare_raw(&self) -> bool {
        if self.raw.load(Ordering::Relaxed) == Self::RETIRING {
            self.raw.store(Self::RETIRED, Ordering::Relaxed);
            return true;
        }
        if self.raw_compatible()
            || self.has_reservations()
            || (!self.unmaterialized_zero()
                && !(self.storage().as_ptr() as usize).is_multiple_of(16))
            || !self.storage().private_ram()
        {
            return false;
        }
        self.raw.store(Self::RAW, Ordering::Relaxed);
        true
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(super) unsafe fn raw_read_borrow(&self, offset: usize, len: usize) -> Guard<'_> {
        Guard::new(self, mask(offset, len), 6)
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(super) unsafe fn raw_borrow(&self, offset: usize, len: usize) -> Guard<'_> {
        // The frozen epoch pins this allocation; this is a cold capability,
        // not a region lock or an ordinary access counter.
        unsafe {
            self.writer().begin();
        }
        Guard::new(self, mask(offset, len), 5)
    }
    pub(crate) fn writer(&self) -> crate::PageWriter {
        crate::PageWriter {
            active: &self.writers,
            version: &self.version,
        }
    }
    #[cfg(feature = "native-code")]
    pub(super) fn defer_executable_data(&self) -> bool {
        let seen = &self.observation;
        // A hot subpage must not cost its neighbours their future proofs.
        if crate::host_mapping_granule() != crate::PAGE_SIZE as usize {
            return true;
        }
        let n = seen.read_faults.load(Ordering::Relaxed);
        if n == 0 && !self.owns_private_storage() {
            // Already exported or externally owned: cannot issue a data_token.
            return false;
        }
        // A loader may scan a page as data before its first instruction
        // fetch. Exporting even then forces subsequent byte validation at
        // every dispatch. Wait for a full page of lookups and require more
        // reuse on known code. This is a hint: races can delay promotion,
        // and export still withdraws any proof under the original protocol.
        let threshold = if seen.enabled.load(Ordering::Relaxed) {
            8 * PAGE as u16
        } else {
            PAGE as u16
        };
        if n >= threshold - 1 {
            return false;
        }
        seen.read_faults.store(n + 1, Ordering::Relaxed);
        true
    }
    pub(crate) fn data_token(&self) -> Option<(u64, u64, u64)> {
        // The full original guard serializes rearming with checked writers.
        // Live cached raw writers are represented by their slice-scoped grant.
        // Observation is optional: do not spin behind a live byte callback.
        let regions = if let Some(stripes) = self.stripes() {
            if !stripes.try_lock(u64::MAX) {
                return None;
            }
            Regions::new(self, u64::MAX, true)
        } else {
            self.held
                .compare_exchange(0, u64::MAX, Ordering::Acquire, Ordering::Relaxed)
                .ok()?;
            Regions::new(self, u64::MAX, false)
        };
        // The region lock protects the storage kind. Declining a hardware
        // page needs no host byte access (which would revoke its aliases).
        if self.writers.load(Ordering::Acquire) != 0
            || self.has_external_revision()
            || !self.storage().private_ram()
        {
            return None;
        }
        let _guard = regions.into_bytes();
        let observation = &self.observation;
        observation.enabled.store(true, Ordering::Relaxed);
        let mut epoch = observation.epoch.load(Ordering::Relaxed);
        if observation.dirty.load(Ordering::Relaxed) {
            epoch = epoch.wrapping_add(1);
            observation.epoch.store(epoch, Ordering::Relaxed);
            observation.dirty.store(false, Ordering::Relaxed);
            #[cfg(feature = "native-code")]
            observation.read_faults.store(0, Ordering::Relaxed);
        }
        Some((self.identity, epoch, self.revision()))
    }
    pub fn revision(&self) -> u64 {
        self.version
            .load(Ordering::Acquire)
            .wrapping_add(self.outside_writes())
    }
    fn outside_writes(&self) -> u64 {
        self.external_revision
            .as_ref()
            .map_or(0, |v| v.load(Ordering::Relaxed))
            .wrapping_add(self.hardware_writers.get().map_or(0, |w| w.revision()))
    }
    pub(crate) fn watch_code(&self) {
        self.observation
            .code_readers
            .fetch_add(1, Ordering::Relaxed);
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(crate) fn unwatch_code(&self) {
        let old = self
            .observation
            .code_readers
            .fetch_sub(1, Ordering::Relaxed);
        debug_assert_ne!(old, 0);
    }
    pub(crate) fn observed_code(&self) -> bool {
        self.observation.code_readers.load(Ordering::Relaxed) != 0
    }
    pub(crate) fn has_external_revision(&self) -> bool {
        self.external_revision.is_some()
    }
    pub(crate) fn external_write_epoch(&self) -> Option<alloc::sync::Arc<AtomicU64>> {
        self.external_revision.clone()
    }
    pub(crate) fn snapshot(&self) -> [u8; PAGE] {
        let mut bytes = [0; PAGE];
        self.copy_read(0, &mut bytes);
        bytes
    }
    /// Ordinary guest transfer: no reference into potentially concurrent RAM.
    pub fn copy_read(&self, offset: usize, out: &mut [u8]) {
        self.raw_lock(offset, out.len()).read_into(offset, out);
    }
    pub fn copy_write(&self, offset: usize, bytes: &[u8]) {
        let mut raw = self.raw_lock(offset, bytes.len());
        self.changed(&mut raw.ownership, offset, bytes.len());
        raw.write_from(offset, bytes);
    }
    page_publication_word!(load_acquire_u16, store_release_u16, u16, 2);
    page_publication_word!(load_acquire_u32, store_release_u32, u32, 4);
    page_publication_word!(load_acquire_u64, store_release_u64, u64, 8);
    pub(crate) fn raw_lock(&self, offset: usize, len: usize) -> RawGuard<'_> {
        self.raw_mask(mask(offset, len))
    }
    pub(crate) fn raw_mask(&self, mask: u64) -> RawGuard<'_> {
        Self::raw_regions(self.lock_regions(mask))
    }
    /// # Safety
    /// Backend is the checked row's immutable epoch-qualified selection. No
    /// backend publication may occur until the whole cohort retires/invalidates.
    #[inline(always)]
    #[cfg(not(target_os = "none"))]
    #[cfg(any(feature = "software-execution", test))]
    pub(super) unsafe fn raw_lock_cached(
        &self,
        offset: usize,
        len: usize,
        striped: bool,
    ) -> RawGuard<'_> {
        let mask = mask(offset, len);
        let regions = if striped {
            // SAFETY: selected stripe capability was filled while this same
            // immutable physical backend was present and remains pinned.
            let stripes = unsafe { self.stripes().unwrap_unchecked() };
            self.lock_stripes(stripes, mask)
        } else {
            self.lock_regions_word(mask)
        };
        Self::raw_regions(regions)
    }
    #[inline(always)]
    fn raw_regions<'a>(regions: Regions<'a>) -> RawGuard<'a> {
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        let ownership = Guard {
            page: regions.page,
            mask: regions.mask,
            _owner: core::marker::PhantomData,
        };
        // Unsupported raw-copy architectures retain the original exclusion.
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        let ownership = Guard::from_regions(&regions);
        core::mem::forget(regions);
        RawGuard { ownership }
    }
    /// A shared logical zero page stays unallocated until its first write.
    pub fn zero() -> Self {
        Self::with_storage(Bytes::Zero(ZeroPage {
            storage: Published::new(),
            #[cfg(feature = "native-code")]
            slot: None,
        }))
    }
    pub fn new(bytes: [u8; PAGE]) -> Self {
        Self::with_storage(Bytes::Heap(HeapPage::new(Box::new(
            bytes.map(UnsafeCell::new),
        ))))
    }
    fn with_storage(bytes: Bytes) -> Self {
        let unmaterialized = matches!(&bytes, Bytes::Zero(zero) if zero.storage.get().is_none());
        Self {
            resource: Published::new(),
            external_revision: None,
            pins: core::sync::atomic::AtomicUsize::new(0),
            hardware_writers: Published::new(),
            unmaterialized: AtomicBool::new(unmaterialized),
            unmonitored: AtomicBool::new(true),
            bytes: UnsafeCell::new(bytes),
            readers: Default::default(),
            raw: AtomicU8::new(0),
            writers: AtomicU32::new(0),
            identity: crate::new_backing_identity(),
            observation: Observation {
                code_readers: AtomicU32::new(0),
                enabled: AtomicBool::new(false),
                #[cfg(feature = "native-code")]
                read_faults: AtomicU16::new(0),
                dirty: AtomicBool::new(false),
                epoch: AtomicU64::new(0),
            },
            version: AtomicU64::new(0),
            held: word::Word::default(),
            stripes: UnsafeCell::new(None),
            #[cfg(test)]
            acquisitions: AtomicU64::new(0),
            reservations: Published::new(),
            cgroup: Default::default(),
            cgroup_ready: AtomicBool::new(false),
            dirty: AtomicU64::new(0),
            monitored_regions: AtomicU64::new(0),
        }
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn new_mapped(bytes: [u8; PAGE], slot: alloc::sync::Arc<crate::mmu::Slot>) -> Self {
        slot.initialize(&bytes);
        Self::with_storage(Bytes::Mapped {
            owner: slot.owner.clone(),
            offset: slot.offset,
            _lease: Some(slot),
        })
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(crate) fn new_zero(slot: Option<alloc::sync::Arc<crate::mmu::Slot>>) -> Self {
        #[cfg(feature = "native-code")]
        {
            // Bare physical slots have no lazy software CPU alias. A fresh
            // slot is already zero and a recycled one is still exclusively
            // owned here. Hosted defers touching it until write admission.
            #[cfg(target_os = "none")]
            if let Some(slot) = &slot {
                slot.initialize_zero();
            }
            Self::with_storage(Bytes::Zero(ZeroPage {
                storage: Published::new(),
                slot,
            }))
        }
        #[cfg(not(feature = "native-code"))]
        if let Some(slot) = slot {
            slot.initialize_zero();
            Self::with_storage(Bytes::Mapped {
                owner: slot.owner.clone(),
                offset: slot.offset,
                _lease: Some(slot),
            })
        } else {
            Self::zero()
        }
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(crate) fn physical(&self) -> Option<(&alloc::sync::Arc<crate::mmu::host::Mapping>, usize)> {
        match self.storage() {
            Bytes::Mapped { owner, offset, .. } => Some((owner, *offset)),
            #[cfg(feature = "native-code")]
            Bytes::Zero(zero) => match zero.storage.get()? {
                ZeroBytes::Mapped(slot) => Some((&slot.owner, slot.offset)),
                _ => None,
            },
            _ => None,
        }
    }
    pub(crate) fn lock(&self, offset: usize, len: usize) -> Guard<'_> {
        self.lock_mask(mask(offset, len))
    }
    /// # Safety
    /// The caller owns these private byte ranges and monitor metadata until the
    /// guard and derived slices end: either one exclusive actor, or read-only
    /// actors with no byte/monitor writers (initial publication is allowed).
    /// Read-only ownership never grants mutable access through this guard.
    #[cfg(any(feature = "software-execution", test))]
    pub(crate) unsafe fn unlocked(&self, offset: usize, len: usize, readonly: bool) -> Guard<'_> {
        Guard::new(self, mask(offset, len), if readonly { 2 } else { 1 })
    }
    /// # Safety
    /// Same ownership contract as unlocked(), for the union of both ranges.
    #[cfg(any(feature = "software-execution", test))]
    pub(crate) unsafe fn unlocked_pair(
        &self,
        a: usize,
        b: usize,
        len: usize,
        readonly: bool,
    ) -> Guard<'_> {
        Guard::new(
            self,
            mask(a, len) | mask(b, len),
            if readonly { 2 } else { 1 },
        )
    }
    pub(crate) fn request_pair(
        &self,
        a: usize,
        b: usize,
        len: usize,
        address: u64,
    ) -> Result<Guard<'_>, crate::MemoryError> {
        Ok(self
            .request_mask(mask(a, len) | mask(b, len), address)?
            .into_bytes())
    }
    pub(crate) fn lock_pair(&self, a: usize, b: usize, len: usize) -> Guard<'_> {
        self.lock_mask(mask(a, len) | mask(b, len))
    }
    #[cfg(test)]
    pub(super) fn acquisitions(&self) -> u64 {
        self.acquisitions.load(Ordering::Relaxed)
    }
    fn lock_mask(&self, mask: u64) -> Guard<'_> {
        self.lock_regions(mask).into_bytes()
    }
    /// # Safety
    /// Complete original VM private-epoch admission: no byte actor, monitor,
    /// native loan, retained pin or other VM may access this physical page.
    /// No old lock-domain operation can resume after publishing this backend.
    #[cfg(any(feature = "software-execution", test))]
    pub(super) unsafe fn prepare_stripes(&self) -> bool {
        if !self.storage().private_ram() {
            // Existing external/hardware actors have a separate lifetime gate;
            // never switch their currently published lock backend here.
            return false;
        }
        // SAFETY: caller owns the cold metadata handoff. After publication the
        // Option and Box address remain immutable until this page is dropped.
        let stripes = unsafe { &mut *self.stripes.get() };
        if stripes.is_none() {
            debug_assert_eq!(self.held.load(Ordering::Relaxed), 0);
            *stripes = Some(Box::new(stripes::Stripes::new()));
            return true;
        }
        false
    }
    #[inline]
    fn stripes(&self) -> Option<&stripes::Stripes> {
        // SAFETY: only prepare_stripes writes the Option, before this complete
        // execution set is released; ordinary actors never mutate it.
        unsafe { (&*self.stripes.get()).as_deref() }
    }
    #[inline(always)]
    fn unlock_regions(&self, mask: u64, striped: bool) {
        if striped {
            // SAFETY: this bit was captured when acquiring the immutable stripe
            // backend. Its Box remains present and pinned until this guard ends.
            unsafe { self.stripes().unwrap_unchecked() }.unlock(mask);
        } else {
            self.held.release(mask);
        }
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn is_striped(&self) -> bool {
        self.stripes().is_some()
    }
    #[inline(always)]
    fn lock_stripes<'a>(&'a self, stripes: &stripes::Stripes, mask: u64) -> Regions<'a> {
        stripes.lock(mask);
        #[cfg(test)]
        self.acquisitions.fetch_add(1, Ordering::Relaxed);
        Regions::new(self, mask, true)
    }
    #[inline(always)]
    fn lock_regions(&self, mask: u64) -> Regions<'_> {
        if let Some(stripes) = self.stripes() {
            self.lock_stripes(stripes, mask)
        } else {
            self.lock_regions_word(mask)
        }
    }
    #[inline(always)]
    fn lock_regions_word(&self, mask: u64) -> Regions<'_> {
        if !self.held.acquire(mask) {
            word::synchronous((&self.held, mask), || {
                (!self.held.acquire(mask)).then_some((&self.held, mask))
            });
        }
        #[cfg(test)]
        self.acquisitions.fetch_add(1, Ordering::Relaxed);
        Regions::new(self, mask, false)
    }
    // The failed stripe has already released every provisional bit. Register
    // only against the actual conflicting word and retry the union on resume.
    #[cfg(any(test, target_os = "none"))]
    fn request_regions(&self, mask: u64) -> Result<Regions<'_>, alloc::sync::Arc<crate::PageWait>> {
        let stripes = self.stripes();
        let mut retries = 0;
        loop {
            let conflict = match stripes {
                Some(s) => s.conflict(mask),
                None => (!self.held.acquire(mask)).then_some((&self.held, mask)),
            };
            let Some((word, part)) = conflict else {
                #[cfg(test)]
                self.acquisitions.fetch_add(1, Ordering::Relaxed);
                return Ok(Regions::new(self, mask, stripes.is_some()));
            };
            if retries < 8 {
                retries += 1;
                core::hint::spin_loop();
            } else if let Some(wait) = word.wait(part) {
                return Err(wait);
            }
        }
    }
    #[inline(always)]
    fn request_mask(&self, mask: u64, address: u64) -> Result<Regions<'_>, crate::MemoryError> {
        #[cfg(target_os = "none")]
        {
            self.request_regions(mask)
                .map_err(|wait| wait.fault(address))
        }
        #[cfg(not(target_os = "none"))]
        {
            let _ = address;
            Ok(self.lock_regions(mask))
        }
    }
    #[inline(always)]
    pub(crate) fn request(
        &self,
        offset: usize,
        len: usize,
        address: u64,
    ) -> Result<Guard<'_>, crate::MemoryError> {
        Ok(self.request_mask(mask(offset, len), address)?.into_bytes())
    }
    /// Claim all fragments referring to this same page together. On
    /// contention the caller drops every earlier claim before returning.
    #[cfg(any(test, target_os = "none"))]
    pub(crate) fn request_raw_mask(
        &self,
        mask: u64,
        address: u64,
    ) -> Result<RawGuard<'_>, crate::MemoryError> {
        self.request_regions(mask)
            .map(Self::raw_regions)
            .map_err(|wait| wait.fault(address))
    }

    #[inline(always)]
    pub(crate) fn request_raw(
        &self,
        offset: usize,
        len: usize,
        address: u64,
    ) -> Result<RawGuard<'_>, crate::MemoryError> {
        Ok(Self::raw_regions(
            self.request_mask(mask(offset, len), address)?,
        ))
    }
    /// Like with_read, with Guest suspension before the callback on conflict.
    /// The caller supplies the virtual address when mapping a pending fault.
    pub fn try_with_read<T>(
        &self,
        offset: usize,
        len: usize,
        f: impl FnOnce(&[u8]) -> T,
    ) -> Result<T, crate::MemoryError> {
        let guard = self.request(offset, len, 0)?;
        Ok(guard.external_read(offset, len, f))
    }
    /// Like with_write, without invalidating any bytes on failed admission.
    pub fn try_with_write<T>(
        &self,
        offset: usize,
        len: usize,
        f: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<T, crate::MemoryError> {
        let mut guard = self.request(offset, len, 0)?;
        self.changed(&mut guard, offset, len);
        Ok(guard.external_write(offset, len, f))
    }
}

// Metadata ownership only: no byte accessor or raw byte pointer is exposed.
// The existing region mask excludes storage replacement; hardware may still
// access the stable allocation's bytes. Conversion transfers the same mask to
// a byte Guard after beginning its original hardware host-access gate.
struct Regions<'a> {
    // Bit 2 records the immutable selected backend; no tagged dereference.
    page: *const MutablePage,
    mask: u64,
    _owner: core::marker::PhantomData<&'a MutablePage>,
}
impl<'a> Regions<'a> {
    #[inline(always)]
    fn new(page: &'a MutablePage, mask: u64, striped: bool) -> Self {
        Self {
            page: core::ptr::from_ref(page).map_addr(|at| at | if striped { 4 } else { 0 }),
            mask,
            _owner: core::marker::PhantomData,
        }
    }
    #[inline(always)]
    fn page(&self) -> &'a MutablePage {
        // SAFETY: original retained page provenance/lifetime, clearing only
        // the backend tag. MutablePage alignment provides three free bits.
        unsafe { &*self.page.map_addr(|at| at & !7) }
    }
    #[inline(always)]
    fn into_bytes(self) -> Guard<'a> {
        let guard = Guard::from_regions(&self);
        core::mem::forget(self);
        guard
    }
}
impl Drop for Regions<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        self.page()
            .unlock_regions(self.mask, self.page.addr() & 4 != 0);
    }
}

/// A region/lifetime capability with no guest slice accessor. Its embedded
/// guard is used only for monitor metadata and unlocking, never read()/write().
/// Hardware and raw asm may race with ordinary ARM semantics. Existing host
/// slice callbacks still acquire these regions AND their hardware gate.
pub(crate) struct RawGuard<'a> {
    pub(crate) ownership: Guard<'a>,
}
impl RawGuard<'_> {
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    pub(crate) fn atomic(
        &mut self,
        offset: usize,
        len: usize,
        operation: crate::AtomicOp,
    ) -> (u128, bool) {
        self.ownership.covers(offset, len);
        let page = self.ownership.page();
        let pointer = unsafe { page.storage().write_ptr(&page.unmaterialized).add(offset) };
        let result = unsafe { crate::atomic::hardware::update(pointer, len, operation) };
        if result.1 {
            self.publish_write(offset, len);
        }
        result
    }
    #[cfg(all(target_arch = "aarch64", feature = "native-code"))]
    pub(super) fn acquire(&self, offset: usize, len: usize) -> u64 {
        self.ownership.covers(offset, len);
        unsafe {
            crate::atomic::hardware::ordered_load(
                self.ownership
                    .page()
                    .storage()
                    .as_ptr()
                    .cast::<u8>()
                    .add(offset),
                len,
            )
        }
    }
    #[cfg(all(target_arch = "aarch64", feature = "native-code"))]
    pub(super) fn release(&mut self, offset: usize, len: usize, value: u64) {
        self.ownership.covers(offset, len);
        let page = self.ownership.page();
        unsafe {
            crate::atomic::hardware::ordered_store(
                page.storage().write_ptr(&page.unmaterialized).add(offset),
                len,
                value,
            );
        }
        self.publish_write(offset, len);
    }
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    fn publish_write(&self, offset: usize, len: usize) {
        if let Bytes::Hardware(storage) | Bytes::ReadOnlyHardware(storage) =
            self.ownership.page().storage()
        {
            storage.publish_host_write(offset, len);
        }
    }

    #[cfg(feature = "native-code")]
    pub(crate) fn native_ram(&self, write: bool) -> Option<crate::SharedNativePage> {
        self.native_ram_mask(if write { self.ownership.mask } else { 0 })
    }
    // A native operand loan needs registered recovery for the entire span.
    // Hardware exports and permission-checked copies use separate paths.
    #[cfg(all(not(unix), feature = "native-code"))]
    pub(super) fn native_ram_mask(&self, _: u64) -> Option<crate::SharedNativePage> {
        None
    }
    #[cfg(all(unix, feature = "native-code"))]
    pub(super) fn native_ram_mask(&self, write_mask: u64) -> Option<crate::SharedNativePage> {
        debug_assert_eq!(write_mask & !self.ownership.mask, 0);
        let write = write_mask != 0;
        // A zero-length transfer owns no bit and cannot stabilize the storage
        // enum against a cold hardware migration. It exports no RAM metadata.
        if self.ownership.mask == 0 {
            return None;
        }
        let page = self.ownership.page();
        let storage = page.storage();
        if page.unmaterialized_zero()
            || !matches!(
                storage,
                Bytes::Heap(_) | Bytes::Mapped { .. } | Bytes::Zero(_)
            )
            || (write && self.ownership.has_reservations_in(write_mask))
        {
            return None;
        }
        // Mapped arenas register their kernel range at allocation. Heap RAM
        // registers exactly this allocation once, never neighboring host data.
        let registered = match storage {
            Bytes::Heap(bytes) => bytes.register_native(),
            Bytes::Zero(zero) => match zero.storage.get()? {
                ZeroBytes::Heap(bytes) => bytes.register_native(),
                ZeroBytes::Mapped(_) => true,
            },
            Bytes::Mapped { .. } => true,
            _ => false,
        };
        if !registered {
            return None;
        }
        let pointer = storage.as_ptr().cast::<u8>() as usize;
        Some(crate::SharedNativePage {
            base: 0,
            read: pointer,
            write: if write { pointer } else { 0 },
            held: &*page.held,
            stripes: page
                .stripes()
                .map_or(core::ptr::null(), stripes::Stripes::pointer),
            unmonitored: &page.unmonitored,
            version: &page.version,
            writer: page.writer(),
        })
    }
    pub fn read_into(&self, offset: usize, out: &mut [u8]) {
        self.ownership.covers(offset, out.len());
        let page = self.ownership.page();
        // SAFETY: region ownership stabilizes storage/its allocation and
        // excludes host references. asm permits concurrent hardware bytes.
        unsafe {
            crate::raw::copy(
                page.storage().as_ptr().cast::<u8>().add(offset),
                out.as_mut_ptr(),
                out.len(),
            );
        }
    }
    pub fn write_from(&mut self, offset: usize, input: &[u8]) {
        self.ownership.covers(offset, input.len());
        let page = self.ownership.page();
        unsafe {
            crate::raw::copy(
                input.as_ptr(),
                page.storage().write_ptr(&page.unmaterialized).add(offset),
                input.len(),
            );
        }
        if let Bytes::Hardware(storage) | Bytes::ReadOnlyHardware(storage) = page.storage() {
            storage.publish_host_write(offset, input.len());
        }
    }
}

// Mode and backend occupy three unused aligned pointer bits, keeping this hot return
// value at two words on supported 64-bit hosts. map_addr preserves provenance;
// no tagged pointer is dereferenced or exposed outside this scoped guard.
const _: () = assert!(core::mem::align_of::<MutablePage>() >= 8);
#[cfg(any(feature = "software-execution", test))]
pub(super) enum SoftwarePointer {
    Ready(*const u8),
    PendingZero,
    Unsupported,
}
pub(crate) struct Guard<'a> {
    page: *const MutablePage,
    mask: u64,
    _owner: core::marker::PhantomData<&'a MutablePage>,
}
impl<'a> Guard<'a> {
    #[inline(always)]
    fn from_regions(regions: &Regions<'a>) -> Self {
        let mut pointer = regions.page;
        if let Bytes::Hardware(storage) | Bytes::ReadOnlyHardware(storage) =
            regions.page().storage()
        {
            storage.begin_host_access();
            pointer = pointer.map_addr(|at| at | 3);
        }
        Self {
            page: pointer,
            mask: regions.mask,
            _owner: core::marker::PhantomData,
        }
    }
    #[cfg(any(feature = "software-execution", test))]
    fn new(page: &'a MutablePage, mask: u64, mut mode: usize) -> Self {
        if mode == 0 {
            if let Bytes::Hardware(storage) | Bytes::ReadOnlyHardware(storage) = page.storage() {
                storage.begin_host_access();
                mode = 3;
            }
        }
        Self {
            page: core::ptr::from_ref(page).map_addr(|at| at | mode),
            mask,
            _owner: core::marker::PhantomData,
        }
    }
    #[inline]
    fn page(&self) -> &'a MutablePage {
        // SAFETY: constructed from a live, aligned page with its provenance and
        // lifetime retained. Clearing only our low tags restores that pointer.
        unsafe { &*self.page.map_addr(|at| at & !7) }
    }
    #[inline]
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn has_reservations_in(&self, mask: u64) -> bool {
        self.page().monitored_regions.load(Ordering::Relaxed) & mask != 0
    }
    #[inline]
    pub(crate) fn is_exclusive(&self) -> bool {
        self.page.addr() & 7 == 1
    }
    fn is_readonly(&self) -> bool {
        matches!(self.page.addr() & 7, 2 | 6)
    }
    fn is_locked(&self) -> bool {
        matches!(self.page.addr() & 3, 0 | 3)
    }
    #[inline]
    fn covers(&self, offset: usize, len: usize) {
        assert_eq!(mask(offset, len) & !self.mask, 0, "unguarded byte range");
    }
    /// Initialize paid native zero geometry without changing guest bytes. The
    /// publication cell permits simultaneous immutable readers during setup.
    #[cfg(feature = "native-code")]
    pub(crate) fn prepare_native_zero(&self) {
        if matches!(self.page().storage(), Bytes::Zero(zero) if zero.slot.is_some()) {
            self.page().storage().write_ptr(&self.page().unmaterialized);
        }
    }
    /// Mapping geometry only; no byte reference crosses page allocations.
    /// Private epoch admission keeps all matching pages stable until the
    /// synchronous native call ends. Guarded/shared pages cannot use this API.
    #[cfg(any(feature = "software-execution", test))]
    pub(crate) fn private_mapping(&self, offset: usize) -> Option<(*mut u8, usize, usize)> {
        if self.is_locked() {
            return None;
        }
        match self.page().storage() {
            #[cfg(feature = "native-code")]
            Bytes::Zero(zero) => match zero.storage.get()? {
                ZeroBytes::Mapped(slot) => {
                    let (base, len) = slot.owner.native_allocation();
                    Some((base, len, slot.offset + offset))
                }
                _ => None,
            },
            Bytes::Mapped {
                owner,
                offset: page,
                ..
            } => {
                let (base, len) = owner.native_allocation();
                Some((base, len, page + offset))
            }
            Bytes::External {
                mapping: Some((base, len)),
                pointer,
                ..
            } => Some((
                core::ptr::with_exposed_provenance_mut(*base),
                *len,
                pointer - base + offset,
            )),
            _ => None,
        }
    }
    /// Stable initialized RAM geometry under the current region ownership.
    /// No guest byte reference; external/hardware storage is never admitted.
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn software_pointer(&self) -> SoftwarePointer {
        match self.page().storage() {
            Bytes::Heap(bytes) => SoftwarePointer::Ready(bytes.as_ptr().cast::<u8>()),
            Bytes::Mapped { owner, offset, .. } => {
                SoftwarePointer::Ready(owner.kernel.as_ptr().wrapping_add(*offset).cast_const())
            }
            Bytes::Zero(zero) => zero
                .storage
                .get()
                .map_or(SoftwarePointer::PendingZero, |bytes| {
                    SoftwarePointer::Ready(bytes.pointer().cast::<u8>())
                }),
            _ => SoftwarePointer::Unsupported,
        }
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn read_pointer(&self, offset: usize, len: usize) -> *const u8 {
        self.covers(offset, len);
        self.page()
            .storage()
            .as_ptr()
            .cast::<u8>()
            .wrapping_add(offset)
    }
    /// Checked ordinary transfer without constructing a reference into RAM.
    #[inline]
    pub(crate) fn copy_read_into(&self, offset: usize, out: &mut [u8]) {
        self.covers(offset, out.len());
        // SAFETY: original complete region/hardware ownership and exact bounds;
        // output retains its caller's existing exclusive ownership.
        unsafe {
            crate::raw::copy(
                self.page().storage().as_ptr().cast::<u8>().add(offset),
                out.as_mut_ptr(),
                out.len(),
            )
        };
    }
    #[inline]
    #[cfg(any(feature = "software-execution", test, target_os = "none"))]
    pub(crate) fn copy_write_from(&mut self, offset: usize, input: &[u8]) {
        debug_assert!(!self.is_readonly(), "read-only guard cannot grant mutation");
        self.covers(offset, input.len());
        // SAFETY: original writable ownership and nonoverlapping caller input; first-zero
        // materialization keeps the original cell and charge admission.
        unsafe {
            crate::raw::copy(
                input.as_ptr(),
                self.page()
                    .storage()
                    .write_ptr(&self.page().unmaterialized)
                    .add(offset),
                input.len(),
            )
        };
    }
    #[inline]
    pub fn read(&self, offset: usize, len: usize) -> &[u8] {
        debug_assert!(
            !matches!(self.page.addr() & 7, 5 | 6),
            "raw epoch RAM requires staged callbacks"
        );
        self.covers(offset, len);
        // SAFETY: UnsafeCell is transparent over u8; bounds and ownership of
        // every touched region were checked. The reference ends before unlock.
        unsafe {
            core::slice::from_raw_parts(
                self.page().storage().as_ptr().cast::<u8>().add(offset),
                len,
            )
        }
    }
    pub(in crate::parallel) fn write_pointer(&mut self, offset: usize, len: usize) -> *mut u8 {
        debug_assert!(!self.is_readonly(), "read-only guard cannot grant mutation");
        self.covers(offset, len);
        self.page()
            .storage()
            .write_ptr(&self.page().unmaterialized)
            .wrapping_add(offset)
    }
    pub fn write(&mut self, offset: usize, len: usize) -> &mut [u8] {
        debug_assert!(
            !matches!(self.page.addr() & 7, 5 | 6),
            "raw epoch RAM requires staged callbacks"
        );
        debug_assert!(!self.is_readonly(), "read-only guard cannot grant mutation");
        self.covers(offset, len);
        // SAFETY: the live exclusive region mask excludes every overlapping
        // reader/writer. &mut self also excludes another slice from this guard.
        unsafe {
            core::slice::from_raw_parts_mut(
                self.page()
                    .storage()
                    .write_ptr(&self.page().unmaterialized)
                    .add(offset),
                len,
            )
        }
    }
    pub fn copy_within(&mut self, source: usize, destination: usize, len: usize) {
        debug_assert!(!self.is_readonly(), "read-only guard cannot grant mutation");
        self.covers(source, len);
        self.covers(destination, len);
        // SAFETY: both ranges are protected by this single guard; ptr::copy
        // permits overlap. No byte reference is alive across this mutable call.
        unsafe {
            let ptr = self.page().storage().write_ptr(&self.page().unmaterialized);
            if self.page().raw_compatible() {
                crate::raw::move_bytes(ptr.add(source), ptr.add(destination), len);
            } else {
                core::ptr::copy(ptr.add(source), ptr.add(destination), len);
            }
        }
    }
    pub fn reservation(&self, slot: usize) -> u64 {
        self.covers(slot * 16, 16);
        let external = self.page().outside_writes();
        #[cfg(all(
            feature = "native-code",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        if let Bytes::Hardware(storage) | Bytes::ReadOnlyHardware(storage) = self.page().storage() {
            if let Some(native) = storage.fastmem_storage() {
                // Every new software reservation reacquires the page, even
                // when its version table predates a native ownership epoch.
                native.use_software_exclusives();
            }
        }
        let rows = self.page().reservations.get_or_publish(|| {
            // Same-region writers hold the same guard. They either finish
            // before this first reservation, or observe revocation after their
            // acquire. Disjoint initialization cannot monitor their bytes.
            self.page().unmonitored.store(false, Ordering::Relaxed);
            Box::new(ReservationRows {
                written: AtomicU64::new(0),
                base: AtomicU64::new(self.page().version.load(Ordering::Relaxed)),
                values: core::array::from_fn(|_| UnsafeCell::new([0; 4])),
                overrides: core::array::from_fn(|_| UnsafeCell::new(0)),
            })
        });
        let region = slot / 4;
        let bit = 1u64 << region;
        if self.page().monitored_regions.load(Ordering::Relaxed) & bit == 0 {
            self.page()
                .monitored_regions
                .fetch_or(bit, Ordering::Relaxed);
        }
        if rows.written.load(Ordering::Relaxed) & (1 << region) == 0 {
            return rows.base.load(Ordering::Relaxed).wrapping_add(external);
        }
        // SAFETY: this region's ownership also protects its reservation row and
        // override byte. Immutable epochs have no invalidators. The cell above
        // publishes initialization to all readers. No mutable reference survives
        // a locked/exclusive epoch boundary.
        let (values, overrides) =
            unsafe { (&*rows.values[region].get(), *rows.overrides[region].get()) };
        let local = slot % 4;
        values[if local == 0 || overrides & (1 << local) != 0 {
            local
        } else {
            0
        }]
        .wrapping_add(external)
    }
    pub fn invalidate(&mut self, offset: usize, len: usize, version: u64) {
        debug_assert!(
            !self.is_readonly(),
            "read-only guard cannot change monitors"
        );
        self.covers(offset, len);
        if len == 0 {
            return;
        }
        // Before the first exclusive read there is no monitor to invalidate.
        // A writer that observes no table still holds its region guard: an
        // overlapping reader can only create/capture a monitor after unlock.
        // Disjoint initialization/readers do not monitor this writer's region.
        let Some(rows) = self.page().reservations.get() else {
            return;
        };
        if offset == 0 && len == PAGE {
            rows.base.store(version, Ordering::Relaxed);
            rows.written.store(0, Ordering::Relaxed);
        } else {
            let active = rows.written.load(Ordering::Relaxed);
            let base = rows.base.load(Ordering::Relaxed);
            let mut added = 0;
            for region in offset / REGION..=(offset + len - 1) / REGION {
                // SAFETY: covers() ensures exclusive ownership of every touched
                // region. Different guards only access disjoint metadata rows.
                let (values, overrides) = unsafe {
                    (
                        &mut *rows.values[region].get(),
                        &mut *rows.overrides[region].get(),
                    )
                };
                if active & (1 << region) == 0 {
                    values[0] = base;
                    *overrides = 0;
                    added |= 1 << region;
                }
                let first = offset.max(region * REGION) / 16 % 4;
                let last = (offset + len - 1).min(region * REGION + REGION - 1) / 16 % 4;
                if first == 0 && last == 3 {
                    // A complete 64-byte write invalidates four granules with
                    // one base store, including unaligned bulk-copy interiors.
                    values[0] = version;
                    *overrides = 0;
                } else {
                    if first == 0 {
                        // Preserve unaffected granules before replacing their
                        // inherited base. No spurious neighbor invalidation.
                        for slot in last + 1..4 {
                            if *overrides & (1 << slot) == 0 {
                                values[slot] = values[0];
                                *overrides |= 1 << slot;
                            }
                        }
                    }
                    for (slot, value) in values.iter_mut().enumerate().take(last + 1).skip(first) {
                        *value = version;
                        if slot != 0 {
                            *overrides |= 1 << slot;
                        }
                    }
                }
            }
            if added != 0 {
                if self.is_exclusive() {
                    rows.written.store(active | added, Ordering::Relaxed);
                } else {
                    rows.written.fetch_or(added, Ordering::Relaxed);
                }
            }
        }
    }
}
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if self.page.addr() & 7 == 5 {
            unsafe {
                self.page().writer().end();
            }
        }
        if self.page.addr() & 3 == 3 {
            if let Bytes::Hardware(storage) | Bytes::ReadOnlyHardware(storage) =
                self.page().storage()
            {
                // Scoped callbacks can write or unwind; conservatively publish
                // this page before restoring hardware, never the whole image.
                storage.publish_host_write(0, PAGE);
                storage.end_host_access();
            }
        }
        if self.is_locked() {
            self.page()
                .unlock_regions(self.mask, self.page.addr() & 4 != 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[cfg(target_arch = "aarch64")]
    fn raw_zero_eligibility_waits_for_actual_storage_publication() {
        let page = alloc::sync::Arc::new(MutablePage::zero());
        assert!(unsafe { page.prepare_raw() });
        std::thread::scope(|scope| {
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let initializing = page.clone();
            let worker = scope.spawn(move || {
                let Bytes::Zero(zero) = initializing.storage() else {
                    panic!("zero fixture")
                };
                zero.storage.get_or_publish(|| {
                    initializing.unmaterialized.store(false, Ordering::Relaxed);
                    ready_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    ZeroBytes::Heap(HeapPage::new(Box::new(core::array::from_fn(|_| {
                        UnsafeCell::new(9)
                    }))))
                });
            });
            ready_rx.recv().unwrap();
            let premature = page.supports_raw();
            release_tx.send(()).unwrap();
            worker.join().unwrap();
            assert!(
                !premature,
                "an in-flight initializer exports no writable ZERO fallback"
            );
        });
        assert!(page.supports_raw());
        let pointer = unsafe { page.private_raw_base(true) }.unwrap();
        assert_ne!(pointer.cast_const(), ZERO.as_ptr());
        assert_eq!(unsafe { crate::raw::read_array::<8>(pointer) }, [9; 8]);
    }
    #[test]
    #[cfg(target_arch = "aarch64")]
    fn pinned_observers_of_guarded_slice_writers_are_bounded_to_guest_bytes() {
        let page = alloc::sync::Arc::new(MutablePage::new([0x11; PAGE]));
        let reader = page.read_descriptor().unwrap();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                for _ in 0..10000 {
                    let value = unsafe { crate::raw::read_array::<8>(reader.pointer().unwrap()) };
                    assert!(value.iter().all(|v| matches!(v, 0x11 | 0x22)));
                }
            });
            scope.spawn(|| {
                barrier.wait();
                for i in 0..10000 {
                    page.with_write(0, 8, |b| b.fill(if i & 1 == 0 { 0x22 } else { 0x11 }));
                }
            });
        });
        let mut tail = [0; 8];
        page.copy_read(8, &mut tail);
        assert_eq!(tail, [0x11; 8]);
    }
    #[test]
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    fn native_queue_publication_orders_payload_and_acknowledgement() {
        #[repr(align(4096))]
        struct Storage(UnsafeCell<[u8; PAGE]>);
        // SAFETY: storage is touched only by the native raw transport and the
        // original SharedPage guards. The protocol orders payload ownership;
        // neither thread constructs a reference into concurrent native bytes.
        unsafe impl Sync for Storage {}
        let storage = alloc::sync::Arc::new(Storage(UnsafeCell::new([0; PAGE])));
        let pointer = storage.0.get().cast::<u8>();
        let address = pointer as usize;
        // SAFETY: the initialized aligned page stays owned by this Arc. No
        // storage reference or mutable Rust slice survives its publication.
        let page = unsafe { MutablePage::from_mapping(pointer, storage) };
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let pointer = address as *mut u8;
                for sequence in 1..=4096u32 {
                    // Test-only rendezvous models a native guest producer.
                    while unsafe { crate::raw::load_acquire_u32(pointer.add(4)) } != sequence - 1 {
                        std::thread::yield_now();
                    }
                    let payload = [sequence as u8; 32];
                    unsafe {
                        crate::raw::copy(payload.as_ptr(), pointer.add(64), payload.len());
                        crate::raw::store_release_u32(pointer, sequence);
                    }
                }
            });
            for sequence in 1..=4096u32 {
                while unsafe { page.load_acquire_u32(0) } != sequence {
                    std::thread::yield_now();
                }
                let mut payload = [0; 32];
                page.copy_read(64, &mut payload);
                assert_eq!(payload, [sequence as u8; 32]);
                unsafe {
                    page.store_release_u32(4, sequence);
                }
            }
        });
    }
    #[test]
    fn unpublished_bytes_keep_one_allocation_and_switch_to_guarded_publication() {
        let page = MutablePage::zero();
        assert!(page.unmaterialized_zero());
        // SAFETY: this test owns the only page and has not exported a handle.
        unsafe { page.with_unpublished_write(7, 4, |b| b.copy_from_slice(b"warm")) };
        assert!(!page.unmaterialized_zero());
        // SAFETY: still the sole unpublished actor, with no active monitors.
        let pointer = unsafe { page.with_unpublished_read(7, 4, |b| b.as_ptr() as usize) };
        assert_eq!(page.acquisitions(), 0);
        assert_eq!(page.revision(), 0);
        let page = alloc::sync::Arc::new(page);
        let worker = page.clone();
        std::thread::spawn(move || {
            worker.with_write(7, 4, |b| b.copy_from_slice(b"live"));
        })
        .join()
        .unwrap();
        page.with_read(7, 4, |b| {
            assert_eq!(b, b"live");
            assert_eq!(b.as_ptr() as usize, pointer);
        });
        assert!(page.acquisitions() > 0);
        assert!(page.revision() > 0);
    }
    #[test]
    fn readonly_guard_keeps_region_ownership_and_the_compact_layout() {
        let page = MutablePage::new([37; PAGE]);
        let held = page.lock(0, REGION);
        let before = page.held.load(Ordering::Relaxed);
        // SAFETY: this scope only reads bytes; even the overlapping held guard
        // remains read-only. No byte/monitor invalidation can run concurrently.
        let read = unsafe { page.unlocked_pair(0, 32, 8, true) };
        assert_eq!(read.read(0, 8), read.read(32, 8));
        assert!(!read.is_exclusive());
        assert!(read.is_readonly());
        assert_eq!(core::mem::size_of_val(&read), 16);
        drop(read);
        assert_eq!(page.held.load(Ordering::Relaxed), before);
        drop(held);
        assert_eq!(page.held.load(Ordering::Relaxed), 0);
    }
    #[test]
    fn software_zero_pages_allocate_only_on_first_write() {
        let page = MutablePage::zero();
        page.with_read(0, PAGE, |bytes| assert!(bytes.iter().all(|&b| b == 0)));
        assert!(matches!(page.storage(), Bytes::Zero(bytes) if bytes.storage.get().is_none()));
        page.with_write(64, 8, |bytes| bytes.fill(42));
        page.with_read(0, PAGE, |bytes| {
            assert_eq!(&bytes[64..72], &[42; 8]);
            assert!(bytes[..64].iter().chain(&bytes[72..]).all(|&b| b == 0));
        });
        assert!(matches!(page.storage(), Bytes::Zero(bytes) if bytes.storage.get().is_some()));
    }
    #[test]
    fn first_disjoint_writers_share_zero_storage_and_one_reservation_base() {
        let page = MutablePage::zero();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for i in 0..8 {
                let (page, start) = (&page, &start);
                scope.spawn(move || {
                    let at = i * REGION;
                    let mut guard = page.lock(at, REGION);
                    start.wait();
                    let token = guard.reservation(at / 16);
                    start.wait();
                    guard.write(at, 1)[0] = (i + 1) as u8;
                    guard.invalidate(at, 1, 23 + i as u64);
                    assert_eq!(guard.reservation(at / 16 + 1), token);
                    assert_ne!(guard.reservation(at / 16), token);
                });
            }
        });
        let mut guard = page.lock(0, PAGE);
        for i in 0..8 {
            assert_eq!(guard.read(i * REGION, 1), &[(i + 1) as u8]);
            assert_eq!(guard.reservation(i * REGION / 16), 23 + i as u64);
        }
        guard.invalidate(0, PAGE, 71);
        for slot in 0..PAGE / 16 {
            assert_eq!(guard.reservation(slot), 71);
        }
    }

    #[test]
    fn ordinary_writes_need_no_exclusive_table_and_late_monitors_observe_aba() {
        let page = MutablePage::new([0; PAGE]);
        {
            let mut guard = page.lock(0, PAGE);
            guard.write(0, 8).copy_from_slice(&17u64.to_le_bytes());
            guard.invalidate(0, 8, 1);
        }
        assert!(page.reservations.get().is_none());
        let token = page.lock(0, 16).reservation(0);
        assert!(page.reservations.get().is_some());
        {
            let mut peer = page.lock(64, 16);
            peer.invalidate(64, 8, 2);
        }
        assert_eq!(page.lock(0, 16).reservation(0), token);
        {
            let mut writer = page.lock(0, 16);
            writer.invalidate(0, 8, 3);
            writer.invalidate(0, 8, 4);
        }
        assert_ne!(page.lock(0, 16).reservation(0), token);
    }
    use alloc::sync::Arc;
    use core::time::Duration;
    use std::sync::mpsc;

    #[test]
    fn disjoint_regions_progress_while_a_peer_borrows_the_same_page() {
        let page = Arc::new(MutablePage::new([0; PAGE]));
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let first_page = page.clone();
        let first = std::thread::spawn(move || {
            let mut guard = first_page.lock(0, 64);
            let bytes = guard.write(0, 64);
            ready_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            bytes.fill(11);
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let peer_page = page.clone();
        let peer = std::thread::spawn(move || {
            // A real live mutable slice exists in the first region. Only this
            // disjoint byte interval may be exposed on the other thread.
            let mut guard = peer_page.lock(64, 64);
            guard.write(64, 64).fill(22);
            done_tx.send(()).unwrap();
        });
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        release_tx.send(()).unwrap();
        first.join().unwrap();
        peer.join().unwrap();
        let guard = page.lock(0, PAGE);
        assert_eq!(guard.read(0, 64), [11; 64]);
        assert_eq!(guard.read(64, 64), [22; 64]);
        assert_eq!(guard.read(128, PAGE - 128), [0; PAGE - 128]);
    }

    #[test]
    fn overlapping_masks_publish_bytes_and_unwind_releases_the_guard() {
        let page = Arc::new(MutablePage::new([0; PAGE]));
        let guard = page.lock(63, 2);
        let (done_tx, done_rx) = mpsc::channel();
        let peer_page = page.clone();
        let peer = std::thread::spawn(move || {
            let mut guard = peer_page.lock(64, 8);
            assert_eq!(guard.read(64, 1), [33]);
            guard.write(64, 8).fill(44);
            done_tx.send(()).unwrap();
        });
        let mut guard = guard;
        guard.write(63, 2).fill(33);
        drop(guard);
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        peer.join().unwrap();
        let _ = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
            let mut guard = page.lock(128, 1);
            guard.write(128, 1)[0] = 55;
            panic!("internal operation unwinds");
        }));
        let guard = page.lock(0, PAGE);
        assert_eq!(guard.read(63, 9), [33, 44, 44, 44, 44, 44, 44, 44, 44]);
        assert_eq!(guard.read(128, 1), [55]);
    }
}

#[cfg(test)]
mod scalar_layout_tests {
    use super::*;
    #[test]
    fn readonly_scalar_gates_stay_away_from_the_contended_lock_word() {
        let held = core::mem::offset_of!(MutablePage, held);
        let monitors = core::mem::offset_of!(MutablePage, monitored_regions);
        let gate = core::mem::offset_of!(MutablePage, unmonitored);
        let storage_end = core::mem::offset_of!(MutablePage, bytes) + core::mem::size_of::<Bytes>();
        let stripes = core::mem::offset_of!(MutablePage, stripes);
        assert!(
            held - stripes >= 128,
            "backend lookup must not read the contended held line"
        );
        assert!(held - monitors >= 128);
        assert!(held - gate >= 128);
        assert!(held - storage_end >= 63);
        std::println!(
            "page_read_layout held={held} monitors={monitors} gate={gate} storage_end={storage_end} test_header={}",
            core::mem::size_of::<MutablePage>()
        );
    }
}
