// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared physical exports and one-shot wakeups. No hardware policy is added
//! to ordinary guest loads; only host byte borrows revoke hardware access.
use alloc::{sync::Arc, sync::Weak};
use core::{sync::atomic::AtomicBool, sync::atomic::Ordering};
use trames_shared::prelude::*;
use trames_shared::{memory::WeakIndex, state::Slot};

/// Construct a shared inode whose page faults and byte I/O use the same
/// region guards. Native file descriptors remain in the Hosted adapter.
pub fn anonymous_file(
    budget: trames_shared::SharedBudget,
) -> trames_shared::io::Result<trames_shared::SharedFile> {
    #[cfg(not(target_os = "none"))]
    {
        trames_shared::SharedFile::anonymous_in(budget)
    }
    #[cfg(target_os = "none")]
    {
        const _: () = assert!(trames_shared::ResidentStorage::SIZE == crate::PAGE_SIZE as usize);
        trames_shared::SharedFile::resident_in(budget, |storage| {
            Arc::new(crate::SharedPage::from_hardware(storage))
        })
    }
}

// SAFETY: the resident file allocator owns one zeroed, aligned physical
// frame per page. A PTE pins that allocation and its charge directly. The
// original SharedPage still owns the byte guards for file and CPU access.
// No external backing can replace the frame or revoke hardware access.
#[cfg(target_os = "none")]
unsafe impl HardwareStorage for trames_shared::ResidentStorage {
    fn pointer(&self) -> *mut u8 {
        self.pointer()
    }
    fn physical_address(&self) -> u64 {
        self.physical_address()
    }
    fn begin_host_access(&self) {}
    fn end_host_access(&self) {}
}
#[cfg(target_os = "none")]
fn page_io_error(error: crate::MemoryError) -> trames_shared::io::Error {
    match error {
        crate::MemoryError::Pending(fault) => trames_shared::ResourcePending::io_error(fault.wait),
        _ => trames_shared::io::ErrorKind::InvalidInput.into(),
    }
}
#[cfg(target_os = "none")]
impl trames_shared::ResidentPage for crate::SharedPage {
    fn read(&self, at: usize, out: &mut [u8]) -> trames_shared::io::Result<()> {
        self.request(at, out.len(), 0)
            .map_err(page_io_error)?
            .copy_read_into(at, out);
        Ok(())
    }
    fn write(&self, at: usize, bytes: &[u8]) -> trames_shared::io::Result<()> {
        let mut guard = self.request(at, bytes.len(), 0).map_err(page_io_error)?;
        self.changed(&mut guard, at, bytes.len());
        guard.copy_write_from(at, bytes);
        Ok(())
    }
    fn prepare_clear(
        &self,
        at: usize,
        len: usize,
    ) -> trames_shared::io::Result<Box<dyn FnOnce() + '_>> {
        static ZERO: [u8; crate::PAGE_SIZE as usize] = [0; crate::PAGE_SIZE as usize];
        let mut guard = self.request(at, len, 0).map_err(page_io_error)?;
        Ok(Box::new(move || {
            self.changed(&mut guard, at, len);
            guard.copy_write_from(at, &ZERO[..len]);
        }))
    }
}
impl crate::SharedPage {
    /// # Safety
    /// The lease covers one aligned original page. Native consumers may
    /// change logical EOF but must not shrink the physical allocation.
    pub unsafe fn from_file_mapping(mapping: trames_shared::Mapping) -> Arc<Self> {
        #[cfg(not(target_os = "none"))]
        {
            // SAFETY: the caller retains the file's physical geometry.
            unsafe { SharedMapping::from_shared_file(mapping) }.shared_page()
        }
        #[cfg(target_os = "none")]
        {
            assert_eq!(mapping.len(), crate::PAGE_SIZE as usize);
            assert_eq!(mapping.allocation_offset(), 0);
            let page: Arc<dyn core::any::Any + Send + Sync> =
                mapping.into_page().expect("mapped file page");
            page.downcast::<Self>().expect("original memory provider")
        }
    }
}

/// Retained host resource mapping. Geometry is explicit: an executor may
/// import complete host granules without moving bytes observed by a presenter.
#[derive(Clone)]
pub struct SharedMapping {
    pub(crate) pages: Arc<WeakIndex<crate::SharedPage>>,
    #[cfg(any(unix, windows))]
    pub(crate) file_alias: Option<FileAlias>,
    pub(crate) external_revision: Option<alloc::sync::Arc<core::sync::atomic::AtomicU64>>,
    pub(crate) base: usize,
    pub(crate) length: usize,
    pub(crate) offset: usize,
    pub(crate) writable: bool,
    // Set only on RAM supplied by pin_device_ram. An imported device
    // aperture, fence or file must never be offered back as ordinary RAM.
    #[cfg(any(test, target_os = "none"))]
    pub(crate) device_ram: bool,
    pub(crate) _owner: alloc::sync::Arc<dyn Send + Sync>,
}
impl SharedMapping {
    /// Retain initialized host storage, including complete host-page granules.
    ///
    /// # Safety
    /// base..base+length is stable initialized RW storage until owner drops.
    /// Foreign actors use raw accesses and their API's synchronization contract;
    /// guest CPU accesses use the existing region/hardware borrow protocol.
    pub unsafe fn from_allocation(
        base: *mut u8,
        length: usize,
        owner: impl Send + Sync + 'static,
    ) -> Self {
        // SAFETY: the caller retains initialized readable and writable storage.
        unsafe { Self::from_storage(base, length, true, owner) }
    }
    /// Retain initialized read-only native storage, such as a WDDM fence page.
    ///
    /// # Safety
    /// The complete allocation remains readable at this stable address until
    /// owner drops. Foreign device writes follow their native synchronization
    /// contract and do not create Rust references to the bytes.
    pub unsafe fn from_readonly_allocation(
        base: *const u8,
        length: usize,
        owner: impl Send + Sync + 'static,
    ) -> Self {
        // SAFETY: the caller guarantees readable initialized native storage.
        unsafe { Self::from_storage(base.cast_mut(), length, false, owner) }
    }
    unsafe fn from_storage(
        base: *mut u8,
        length: usize,
        writable: bool,
        owner: impl Send + Sync + 'static,
    ) -> Self {
        assert!(!base.is_null() && length >= crate::PAGE_SIZE as usize);
        Self {
            pages: Default::default(),
            #[cfg(any(unix, windows))]
            file_alias: None,
            external_revision: None,
            base: base as usize,
            length,
            offset: 0,
            writable,
            #[cfg(any(test, target_os = "none"))]
            device_ram: false,
            _owner: alloc::sync::Arc::new(owner),
        }
    }
    pub fn writable(&self) -> bool {
        self.writable
    }
    /// Retain an additional native API lease without replacing byte ownership.
    pub fn retaining(mut self, owner: impl Send + Sync + 'static) -> Self {
        self._owner = alloc::sync::Arc::new((self._owner, owner));
        self
    }
    pub fn allocation_pointer(&self) -> *mut u8 {
        self.base as *mut u8
    }
    /// Reuse the original byte-borrow domain across resource aliases and mms.
    /// The cache holds only weak pages; page owners retain the allocation.
    pub fn shared_page(&self) -> alloc::sync::Arc<crate::SharedPage> {
        assert!(self.offset.is_multiple_of(crate::PAGE_SIZE as usize));
        self.pages
            .intern(
                self.offset as u128,
                |_| true,
                || {
                    // SAFETY: the capability retains a full page. A losing candidate
                    // has never touched its bytes or been handed to any executor.
                    Arc::new(unsafe { crate::SharedPage::from_resource_mapping(self.clone()) })
                },
            )
            .0
    }
    /// Optional code-version publication by an external device at its original
    /// synchronization boundaries. Data loads/stores never inspect this token.
    pub fn with_external_revision(
        mut self,
        revision: alloc::sync::Arc<core::sync::atomic::AtomicU64>,
    ) -> Self {
        self.external_revision = Some(revision);
        self
    }
    pub fn allocation_len(&self) -> usize {
        self.length
    }
    pub fn allocation_offset(&self) -> usize {
        self.offset
    }
    pub fn pointer(&self) -> *mut u8 {
        (self.base + self.offset) as *mut u8
    }
    pub fn with_offset(&self, offset: usize) -> Option<Self> {
        offset
            .checked_add(crate::PAGE_SIZE as usize)
            .filter(|end| *end <= self.length)?;
        Some(Self {
            offset,
            ..self.clone()
        })
    }
}

#[cfg(any(unix, windows))]
#[derive(Clone)]
pub(crate) struct FileAlias {
    pub(crate) descriptor: FileDescriptor,
    pub(crate) offset: u64,
}
#[cfg(any(unix, windows))]
#[derive(Clone)]
pub(crate) enum FileDescriptor {
    Owned(alloc::sync::Arc<trames_platform::fd::OwnedFd>),
    Shared(trames_shared::Mapping),
}
#[cfg(any(unix, windows))]
impl SharedMapping {
    /// Retain the original mapped file's bytes and its typed physical-lifetime
    /// guarantee. Mapping construction already proves geometry; no new syscall,
    /// descriptor duplication or file-size validation is needed per guest page.
    ///
    /// # Safety
    /// Native consumers of exported descriptors must not physically shrink the
    /// inode for this capability's lifetime. SharedFile's logical set_len keeps
    /// that invariant; arbitrary host ftruncate calls do not. Original byte
    /// access and native device synchronization remain the provider's duty.
    pub unsafe fn from_shared_file(mapping: trames_shared::Mapping) -> Self {
        let alias = mapping.file_alias().map(|(_, offset)| FileAlias {
            descriptor: FileDescriptor::Shared(mapping.clone()),
            offset,
        });
        let offset = mapping.allocation_offset();
        // SAFETY: Mapping retains the complete stable, initialized allocation.
        let mut resource = unsafe {
            Self::from_allocation(
                mapping.allocation_pointer(),
                mapping.allocation_len(),
                mapping,
            )
        };
        resource.offset = offset;
        resource.file_alias = alias;
        resource
    }
    /// The typed SharedFile owner controls physical size for the whole lease;
    /// logical truncate cannot invalidate any retained hardware alias.
    pub fn file_geometry_owned(&self) -> bool {
        self.file_alias
            .as_ref()
            .is_some_and(|alias| matches!(&alias.descriptor, FileDescriptor::Shared(_)))
    }
    /// Attach an independently retained, byte-identical shared-file mapping.
    /// The offset describes allocation_pointer(), before allocation_offset().
    ///
    /// # Safety
    /// MAP_SHARED at descriptor/offset denotes exactly these original bytes.
    /// The owner prevents shrink/replacement for every retained alias. Original
    /// page/backing identity and foreign-device synchronization remain shared;
    /// this capability never authorizes guest descriptors or opaque GPU handles.
    pub unsafe fn with_file_descriptor(
        mut self,
        descriptor: alloc::sync::Arc<trames_platform::fd::OwnedFd>,
        offset: u64,
    ) -> trames_shared::io::Result<Self> {
        #[cfg(unix)]
        use trames_platform::fd::AsRawFd;
        if self.pages.has_live() {
            return Err(trames_shared::io::Error::from_raw_os_error(libc::EBUSY));
        }
        let granule = crate::host_mapping_granule();
        if !self.base.is_multiple_of(granule)
            || !self.length.is_multiple_of(granule)
            || !offset.is_multiple_of(granule as u64)
        {
            return Err(trames_shared::io::Error::from_raw_os_error(libc::EINVAL));
        }
        #[cfg(unix)]
        let length = {
            let mut stat: libc::stat = unsafe { core::mem::zeroed() };
            if unsafe { libc::fstat(descriptor.as_raw_fd(), &mut stat) } != 0 {
                return Err(trames_shared::io::Error::last_os_error());
            }
            u64::try_from(stat.st_size).map_err(|_| trames_shared::io::ErrorKind::InvalidInput)?
        };
        #[cfg(windows)]
        let length = trames_platform::file_length(trames_platform::fd::AsFd::as_fd(&descriptor))?;
        if offset
            .checked_add(self.length as u64)
            .is_none_or(|end| end > length)
        {
            return Err(trames_shared::io::Error::from_raw_os_error(libc::EINVAL));
        }
        self.file_alias = Some(FileAlias {
            descriptor: FileDescriptor::Owned(descriptor),
            offset,
        });
        Ok(self)
    }
    pub fn file_descriptor(&self) -> Option<trames_platform::fd::BorrowedFd<'_>> {
        use trames_platform::fd::AsFd;
        self.file_alias.as_ref().map(|file| match &file.descriptor {
            FileDescriptor::Owned(descriptor) => descriptor.as_fd(),
            FileDescriptor::Shared(mapping) => {
                mapping.file_alias().expect("retained physical alias").0
            }
        })
    }
    pub fn file_offset(&self) -> Option<u64> {
        self.file_alias.as_ref().map(|file| file.offset)
    }
}
#[cfg(target_os = "linux")]
#[path = "hardware_shared/file.rs"]
mod file;

/// A complete stable initialized RW guest page, with scoped host ownership.
///
/// # Safety
/// The pointer remains valid until the last owner drops. begin_host_access
/// must synchronously exclude every hardware access to the page before any
/// Rust reference is made, until the matching end_host_access. Calls may nest
/// for disjoint regions. Failures must not grant access. Hardware page tables
/// or execution Views retain this owner while hardware can run. A stopped
/// table may retain weak aliases only if it invalidates them before reuse.
pub unsafe trait HardwareStorage: Send + Sync {
    #[cfg(all(
        feature = "native-code",
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    ))]
    fn fastmem_storage(&self) -> Option<&crate::FastmemStorage> {
        None
    }
    /// Ordinary exported slots are accounted per page. A slice of demand-paged
    /// native RAM asks its physical owner even after leaving the sparse index.
    fn page_resident(&self) -> Result<u8, crate::MemoryError> {
        Ok(1)
    }
    fn pointer(&self) -> *mut u8;
    fn physical_address(&self) -> u64;
    /// False only after this storage can never again have a hardware actor.
    fn is_live(&self) -> bool {
        true
    }
    /// Cold migration capability for private RAM only. External devices and
    /// shared providers keep stable bytes and must leave this false.
    fn relocatable(&self) -> bool {
        false
    }
    /// Permanently retire native access while a full-page host gate is held.
    /// Subsequent end_host_access must not restore its native aliases.
    ///
    /// # Safety
    /// Original execution is stopped and all byte regions are exclusively held.
    /// A true return must make is_live false before that gate is released.
    unsafe fn retire_for_relocation(&self) -> bool {
        false
    }
    /// Preserves stable external aliases when a retired VM is replaced.
    fn shared_mapping(&self) -> Option<SharedMapping> {
        None
    }
    /// Publish exactly a host-written range for instruction fetch. This may
    /// run concurrently with hardware; it must not create a guest reference.
    /// Data-only storage needs no action. Guest IC/DC instructions retain the
    /// architectural guest responsibility for self-modifying code.
    fn publish_host_write(&self, _offset: usize, _len: usize) {}
    fn begin_host_access(&self);
    fn end_host_access(&self);
}

/// Stable demand-zero private RAM for one uniform anonymous extent.
///
/// # Safety
/// Every page has HardwareStorage's lifetime and borrow contract. The complete
/// initialized range remains at pointer()/physical_address() until Drop. Native
/// hardware writes are canonical immediately, even before a page wrapper exists.
/// Residency queries inspect host metadata only, never guest byte references.
pub unsafe trait HardwareRange: HardwareStorage {
    fn len(&self) -> usize;
    /// A detached private subpage can retain a nested host gate until
    /// its last hardware reference retires without stalling other pages.
    fn relocatable_subpages(&self) -> bool {
        false
    }
    /// Borrow one aligned guest page. Providers may revoke only that page;
    /// the default retains the complete-range exclusion contract. Overlapping
    /// page and complete-range borrows must stay excluded until both end.
    fn begin_host_page(&self, offset: usize) {
        assert!(offset.is_multiple_of(crate::PAGE_SIZE as usize));
        assert!(offset < self.len());
        self.begin_host_access();
    }
    fn end_host_page(&self, offset: usize) {
        assert!(offset.is_multiple_of(crate::PAGE_SIZE as usize));
        assert!(offset < self.len());
        self.end_host_access();
    }
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn resident_bytes(&self) -> usize;
    /// Fill one byte per requested 4 KiB guest page with current physical residency.
    /// Offset and length describe an aligned subrange of this allocation.
    fn residency(&self, offset: usize, pages: &mut [u8]) -> Result<(), crate::MemoryError> {
        // An aggregate distinguishes empty and full ranges only. A provider
        // with partially resident RAM must supply its own page-level query.
        let resident = self.resident_bytes();
        if resident != 0 && resident != self.len() {
            return Err(crate::MemoryError::BackingIo(95));
        }
        if !offset.is_multiple_of(crate::PAGE_SIZE as usize)
            || pages.len() > self.len().saturating_sub(offset) / crate::PAGE_SIZE as usize
            || offset > self.len()
        {
            return Err(crate::MemoryError::InvalidRange);
        }
        pages.fill(u8::from(resident != 0));
        Ok(())
    }
    /// Guest-page offsets whose bytes may differ from untouched zeroes, including
    /// compressed/paged-out storage. Returning every page is a safe fallback.
    /// Omitted pages must still be the original zeroes; residency alone is not
    /// sufficient, since a nonresident page can retain modified contents.
    fn populated_pages(&self) -> Vec<usize> {
        (0..self.len()).step_by(crate::PAGE_SIZE as usize).collect()
    }
}

/// Race-free one-shot readiness. Callbacks carry only scheduling authority,
/// never guest bytes. A blocked hardware task returns its execution slot.
#[derive(Default)]
pub struct HardwareWait {
    ready: AtomicBool,
    state: Slot<WaitState>,
}
#[derive(Default)]
struct WaitState {
    wake: Option<HardwareWake>,
    completion: Option<Box<dyn Send + Sync>>,
}
struct HardwareWake {
    callback: Box<dyn FnOnce() + Send>,
    wrapper: Option<Weak<HardwareWait>>,
}
impl HardwareWait {
    /// Keep a completion lease while this original resource is awaited. The
    /// source retains only a weak wrapper, so cancellation releases the lease.
    pub fn retaining(self: &Arc<Self>, lease: impl Send + Sync + 'static) -> Arc<Self> {
        let wrapper = Arc::new(Self {
            // Resource registries may hold only Weak<HardwareWait>. The
            // wrapper owns the source until firing/cancellation; the source's
            // callback owns only Weak<HardwareWait>, so this creates no cycle.
            state: Slot::new(WaitState {
                completion: Some(Box::new((self.clone(), lease))),
                wake: None,
            }),
            ..Self::default()
        });
        let weak = Arc::downgrade(&wrapper);
        let target = weak.clone();
        self.subscribe_inner(
            Box::new(move || {
                if let Some(wrapper) = target.upgrade() {
                    wrapper.fire();
                }
            }),
            Some(weak),
        );
        wrapper
    }
    pub fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }
    pub fn subscribe(&self, wake: impl FnOnce() + Send + 'static) {
        self.subscribe_inner(Box::new(wake), None);
    }
    fn subscribe_inner(&self, wake: Box<dyn FnOnce() + Send>, wrapper: Option<Weak<Self>>) {
        let mut pending = Some(HardwareWake {
            callback: wake,
            wrapper,
        });
        let canceled = self.state.with(|state| {
            if self.ready() {
                return None;
            }
            assert!(state
                .wake
                .as_ref()
                .is_none_or(|wake| wake.wrapper.as_ref().is_some_and(|w| w.strong_count() == 0)));
            core::mem::replace(&mut state.wake, pending.take())
        });
        drop(canceled);
        if let Some(immediate) = pending {
            (immediate.callback)();
        }
    }
    pub fn fire(&self) {
        let WaitState { wake, completion } = self.state.with(|state| {
            self.ready.store(true, Ordering::Release);
            core::mem::take(state)
        });
        drop(completion);
        if let Some(wake) = wake {
            (wake.callback)();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{HardwareStorage, SharedPage, PAGE_SIZE};
    #[test]
    fn completion_release_can_reenter_source_and_wake_once() {
        struct Lease(Weak<HardwareWait>);
        impl Drop for Lease {
            fn drop(&mut self) {
                self.0.upgrade().unwrap().fire();
            }
        }
        let source = Arc::new(HardwareWait::default());
        let wrapper = source.retaining(Lease(Arc::downgrade(&source)));
        let wakes = Arc::new(core::sync::atomic::AtomicUsize::new(0));
        let seen = wakes.clone();
        let target = Arc::downgrade(&wrapper);
        wrapper.subscribe(move || {
            target.upgrade().unwrap().fire();
            seen.fetch_add(1, Ordering::Relaxed);
        });
        source.fire();
        assert!(wrapper.ready());
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
    }
    #[test]
    fn retained_hardware_wait_owns_its_weakly_registered_source() {
        for fire in [false, true] {
            let source = Arc::new(HardwareWait::default());
            let weak = Arc::downgrade(&source);
            let wrapper = source.retaining(());
            drop(source);
            assert!(weak.upgrade().is_some(), "resource owns only a Weak wait");
            if fire {
                weak.upgrade().unwrap().fire();
                assert!(wrapper.ready());
                assert!(weak.upgrade().is_none(), "completion releases the source");
            }
            drop(wrapper);
            assert!(weak.upgrade().is_none(), "cancellation releases the source");
        }
    }
    use alloc::sync::Arc;
    use core::{cell::UnsafeCell, sync::atomic::AtomicUsize, sync::atomic::Ordering};
    struct Storage {
        bytes: Box<UnsafeCell<[u8; PAGE_SIZE as usize]>>,
        borrows: AtomicUsize,
    }
    struct PublishedPage {
        bytes: Arc<SharedPage>,
        identity: u64,
        published: AtomicUsize,
        grants: AtomicUsize,
        registrations: AtomicUsize,
        fail: core::sync::atomic::AtomicBool,
    }
    impl PublishedPage {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                bytes: Arc::new(SharedPage::new([0; PAGE_SIZE as usize])),
                identity: crate::new_backing_identity(),
                published: AtomicUsize::new(0),
                grants: AtomicUsize::new(0),
                registrations: AtomicUsize::new(0),
                fail: Default::default(),
            })
        }
    }
    impl crate::PageBacking for PublishedPage {
        fn shared_page(&self) -> Option<Arc<SharedPage>> {
            Some(self.bytes.clone())
        }
        fn write_tracking(&self) -> crate::WriteTracking {
            self.grants.fetch_add(1, Ordering::Relaxed);
            crate::WriteTracking::File
        }
        fn parallel_key(&self) -> Option<(u64, u64)> {
            Some((self.identity, 0))
        }
        fn parallel_commit_isolated(&self) -> bool {
            self.registrations.fetch_add(1, Ordering::Relaxed);
            false
        }
        fn parallel_versioned(&self) -> bool {
            true
        }
        fn parallel_change_domain(&self) -> Option<(u64, u64)> {
            Some((self.identity, self.version()))
        }
        fn parallel_metadata_domain(&self) -> Option<(u64, u64)> {
            Some((self.identity, 0))
        }
        fn parallel_metadata_changes_since(&self, _: u64) -> Option<Vec<core::ops::Range<u64>>> {
            Some(Vec::new())
        }
        fn publish_write(&self, _: usize, _: usize) -> Result<(), crate::MemoryError> {
            if self.fail.swap(false, Ordering::Relaxed) {
                return Err(crate::MemoryError::BackingIo(5));
            }
            self.published.fetch_add(1, Ordering::Relaxed);
            crate::backing_changed();
            Ok(())
        }
        fn check(&self, _: u64) -> Result<(), crate::MemoryError> {
            Ok(())
        }
        fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), crate::MemoryError> {
            out.copy_from_slice(self.bytes.lock(offset, out.len()).read(offset, out.len()));
            Ok(())
        }
        fn write(&self, offset: usize, bytes: &[u8]) -> Result<(), crate::MemoryError> {
            self.bytes
                .lock(offset, bytes.len())
                .write(offset, bytes.len())
                .copy_from_slice(bytes);
            self.publish_write(offset, bytes.len())
        }
        fn sync(&self) -> Result<(), crate::MemoryError> {
            Ok(())
        }
        fn version(&self) -> u64 {
            self.published.load(Ordering::Relaxed) as u64
        }
        fn writable(&self) -> bool {
            true
        }
        fn next_page(&self, _: u64) -> Result<Arc<dyn crate::PageBacking>, crate::MemoryError> {
            Err(crate::MemoryError::InvalidRange)
        }
    }

    fn retained_writers(pages: &[Arc<PublishedPage>]) -> (crate::Memory, crate::HardwareWrites) {
        use crate::CpuMemory;
        let mut memory = crate::Memory::default();
        memory
            .map_backed(
                PAGE_SIZE,
                pages
                    .iter()
                    .map(|page| page.clone() as Arc<dyn crate::PageBacking>)
                    .collect(),
                true,
                crate::Permissions::RW,
                false,
            )
            .unwrap();
        let mut writes = crate::HardwareWrites::default();
        let mut view = memory.task_memory().unwrap();
        for i in 1..=pages.len() as u64 {
            let va = i * PAGE_SIZE;
            view.write_array(va, [7]).unwrap();
            let token = view.mm().hosted_root().hardware_write_frame(va).unwrap();
            assert!(token.writers().is_some());
            writes.replace(va, Some(token));
        }
        writes.publish(view.mm()).unwrap();
        drop(view);
        memory.publish_joined().unwrap();
        (memory, writes)
    }

    #[test]
    fn original_mm_publishes_without_an_executor_or_cache_and_retries_only_the_suffix() {
        use crate::{Memory, MemoryError};
        for count in [3, 130] {
            let pages: Vec<_> = (0..count).map(|_| PublishedPage::new()).collect();

            let (mut m, writes) = retained_writers(&pages);
            assert!(!m.has_software_translations());

            let before: Vec<_> = pages
                .iter()
                .map(|p| p.published.load(Ordering::Relaxed))
                .collect();
            let versions: Vec<_> = pages.iter().map(|p| p.bytes.revision()).collect();
            let other = Memory::default();
            assert_eq!(
                writes.publish(&other.owner.mm),
                Err(MemoryError::InvalidRange)
            );
            assert!(!other.owner.mm.private_writes_pending());
            for (i, p) in pages.iter().enumerate() {
                assert_eq!(p.bytes.revision(), versions[i]);
            }
            writes.publish(&m.owner.mm).unwrap();
            let failure = count / 2;
            pages[failure].fail.store(true, Ordering::Relaxed);
            assert_eq!(m.publish_joined(), Err(MemoryError::BackingIo(5)));
            for (i, p) in pages.iter().enumerate() {
                assert_eq!(
                    p.published.load(Ordering::Relaxed),
                    before[i] + usize::from(i < failure)
                );
            }
            drop(writes);
            m.publish_joined().unwrap();
            m.publish_joined().unwrap();
            for (i, p) in pages.iter().enumerate() {
                assert_eq!(p.published.load(Ordering::Relaxed), before[i] + 1);
            }
            assert!(!m.has_software_translations());
            assert!(!m.has_uncommitted());
        }
    }

    #[test]
    fn original_mm_advances_executable_page_without_an_executor_or_cache() {
        use crate::{HardwareWrites, Memory, Permissions};
        let mut m = Memory::default();
        let page = PublishedPage::new();
        m.map_backed(
            PAGE_SIZE,
            vec![page.clone()],
            true,
            Permissions {
                execute: true,
                ..Permissions::RW
            },
            false,
        )
        .unwrap();
        m.write_array(PAGE_SIZE, [32]).unwrap();

        let view = m.task_memory().unwrap();
        let grant = view
            .mm()
            .hosted_root()
            .hardware_write_frame(PAGE_SIZE)
            .unwrap();
        let crate::hardware::WriteGrant::Exact(Some(epoch), _) = &grant.grant else {
            panic!("executable writer")
        };
        let epoch = epoch.clone();
        let mut writes = HardwareWrites::with_dirty_tracking();
        writes.replace(PAGE_SIZE, Some(grant));
        drop(view);
        assert!(!m.has_software_translations());

        let before = page.published.load(Ordering::Relaxed);
        let revision = page.bytes.revision();
        let code = epoch.load(Ordering::Relaxed);
        assert!(!writes.tracked_entry().try_publish());
        writes.publish(&m.owner.mm).unwrap();
        assert_ne!(page.bytes.revision(), revision);
        assert_eq!(epoch.load(Ordering::Relaxed), code + 1);
        writes.replace(PAGE_SIZE, None);
        drop(writes);
        m.publish_joined().unwrap();
        assert_eq!(page.published.load(Ordering::Relaxed), before + 1);
        assert!(!m.has_software_translations());
    }

    #[test]
    fn mm_publication_missing_cache_cannot_release_a_failed_mapping() {
        for op in 0..6 {
            use crate::Permissions;
            let page = PublishedPage::new();

            let (mut memory, writes) = retained_writers(core::slice::from_ref(&page));
            let initial = page.published.load(Ordering::Relaxed);
            let view = memory.task_memory().unwrap();
            writes.publish(view.mm()).unwrap();
            drop(view);
            drop(writes);
            assert!(!memory.has_software_translations());
            let apply = |m: &mut crate::Memory| match op {
                0 => m.unmap(PAGE_SIZE, PAGE_SIZE),
                1 => m.protect(PAGE_SIZE, PAGE_SIZE, Permissions::R),
                2 => m.discard(PAGE_SIZE, PAGE_SIZE),
                3 => m.remap(PAGE_SIZE, PAGE_SIZE, PAGE_SIZE * 8, PAGE_SIZE, false),
                4 => m.release_process_memory(),
                _ => m.set_total_limit(1 << 26),
            };
            page.fail.store(true, Ordering::Relaxed);
            assert_eq!(
                apply(&mut memory),
                Err(crate::MemoryError::BackingIo(5)),
                "edit {op}"
            );
            assert!(memory.owner.pages.get(&PAGE_SIZE).is_some());
            assert_eq!(memory.worker_dirty_backing(PAGE_SIZE), Some(false));
            assert_eq!(page.published.load(Ordering::Relaxed), initial);
            assert!(!memory.memory_report().process_reaped());
            apply(&mut memory).unwrap();
            assert_eq!(page.published.load(Ordering::Relaxed), initial + 1);
            if op == 0 {
                memory.map(PAGE_SIZE, PAGE_SIZE, Permissions::RW).unwrap();
                memory.write_array(PAGE_SIZE, [71]).unwrap();
                assert_eq!(memory.read_array::<1>(PAGE_SIZE), Ok([71]));
            }
            memory.publish_joined().unwrap();
            assert_eq!(page.published.load(Ordering::Relaxed), initial + 1);
        }
    }

    #[test]
    fn mm_publication_does_not_replay_an_alias_after_an_unrelated_failure() {
        use crate::{CpuMemory, HardwareWrites, Memory, Permissions};
        let a = PublishedPage::new();
        let b = PublishedPage::new();
        let mut m = Memory::default();

        let mut writes = HardwareWrites::default();
        m.map_backed(
            PAGE_SIZE,
            vec![a.clone(), b.clone(), a.clone()],
            true,
            Permissions::RW,
            false,
        )
        .unwrap();
        let mut v = m.task_memory().unwrap();
        for base in [PAGE_SIZE, PAGE_SIZE * 2, PAGE_SIZE * 3] {
            v.write_array(base, [8]).unwrap();
            writes.replace(
                base,
                Some(v.mm().hosted_root().hardware_write_frame(base).unwrap()),
            );
        }
        writes.publish(v.mm()).unwrap();
        drop(v);
        drop(writes);
        assert!(!m.has_software_translations());
        let count = || {
            [
                a.published.load(Ordering::Relaxed),
                b.published.load(Ordering::Relaxed),
            ]
        };
        let [x, y] = count();
        b.fail.store(true, Ordering::Relaxed);
        assert_eq!(m.publish_joined(), Err(crate::MemoryError::BackingIo(5)));
        assert_eq!(count(), [x + 1, y]);
        m.publish_joined().unwrap();
        assert_eq!(count(), [x + 1, y + 1]);
    }

    #[test]
    fn mm_publication_preserves_mixed_fragments_without_duplicating_grants() {
        use crate::CpuMemory;
        for n in [1, 65] {
            let pages: Vec<_> = (0..n).map(|_| PublishedPage::new()).collect();

            let (mut memory, writes) = retained_writers(&pages);
            let (peer, _) = retained_writers(&pages);
            let initial = pages[0].published.load(Ordering::Relaxed);
            let mut view = memory.task_memory().unwrap();
            writes.publish(view.mm()).unwrap();
            let last = n as u64 * PAGE_SIZE;
            assert_eq!(peer.worker_dirty_backing(last), Some(false));
            assert_eq!(pages[n - 1].bytes.dirty.load(Ordering::Relaxed), 0);
            view.write_array(last + 73, [47]).unwrap();
            assert_eq!(pages[n - 1].bytes.dirty.load(Ordering::Relaxed), 2);
            drop(view);
            drop(writes);
            assert!(!memory.has_software_translations());
            assert!(memory.task_memory().is_none());
            pages[n - 1].fail.store(true, Ordering::Relaxed);
            assert_eq!(
                memory.publish_joined(),
                Err(crate::MemoryError::BackingIo(5))
            );
            assert_eq!(peer.worker_dirty_backing(last), Some(false));
            assert!(memory.task_memory().is_none());
            memory.publish_joined().unwrap();
            assert_eq!(peer.worker_dirty_backing(last), None);
            assert_eq!(peer.read_array::<1>(last + 73), Ok([47]));
            assert!(pages
                .iter()
                .all(|p| p.published.load(Ordering::Relaxed) == initial + 1));
            let mut next = memory.task_memory().unwrap();
            next.write_array(last + 137, [48]).unwrap();
            drop(next);
            memory.publish_joined().unwrap();
            assert_eq!(peer.read_array::<1>(last + 137), Ok([48]));
            assert_eq!(pages[n - 1].published.load(Ordering::Relaxed), initial + 2);
        }
    }
    #[test]
    fn mm_publication_outlives_cached_shared_translations() {
        use crate::CpuMemory;
        for n in [1, 3, 65, 130] {
            for software in [false, true] {
                let pages: Vec<_> = (0..n).map(|_| PublishedPage::new()).collect();

                let (mut memory, writes) = retained_writers(&pages);
                let initial = pages[0].published.load(Ordering::Relaxed);
                if software {
                    let mut view = memory.parallel_view(&mut Default::default()).unwrap();
                    for i in 1..=n as u64 {
                        view.write_array(i * PAGE_SIZE + 129, [29]).unwrap();
                    }
                    drop(view);
                    drop(memory.owner.software_cache.take().unwrap());
                } else {
                    let view = memory.task_memory().unwrap();
                    writes.publish(view.mm()).unwrap();
                }
                drop(writes);
                assert!(!memory.has_software_translations());
                let failed = n / 2;
                pages[failed].fail.store(true, Ordering::Relaxed);
                assert_eq!(
                    memory.publish_joined(),
                    Err(crate::MemoryError::BackingIo(5))
                );
                for (i, p) in pages.iter().enumerate() {
                    assert_eq!(
                        p.published.load(Ordering::Relaxed),
                        initial + usize::from(i < failed)
                    );
                    assert_eq!(
                        memory.worker_dirty_backing((i as u64 + 1) * PAGE_SIZE),
                        (i >= failed).then_some(false)
                    );
                }
                memory.publish_joined().unwrap();
                memory.publish_joined().unwrap();
                for (i, p) in pages.iter().enumerate() {
                    assert_eq!(p.published.load(Ordering::Relaxed), initial + 1);
                    assert_eq!(
                        memory.worker_dirty_backing((i as u64 + 1) * PAGE_SIZE),
                        None
                    );
                    if software {
                        assert_eq!(
                            memory.read_array::<1>((i as u64 + 1) * PAGE_SIZE + 129),
                            Ok([29])
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn mm_publication_outlives_hardware_harvest_and_alias_removal() {
        use crate::{ExecutionState, HardwareWrites, Memory, Permissions};
        struct Backend(parking_lot::Mutex<Vec<u64>>);
        impl ExecutionState for Backend {
            fn invalidate_instructions(&self) {}
            fn harvest_hardware_writes(&self, mark: &mut dyn FnMut(u64)) -> bool {
                for va in self.0.lock().drain(..) {
                    mark(va);
                }
                true
            }
        }
        let backend = Arc::new(Backend(Default::default()));
        let mut memory = Memory::default();
        memory
            .get_or_init_execution_state(|| Ok(backend.clone()))
            .unwrap();
        let pages = [
            PublishedPage::new(),
            PublishedPage::new(),
            PublishedPage::new(),
        ];
        let addresses = [0x1000, 0x80000, 0x20_1000, 0x40_2000];
        for (a, i) in addresses.into_iter().zip([0, 0, 1, 2]) {
            memory
                .map_backed(a, vec![pages[i].clone()], true, Permissions::RW, false)
                .unwrap();
            memory.write_array(a, [0]).unwrap();
        }
        let count = || {
            pages
                .each_ref()
                .map(|p| p.published.load(Ordering::Relaxed))
        };
        let [x, y, z] = count();

        let view = memory.task_memory().unwrap();
        let mut writes = HardwareWrites::with_dirty_tracking();
        for va in addresses {
            writes.replace(
                va,
                Some(view.mm().hosted_root().hardware_write_frame(va).unwrap()),
            );
        }
        writes.publish(view.mm()).unwrap();
        drop(view);
        backend
            .0
            .lock()
            .extend([addresses[0], addresses[1], addresses[3]]);
        assert!(!memory.has_software_translations());
        pages[2].fail.store(true, Ordering::Relaxed);
        assert_eq!(
            memory.publish_joined(),
            Err(crate::MemoryError::BackingIo(5))
        );
        assert_eq!(count(), [x + 1, y, z]);
        writes.remove_range(0..0x80_0000);
        assert!(backend.0.lock().is_empty());
        memory.publish_joined().unwrap();
        assert_eq!(count(), [x + 1, y, z + 1]);
        memory.unmap(addresses[3], PAGE_SIZE).unwrap();
        memory
            .map(addresses[3], PAGE_SIZE, Permissions::RW)
            .unwrap();
        memory.publish_joined().unwrap();
        assert_eq!(count(), [x + 1, y, z + 1]);
    }

    #[test]
    fn mm_publication_rebind_drains_the_old_writer_before_changing_ownership() {
        let pages: Vec<_> = (0..3).map(|_| PublishedPage::new()).collect();

        let (mut memory, writes) = retained_writers(&pages);
        let count = || {
            pages
                .iter()
                .map(|p| p.published.load(Ordering::Relaxed))
                .collect::<Vec<_>>()
        };
        let original = count()[0];
        let view = memory.task_memory().unwrap();
        writes.publish(view.mm()).unwrap();
        drop(writes);
        drop(view);
        pages[1].fail.store(true, Ordering::Relaxed);
        assert_eq!(
            memory.set_cgroup_controlled(true),
            Err(crate::MemoryError::BackingIo(5))
        );
        assert!(!memory.cgroup_controlled());
        assert_eq!(count(), [original + 1, original, original]);
        memory.set_cgroup_controlled(true).unwrap();
        assert!(memory.cgroup_controlled());
        assert_eq!(count(), [original + 1; 3]);
        memory.publish_joined().unwrap();
        assert_eq!(count(), [original + 1; 3]);
    }

    #[test]
    fn private_write_survives_retiring_its_last_execution_cache() {
        use crate::CpuMemory;
        for software in [false, true] {
            let mut memory = crate::Memory::unprojected(1 << 25);
            memory
                .map(0x1000, PAGE_SIZE * 512, crate::Permissions::RW)
                .unwrap();

            let before = memory.revision();
            if software {
                let mut view = memory.parallel_view(&mut Default::default()).unwrap();
                view.write_array(0x1000, [93]).unwrap();
                drop(view);
                // The dirty obligation must survive the last software translation.
                drop(memory.owner.software_cache.take().unwrap());
            } else {
                let mut task = memory.task_memory().unwrap();
                task.write_array(0x1000, [93]).unwrap();
                task.mm().mark_private_writes();
            }
            assert!(!memory.has_software_translations());
            memory.publish_joined().unwrap();
            assert_eq!(memory.revision(), before.wrapping_add(1));
            assert_eq!(memory.read_array::<1>(0x1000), Ok([93]));
            memory.publish_joined().unwrap();
            assert_eq!(memory.revision(), before.wrapping_add(1));
        }
    }

    #[test]
    fn mm_publication_one_private_generation_survives_replacing_the_snapshot() {
        use crate::CpuMemory;
        let mut memory = crate::Memory::unprojected(1 << 25);
        memory
            .map(0x1000, PAGE_SIZE, crate::Permissions::RW)
            .unwrap();

        let mut view = memory.task_memory().unwrap();
        view.write_array(0x1000, [94]).unwrap();
        view.mm().mark_private_writes();
        let before = memory.revision();
        drop(view);
        memory.set_cgroup_controlled(true).unwrap();
        memory.publish_joined().unwrap();
        assert_eq!(memory.revision(), before.wrapping_add(1));
        assert_eq!(memory.read_array::<1>(0x1000), Ok([94]));
        memory.publish_joined().unwrap();
        assert_eq!(memory.revision(), before.wrapping_add(1));
    }
    #[test]
    fn packed_observation_survives_binding_changes_until_the_last_dirty_bit_drains() {
        let pages: Vec<_> = (0..130).map(|_| PublishedPage::new()).collect();

        let (mut memory, mut writes) = retained_writers(&pages);
        let (peer, _) = retained_writers(&pages);
        let view = memory.task_memory().unwrap();
        writes.publish(view.mm()).unwrap();
        assert_eq!(writes.replayed_words.load(Ordering::Relaxed), 3);
        writes.replace(PAGE_SIZE, None);
        assert_eq!(peer.worker_dirty_backing(PAGE_SIZE), Some(false));
        assert_eq!(peer.worker_dirty_backing(130 * PAGE_SIZE), Some(false));
        writes.publish(view.mm()).unwrap();
        drop(writes);
        drop(view);
        pages[64].fail.store(true, Ordering::Relaxed);
        assert_eq!(
            memory.publish_joined(),
            Err(crate::MemoryError::BackingIo(5))
        );
        assert_eq!(peer.worker_dirty_backing(PAGE_SIZE), None);
        assert_eq!(peer.worker_dirty_backing(65 * PAGE_SIZE), Some(false));
        assert_eq!(peer.worker_dirty_backing(130 * PAGE_SIZE), Some(false));
        memory.publish_joined().unwrap();
        assert_eq!(peer.worker_dirty_backing(130 * PAGE_SIZE), None);
        assert_eq!(peer.worker_dirty_backing(65 * PAGE_SIZE), None);
    }

    #[test]
    fn replacing_a_dirty_grant_does_not_follow_its_recycled_slot() {
        use crate::Permissions;
        let pages: Vec<_> = (0..12).map(|_| PublishedPage::new()).collect();

        let (mut memory, mut writes) = retained_writers(&pages);
        let (peer, _) = retained_writers(&pages);
        let view = memory.task_memory().unwrap();
        let old = view
            .mm()
            .hosted_root()
            .hardware_write_frame(PAGE_SIZE)
            .unwrap();
        writes.publish(view.mm()).unwrap();
        writes.replace(PAGE_SIZE, None);
        assert_eq!(peer.worker_dirty_backing(PAGE_SIZE), Some(false));
        drop(view);
        memory.publish_joined().unwrap();
        let fresh = PublishedPage::new();
        memory.unmap(PAGE_SIZE, PAGE_SIZE).unwrap();
        memory
            .map_backed(PAGE_SIZE, vec![fresh.clone()], true, Permissions::RW, false)
            .unwrap();
        memory.write_array(PAGE_SIZE, [3]).unwrap();
        let view = memory.task_memory().unwrap();
        let new = view
            .mm()
            .hosted_root()
            .hardware_write_frame(PAGE_SIZE)
            .unwrap();
        assert_eq!(old.root, new.root);
        assert_ne!(old.storage, new.storage);
        writes.replace(PAGE_SIZE, Some(new));
        writes.publish(view.mm()).unwrap();
        assert!(view.mm().writes.load().unwrap().armed(old.root));
        assert_eq!(peer.worker_dirty_backing(PAGE_SIZE), None);
        assert_eq!(peer.worker_dirty_backing(2 * PAGE_SIZE), Some(false));
        drop(view);
        memory.publish_joined().unwrap();
    }

    #[test]
    fn only_multiple_writable_grants_require_scalar_alias_publication() {
        use crate::Permissions;
        let pages: Vec<_> = (0..12).map(|_| PublishedPage::new()).collect();

        let (mut memory, mut writes) = retained_writers(&pages);
        let (peer, _) = retained_writers(&pages);
        let ro = 0x30000;
        let rw = 0x40000;
        memory
            .map_backed(ro, vec![pages[0].clone()], true, Permissions::R, false)
            .unwrap();
        memory
            .map_backed(rw, vec![pages[0].clone()], true, Permissions::RW, false)
            .unwrap();
        memory.write_array(rw, [1]).unwrap();
        let view = memory.task_memory().unwrap();
        writes.publish(view.mm()).unwrap();
        drop(view);
        memory.publish_joined().unwrap();
        let before = pages[0].published.load(Ordering::Relaxed);
        let view = memory.task_memory().unwrap();
        writes.publish(view.mm()).unwrap();
        assert_eq!(writes.replayed_words.load(Ordering::Relaxed), 1);
        assert_eq!(memory.worker_dirty_backing(ro), Some(false));
        assert_eq!(peer.worker_dirty_backing(PAGE_SIZE), Some(false));
        writes.replace(
            rw,
            Some(view.mm().hosted_root().hardware_write_frame(rw).unwrap()),
        );
        assert_eq!(memory.worker_dirty_backing(ro), Some(false));
        assert_eq!(peer.worker_dirty_backing(PAGE_SIZE), Some(false));
        writes.publish(view.mm()).unwrap();
        drop(view);
        memory.publish_joined().unwrap();
        assert_eq!(pages[0].published.load(Ordering::Relaxed), before + 1);
        for _ in 0..2 {
            let view = memory.task_memory().unwrap();
            writes.publish(view.mm()).unwrap();
            drop(view);
            memory.publish_joined().unwrap();
        }
        assert_eq!(pages[0].published.load(Ordering::Relaxed), before + 3);
        assert_eq!(writes.replayed_words.load(Ordering::Relaxed), 1);
        writes.replace(PAGE_SIZE, None);
        for _ in 0..2 {
            let view = memory.task_memory().unwrap();
            writes.publish(view.mm()).unwrap();
            assert_eq!(peer.worker_dirty_backing(PAGE_SIZE), Some(false));
            drop(view);
            memory.publish_joined().unwrap();
        }
        assert_eq!(pages[0].published.load(Ordering::Relaxed), before + 5);
        assert_eq!(writes.replayed_words.load(Ordering::Relaxed), 2);
        assert_eq!(memory.worker_dirty_backing(ro), None);
        assert_eq!(peer.worker_dirty_backing(PAGE_SIZE), None);
    }

    #[test]
    fn packed_writers_keep_cross_mm_visibility_retry_suffix_and_reject_stale_slots() {
        let pages: Vec<_> = (0..130).map(|_| PublishedPage::new()).collect();

        let (mut memory, mut writes) = retained_writers(&pages);
        let (mut peer, _) = retained_writers(&pages);
        let counts = || {
            pages
                .iter()
                .map(|p| p.published.load(Ordering::Relaxed))
                .collect::<Vec<_>>()
        };
        let before = counts();
        let view = memory.task_memory().unwrap();
        writes.publish(view.mm()).unwrap();
        writes.publish(view.mm()).unwrap();
        assert_eq!(writes.replayed_words.load(Ordering::Relaxed), 3);
        assert_eq!(peer.worker_dirty_backing(PAGE_SIZE), Some(false));
        drop(view);
        pages[64].fail.store(true, Ordering::Relaxed);
        assert!(matches!(
            memory.publish_joined(),
            Err(crate::MemoryError::BackingIo(5))
        ));
        assert_eq!(peer.worker_dirty_backing(PAGE_SIZE), None);
        assert_eq!(peer.worker_dirty_backing(130 * PAGE_SIZE), Some(false));
        peer.publish_joined().unwrap();
        memory.publish_joined().unwrap();
        assert_eq!(peer.worker_dirty_backing(130 * PAGE_SIZE), None);
        for (old, now) in before.into_iter().zip(counts()) {
            assert_eq!(old + 1, now);
        }
        // Retaining a VA or a root index alone does not retain a write grant.
        memory
            .protect(PAGE_SIZE, PAGE_SIZE, crate::Permissions::R)
            .unwrap();
        let view = memory.task_memory().unwrap();
        assert_eq!(
            writes.publish(view.mm()),
            Err(crate::MemoryError::InvalidRange)
        );
        assert_eq!(writes.replayed_words.load(Ordering::Relaxed), 3);
        writes.replace(PAGE_SIZE, None);
        writes.publish(view.mm()).unwrap();
        drop(view);
        memory.publish_joined().unwrap();
        let before = counts();
        let view = memory.task_memory().unwrap();
        writes.publish(view.mm()).unwrap();
        drop(view);
        memory.publish_joined().unwrap();
        assert_eq!(writes.replayed_words.load(Ordering::Relaxed), 6);
        for (i, (old, now)) in before.into_iter().zip(counts()).enumerate() {
            assert_eq!(old + usize::from(i != 0), now);
        }
    }

    #[test]
    #[ignore = "release-mode retained writer timing"]
    fn packed_writers_benchmark() {
        for count in [8, 512, 4096] {
            let pages: Vec<_> = (0..count).map(|_| PublishedPage::new()).collect();

            let (mut memory, mut writes) = retained_writers(&pages);
            let initial = pages[0].published.load(Ordering::Relaxed);
            let mut times = [Vec::new(), Vec::new()];
            for round in 0..128 {
                let mode = (round ^ (round >> 1)) & 1;
                writes.force_scalar = mode == 0;
                let view = memory.task_memory().unwrap();
                let start = trames_shared::time::Instant::now();
                writes.publish(view.mm()).unwrap();
                let publication = start.elapsed().as_nanos();
                drop(view);
                memory.publish_joined().unwrap();
                times[mode].push((publication, start.elapsed().as_nanos()));
            }
            assert!(pages
                .iter()
                .all(|page| page.published.load(Ordering::Relaxed) == initial + 128));
            for (mode, mut rows) in times.into_iter().enumerate() {
                rows.sort_unstable();
                let publish = rows[32].0;
                rows.sort_unstable_by_key(|row| row.1);
                trames_shared::eprintln!(
                    "writers={count} packed={mode} publish_ns={publish} publish_and_commit_ns={}",
                    rows[32].1
                );
            }
        }
    }

    #[test]
    fn anonymous_hardware_publication_tracks_only_joined_writes_across_aliases() {
        use crate::{HardwareWrites, Memory, Permissions, SharedAnonymousPages};
        struct Dirty(parking_lot::Mutex<Vec<u64>>);
        impl crate::ExecutionState for Dirty {
            fn invalidate_instructions(&self) {}
            fn harvest_hardware_writes(&self, mark: &mut dyn FnMut(u64)) -> bool {
                for va in self.0.lock().drain(..) {
                    mark(va);
                }
                true
            }
        }

        let pages = SharedAnonymousPages::default().mapping(2);
        let mut memory = Memory::default();
        let dirty = Arc::new(Dirty(Default::default()));
        memory
            .get_or_init_execution_state(|| Ok(dirty.clone()))
            .unwrap();
        for base in [0x1000, 0x200000] {
            memory
                .map_backed(base, pages.clone(), true, Permissions::RW, false)
                .unwrap();
            memory.write_array(base, [7]).unwrap();
            memory.write_array(base + PAGE_SIZE, [9]).unwrap();
        }

        let view = memory.task_memory().unwrap();
        let mut writes = HardwareWrites::with_dirty_tracking();
        let entry = writes.tracked_entry();
        assert!(entry.try_publish());
        for va in [0x1000, 0x2000, 0x200000, 0x201000] {
            writes.replace(
                va,
                Some(view.mm().hosted_root().hardware_write_frame(va).unwrap()),
            );
        }
        assert_eq!(writes.publication_sizes(), (0, 0));
        assert_eq!(writes.tracked_chunks().count(), 2);
        let versions = || [pages[0].version(), pages[1].version()];
        let before = versions();
        for _ in 0..100 {
            assert!(entry.try_publish());
        }
        // The shared clock advances once per entry, including through two
        // aliases. No provider is charged for writes until the PTE harvest.
        let entered = before.map(|v| v + 100);
        assert_eq!(versions(), entered);
        drop(view);
        memory.publish_joined().unwrap();
        assert_eq!(versions(), entered);
        let view = memory.task_memory().unwrap();
        writes.publish(view.mm()).unwrap();
        drop(view);
        dirty.0.lock().extend([0x1000, 0x200000]);
        memory.publish_joined().unwrap();
        assert_eq!(versions(), [entered[0] + 2, entered[1] + 1]);
        let current = versions();
        writes.remove_range(0x1000..0x3000);
        assert_eq!(writes.tracked_chunks().count(), 1);
        drop(writes);
        assert_eq!(
            versions(),
            current,
            "unbinding must retain the observed version"
        );
    }

    #[test]
    fn anonymous_hardware_writers_share_versions_until_retirement_and_preserve_code() {
        use crate::{HardwareWrites, Memory, Permissions, SharedAnonymousPages};
        let page = SharedAnonymousPages::fixed_mapping(1).pop().unwrap();

        let create = || {
            let mut mm = Memory::default();
            mm.map_backed(0x1000, vec![page.clone()], true, Permissions::RW, false)
                .unwrap();
            mm.write_array(0x1000, [13]).unwrap();
            let view = mm.task_memory().unwrap();
            let mut writes = HardwareWrites::default();
            writes.replace(
                0x1000,
                Some(
                    view.mm()
                        .hosted_root()
                        .hardware_write_frame(0x1000)
                        .unwrap(),
                ),
            );
            assert_eq!(writes.publication_sizes(), (0, 0));
            (mm, view, writes)
        };
        let (mut a, va, wa) = create();
        let (mut b, vb, wb) = create();
        let start = page.version();
        wa.publish(va.mm()).unwrap();
        wb.publish(vb.mm()).unwrap();
        assert_eq!(page.version(), start + 2);
        drop(va);
        drop(wa);
        a.publish_joined().unwrap();
        let v = page.version();
        wb.publish(vb.mm()).unwrap();
        assert_eq!(page.version(), v + 1);
        drop(vb);
        drop(wb);
        b.publish_joined().unwrap();
        a.protect(
            0x1000,
            PAGE_SIZE,
            Permissions {
                execute: true,
                ..Permissions::RW
            },
        )
        .unwrap();
        let view = a.task_memory().unwrap();
        let token = view
            .mm()
            .hosted_root()
            .hardware_write_frame(0x1000)
            .unwrap();
        assert!(token.writers().is_none());
        let mut code = HardwareWrites::with_dirty_tracking();
        let entry = code.tracked_entry();
        code.replace(0x1000, Some(token));
        assert_eq!(code.publication_sizes(), (1, 0));
        assert!(!entry.try_publish());
        let old = view
            .mm()
            .hosted_root()
            .page_info(0x1000)
            .unwrap()
            .instruction_revision;
        code.publish(view.mm()).unwrap();
        assert_ne!(
            view.mm()
                .hosted_root()
                .page_info(0x1000)
                .unwrap()
                .instruction_revision,
            old
        );
        drop(view);
        a.publish_joined().unwrap();
    }

    #[test]
    fn tracked_writers_only_publish_harvested_pages_and_preserve_failed_suffix() {
        use crate::{HardwareWrites, Memory, Permissions};
        struct Backend(parking_lot::Mutex<Vec<u64>>);
        impl crate::ExecutionState for Backend {
            fn invalidate_instructions(&self) {}
            fn harvest_hardware_writes(&self, mark: &mut dyn FnMut(u64)) -> bool {
                for va in self.0.lock().drain(..) {
                    mark(va);
                }
                true
            }
        }
        let backend = Arc::new(Backend(Default::default()));
        let mut memory = Memory::default();
        memory
            .get_or_init_execution_state(|| Ok(backend.clone()))
            .unwrap();
        let pages = [
            PublishedPage::new(),
            PublishedPage::new(),
            PublishedPage::new(),
        ];
        let addresses = [0x1000, 0x1ff000, 0x200000];
        for (va, page) in addresses.into_iter().zip(&pages) {
            memory
                .map_backed(va, vec![page.clone()], true, Permissions::RW, false)
                .unwrap();
            memory.write_array(va, [0]).unwrap();
        }
        let counts = || {
            pages
                .each_ref()
                .map(|page| page.published.load(Ordering::Relaxed))
        };
        let initial = counts();

        let mut writes = HardwareWrites::with_dirty_tracking();
        for _ in 0..100 {
            let view = memory.task_memory().unwrap();
            for va in addresses {
                writes.replace(
                    va,
                    Some(view.mm().hosted_root().hardware_write_frame(va).unwrap()),
                );
            }
            writes.publish(view.mm()).unwrap();
            drop(view);
            memory.publish_joined().unwrap();
        }
        assert_eq!(counts(), initial);
        assert_eq!(writes.tracked_chunks().count(), 2);
        let view = memory.task_memory().unwrap();
        writes.publish(view.mm()).unwrap();
        drop(view);
        backend.0.lock().extend([addresses[0], addresses[2]]);
        pages[0].fail.store(true, Ordering::Relaxed);
        struct Replacement;
        impl crate::ExecutionState for Replacement {
            fn invalidate_instructions(&self) {}
        }
        assert!(memory
            .get_or_init_execution_state::<Replacement>(|| unreachable!())
            .is_err());
        assert!(Arc::ptr_eq(
            &backend,
            &memory.execution_state::<Backend>().unwrap()
        ));
        memory.publish_joined().unwrap();
        assert_eq!(counts(), [initial[0] + 1, initial[1], initial[2] + 1]);
        writes.remove_range(0..0x200000);
        assert_eq!(
            writes
                .tracked_chunks()
                .map(|(base, _)| base)
                .collect::<Vec<_>>(),
            [0x200000]
        );
        writes.replace(addresses[2], None);
        assert_eq!(writes.tracked_chunks().count(), 0);
    }
    #[test]
    fn hardware_writer_aliases_retire_without_losing_versions_or_dirty_work() {
        use crate::{CpuMemory, HardwareWrites, Memory, Permissions};
        let first = PublishedPage::new();
        let second = PublishedPage::new();
        let mut memory = Memory::default();
        for (va, p) in [(0x1000, &first), (0x2000, &second), (0x90000, &first)] {
            memory
                .map_backed(va, vec![p.clone()], true, Permissions::RW, false)
                .unwrap();
            memory.write_array(va, [0]).unwrap();
        }

        let mut view = memory.task_memory().unwrap();
        let mut writes = HardwareWrites::default();
        let token = view
            .mm()
            .hosted_root()
            .hardware_write_frame(0x1000)
            .unwrap();
        assert!(token.writers().is_some());
        let start = first.bytes.revision();
        let untouched = second.bytes.revision();
        let before = first.published.load(Ordering::Relaxed);
        writes.replace(0x1000, Some(token.clone()));
        writes.publish(view.mm()).unwrap();
        writes.replace(
            0x90000,
            Some(
                view.mm()
                    .hosted_root()
                    .hardware_write_frame(0x90000)
                    .unwrap(),
            ),
        );
        let monitor = view.exclusive_read(0x90000, &mut [0; 8]).unwrap();
        writes.publish(view.mm()).unwrap();
        assert!(!view
            .exclusive_write(0x90000, &[1; 8], Some(monitor))
            .unwrap());
        assert_eq!(first.bytes.revision(), start + 2);
        assert_eq!(second.bytes.revision(), untouched);
        writes.replace(0x1000, None);
        writes.replace(
            0x2000,
            Some(
                view.mm()
                    .hosted_root()
                    .hardware_write_frame(0x2000)
                    .unwrap(),
            ),
        );
        writes.publish(view.mm()).unwrap();
        assert_eq!(first.bytes.revision(), start + 3);
        assert_eq!(second.bytes.revision(), untouched + 1);
        writes.replace(0x90000, None);
        writes.publish(view.mm()).unwrap();
        assert_eq!(first.bytes.revision(), start + 3);
        writes.replace(0x1000, Some(token));
        drop(view);
        memory.publish_joined().unwrap();
        assert_eq!(first.published.load(Ordering::Relaxed), before + 1);
        let retained = memory.task_memory().unwrap();
        crate::backing_changed();
        let next = memory.task_memory().unwrap();
        writes.publish(retained.mm()).unwrap();
        drop(retained);
        drop(next);
        drop(writes);
        assert_eq!(first.bytes.revision(), start + 4);
        memory.publish_joined().unwrap();
        assert_eq!(first.published.load(Ordering::Relaxed), before + 2);
        memory.unmap(0x1000, 4096).unwrap();
        memory.map(0x1000, 4096, Permissions::RW).unwrap();
        memory.write_array(0x1000, [7]).unwrap();
        assert_eq!(first.bytes.revision(), start + 4);
    }

    #[test]
    fn hardware_writer_concurrent_mms_rearm_and_retry_independently() {
        use crate::{HardwareWrites, Memory, Permissions};
        let page = PublishedPage::new();

        let create = || {
            let mut memory = Memory::default();
            memory
                .map_backed(0x1000, vec![page.clone()], true, Permissions::RW, false)
                .unwrap();
            memory.write_array(0x1000, [0]).unwrap();
            let view = memory.task_memory().unwrap();
            let mut writes = HardwareWrites::default();
            writes.replace(
                0x1000,
                Some(
                    view.mm()
                        .hosted_root()
                        .hardware_write_frame(0x1000)
                        .unwrap(),
                ),
            );
            (memory, view, writes)
        };
        let (mut left, a, wa) = create();
        let (mut right, b, wb) = create();
        let before = page.published.load(Ordering::Relaxed);
        let start = page.bytes.revision();
        std::thread::scope(|scope| {
            for (view, writes) in [(&a, &wa), (&b, &wb)] {
                let peer = view.clone();
                scope.spawn(move || {
                    for _ in 0..100 {
                        writes.publish(peer.mm()).unwrap();
                    }
                });
            }
        });
        assert_eq!(page.bytes.revision(), start + 200);
        drop(a);
        drop(b);
        page.fail.store(true, Ordering::Relaxed);
        assert!(matches!(
            left.publish_joined(),
            Err(crate::MemoryError::BackingIo(5))
        ));
        right.publish_joined().unwrap();
        left.publish_joined().unwrap();
        assert_eq!(page.published.load(Ordering::Relaxed), before + 2);
        let v = left.task_memory().unwrap();
        wa.publish(v.mm()).unwrap();
        drop(v);
        drop(wa);
        drop(wb);
        assert_eq!(page.bytes.revision(), start + 201);
        left.publish_joined().unwrap();
        assert_eq!(page.published.load(Ordering::Relaxed), before + 3);
    }

    #[test]
    fn replacing_an_alias_of_the_same_physical_page_rejects_the_old_grant() {
        use crate::{Memory, MemoryError, Permissions};
        let provider = PublishedPage::new();
        let mut memory = Memory::default();

        let bind = |memory: &mut Memory| {
            memory
                .map_backed(0x1000, vec![provider.clone()], true, Permissions::RW, false)
                .unwrap();
            memory.write(0x1000, &[37]).unwrap();
            let view = memory.task_memory().unwrap();
            let grant = view
                .mm()
                .hosted_root()
                .hardware_write_frame(0x1000)
                .unwrap();
            (view, grant)
        };
        let (first, old) = bind(&mut memory);
        drop(first);
        memory.publish_joined().unwrap();
        memory.unmap(0x1000, PAGE_SIZE).unwrap();
        let (second, current) = bind(&mut memory);
        assert_eq!(
            (old.vm, old.base, old.root, old.storage),
            (current.vm, current.base, current.root, current.storage)
        );
        assert_eq!(old.validate(second.mm()), Err(MemoryError::InvalidRange));
        assert_eq!(
            second.mm().hosted_root().publish_dirty(&old),
            Err(MemoryError::InvalidRange)
        );
        current.validate(second.mm()).unwrap();
        current
            .arm(&second.mm().writes.load().unwrap(), false)
            .unwrap();
        second.mm().hosted_root().publish_dirty(&current).unwrap();
        drop(second);
        memory.publish_joined().unwrap();
    }

    #[test]
    fn replacing_a_mapping_retires_the_batched_writer_even_with_identical_bytes() {
        use crate::{MemoryError, Permissions};
        for total in [1, 12, 130] {
            let pages: Vec<_> = (0..total).map(|_| PublishedPage::new()).collect();

            let (mut memory, mut writes) = retained_writers(&pages);
            let va = PAGE_SIZE * total as u64;
            let last = &pages[total - 1];
            let view = memory.task_memory().unwrap();
            let old = view.mm().hosted_root().hardware_write_frame(va).unwrap();
            writes.publish(view.mm()).unwrap();
            drop(view);
            memory.publish_joined().unwrap();
            memory.unmap(va, PAGE_SIZE).unwrap();
            memory
                .map_backed(va, vec![last.clone()], true, Permissions::RW, false)
                .unwrap();
            memory.write(va, &[0x55]).unwrap();
            let view = memory.task_memory().unwrap();
            let new = view.mm().hosted_root().hardware_write_frame(va).unwrap();
            assert_eq!(
                (old.vm, old.base, old.root, old.storage),
                (new.vm, new.base, new.root, new.storage)
            );
            // Retired tokens must not keep the original mapping or its charge.
            assert!(old.binding.upgrade().is_none());
            let calls = last.published.load(Ordering::Relaxed);
            assert_eq!(writes.publish(view.mm()), Err(MemoryError::InvalidRange));
            assert_eq!(memory.worker_dirty_backing(va), None);
            writes.replace(va, Some(new));
            writes.publish(view.mm()).unwrap();
            assert_eq!(memory.worker_dirty_backing(va), Some(false));
            writes.remove_range(va..va + PAGE_SIZE);
            drop(view);
            memory.publish_joined().unwrap();
            assert_eq!(last.published.load(Ordering::Relaxed), calls + 1);
            memory.unmap(va, PAGE_SIZE).unwrap();
        }
    }

    #[test]
    fn software_mapping_edits_cannot_leave_retired_hardware_domains() {
        use crate::{Memory, Permissions, TaskAccess};
        let mut memory = Memory::default();
        let mut registry = crate::parallel::Registry::default();
        let file = PublishedPage::new();
        memory
            .map_backed(PAGE_SIZE, vec![file.clone()], true, Permissions::RW, false)
            .unwrap();
        let task = memory.task_memory().unwrap();
        assert!(task.commit_domains().contains(&(1, file.identity)));
        assert!(memory.parallel_view(&mut registry).is_none());
        drop(task);
        memory.publish_joined().unwrap();
        drop(memory.parallel_view(&mut registry).unwrap());
        memory.publish_joined().unwrap();
        memory.unmap(PAGE_SIZE, PAGE_SIZE).unwrap();
        drop(memory.parallel_view(&mut registry).unwrap());
        memory.publish_joined().unwrap();
        let task = memory.task_memory().unwrap();
        assert!(task.commit_domains().is_empty());
        assert!(!memory.has_software_translations());
    }

    #[test]
    fn sparse_edits_do_not_register_unrelated_file_slots_again() {
        use crate::{CpuMemory, Memory, Permissions, TaskAccess};
        let file = PublishedPage::new();
        let replacement = PublishedPage::new();
        let mut memory = Memory::default();
        let base = 0x10000;
        let private = 0x1000000;
        let slot = base + 128 * PAGE_SIZE;
        memory
            .map_backed(
                base,
                (0..256)
                    .map(|_| file.clone() as Arc<dyn crate::PageBacking>)
                    .collect(),
                true,
                Permissions::RW,
                false,
            )
            .unwrap();
        memory.map(private, 1 << 30, Permissions::RW).unwrap();
        let task = memory.task_memory().unwrap();
        assert!(task.commit_domains().contains(&(1, file.identity)));
        drop(task);
        memory.publish_joined().unwrap();
        let n = file.registrations.load(Ordering::Relaxed);
        assert_eq!(n, 256);
        memory.protect(private, PAGE_SIZE, Permissions::R).unwrap();
        let mut task = memory.task_memory().unwrap();
        assert!(task.write_array(private, [1]).is_err());
        drop(task);
        memory.publish_joined().unwrap();
        memory.discard(private + PAGE_SIZE, PAGE_SIZE).unwrap();
        drop(memory.task_memory().unwrap());
        memory.publish_joined().unwrap();
        memory.unmap(private, 1 << 30).unwrap();
        drop(memory.task_memory().unwrap());
        memory.publish_joined().unwrap();
        assert_eq!(file.registrations.load(Ordering::Relaxed), n);
        memory.unmap(slot, PAGE_SIZE).unwrap();
        memory
            .map_backed(
                slot,
                vec![replacement.clone()],
                true,
                Permissions::RW,
                false,
            )
            .unwrap();
        let task = memory.task_memory().unwrap();
        assert!(task.commit_domains().contains(&(1, file.identity)));
        assert!(task.commit_domains().contains(&(1, replacement.identity)));
        drop(task);
        assert_eq!(file.registrations.load(Ordering::Relaxed), n);
        assert_eq!(replacement.registrations.load(Ordering::Relaxed), 1);
        memory.publish_joined().unwrap();
        memory.unmap(base, 256 * PAGE_SIZE).unwrap();
        assert!(memory.task_memory().unwrap().commit_domains().is_empty());
    }

    #[test]
    fn retirement_completes_predecessor_writes_before_taking_idle_mm() {
        use crate::{CpuMemory, Memory, MemoryError, Permissions, TaskAccess, TaskMemory};
        let provider = PublishedPage::new();
        let mut memory = Memory::default();
        memory
            .map_backed(
                PAGE_SIZE,
                vec![provider.clone()],
                true,
                Permissions::RW,
                false,
            )
            .unwrap();
        let before = provider.published.load(Ordering::Relaxed);
        let mut task = memory.task_memory().unwrap();
        task.write_array(PAGE_SIZE, [41, 0, 0, 0]).unwrap();
        let sibling = TaskMemory::acquire(&mut memory, &mut ()).unwrap().unwrap();
        drop(task);
        assert!(!memory.tasks_idle());
        assert_eq!(sibling.read_array::<4>(PAGE_SIZE).unwrap(), [41, 0, 0, 0]);
        drop(sibling);
        assert!(memory.tasks_idle() && memory.has_uncommitted());
        assert!(memory.task_memory().is_none());
        assert_eq!(provider.published.load(Ordering::Relaxed), before);
        provider.fail.store(true, Ordering::Relaxed);
        assert!(matches!(
            TaskMemory::acquire(&mut memory, &mut ()),
            Err(MemoryError::BackingIo(5))
        ));
        assert!(memory.tasks_idle() && memory.has_uncommitted());
        let mut exit = TaskMemory::acquire(&mut memory, &mut ()).unwrap().unwrap();
        assert_eq!(exit.read_array::<4>(PAGE_SIZE).unwrap(), [41, 0, 0, 0]);
        assert_eq!(provider.published.load(Ordering::Relaxed), before + 1);
        exit.write_array(PAGE_SIZE, [0; 4]).unwrap();
        drop(exit);
        memory.publish_joined().unwrap();
        assert_eq!(provider.published.load(Ordering::Relaxed), before + 2);
        assert!(memory.tasks_idle() && !memory.has_uncommitted());
    }

    #[test]
    fn only_hardware_grants_consult_the_shared_write_provider() {
        use crate::{CpuMemory, Memory, Permissions};
        let provider = PublishedPage::new();
        let mut memory = Memory::default();
        memory
            .map_backed(
                0x1000,
                vec![provider.clone(), provider.clone()],
                true,
                Permissions::RW,
                false,
            )
            .unwrap();

        let mut software = memory.task_memory().unwrap();
        software.write_array(0x1000, [27]).unwrap();
        drop(software);
        memory.publish_joined().unwrap();
        assert_eq!(provider.grants.load(Ordering::Relaxed), 0);
        let view = memory.task_memory().unwrap();
        assert_eq!(view.read_array::<1>(0x2000).unwrap(), [27]);
        assert_eq!(provider.grants.load(Ordering::Relaxed), 0);
        let token = view
            .mm()
            .hosted_root()
            .hardware_write_frame(0x1000)
            .unwrap();
        assert!(token.writers().is_some());
        assert_eq!(provider.grants.load(Ordering::Relaxed), 1);
        let mut writes = crate::HardwareWrites::default();
        writes.replace(0x1000, Some(token));
        writes.publish(view.mm()).unwrap();
        writes.publish(view.mm()).unwrap();
        assert_eq!(provider.grants.load(Ordering::Relaxed), 1);
        drop(writes);
        drop(view);
        memory.publish_joined().unwrap();
    }

    #[test]
    fn hardware_write_words_preserve_provider_publication_and_mapping_lifetime() {
        use crate::{CpuMemory, Memory, Permissions};
        let first = PublishedPage::new();
        let second = PublishedPage::new();
        let mut memory = Memory::default();
        memory
            .map_backed(
                0x1000,
                vec![first.clone(), second.clone()],
                true,
                Permissions::RW,
                false,
            )
            .unwrap();

        let mut view = memory.task_memory().unwrap();
        view.write_array(0x1000, [73]).unwrap();
        let token = view
            .mm()
            .hosted_root()
            .hardware_write_frame(0x1000)
            .unwrap();
        let mut writes = crate::HardwareWrites::default();
        writes.replace(0x1000, Some(token));
        // Merely reading a second writable page does not bind it for HW writes.
        assert_eq!(view.read_array::<1>(0x2000).unwrap(), [0]);
        drop(view);
        memory.publish_joined().unwrap();
        let before = first.published.load(Ordering::Relaxed);
        let view = memory.task_memory().unwrap();
        std::thread::scope(|scope| {
            for _ in 0..12 {
                let peer = view.clone();
                let writes = &writes;
                scope.spawn(move || {
                    for _ in 0..16 {
                        writes.publish(peer.mm()).unwrap();
                    }
                });
            }
        });
        drop(view);
        memory.publish_joined().unwrap();
        assert_eq!(first.published.load(Ordering::Relaxed), before + 1);
        assert_eq!(second.published.load(Ordering::Relaxed), 0);
        assert_eq!(memory.read_array::<1>(0x1000).unwrap(), [73]);

        let retained = memory.task_memory().unwrap();
        retained
            .mm()
            .hosted_root()
            .hardware_write_frame(0x1000)
            .unwrap();
        crate::backing_changed(); // replacement snapshot while old View is retained
        let next = memory.task_memory().unwrap();
        writes.publish(retained.mm()).unwrap();
        drop(next);
        drop(retained);
        memory.publish_joined().unwrap();
        assert_eq!(first.published.load(Ordering::Relaxed), before + 2);

        memory.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        memory.unmap(0x2000, PAGE_SIZE).unwrap();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        let view = memory.task_memory().unwrap();
        assert!(writes.publish(view.mm()).is_err());
        drop(view);
        memory.publish_joined().unwrap();
        assert_eq!(first.published.load(Ordering::Relaxed), before + 2);
        assert_eq!(second.published.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn hardware_write_word_preserves_an_accepted_prefix_when_a_later_member_faults() {
        use crate::{CpuMemory, Memory, Permissions};
        let first = PublishedPage::new();
        let second = PublishedPage::new();
        let mut memory = Memory::default();
        memory
            .map_backed(
                0x1000,
                vec![first.clone(), second.clone()],
                true,
                Permissions::RW,
                false,
            )
            .unwrap();

        let mut view = memory.task_memory().unwrap();
        view.write_array(0x1000, [17]).unwrap();
        view.write_array(0x2000, [29]).unwrap();
        let one = view
            .mm()
            .hosted_root()
            .hardware_write_frame(0x1000)
            .unwrap();
        let two = view
            .mm()
            .hosted_root()
            .hardware_write_frame(0x2000)
            .unwrap();
        assert_eq!(one.root / 64, two.root / 64);
        assert!(one.root < two.root);
        drop(view);
        memory.publish_joined().unwrap();
        let before = first.published.load(Ordering::Relaxed);
        let untouched = second.published.load(Ordering::Relaxed);
        memory.protect(0x2000, PAGE_SIZE, Permissions::R).unwrap();
        let view = memory.task_memory().unwrap();
        view.mm()
            .hosted_root()
            .hardware_write_frame(0x1000)
            .unwrap();
        let journal = view.mm().writes.load().unwrap();
        let result = [one, two].iter().try_for_each(|token| {
            token.validate(view.mm())?;
            token.arm(&journal, false)
        });
        assert_eq!(result, Err(crate::MemoryError::InvalidRange));
        drop(journal);
        drop(view);
        memory.publish_joined().unwrap();
        assert_eq!(first.published.load(Ordering::Relaxed), before + 1);
        assert_eq!(second.published.load(Ordering::Relaxed), untouched);
        assert_eq!(memory.read_array::<1>(0x1000).unwrap(), [17]);
    }

    #[test]
    #[ignore = "hardware publication timing; run with --release --nocapture"]
    fn hardware_publication_benchmark() {
        use crate::{CpuMemory, Memory, Permissions};
        for legacy in [true, false] {
            let pages: Vec<_> = (0..512).map(|_| PublishedPage::new()).collect();
            let mut memory = Memory::default();
            memory
                .map_backed(
                    0x1000,
                    pages
                        .iter()
                        .map(|p| p.clone() as Arc<dyn crate::PageBacking>)
                        .collect(),
                    true,
                    Permissions::RW,
                    false,
                )
                .unwrap();

            let mut view = memory.task_memory().unwrap();
            let mut tokens = Vec::new();
            for page in 0..512 {
                let address = 0x1000 + page * PAGE_SIZE;
                view.write_array(address, [1]).unwrap();
                tokens.push(
                    view.mm()
                        .hosted_root()
                        .hardware_write_frame(address)
                        .unwrap(),
                );
            }
            let mut writes = crate::HardwareWrites::default();
            for token in &tokens {
                writes.replace(token.base, Some(token.clone()));
            }
            drop(view);
            memory.publish_joined().unwrap();
            let initial = pages[0].published.load(Ordering::Relaxed);
            let began = trames_shared::time::Instant::now();
            for _ in 0..128 {
                let view = memory.task_memory().unwrap();
                for _ in 0..12 {
                    if legacy {
                        for token in &tokens {
                            view.mm()
                                .hosted_root()
                                .publish_dirty(&token.clone())
                                .unwrap();
                        }
                    } else {
                        writes.publish(view.mm()).unwrap();
                    }
                }
                drop(view);
                memory.publish_joined().unwrap();
            }
            std::println!(
                "hardware publication legacy={legacy}: 12 CPUs, 512 pages, 128 joins, {} us",
                began.elapsed().as_micros()
            );
            assert!(pages
                .iter()
                .all(|p| p.published.load(Ordering::Relaxed) == initial + 128));
        }
    }
    #[test]
    fn hardware_fork_last_survivor_upgrades_its_existing_page_without_copying() {
        use crate::{Access, CpuMemory, Memory, Permissions};
        for (readers, sparse) in [0, 1, 7].into_iter().flat_map(|n| [(n, false), (n, true)]) {
            let base = 0x40000;
            let mut parent = if sparse {
                Memory::unprojected(1 << 25)
            } else {
                Memory::default()
            };
            parent.map(base, PAGE_SIZE, Permissions::RW).unwrap();

            let original = parent.task_memory().unwrap();
            // SAFETY: fresh private page in a single simulated hardware root.
            let grant = unsafe {
                original.mm().hosted_root().resolve_hosted(
                    &original.fault(),
                    base,
                    Access::Write,
                    |_| {
                        Ok(Arc::new(Storage {
                            bytes: Box::new(UnsafeCell::new([0; PAGE_SIZE as usize])),
                            borrows: AtomicUsize::new(0),
                        }))
                    },
                    |_| unreachable!(),
                )
            }
            .unwrap();
            unsafe { grant.owner.pointer().write(7) };
            drop(original);
            parent.publish_joined().unwrap();
            let sibling = parent.try_fork().unwrap();
            parent.memory_report().bind_read_waker(Arc::new(|_| {}));
            let view = parent.task_memory().unwrap();
            assert_eq!(view.read_array::<1>(base).unwrap(), [7]);
            assert!(!view.mm().hosted_root().page_info(base).unwrap().writable);
            let mut peers = (0..readers).map(|_| view.clone()).collect::<Vec<_>>();
            for peer in &mut peers {
                assert_eq!(peer.read_array::<1>(base).unwrap(), [7]);
            }
            drop(sibling);
            // SAFETY: all original actors are stopped. The physical store
            // below is sequential, with every observer using the same pin.

            let promoted = unsafe {
                view.mm()
                    .read_root()
                    .map(|read| {
                        read.resolve_fault(
                            &view.guest_fault(),
                            base,
                            Access::Write,
                            |_| panic!("unnecessary page copy"),
                            |_| unreachable!(),
                            |_| panic!("same-page upgrade must not withdraw"),
                        )
                    })
                    .ok()
                    .unwrap()
                    .unwrap()
            };
            assert!(view.mm().hosted_root().page_info(base).unwrap().writable);
            assert!(Arc::ptr_eq(&grant.owner, &promoted.owner));
            unsafe { promoted.owner.pointer().write(9) };
            for peer in &mut peers {
                assert_eq!(peer.read_array::<1>(base).unwrap(), [9]);
                let again = unsafe {
                    peer.mm().hosted_root().resolve_hosted(
                        &peer.fault(),
                        base,
                        Access::Write,
                        |_| unreachable!(),
                        |_| unreachable!(),
                    )
                }
                .unwrap();
                assert!(Arc::ptr_eq(&grant.owner, &again.owner));
                assert!(again.info.writable);
            }
            drop((view, peers));
            parent.publish_joined().unwrap();
            assert_eq!(parent.read_array::<1>(base).unwrap(), [9]);
            assert!(!parent.has_software_translations());
        }
    }

    #[test]
    fn hardware_fork_local_split_is_private_and_publishes_exactly_the_granted_page() {
        for sparse in [false, true] {
            check_local_split(sparse, 0, false);
            check_local_split(sparse, 2, false);
            check_local_split(sparse, 0, true);
        }
    }

    fn check_local_split(sparse: bool, readers: usize, retire_parent: bool) {
        use crate::{Access, CpuMemory, Memory, MemoryError, Permissions};
        let target = Arc::new(crate::CgroupMemoryTarget::default());
        let _scope = target.scope();
        let group = crate::MemoryCgroup::new(None);
        target.set(Some(group.clone()));
        let base = 0x40000;
        let mut parent = if sparse {
            Memory::unprojected(1 << 25)
        } else {
            Memory::default()
        };
        parent.map(base, PAGE_SIZE, Permissions::RW).unwrap();

        let mut initial = parent.task_memory().unwrap();
        initial.write_array(base, [8]).unwrap();
        drop(initial);
        parent.publish_joined().unwrap();
        let mut child = parent.try_fork().unwrap();
        let physical = |mm: &Memory| {
            mm.owner
                .anonymous
                .containing(base)
                .and_then(|(_, r)| r.template.store.lookup(base))
        };
        let parent_slot = physical(&parent);
        let child_slot = physical(&child);
        assert_eq!(child_slot.is_some(), sparse);
        assert_eq!(parent_slot.is_some(), sparse);
        let report = child.memory_report();
        report.bind_read_waker(Arc::new(|_| {}));
        let mut view = child.task_memory().unwrap();
        let original = view.mm().hosted_root().page_info(base).unwrap().storage_id;
        // Dormant readers may have reached kernel access metadata before
        // the store. A later read must resolve the new physical identity.
        let mut peers: Vec<_> = (0..readers).map(|_| view.clone()).collect();
        for peer in &mut peers {
            assert_eq!(peer.read_array::<1>(base).unwrap(), [8]);
        }

        // SAFETY: no CPU has installed an alias in this simulated root.
        let loans = peers
            .iter()
            .map(|p| p.mm().hosted_root())
            .collect::<Vec<_>>();
        let failure = unsafe {
            view.mm()
                .read_root()
                .map(|read| {
                    read.resolve_fault(
                        &view.guest_fault(),
                        base,
                        Access::Write,
                        |_| Err(MemoryError::Limit),
                        |_| unreachable!(),
                        |_| unreachable!(),
                    )
                })
                .ok()
                .unwrap()
        };
        drop(loans);
        if readers != 0 {
            // A hosted mapping reader cannot atomically upgrade. It must
            // queue one joined write, never run the allocation or withdrawal.
            let Err(MemoryError::Pending(fault)) = failure else {
                panic!("multiple hosted actors must rejoin");
            };
            assert_eq!(fault.address, base);
            assert_eq!(group.current(), 2 * PAGE_SIZE as usize);
            for peer in &mut peers {
                assert_eq!(peer.read_array::<1>(base).unwrap(), [8]);
                assert!(!peer.mm().hosted_root().page_info(base).unwrap().writable);
            }
            drop((peers, view));
            child.publish_joined().unwrap();
            assert!(child.activate_proc_reads() && fault.wait.ready());
            let mut retry = child.task_memory().unwrap();
            retry.write_array(base, [11]).unwrap();
            assert_eq!(retry.read_array::<1>(base).unwrap(), [11]);
            assert_eq!(parent.read_array::<1>(base).unwrap(), [8]);
            return;
        }
        assert!(matches!(failure, Err(MemoryError::Limit)));
        assert_eq!(group.current(), PAGE_SIZE as usize);
        assert_eq!(view.read_array::<1>(base).unwrap(), [8]);
        assert!(!view.mm().hosted_root().page_info(base).unwrap().writable);
        // SAFETY: the allocation is fresh, initialized and private. The
        // simulated CPU has no other roots, users, or outstanding pointers.
        let mut withdrawn = None;
        let grant = unsafe {
            view.mm()
                .read_root()
                .map(|read| {
                    read.resolve_fault(
                        &view.guest_fault(),
                        base,
                        Access::Write,
                        |bytes| {
                            let page = Storage {
                                bytes: Box::new(UnsafeCell::new(
                                    bytes.unwrap().try_into().unwrap(),
                                )),
                                borrows: AtomicUsize::new(0),
                            };
                            Ok(Arc::new(page))
                        },
                        |_| unreachable!(),
                        |at| {
                            assert_eq!(withdrawn.replace(at), None);
                            // The other mm must still see two COW owners until
                            // its sibling's last old translation has retired.
                            if let Some(slot) = &parent_slot {
                                assert_eq!(slot.owner_count(), 2);
                            }
                        },
                    )
                })
                .ok()
                .unwrap()
        }
        .unwrap();
        assert_eq!(withdrawn, Some(base));
        if let Some(slot) = parent_slot {
            assert_eq!(slot.owner_count(), 1);
            assert!(child_slot.as_ref().unwrap().private());
        }
        assert!(grant.info.writable);
        assert_eq!(group.current(), 2 * PAGE_SIZE as usize);
        assert_ne!(original, grant.info.storage_id);
        assert_eq!(
            view.mm().hosted_root().page_info(base).unwrap().storage_id,
            grant.info.storage_id
        );
        // SAFETY: exclusive simulated CPU store. No region borrows exist.
        unsafe { grant.owner.pointer().write(9) };
        assert_eq!(parent.read_array::<1>(base).unwrap(), [8]);
        assert_eq!(view.read_array::<1>(base).unwrap(), [9]);
        view.write_array(base + 1, [4]).unwrap();
        let parent = (!retire_parent).then_some(parent);
        assert_eq!(
            view.mm().hosted_root().page_info(base).unwrap().storage_id,
            grant.info.storage_id
        );
        // SAFETY: still the same sole actor. Already split pages use the normal leaf path.
        let again = unsafe {
            view.mm()
                .read_root()
                .map(|read| {
                    read.resolve_fault(
                        &view.guest_fault(),
                        base,
                        Access::Write,
                        |_| panic!("duplicate allocation"),
                        |_| unreachable!(),
                        |_| panic!("duplicate withdrawal"),
                    )
                })
                .ok()
                .unwrap()
        }
        .unwrap();
        assert!(Arc::ptr_eq(&grant.owner, &again.owner));
        assert!(again.info.writable);
        assert!(!report.has_requested_reads());
        drop(view);
        // Exercise both cached joins and the same COW split after the
        // last projection was retired. No second byte allocation is legal.
        if readers == 0 {
            assert!(!child.has_software_translations());
        }
        child.publish_joined().unwrap();
        if let Some(slot) = child_slot {
            assert!(slot.same(&physical(&child).unwrap()));
        }
        assert_eq!(child.read_array::<2>(base).unwrap(), [9, 4]);
        let next = child.task_memory().unwrap();
        assert_eq!(
            next.mm().hosted_root().page_info(base).unwrap().storage_id,
            grant.info.storage_id
        );
        let Some(parent) = parent else {
            return;
        };
        assert_eq!(parent.read_array::<2>(base).unwrap(), [8, 0]);
        if sparse {
            assert!(child.owner.pages.is_empty() && child.owner.frames.is_empty());
            assert!(parent.owner.pages.is_empty() && parent.owner.frames.is_empty());
        }
    }

    // SAFETY: tests grant bytes only through the page's existing region locks.
    unsafe impl Sync for Storage {}
    unsafe impl HardwareStorage for Storage {
        fn pointer(&self) -> *mut u8 {
            self.bytes.get().cast()
        }
        fn physical_address(&self) -> u64 {
            0
        }
        fn begin_host_access(&self) {
            self.borrows.fetch_add(1, Ordering::Relaxed);
        }
        fn end_host_access(&self) {
            assert!(self.borrows.fetch_sub(1, Ordering::Relaxed) != 0);
        }
    }
    pub(crate) struct ImportedStorage {
        mapping: SharedMapping,
        borrows: AtomicUsize,
    }
    impl ImportedStorage {
        pub(crate) fn new(mapping: SharedMapping) -> Arc<Self> {
            Arc::new(Self {
                mapping,
                borrows: AtomicUsize::new(0),
            })
        }
    }
    // SAFETY: SharedMapping retains the underlying allocation and pointer validity
    // for the lifetime of this HardwareStorage; host borrows are balanced.
    unsafe impl HardwareStorage for ImportedStorage {
        fn pointer(&self) -> *mut u8 {
            self.mapping.pointer()
        }
        fn physical_address(&self) -> u64 {
            0
        }
        fn shared_mapping(&self) -> Option<SharedMapping> {
            Some(self.mapping.clone())
        }
        fn begin_host_access(&self) {
            self.borrows.fetch_add(1, Ordering::Relaxed);
        }
        fn end_host_access(&self) {
            assert!(self.borrows.fetch_sub(1, Ordering::Relaxed) > 0);
        }
    }

    #[test]
    fn explicit_shared_mapping_keeps_external_aliases_and_opaque_exports_refused() {
        let file = trames_shared::SharedFile::anonymous().unwrap();
        file.set_len(16384).unwrap();
        let owner = Arc::new(file.map(0, 16384).unwrap());
        let pointer = owner.pointer();
        assert_eq!(file.len(), 16384);
        let page =
            unsafe { SharedPage::from_shared_mapping(pointer.cast(), 16384, 4096, owner.clone()) };
        let opaque = unsafe { SharedPage::from_mapping(pointer.cast(), owner.clone()) };
        assert!(matches!(
            unsafe { opaque.export_hardware(|_| panic!("opaque pointer moved")) },
            Err(crate::MemoryError::BackingIo(95))
        ));
        let imported = std::sync::Mutex::new(None);
        let storage = unsafe {
            page.export_hardware_with_mapping(
                |_| panic!("shared mapping copied"),
                |mapping| {
                    assert_eq!(mapping.allocation_len(), 16384);
                    assert_eq!(mapping.allocation_offset(), 4096);
                    let physical = ImportedStorage::new(mapping);
                    *imported.lock().unwrap() = Some(physical.clone());
                    Ok(physical)
                },
            )
        }
        .unwrap();
        drop(owner);
        page.with_write(7, 3, |bytes| bytes.copy_from_slice(b"RGB"));
        assert_eq!(
            unsafe { core::ptr::read_unaligned(storage.pointer().add(7).cast::<[u8; 3]>()) },
            *b"RGB"
        );
        page.with_read(7, 3, |bytes| {
            assert_eq!(bytes, b"RGB");
            assert_eq!(
                imported
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .borrows
                    .load(Ordering::Relaxed),
                1
            );
        });
        let again = unsafe {
            page.export_hardware_with_mapping(|_| panic!(), |_| panic!("duplicate import"))
        }
        .unwrap();
        assert!(Arc::ptr_eq(&storage, &again));
    }
    #[test]
    #[cfg(target_arch = "aarch64")]
    fn ordinary_reader_pins_old_storage_and_redirects_on_hardware_export() {
        let page = SharedPage::new([73; PAGE_SIZE as usize]);
        let reader = page.read_descriptor().unwrap();
        let old = reader.pointer().unwrap();
        let storage = Arc::new(Storage {
            bytes: Box::new(UnsafeCell::new([0; PAGE_SIZE as usize])),
            borrows: AtomicUsize::new(0),
        });
        unsafe {
            page.export_hardware(|bytes| {
                core::ptr::copy_nonoverlapping(
                    bytes.unwrap().as_ptr(),
                    storage.pointer(),
                    PAGE_SIZE as usize,
                );
                Ok(storage.clone())
            })
        }
        .unwrap();
        assert!(reader.pointer().is_none());
        assert_eq!(
            unsafe { crate::raw::read_array::<8>(old) },
            [73; 8],
            "in-flight old reads retain their exact allocation"
        );
        assert!(
            page.read_descriptor().is_none(),
            "hardware reads retain their gate"
        );
        assert_eq!(storage.borrows.load(Ordering::Relaxed), 0);
        drop(reader);
        page.with_read(0, 8, |b| assert_eq!(b, [73; 8]));
        assert_eq!(storage.borrows.load(Ordering::Relaxed), 0);
    }
    #[test]
    fn canonical_export_gates_reads_writes_and_releases_region_ownership() {
        let page = SharedPage::new([73; PAGE_SIZE as usize]);
        let storage = Arc::new(Storage {
            bytes: Box::new(UnsafeCell::new([0; PAGE_SIZE as usize])),
            borrows: AtomicUsize::new(0),
        });
        // SAFETY: unpublished test page, no native aliases or external actors.
        let first = unsafe {
            page.export_hardware(|bytes| {
                core::ptr::copy_nonoverlapping(
                    bytes.unwrap().as_ptr(),
                    storage.pointer(),
                    PAGE_SIZE as usize,
                );
                Ok(storage.clone())
            })
        }
        .unwrap();
        page.with_read(17, 2, |bytes| {
            assert_eq!(bytes, [73, 73]);
            assert_eq!(storage.borrows.load(Ordering::Relaxed), 1);
        });
        page.with_write(17, 1, |bytes| {
            bytes[0] = 29;
            assert_eq!(storage.borrows.load(Ordering::Relaxed), 1);
        });
        page.with_read(17, 1, |bytes| assert_eq!(bytes, [29]));
        assert_eq!(storage.borrows.load(Ordering::Relaxed), 0);
        // SAFETY: same stopped storage; re-export must retain canonical bytes.
        let second =
            unsafe { page.export_hardware(|_| panic!("duplicate physical storage")) }.unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!page.unmaterialized_zero());
        assert_eq!(storage.borrows.load(Ordering::Relaxed), 0);
    }
    #[test]
    fn retaining_live_hardware_storage_never_borrows_its_bytes() {
        use std::sync::mpsc;
        struct Counted {
            bytes: Box<UnsafeCell<[u8; PAGE_SIZE as usize]>>,
            entries: AtomicUsize,
            active: AtomicUsize,
        }
        // SAFETY: all mock byte access follows the original page region guards;
        // metadata exports never inspect the byte allocation.
        unsafe impl Sync for Counted {}
        unsafe impl HardwareStorage for Counted {
            fn pointer(&self) -> *mut u8 {
                self.bytes.get().cast()
            }
            fn physical_address(&self) -> u64 {
                0
            }
            fn begin_host_access(&self) {
                self.entries.fetch_add(1, Ordering::Relaxed);
                self.active.fetch_add(1, Ordering::Relaxed);
            }
            fn end_host_access(&self) {
                assert!(self.active.fetch_sub(1, Ordering::Relaxed) > 0);
            }
        }
        let page = Arc::new(SharedPage::new([19; PAGE_SIZE as usize]));
        let storage = Arc::new(Counted {
            bytes: Box::new(UnsafeCell::new([19; PAGE_SIZE as usize])),
            entries: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
        });
        // SAFETY: unpublished canonical page, no native/hardware alias yet.
        unsafe { page.export_hardware(|_| Ok(storage.clone())) }.unwrap();
        for _ in 0..128 {
            // SAFETY: same canonical allocation, metadata is region-protected.
            let retained =
                unsafe { page.export_hardware(|_| panic!("duplicate allocation")) }.unwrap();
            assert_eq!(retained.pointer(), storage.pointer());
        }
        assert_eq!(storage.entries.load(Ordering::Relaxed), 0);
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let reader = page.clone();
        let reading = std::thread::spawn(move || {
            reader.with_read(0, 1, |bytes| {
                assert_eq!(bytes, [19]);
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
        });
        held_rx.recv().unwrap();
        assert_eq!(storage.active.load(Ordering::Relaxed), 1);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let exporter = page.clone();
        let exporting = std::thread::spawn(move || {
            entered_tx.send(()).unwrap();
            // SAFETY: only retain metadata under the same complete region mask.
            let retained =
                unsafe { exporter.export_hardware(|_| panic!("duplicate allocation")) }.unwrap();
            done_tx.send(retained.physical_address()).unwrap();
        });
        entered_rx.recv().unwrap();
        assert!(done_rx
            .recv_timeout(core::time::Duration::from_millis(20))
            .is_err());
        release_tx.send(()).unwrap();
        reading.join().unwrap();
        assert_eq!(done_rx.recv().unwrap(), 0);
        exporting.join().unwrap();
        assert_eq!(storage.entries.load(Ordering::Relaxed), 1);
        page.with_write(0, 1, |bytes| bytes[0] = 31);
        page.with_read(0, 1, |bytes| assert_eq!(bytes, [31]));
        assert_eq!(storage.entries.load(Ordering::Relaxed), 3);
        assert_eq!(storage.active.load(Ordering::Relaxed), 0);
    }
    #[test]
    fn ordinary_raw_transfers_never_enter_a_hardware_byte_borrow() {
        struct NoBorrow {
            bytes: Box<UnsafeCell<[u8; PAGE_SIZE as usize]>>,
        }
        // All host operations hold the page's regions and use asm for bytes.
        unsafe impl Sync for NoBorrow {}
        unsafe impl HardwareStorage for NoBorrow {
            fn pointer(&self) -> *mut u8 {
                self.bytes.get().cast()
            }
            fn physical_address(&self) -> u64 {
                0
            }
            fn begin_host_access(&self) {
                panic!("ordinary transfer borrowed hardware bytes");
            }
            fn end_host_access(&self) {
                panic!("ordinary transfer ended a byte borrow");
            }
        }
        let storage = Arc::new(NoBorrow {
            bytes: Box::new(UnsafeCell::new([0; PAGE_SIZE as usize])),
        });
        let page = SharedPage::zero();
        unsafe {
            page.export_hardware(|_| Ok(storage.clone())).unwrap();
        }
        for offset in [0, 1, 63, 64, 4096 - 17] {
            let input = [0x39; 17];
            page.copy_write(offset, &input);
            let mut output = [0; 17];
            page.copy_read(offset, &mut output);
            assert_eq!(output, input);
        }
        let _ = page.snapshot();
        assert!(page.revision() > 0);
        // Scalar fast paths must not acquire a byte borrow for an absent
        // protected CPU alias before falling back to ordinary raw transfers.
        let mut memory = crate::Memory::default();
        memory
            .map(0x1000, PAGE_SIZE, crate::Permissions::RW)
            .unwrap();
        let frame = memory.owner.pages[&0x1000];
        memory.owner.frames[frame].as_mut().unwrap().bytes =
            alloc::sync::Arc::new(crate::mmu::PageBytes::Concurrent(Arc::new(page)));
        for word in 0..32u64 {
            memory.write_array(0x1018, word.to_le_bytes()).unwrap();
            assert_eq!(memory.read_array::<8>(0x1018).unwrap(), word.to_le_bytes());
        }
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[test]
    fn typed_scalar_hardware_atomics_keep_the_native_mapping_and_permissions() {
        use crate::{AtomicOp, CpuMemory, Memory, Permissions};
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();

        let mut view = memory.task_memory().unwrap();
        let storage = Arc::new(Storage {
            bytes: Box::new(UnsafeCell::new([0; PAGE_SIZE as usize])),
            borrows: AtomicUsize::new(0),
        });
        unsafe {
            view.mm()
                .hosted_root()
                .resolve_hosted(
                    &view.fault(),
                    0x1000,
                    crate::Access::Write,
                    |_| Ok(storage.clone()),
                    |_| unreachable!("unexpected import"),
                )
                .map(|grant| (grant.owner, grant.info))
                .unwrap();
        }
        for len in [1, 2, 4, 8] {
            let address = 0x1000 + len as u64 * 16;
            let mut old = 0;
            for op in [
                AtomicOp::Swap(0xf1),
                AtomicOp::Add(3),
                AtomicOp::Clear(0x30),
                AtomicOp::Xor(0x55),
                AtomicOp::Set(0x80),
                AtomicOp::SignedMax(3),
                AtomicOp::SignedMin(u128::MAX),
                AtomicOp::Max(0x11),
                AtomicOp::Min(5),
                AtomicOp::CompareExchange {
                    expected: 6,
                    replacement: 99,
                },
                AtomicOp::CompareExchange {
                    expected: 5,
                    replacement: 42,
                },
            ] {
                assert_eq!(view.atomic_op(address, len, op).unwrap(), old);
                old = op.apply(old, len).0;
                let mut bytes = [0; 16];
                view.read(address, &mut bytes[..len]).unwrap();
                assert_eq!(u128::from_le_bytes(bytes), old);
            }
        }
        assert_eq!(storage.borrows.load(Ordering::Relaxed), 0);
        assert!(view.atomic_op(0x1001, 4, AtomicOp::Add(1)).is_err());
        assert!(view.atomic_op(0x2000, 4, AtomicOp::Add(1)).is_err());
        drop(view);
        memory.publish_joined().unwrap();
        memory.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        let mut view = memory.task_memory().unwrap();
        assert!(view.atomic_op(0x1000, 4, AtomicOp::Add(1)).is_err());
        assert_eq!(storage.borrows.load(Ordering::Relaxed), 0);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn typed_hardware_atomic_competes_with_an_unlocked_native_actor() {
        use crate::{AtomicOp, CpuMemory, Memory, Permissions};
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();

        let mut view = memory.task_memory().unwrap();
        let storage = Arc::new(Storage {
            bytes: Box::new(UnsafeCell::new([0; PAGE_SIZE as usize])),
            borrows: AtomicUsize::new(0),
        });
        unsafe {
            view.mm()
                .hosted_root()
                .resolve_hosted(
                    &view.fault(),
                    0x1000,
                    crate::Access::Write,
                    |_| Ok(storage.clone()),
                    |_| unreachable!("unexpected import"),
                )
                .map(|grant| (grant.owner, grant.info))
                .unwrap();
        }
        let actor = storage.clone();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let ready = barrier.clone();
        let native = std::thread::spawn(move || {
            ready.wait();
            for _ in 0..20_000 {
                // Simulates the byte actor that never acquires SharedPage's
                // host region guard, exactly like a running native vCPU.
                unsafe {
                    core::arch::asm!("lock add dword ptr [{pointer}], 1",
                        pointer=in(reg) actor.pointer(), options(nostack));
                }
            }
        });
        barrier.wait();
        for _ in 0..20_000 {
            view.atomic_op(0x1000, 4, AtomicOp::Add(1)).unwrap();
        }
        native.join().unwrap();
        assert_eq!(
            view.read_array::<4>(0x1000).unwrap(),
            40_000u32.to_le_bytes()
        );
        assert_eq!(storage.borrows.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn fastmem_renews_writes_independently_of_mapping_and_backing_identity() {
        use crate::{CpuMemory, Memory, Permissions};
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut registry = crate::parallel::Registry::default();
        registry.use_fastmem();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_fastmem();
        let original = (view.mm().hardware_generation(), view.fastmem_write_round());
        let publication = view.mm().hardware_publication();
        view.write_array(0x1000, 19u64.to_le_bytes()).unwrap();
        assert_eq!(
            (view.mm().hardware_generation(), view.fastmem_write_round()),
            original
        );
        drop(view);
        memory.publish_joined().unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        let joined = (view.mm().hardware_generation(), view.fastmem_write_round());
        assert!(view.mm().hardware_publication_matches(&publication));
        assert_eq!(joined.0, original.0);
        assert_ne!(joined.1, original.1);
        drop(view);
        memory.write_array(0x1000, 23u64.to_le_bytes()).unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(view.mm().hardware_generation(), original.0);
        drop(view);
        memory.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert_ne!(view.mm().hardware_generation(), original.0);
        assert!(!view.mm().hardware_publication_matches(&publication));
    }

    #[test]
    fn joined_shared_writer_uses_post_fork_mapping_history() {
        use crate::{CpuMemory, Permissions};
        let file = PublishedPage::new();
        let (mut memory, mut writes) = retained_writers(core::slice::from_ref(&file));
        let a = 0x40000;
        memory.map(a, PAGE_SIZE, Permissions::RW).unwrap();
        let mut task = memory.task_memory().unwrap();
        task.write_array(a, [7]).unwrap();
        drop(task);
        memory.publish_joined().unwrap();
        let before = memory.owner.mm.hardware_generation();
        let child = memory.try_fork().unwrap();
        let task = memory.task_memory().unwrap();
        assert!(task.mm().hardware_generation() > before);
        assert!(task.mm().hardware_mapping_ranges(before).is_none());
        // Crossing the COW boundary without reconciliation is forbidden.
        assert_eq!(
            writes.publish(task.mm()),
            Err(crate::MemoryError::InvalidRange)
        );
        // A real table fully rechecks this file leaf after COW.
        let current = task
            .mm()
            .hosted_root()
            .hardware_write_frame(PAGE_SIZE)
            .unwrap();
        writes.replace(PAGE_SIZE, Some(current));
        writes.publish(task.mm()).unwrap();
        drop(task);
        memory.publish_joined().unwrap();
        // This later edit touches only a new slot. The post-fork grant
        // is still valid even when the old history predates the fork.
        memory
            .map_backed(
                0x8000,
                vec![PublishedPage::new()],
                true,
                Permissions::RW,
                false,
            )
            .unwrap();
        let task = memory.task_memory().unwrap();
        writes
            .publish(task.mm())
            .expect("shared grant revalidated after fork");
        drop(task);
        memory.publish_joined().unwrap();
        assert_eq!(child.read_array::<1>(a).unwrap(), [7]);
    }

    #[test]
    fn live_writer_survives_lost_edit_history_but_not_same_address_replacement() {
        use crate::{MemoryError, Permissions};
        use trames_execution::memory::revocation::HARDWARE_HISTORY_ENTRIES;
        let first = PublishedPage::new();
        let second = PublishedPage::new();
        let (mut memory, writes) = retained_writers(core::slice::from_ref(&first));
        let unrelated = 0x20000;
        let initial = memory.owner.mm.hardware_generation();
        memory.map(unrelated, PAGE_SIZE, Permissions::RW).unwrap();
        for n in 0..HARDWARE_HISTORY_ENTRIES + 3 {
            memory
                .protect(
                    unrelated,
                    PAGE_SIZE,
                    if n % 2 == 0 {
                        Permissions::R
                    } else {
                        Permissions::RW
                    },
                )
                .unwrap();
            let task = memory.task_memory().unwrap();
            writes.publish(task.mm()).unwrap();
            drop(task);
            memory.publish_joined().unwrap();
        }
        assert!(memory.owner.mm.hardware_mapping_ranges(initial).is_none());
        // The next edit changes explicit slot membership. The original
        // writer has no remaining history but still has its exact mapping.
        memory
            .map_backed(
                0x4000,
                vec![second.clone(), first.clone()],
                true,
                Permissions::RW,
                false,
            )
            .unwrap();
        let task = memory.task_memory().unwrap();
        let before = first.published.load(Ordering::Relaxed);
        writes.publish(task.mm()).expect("unmodified file slot");
        drop(task);
        memory.publish_joined().unwrap();
        assert_eq!(first.published.load(Ordering::Relaxed), before + 1);
        // Keep the old slot owner and the same bytes in another alias.
        // Neither liveness nor the backing alone proves membership.
        let old_slot = memory.owner.pages[&PAGE_SIZE];
        let old_owner = memory.owner.frames[old_slot]
            .as_ref()
            .unwrap()
            .charge
            .clone();
        memory.unmap(PAGE_SIZE, PAGE_SIZE).unwrap();
        memory
            .map_backed(PAGE_SIZE, vec![first.clone()], true, Permissions::RW, false)
            .unwrap();
        let task = memory.task_memory().unwrap();
        assert_eq!(writes.publish(task.mm()), Err(MemoryError::InvalidRange));
        drop(old_owner);
        drop(task);
        memory.publish_joined().unwrap();
        assert_eq!(first.published.load(Ordering::Relaxed), before + 1);
    }

    #[test]
    fn mapping_deltas_are_bounded_and_write_indices_reject_stale_membership() {
        use crate::{CpuMemory, Memory, Permissions};
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE * 8, Permissions::RW).unwrap();

        let mut view = memory.task_memory().unwrap();
        view.write_array(0x1000, [1]).unwrap();
        let token = view
            .mm()
            .hosted_root()
            .hardware_write_frame(0x1000)
            .unwrap();
        let original = view.mm().hardware_generation();
        assert_eq!(
            view.mm()
                .hardware_mapping_changes(original)
                .unwrap()
                .count(),
            0
        );
        drop(view);
        memory.publish_joined().unwrap();
        memory.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        let view = memory.task_memory().unwrap();
        assert_eq!(
            view.mm()
                .hardware_mapping_changes(original)
                .unwrap()
                .collect::<Vec<_>>(),
            [0x1000]
        );
        assert!(view
            .mm()
            .hosted_root()
            .publish_dirty(&token.clone())
            .is_err());
        drop(view);
        for round in 0..2056 {
            memory
                .protect(
                    0x2000,
                    PAGE_SIZE,
                    if round % 2 == 0 {
                        Permissions::R
                    } else {
                        Permissions::RW
                    },
                )
                .unwrap();
            drop(memory.task_memory().unwrap());
        }
        let view = memory.task_memory().unwrap();
        assert!(
            view.mm().hardware_mapping_changes(original).is_none(),
            "lagging consumers must reconcile fully"
        );
        drop(view);
        memory.unmap(0x1000, PAGE_SIZE).unwrap();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut view = memory.task_memory().unwrap();
        view.write_array(0x1000, [2]).unwrap();
        assert!(view
            .mm()
            .hosted_root()
            .publish_dirty(&token.clone())
            .is_err());
        let current = view
            .mm()
            .hosted_root()
            .hardware_write_frame(0x1000)
            .unwrap();
        view.mm().hosted_root().publish_dirty(&current).unwrap();
    }

    #[test]
    fn large_contiguous_vma_changes_keep_a_compact_hardware_journal() {
        use crate::{Memory, Permissions};
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();

        let view = memory.task_memory().unwrap();
        let original = view.mm().hardware_generation();
        drop(view);
        let length = 8192 * PAGE_SIZE;
        memory.map(0x100000, length, Permissions::RW).unwrap();
        memory.materialize_descriptors(0x100000, length as usize);
        let view = memory.task_memory().unwrap();
        let mut ranges = view.mm().hardware_mapping_ranges(original).unwrap();
        assert_eq!(ranges.next(), Some(0x100000..0x100000 + length));
        assert!(ranges.next().is_none());
        drop(ranges);
        assert_eq!(
            view.mm()
                .hardware_mapping_changes(original)
                .unwrap()
                .count(),
            8192
        );
        drop(view);
        memory.unmap(0x100000, length).unwrap();
        let view = memory.task_memory().unwrap();
        let ranges: Vec<_> = view
            .mm()
            .hardware_mapping_ranges(original)
            .unwrap()
            .collect();
        assert!(!ranges.is_empty());
        assert!(ranges
            .iter()
            .all(|range| range == &(0x100000..0x100000 + length)));
        assert_eq!(memory.resident_bytes(), 0);
    }

    #[test]
    fn pinned_bytes_follow_canonical_hardware_storage_and_keep_the_borrow_gate() {
        let mut memory = crate::Memory::default();
        memory
            .map(0x1000, PAGE_SIZE, crate::Permissions::RW)
            .unwrap();
        let pin = memory.pin_rw(0x1000, 16).unwrap();
        pin.write(0, b"before").unwrap();
        memory.prepare_hardware().unwrap();

        let view = memory.task_memory().unwrap();
        let storage = Arc::new(Storage {
            bytes: Box::new(UnsafeCell::new([0; PAGE_SIZE as usize])),
            borrows: AtomicUsize::new(0),
        });
        // SAFETY: cold export has no old hardware alias; pin accesses use the
        // same SharedPage region guards. The mock hardware is stopped here.
        unsafe {
            view.mm()
                .hosted_root()
                .resolve_hosted(
                    &view.fault(),
                    0x1000,
                    crate::Access::Write,
                    |bytes| {
                        if let Some(bytes) = bytes {
                            core::ptr::copy_nonoverlapping(
                                bytes.as_ptr(),
                                storage.pointer(),
                                bytes.len(),
                            );
                        }
                        Ok(storage.clone())
                    },
                    |_| unreachable!("unexpected import"),
                )
                .map(|grant| (grant.owner, grant.info))
                .unwrap();
        }
        assert_eq!(pin.read(0, 6).unwrap(), b"before");
        pin.write(0, b"native").unwrap();
        let mut out = [0; 6];
        crate::CpuMemory::read(&view, 0x1000, &mut out).unwrap();
        assert_eq!(out, *b"native");
        assert_eq!(storage.borrows.load(Ordering::Relaxed), 0);
        drop(view);
        memory.publish_joined().unwrap();
        memory.unmap(0x1000, PAGE_SIZE).unwrap();
        memory
            .map(0x1000, PAGE_SIZE, crate::Permissions::RW)
            .unwrap();
        memory.write(0x1000, b"new VA").unwrap();
        assert_eq!(pin.read(0, 6).unwrap(), b"native");
    }

    #[test]
    fn private_hardware_ram_is_canonical_without_per_page_fake_dirty_writes() {
        use crate::{Memory, Permissions};
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let original = memory.revision();

        let view = memory.task_memory().unwrap();
        let storage = Arc::new(Storage {
            bytes: Box::new(UnsafeCell::new([0; PAGE_SIZE as usize])),
            borrows: AtomicUsize::new(0),
        });
        unsafe {
            view.mm()
                .hosted_root()
                .resolve_hosted(
                    &view.fault(),
                    0x1000,
                    crate::Access::Write,
                    |_| Ok(storage.clone()),
                    |_| unreachable!("unexpected import"),
                )
                .map(|grant| (grant.owner, grant.info))
                .unwrap();
        }
        let token = view
            .mm()
            .hosted_root()
            .hardware_write_frame(0x1000)
            .unwrap();
        assert!(!token.needs_publication());
        // Stand in for a hardware store, not a software View write.
        unsafe {
            storage.pointer().cast::<u64>().write(713);
        }
        view.mm()
            .hosted_root()
            .publish_dirty(&token.clone())
            .unwrap();
        assert!(!token.needs_publication());
        drop(view);
        memory.publish_joined().unwrap();
        assert!(memory.revision() > original);
        assert_eq!(
            memory.read_array::<8>(0x1000).unwrap(),
            713u64.to_le_bytes()
        );
        let mut child = memory.clone();
        child.write_array(0x1000, 919u64.to_le_bytes()).unwrap();
        assert_eq!(
            memory.read_array::<8>(0x1000).unwrap(),
            713u64.to_le_bytes()
        );
        assert_eq!(child.read_array::<8>(0x1000).unwrap(), 919u64.to_le_bytes());
    }

    #[test]
    fn private_hardware_code_does_not_invent_joined_instruction_changes() {
        let mut memory = crate::Memory::default();
        memory
            .map(
                0x1000,
                crate::PAGE_SIZE,
                crate::Permissions {
                    read: true,
                    write: true,
                    execute: true,
                },
            )
            .unwrap();

        let mut view = memory.task_memory().unwrap();
        let storage = Arc::new(Storage {
            bytes: Box::new(UnsafeCell::new([0; PAGE_SIZE as usize])),
            borrows: AtomicUsize::new(0),
        });
        // SAFETY: no external actors; all execution Views use hardware mode.
        unsafe {
            view.mm()
                .hosted_root()
                .resolve_hosted(
                    &view.fault(),
                    0x1000,
                    crate::Access::Write,
                    |_| Ok(storage.clone()),
                    |_| unreachable!("unexpected import"),
                )
                .map(|grant| (grant.owner, grant.info))
                .unwrap();
        }
        let original = view.mm().hosted_root().page_info(0x1000).unwrap();
        let mapping = view.mm().hardware_generation();
        for _ in 0..8 {
            let token = view
                .mm()
                .hosted_root()
                .hardware_write_frame(0x1000)
                .unwrap();
            assert!(!token.needs_publication());
            view.mm()
                .hosted_root()
                .publish_dirty(&token.clone())
                .unwrap();
            drop(view);
            memory.publish_joined().unwrap();
            view = memory.task_memory().unwrap();
            assert_eq!(view.mm().hosted_root().page_info(0x1000).unwrap(), original);
            assert_eq!(view.mm().hardware_generation(), mapping);
        }
    }

    #[test]
    fn entering_hardware_mode_cannot_reuse_a_software_snapshot_token() {
        let mut memory = crate::Memory::default();
        memory
            .map(0x1000, PAGE_SIZE, crate::Permissions::RW)
            .unwrap();
        let mut registry = crate::parallel::Registry::default();
        let software = memory
            .parallel_view(&mut registry)
            .unwrap()
            .mm()
            .hardware_generation();
        registry.use_fastmem();
        memory.prepare_hardware().unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert_ne!(view.mm().hardware_generation(), software);
        assert!(view.mm().hardware_mapping_changes(software).is_none());
    }

    #[test]
    fn hardware_metadata_does_not_require_read_access_or_hide_code_changes() {
        use crate::{Access, CpuMemory, Memory, MemoryError, Permissions};
        let mut memory = Memory::default();
        memory
            .map(
                0x10000,
                crate::PAGE_SIZE,
                Permissions {
                    read: false,
                    write: false,
                    execute: true,
                },
            )
            .unwrap();

        let view = memory.task_memory().unwrap();
        assert!(
            view.mm()
                .hosted_root()
                .page_info(0x10000)
                .unwrap()
                .permissions
                .execute
        );
        assert!(matches!(
            view.check(0x10007, 1, Access::Read),
            Err(MemoryError::Permission {
                address: 0x10007,
                ..
            })
        ));
        let before = view
            .mm()
            .hosted_root()
            .page_info(0x10000)
            .unwrap()
            .instruction_revision;
        drop(view);
        memory
            .protect(
                0x10000,
                crate::PAGE_SIZE,
                Permissions {
                    read: true,
                    write: true,
                    execute: true,
                },
            )
            .unwrap();
        memory.write(0x10000, &[1]).unwrap();
        let view = memory.task_memory().unwrap();
        assert_ne!(
            view.mm()
                .hosted_root()
                .page_info(0x10000)
                .unwrap()
                .instruction_revision,
            before
        );
    }
    #[test]
    fn readiness_race_never_loses_or_replays_a_wakeup() {
        for _ in 0..128 {
            let wait = Arc::new(HardwareWait::default());
            let called = Arc::new(AtomicUsize::new(0));
            let peer = wait.clone();
            let thread = std::thread::spawn(move || {
                peer.fire();
                peer.fire();
            });
            let result = called.clone();
            wait.subscribe(move || {
                result.fetch_add(1, Ordering::Relaxed);
            });
            thread.join().unwrap();
            assert!(wait.ready());
            assert_eq!(called.load(Ordering::Relaxed), 1);
        }
    }
    pub(crate) fn anonymous_storage(
        bytes: Option<&[u8]>,
    ) -> Result<Arc<dyn HardwareStorage>, crate::MemoryError> {
        let mut page = [0; PAGE_SIZE as usize];
        if let Some(src) = bytes {
            page.copy_from_slice(src);
        }
        Ok(Arc::new(Storage {
            bytes: Box::new(UnsafeCell::new(page)),
            borrows: AtomicUsize::new(0),
        }))
    }

    pub(crate) fn explicit_resident(
        mm: &crate::Mm,
        address: u64,
        access: crate::Access,
    ) -> Result<crate::HardwareAdmission, crate::MemoryError> {
        let read = mm.read_root().ok().unwrap();
        let mut task = crate::HardwareFault::new(mm, None);
        task.actors = crate::hardware::HardwareActors::Verified;
        // SAFETY: the only CPU is stopped while installing this page.
        unsafe {
            read.resolve_fault(
                &task,
                address,
                access,
                anonymous_storage,
                |_| unreachable!(),
                |_| unreachable!(),
            )
        }
    }

    #[test]
    fn a_cold_immutable_store_uses_one_private_frame_without_a_join() {
        use crate::{Access, CpuMemory, Memory, Permissions};
        let base = 0x80000;
        for kernel_copy in [true, false] {
            let mut parent = Memory::default();
            parent.map(base, PAGE_SIZE, Permissions::RW).unwrap();
            parent.write_array(base, [13]).unwrap();
            let mut child = parent.try_fork().unwrap();
            let mut task = child.task_memory().unwrap();
            let report = child.memory_report();
            if kernel_copy {
                task.write_array(base, [44]).unwrap();
            } else {
                let writer = explicit_resident(task.mm(), base, Access::Write).unwrap();
                assert!(writer.info.writable);
                // SAFETY: only this simulated stopped CPU owns the writable page.
                unsafe {
                    *writer.owner.pointer() = 44;
                }
            }
            let same = explicit_resident(task.mm(), base, Access::Read).unwrap();
            assert_eq!(task.read_array::<1>(base), Ok([44]));
            assert!(!report.has_requested_reads());
            drop(task);
            child.publish_joined().unwrap();
            assert_eq!(child.read_array::<1>(base), Ok([44]));
            assert_eq!(parent.read_array::<1>(base), Ok([13]));
            child.prepare_hardware().unwrap();
            let retained = explicit_resident(&child.owner.mm, base, Access::Read).unwrap();
            assert!(Arc::ptr_eq(&same.owner, &retained.owner));
        }
    }

    #[test]
    fn immutable_fork_faults_share_only_the_exact_origin_and_join_the_first_write() {
        use crate::{Access, HardwareFault, Memory, MemoryError, Permissions};
        let base = 0x4_0000_0000;
        let mut parent = Memory::unprojected(1 << 25);
        parent.map(base, PAGE_SIZE, Permissions::RW).unwrap();
        parent.materialize_descriptors(base, 1);
        parent.write(base, &[17]).unwrap();
        let slot = *parent.owner.pages.get(&base).unwrap();
        assert!(parent.owner.frames[slot]
            .as_ref()
            .unwrap()
            .bytes
            .shared()
            .is_none());
        let mut child = parent.try_fork().unwrap();
        child.memory_report().bind_read_waker(Arc::new(|_| {}));
        child.prepare_hardware().unwrap();
        assert!(child.owner.software_cache.is_none());
        let mm = child.owner.mm.clone();
        let origin = &child.owner.frames[slot].as_ref().unwrap().bytes;
        let charge = &child.owner.frames[slot].as_ref().unwrap().charge;
        assert!(charge.frozen_page(origin).is_none());
        let read = mm.read_root().ok().unwrap();
        let mut extra = [None];
        // SAFETY: no CPU runs or observes the simulated leaf.
        unsafe {
            assert_eq!(
                read.resolve_resident_prefix(base, Access::Read, &mut extra),
                0
            );
            assert_eq!(
                read.resolve_fault(
                    &HardwareFault::new(&mm, None),
                    base + 7,
                    Access::Read,
                    |_| Err(MemoryError::Limit),
                    |_| unreachable!(),
                    |_| unreachable!()
                )
                .err(),
                Some(MemoryError::Limit)
            );
        }
        assert!(charge.frozen_page(origin).is_none());
        drop(read);
        let original = explicit_resident(&mm, base + 3, Access::Read).unwrap();
        assert!(!original.info.writable && original.write.is_none());
        assert!(charge.frozen_page(origin).is_some());
        let again = explicit_resident(&mm, base + 9, Access::Read).unwrap();
        assert!(Arc::ptr_eq(&original.owner, &again.owner));
        let Err(MemoryError::Pending(wait)) = explicit_resident(&mm, base + 13, Access::Write)
        else {
            panic!("an immutable reader must rejoin before the first store")
        };
        assert_eq!(wait.address, base + 13);
        assert!(child.activate_proc_reads() && wait.wait.ready());
        child.prepare_hardware().unwrap();
        let own = explicit_resident(&mm, base, Access::Write).unwrap();
        assert!(own.info.writable && !Arc::ptr_eq(&original.owner, &own.owner));
        // SAFETY: stopped cpu, no other accesses to either retained owner.
        unsafe {
            assert_eq!(*own.owner.pointer(), 17);
            *own.owner.pointer() = 18;
            assert_eq!(*original.owner.pointer(), 17);
        }
        assert_eq!(parent.read_array::<1>(base).unwrap(), [17]);
        assert_eq!(child.read_array::<1>(base).unwrap(), [18]);
    }

    #[test]
    fn original_instruction_fetch_covers_both_words_and_execute_only_permissions() {
        use crate::{Access, HardwareFault, Memory, MemoryError, Permissions};
        let start = 0x8_1234_0000;
        let boundary = start + PAGE_SIZE;
        let exec = Permissions {
            execute: true,
            ..Permissions::NONE
        };
        let mut memory = Memory::unprojected(1 << 24);
        memory.map(start, PAGE_SIZE * 2, Permissions::RW).unwrap();
        memory.materialize_descriptors(start, (2 * PAGE_SIZE) as usize);
        memory
            .write(boundary - 4, &[1, 2, 3, 4, 5, 6, 7, 8])
            .unwrap();
        memory.protect(start, PAGE_SIZE, exec).unwrap();
        memory.protect(boundary, PAGE_SIZE, Permissions::R).unwrap();
        memory.prepare_hardware().unwrap();
        let mm = memory.owner.mm.clone();
        let task = HardwareFault::new(&mm, None);
        let root = mm.read_root().ok().unwrap();
        assert_eq!(root.fetch_instruction(&task, boundary - 4), Ok(0x04030201));
        assert_eq!(
            root.fetch_instruction(&task, boundary - 3),
            Err(MemoryError::Alignment(boundary - 3))
        );
        assert_eq!(
            root.fetch_instruction(&task, boundary),
            Err(MemoryError::Permission {
                address: boundary,
                access: Access::Execute,
            })
        );
        drop(root);
        assert_eq!(
            explicit_resident(&mm, start, Access::Read).err(),
            Some(MemoryError::Permission {
                address: start,
                access: Access::Read,
            })
        );
        memory.protect(boundary, PAGE_SIZE, exec).unwrap();
        memory.prepare_hardware().unwrap();
        let root = mm.read_root().ok().unwrap();
        assert_eq!(root.fetch_instruction(&task, boundary - 4), Ok(0x04030201));
        assert_eq!(root.fetch_instruction(&task, boundary), Ok(0x08070605));
        assert!(memory.owner.software_cache.is_none());
    }

    #[test]
    fn simultaneous_frozen_exports_use_one_winner_and_release_it_after_withdrawal() {
        use crate::{Access, HardwareFault, Memory, Permissions};
        let base = 0x9_0000_0000;
        let mut parent = Memory::unprojected(1 << 24);
        parent.map(base, PAGE_SIZE, Permissions::RW).unwrap();
        parent.materialize_descriptors(base, 1);
        parent.write(base, &[23, 20, 10, 9]).unwrap();
        parent
            .protect(
                base,
                PAGE_SIZE,
                Permissions {
                    execute: true,
                    ..Permissions::RW
                },
            )
            .unwrap();
        let mut child = parent.try_fork().unwrap();
        child.prepare_hardware().unwrap();
        let mm = child.owner.mm.clone();
        let slot = *child.owner.pages.get(&base).unwrap();
        let page = child.owner.frames[slot].as_ref().unwrap();
        let task = HardwareFault::new(&mm, None);
        let root = mm.read_root().ok().unwrap();
        assert_eq!(root.fetch_instruction(&task, base), Ok(0x090a1417));
        assert!(page.charge.frozen_page(&page.bytes).is_none());
        drop(root);
        let barrier = std::sync::Barrier::new(6);
        let workers = std::thread::scope(|s| {
            let handles: Vec<_> = (0..6)
                .map(|_| {
                    s.spawn(|| {
                        let root = mm.read_root().ok().unwrap();
                        // SAFETY: matching readers race only at allocation; no
                        // CPU has installed a leaf or written the source.
                        unsafe {
                            root.resolve_fault(
                                &HardwareFault::new(&mm, None),
                                base,
                                Access::Execute,
                                |bytes| {
                                    barrier.wait();
                                    anonymous_storage(bytes)
                                },
                                |_| unreachable!(),
                                |_| unreachable!(),
                            )
                        }
                        .unwrap()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        let first = &workers[0].owner;
        assert!(workers
            .iter()
            .all(|w| Arc::ptr_eq(first, &w.owner) && !w.info.writable));
        let weak = Arc::downgrade(first);
        drop(workers);
        assert!(weak.upgrade().is_some());
        child.unmap(base, PAGE_SIZE).unwrap();
        child.prepare_hardware().unwrap();
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn fault_permit_rejects_another_mm_and_checks_original_permissions_after_reuse() {
        use crate::{Access, HardwareFault, Memory, MemoryError, Permissions};
        let base = 0x8_0000_0000;
        let mut memory = Memory::unprojected(1 << 26);
        memory.map(base, PAGE_SIZE, Permissions::RW).unwrap();
        memory.prepare_hardware().unwrap();
        let mm = memory.owner.mm.clone();
        let other = memory.try_fork().unwrap();
        let root = mm.read_root().ok().unwrap();
        // SAFETY: a mismatched context never receives any storage.
        assert_eq!(
            unsafe {
                root.resolve_fault(
                    &HardwareFault::new(&other.owner.mm, None),
                    base,
                    Access::Read,
                    |_| unreachable!(),
                    |_| unreachable!(),
                    |_| unreachable!(),
                )
            }
            .err(),
            Some(MemoryError::InvalidRange)
        );
        drop(root);
        let old = explicit_resident(&mm, base + 15, Access::Read).unwrap();
        memory.unmap(base, PAGE_SIZE).unwrap();
        memory.prepare_hardware().unwrap();
        assert_eq!(
            explicit_resident(&mm, base + 7, Access::Read).err(),
            Some(MemoryError::Unmapped(base + 7))
        );
        memory
            .map_shared_anonymous(base, PAGE_SIZE, Permissions::R, false)
            .unwrap();
        memory.prepare_hardware().unwrap();
        assert_eq!(
            explicit_resident(&mm, base + 5, Access::Write).err(),
            Some(MemoryError::Permission {
                address: base + 5,
                access: Access::Write
            })
        );
        let now = explicit_resident(&mm, base + 9, Access::Read).unwrap();
        assert!(!now.info.writable && !Arc::ptr_eq(&old.owner, &now.owner));
        assert!(memory.owner.software_cache.is_none());
    }

    #[test]
    fn independent_fork_storage_still_pays_for_write_without_a_second_cow_wait() {
        use crate::{Access, CpuMemory, Memory, MemoryError, Permissions};
        for retained in [false, true] {
            let base = 0x40000;
            let target = Arc::new(crate::CgroupMemoryTarget::default());
            let _scope = target.scope();
            let paid = crate::MemoryCgroup::new(None);
            let writer = crate::MemoryCgroup::new(None);
            writer.set_limit(0);
            target.set(Some(paid));
            let mut parent = Memory::default();
            parent.map(base, PAGE_SIZE, Permissions::RW).unwrap();

            let mut initial = parent.task_memory().unwrap();
            initial.write_array(base, [31]).unwrap();
            let mut initial = Some(initial);
            if !retained {
                drop(initial.take());
                parent.publish_joined().unwrap();
            }
            let child = parent.try_fork().unwrap();
            drop(initial);
            parent.publish_joined().unwrap();
            let report = parent.memory_report();
            report.bind_read_waker(Arc::new(|_| {}));
            target.set(Some(writer.clone()));
            let view = parent.task_memory().unwrap();
            // SAFETY: there is one stopped CPU and no installed PTE. The
            // child has its own storage even though the charge is shared.
            let store = || unsafe {
                view.mm().hosted_root().resolve_fault(
                    &view.guest_fault(),
                    base,
                    Access::Write,
                    anonymous_storage,
                    |_| unreachable!(),
                    |_| {},
                )
            };
            assert_eq!(store().err(), Some(MemoryError::Limit));
            assert_eq!(writer.current(), 0);
            writer.set_limit(PAGE_SIZE as usize);
            let grant = store().unwrap();
            assert!(grant.info.writable && !report.has_requested_reads());
            assert_eq!(writer.current(), PAGE_SIZE as usize);
            // SAFETY: sole simulated CPU, no other outstanding byte loans.
            unsafe {
                grant.owner.pointer().write(39);
            }
            assert_eq!(child.read_array::<1>(base).unwrap(), [31]);
            assert_eq!(view.read_array::<1>(base).unwrap(), [39]);
        }
    }

    #[test]
    fn last_private_page_waits_for_a_complete_hardware_cohort_before_upgrading() {
        use crate::{Access, CpuMemory, Memory, MemoryError, Permissions};
        let base = 0x40000;
        let mut parent = Memory::default();
        parent.map(base, PAGE_SIZE, Permissions::RW).unwrap();

        let mut original = parent.task_memory().unwrap();
        original.write_array(base, [19]).unwrap();
        drop(original);
        parent.publish_joined().unwrap();
        let sibling = parent.try_fork().unwrap();
        let report = parent.memory_report();
        report.bind_read_waker(Arc::new(|_| {}));
        let view = parent.task_memory().unwrap();
        let reader = view.clone();
        drop(sibling);
        let fault = || {
            // SAFETY: this stopped cohort may grant no new writable leaf
            // while another, unregistered actor holds a guarded read.
            let Err(MemoryError::Pending(fault)) = (unsafe {
                view.mm()
                    .read_root()
                    .map(|read| {
                        read.resolve_fault(
                            &view.fault(),
                            base,
                            Access::Write,
                            anonymous_storage,
                            |_| unreachable!(),
                            |_| unreachable!(),
                        )
                    })
                    .ok()
                    .unwrap()
            }) else {
                panic!("unverified last owner must join")
            };
            fault.wait
        };
        let first = fault();
        assert!(!reader.mm().hosted_root().page_info(base).unwrap().writable);
        assert!(Arc::ptr_eq(&first, &fault()));
        drop((reader, view));
        parent.publish_joined().unwrap();
        assert!(parent.activate_proc_reads() && first.ready());
        let next = parent.task_memory().unwrap();
        assert_eq!(next.read_array::<1>(base).unwrap(), [19]);
        assert!(next.mm().hosted_root().page_info(base).unwrap().writable);
    }

    #[test]
    fn unprojected_fork_wait_revalidates_the_original_binding_on_resume() {
        use crate::{
            anonymous::FaultPage, hardware::HardwareActors, Access, Memory, MemoryError,
            Permissions,
        };
        let base = 0x3_0000_0000;
        let mut parent = Memory::unprojected(1 << 25);
        parent.map(base, PAGE_SIZE * 256, Permissions::RW).unwrap();
        for i in 0..4 {
            let pin = parent.pin_rw(base + i * PAGE_SIZE, 1).unwrap();
            pin.write(0, &[13 + i as u8]).unwrap();
        }
        parent.prepare_hardware().unwrap();
        let mut child = parent.try_fork().unwrap();
        let report = child.memory_report();
        report.bind_read_waker(Arc::new(|_| {}));
        child.prepare_hardware().unwrap();
        let mm = child.owner.mm.clone();
        let fault = |addr| {
            let read = mm.read_root().ok().unwrap();
            let Some(FaultPage::Explicit(slot, index)) =
                read.fault_page(addr, Some(Access::Write)).unwrap()
            else {
                unreachable!()
            };
            let page = index
                .fault_slot(&mm, slot, addr, Some(Access::Write))
                .unwrap()
                .unwrap();
            // SAFETY: No installed leaf. An unverified actor cannot copy
            // while a dormant translation may still name the source.
            let Err(MemoryError::Pending(fault)) = (unsafe {
                read.admit_resident(
                    page,
                    addr,
                    Access::Write,
                    HardwareActors::Unverified,
                    |_| unreachable!(),
                    |_| unreachable!(),
                    |_| unreachable!(),
                )
            }) else {
                panic!("expected a joined request")
            };
            assert_eq!(fault.address, addr);
            fault.wait
        };
        let first = fault(base + 3);
        assert!(Arc::ptr_eq(&first, &fault(base + 11)));
        let protected = fault(base + PAGE_SIZE);
        let replaced = fault(base + PAGE_SIZE * 2);
        drop(fault(base + PAGE_SIZE * 3));
        child
            .protect(base + PAGE_SIZE, PAGE_SIZE, Permissions::R)
            .unwrap();
        child
            .map_fixed(base + 2 * PAGE_SIZE, PAGE_SIZE, Permissions::RW)
            .unwrap();
        let pin = child.pin_rw(base + 2 * PAGE_SIZE, 1).unwrap();
        pin.write(0, &[99]).unwrap();
        assert!(child.activate_proc_reads());
        assert!(first.ready() && protected.ready() && replaced.ready());
        child.prepare_hardware().unwrap();
        assert_eq!(
            explicit_resident(&mm, base + PAGE_SIZE, Access::Write).err(),
            Some(MemoryError::Permission {
                address: base + PAGE_SIZE,
                access: Access::Write
            })
        );
        let own = explicit_resident(&mm, base, Access::Write).unwrap();
        let replacement = explicit_resident(&mm, base + PAGE_SIZE * 2, Access::Read).unwrap();
        // SAFETY: only this stopped CPU observes the admitted storage.
        unsafe {
            assert_eq!(own.owner.pointer().read(), 13);
            own.owner.pointer().write(66);
            assert_eq!(replacement.owner.pointer().read(), 99);
        }
        assert_eq!(parent.read_array::<1>(base).unwrap(), [13]);
        assert_eq!(child.read_array::<1>(base).unwrap(), [66]);
        assert!(child.owner.software_cache.is_none());
        drop(parent);
        let cancelled = explicit_resident(&mm, base + 3 * PAGE_SIZE, Access::Read).unwrap();
        assert!(!cancelled.info.writable);
        let retry = fault(base + 3 * PAGE_SIZE);
        assert!(!retry.ready());
        assert!(child.activate_proc_reads() && retry.ready());
        child.prepare_hardware().unwrap();
        let last = explicit_resident(&mm, base + 3 * PAGE_SIZE, Access::Write).unwrap();
        assert!(last.info.writable && Arc::ptr_eq(&last.owner, &cancelled.owner));
    }

    #[test]
    fn original_explicit_cow_retries_splits_and_forks_again_without_a_projection() {
        use crate::{
            anonymous::FaultPage, hardware::HardwareActors, Access, Memory, MemoryError,
            Permissions,
        };
        let base = 0x2_0000_0000;
        let mut parent = Memory::unprojected(1 << 24);
        parent.map(base, PAGE_SIZE * 256, Permissions::RW).unwrap();
        let pin = parent.pin_rw(base, 1).unwrap();
        pin.write(0, &[11]).unwrap();
        drop(pin);
        parent.prepare_hardware().unwrap();
        let old = explicit_resident(&parent.owner.mm, base, Access::Read).unwrap();
        let mut child = parent.try_fork().unwrap();
        child.prepare_hardware().unwrap();
        let mm = child.owner.mm.clone();
        let original = explicit_resident(&mm, base, Access::Read).unwrap();
        assert!(!original.info.writable && Arc::ptr_eq(&old.owner, &original.owner));
        let split = |fail: bool| {
            let read = mm.read_root().ok().unwrap();
            let Some(FaultPage::Explicit(slot, index)) =
                read.fault_page(base, Some(Access::Write)).unwrap()
            else {
                unreachable!()
            };
            let page = index
                .fault_slot(&mm, slot, base, Some(Access::Write))
                .unwrap()
                .unwrap();
            let mut count = 0;
            // SAFETY: the single simulated CPU owns all translations of
            // this mm. No pointer survives the synchronous invalidation.
            let result = unsafe {
                read.admit_resident(
                    page,
                    base,
                    Access::Write,
                    HardwareActors::Verified,
                    |src| {
                        if fail {
                            Err(MemoryError::Limit)
                        } else {
                            anonymous_storage(src)
                        }
                    },
                    |_| unreachable!(),
                    |at| {
                        assert_eq!(at, base);
                        count += 1;
                    },
                )
            };
            assert_eq!(count, usize::from(!fail));
            result
        };
        assert_eq!(split(true).err(), Some(MemoryError::Limit));
        assert!(!child.has_uncommitted());
        let grant = split(false).unwrap();
        assert!(!Arc::ptr_eq(&old.owner, &grant.owner));
        // SAFETY: exclusive hardware store, no active byte borrows.
        unsafe {
            grant.owner.pointer().write(77);
        }
        assert_eq!(parent.read_array::<1>(base).unwrap(), [11]);
        drop(parent);
        let read = explicit_resident(&mm, base, Access::Read).unwrap();
        assert!(Arc::ptr_eq(&grant.owner, &read.owner));
        child.publish_writes(false).unwrap();
        assert_eq!(child.read_array::<1>(base).unwrap(), [77]);
        let mut grandchild = child.try_fork().unwrap();
        grandchild.prepare_hardware().unwrap();
        drop(child);
        let last = explicit_resident(&grandchild.owner.mm, base, Access::Write).unwrap();
        assert!(last.info.writable && Arc::ptr_eq(&grant.owner, &last.owner));
        assert!(
            grandchild.owner.task_users.get().is_none()
                && grandchild.owner.software_cache.is_none()
        );
    }

    #[test]
    fn original_shared_fault_handles_aliases_retry_and_reuse_without_a_registry() {
        use crate::{Access, Memory, MemoryError, Permissions};
        let mut m = Memory::unprojected(1 << 24);
        let provider = PublishedPage::new();
        let ro = PAGE_SIZE;
        let rw = ro + PAGE_SIZE * 93;
        m.map_backed(ro, vec![provider.clone()], true, Permissions::R, false)
            .unwrap();
        m.map_backed(rw, vec![provider.clone()], true, Permissions::RW, false)
            .unwrap();
        m.prepare_hardware().unwrap();
        let mm = m.owner.mm.clone();
        let read = explicit_resident(&mm, ro, Access::Read).unwrap();
        let second = explicit_resident(&mm, rw, Access::Read).unwrap();
        assert!(Arc::ptr_eq(&read.owner, &second.owner));
        assert!(!read.info.writable && !second.info.writable && second.write.is_none());
        assert_eq!(provider.grants.load(Ordering::Relaxed), 0);
        assert_eq!(
            explicit_resident(&mm, ro + 39, Access::Write).err(),
            Some(MemoryError::Permission {
                address: ro + 39,
                access: Access::Write
            })
        );
        let grant = explicit_resident(&mm, rw + 39, Access::Write).unwrap();
        assert!(grant.info.writable && Arc::ptr_eq(&read.owner, &grant.owner));
        assert_eq!(provider.grants.load(Ordering::Relaxed), 1);
        let token = grant.write.unwrap();
        assert!(token.writers().is_some());
        // SAFETY: the sole simulated hardware writer holds the allocation.
        unsafe {
            grant.owner.pointer().add(39).write(57);
        }
        provider.fail.store(true, Ordering::Relaxed);
        assert_eq!(m.publish_writes(false), Err(MemoryError::BackingIo(5)));
        assert!(m.has_uncommitted());
        m.publish_writes(false).unwrap();
        assert_eq!(provider.published.load(Ordering::Relaxed), 1);
        assert_eq!(provider.bytes.lock(39, 1).read(39, 1), &[57]);
        assert!(!m.has_uncommitted());
        let again = explicit_resident(&mm, rw, Access::Write).unwrap();
        assert!(Arc::ptr_eq(&read.owner, &again.owner));
        m.publish_writes(false).unwrap();
        assert_eq!(provider.published.load(Ordering::Relaxed), 2);
        drop((again, read, second, grant.owner));
        m.unmap(rw, PAGE_SIZE).unwrap();
        m.map_backed(rw, vec![provider.clone()], true, Permissions::RW, false)
            .unwrap();
        m.prepare_hardware().unwrap();
        let replacement = explicit_resident(&mm, rw, Access::Write)
            .unwrap()
            .write
            .unwrap();
        assert_eq!(replacement.root, token.root);
        assert_eq!(replacement.storage, token.storage);
        assert_eq!(token.validate(&mm), Err(MemoryError::InvalidRange));
        replacement.validate(&mm).unwrap();
        m.publish_writes(false).unwrap();
        assert_eq!(provider.published.load(Ordering::Relaxed), 3);
        assert!(
            m.owner.task_users.get().is_none()
                && m.owner.software_cache.is_none()
                && m.owner.mmu.is_none()
        );
        drop(m);
        assert_eq!(replacement.validate(&mm), Err(MemoryError::InvalidRange));
    }

    #[test]
    fn sparse_executable_observation_ends_with_the_last_reader() {
        use crate::{CpuMemory, Memory, Permissions};
        let mut m = Memory::unprojected(1 << 25);
        let base = 0x40000;
        m.map(
            base,
            128 * PAGE_SIZE,
            Permissions {
                execute: true,
                ..Permissions::RW
            },
        )
        .unwrap();

        let mut task = m.task_memory().unwrap();
        let before = task.mm().ic_epoch.load(Ordering::Relaxed);
        task.write_array(base, [0]).unwrap();
        assert_ne!(task.mm().ic_epoch.load(Ordering::Relaxed), before);
        drop(task);
        m.publish_joined().unwrap();
        assert!(!m.has_software_translations());
        // A subsequent software reader needs an observer while its
        // translation is live and must release it at teardown.
        let mut registry = crate::parallel::Registry::default();
        let view = m.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<1>(base).unwrap(), [0]);
        let store = m
            .owner
            .anonymous
            .containing(base)
            .unwrap()
            .1
            .template
            .store
            .clone();
        let page = store
            .lookup(base)
            .unwrap()
            .with_anonymous(|bytes, _| bytes.clone());
        assert!(page.observed_code());
        drop(view);
        drop(m);

        assert!(!page.observed_code());
    }

    #[test]
    fn original_writers_honor_a_live_software_code_alias_and_release_it() {
        use crate::{Access, Memory, Permissions};
        let page = PublishedPage::new();
        let mut m = Memory::unprojected(1 << 24);
        m.map_backed(PAGE_SIZE, vec![page.clone()], true, Permissions::RW, false)
            .unwrap();
        m.prepare_hardware().unwrap();
        let mm = m.owner.mm.clone();
        let mut software = Memory::default();
        software
            .map_backed(
                2 * PAGE_SIZE,
                vec![page.clone()],
                true,
                Permissions {
                    execute: true,
                    ..Permissions::R
                },
                false,
            )
            .unwrap();
        let mut registry = Default::default();
        let observer = software.parallel_view(&mut registry).unwrap();
        assert!(page.bytes.observed_code());
        drop(software);
        let before = page.bytes.revision();
        let first = explicit_resident(&mm, PAGE_SIZE, Access::Write).unwrap();
        assert!(first.write.as_ref().unwrap().writers().is_none());
        assert_ne!(before, page.bytes.revision());
        drop(first);
        m.publish_writes(false).unwrap();
        drop(observer);
        assert!(!page.bytes.observed_code());
        let second = explicit_resident(&mm, PAGE_SIZE, Access::Write).unwrap();
        assert!(second.write.as_ref().unwrap().writers().is_some());
        m.publish_writes(false).unwrap();
    }

    #[test]
    fn pin_and_explicit_fault_use_the_original_slot_through_replacement_and_exit() {
        use crate::{
            anonymous::FaultPage, hardware::HardwareActors, Access, Memory, MemoryError,
            Permissions,
        };
        let base = 1 << 36;
        let mut m = Memory::unprojected(1 << 24);
        m.map(base, 1 << 25, Permissions::RW).unwrap();
        let pin = m.pin_rw(base, 1).unwrap();
        pin.write(0, &[11]).unwrap();
        m.prepare_hardware().unwrap();
        let mm = m.owner.mm.clone();
        let old = mm.mappings.load().unwrap();
        let slot = old.pages[&base];
        let grant = {
            let read = mm.read_root().ok().unwrap();
            let Some(FaultPage::Explicit(n, root)) =
                read.fault_page(base, Some(Access::Write)).unwrap()
            else {
                unreachable!()
            };
            let page = root.private_slot(n, base).unwrap().unwrap();
            assert_eq!(page.slot(), slot);
            assert_eq!(
                Arc::strong_count(&m.owner.frames[n].as_ref().unwrap().bytes),
                1
            );
            // SAFETY: the pin uses the same byte gate as this sole installer.
            unsafe {
                read.admit_resident(
                    page,
                    base,
                    Access::Write,
                    HardwareActors::Verified,
                    anonymous_storage,
                    |_| unreachable!(),
                    |_| unreachable!(),
                )
            }
            .unwrap()
        };
        assert_eq!(grant.write.as_ref().unwrap().root, slot);
        // SAFETY: the only CPU is stopped and the pin has no live borrow.
        unsafe {
            assert_eq!(grant.owner.pointer().read(), 11);
            grant.owner.pointer().write(28);
        }
        assert_eq!(pin.read(0, 1).unwrap(), [28]);
        assert!(
            m.owner.task_users.get().is_none()
                && m.owner.software_cache.is_none()
                && m.owner.mmu.is_none()
        );
        let previous = Arc::downgrade(&grant.owner);
        drop(grant);
        m.unmap(base, PAGE_SIZE).unwrap();
        assert!(matches!(
            old.private_slot(slot, base),
            Err(MemoryError::InvalidRange)
        ));
        m.map(base, PAGE_SIZE, Permissions::RW).unwrap();
        let replacement = m.pin_rw(base, 1).unwrap();
        replacement.write(0, &[53]).unwrap();
        m.prepare_hardware().unwrap();
        let live = mm.mappings.load().unwrap();
        assert_eq!(live.pages[&base], slot);
        assert!(matches!(
            old.private_slot(slot, base),
            Err(MemoryError::InvalidRange)
        ));
        assert!(previous.upgrade().is_some());
        assert_eq!(pin.read(0, 1).unwrap(), [28]);
        drop(pin);
        assert!(previous.upgrade().is_none());
        assert_eq!(m.read_array::<1>(base).unwrap(), [53]);
        drop((replacement, m));
        assert!(matches!(
            live.private_slot(slot, base),
            Err(MemoryError::InvalidRange)
        ));
    }

    #[test]
    fn original_root_installs_one_anonymous_owner_without_an_execution_projection() {
        use crate::{
            anonymous::FaultPage, hardware::HardwareActors, Access, Memory, MemoryError,
            Permissions,
        };
        use std::sync::Barrier;
        let base = crate::ADDRESS_LIMIT - (1 << 30);
        let mut m = Memory::unprojected((2 * PAGE_SIZE) as usize);
        m.map(base, 1 << 30, Permissions::RW).unwrap();
        m.prepare_hardware().unwrap();
        let mm = m.owner.mm.clone();
        let faults = AtomicUsize::new(0);
        let gate = Barrier::new(20);
        let leases: Vec<_> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..20)
                .map(|i| {
                    let (mm, gate, faults) = (&mm, &gate, &faults);
                    scope.spawn(move || {
                        let address = base + i;
                        let read = mm.read_root().ok().unwrap();
                        gate.wait();
                        let Some(FaultPage::Sparse(page)) =
                            read.fault_page(address, Some(Access::Write)).unwrap()
                        else {
                            panic!("no anonymous owner");
                        };
                        // SAFETY: all installers share the original byte guard.
                        // The mock hardware does not run until all actors join.
                        unsafe {
                            read.admit_resident(
                                page,
                                address,
                                Access::Write,
                                HardwareActors::Verified,
                                |bytes| {
                                    faults.fetch_add(1, Ordering::Relaxed);
                                    anonymous_storage(bytes)
                                },
                                |_| unreachable!(),
                                |_| unreachable!(),
                            )
                        }
                        .unwrap()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(faults.load(Ordering::Relaxed), 1);
        assert_eq!(m.resident_bytes(), PAGE_SIZE as usize);
        for grant in &leases {
            assert!(Arc::ptr_eq(&grant.owner, &leases[0].owner));
            assert_eq!(grant.info, leases[0].info);
            assert!(grant.info.writable && grant.write.is_some());
        }
        let old = Arc::downgrade(&leases[0].owner);
        drop(leases);
        let second = base + PAGE_SIZE;
        for fail in [true, false] {
            let read = mm.read_root().ok().unwrap();
            let Some(FaultPage::Sparse(page)) =
                read.fault_page(second, Some(Access::Read)).unwrap()
            else {
                unreachable!()
            };
            // SAFETY: one stopped actor. Failure returns no physical handle.
            let result = unsafe {
                read.admit_resident(
                    page,
                    second,
                    Access::Read,
                    HardwareActors::Verified,
                    |bytes| {
                        if fail {
                            Err(MemoryError::BackingIo(12))
                        } else {
                            anonymous_storage(bytes)
                        }
                    },
                    |_| unreachable!(),
                    |_| unreachable!(),
                )
            };
            assert_eq!(result.err(), fail.then_some(MemoryError::BackingIo(12)));
            assert_eq!(m.resident_bytes(), (2 * PAGE_SIZE) as usize);
        }
        assert!(m.owner.pages.is_empty());
        assert!(m.owner.task_users.get().is_none());
        assert!(m.owner.mmu.is_none() && m.owner.software_cache.is_none());
        assert!(old.upgrade().is_some());
        m.unmap(base, 1 << 30).unwrap();
        m.prepare_hardware().unwrap();
        assert!(old.upgrade().is_none());
        assert_eq!(m.resident_bytes(), 0);
        assert!(mm
            .read_root()
            .ok()
            .unwrap()
            .fault_page(base, Some(Access::Read))
            .unwrap()
            .is_none());
        drop(m);
        assert!(mm.mappings.load().is_none());
    }

    #[test]
    fn anonymous_fork_split_preserves_the_last_reader_without_an_execution_projection() {
        use crate::{
            anonymous::FaultPage, hardware::HardwareActors, Access, Memory, MemoryError,
            Permissions,
        };
        let mut parent = Memory::unprojected(1 << 24);
        let base = 1 << 35;
        parent.map(base, 1 << 26, Permissions::RW).unwrap();
        parent.prepare_hardware().unwrap();
        {
            let read = parent.owner.mm.read_root().ok().unwrap();
            let Some(FaultPage::Sparse(page)) = read.fault_page(base, Some(Access::Write)).unwrap()
            else {
                unreachable!()
            };
            // SAFETY: no other user. The write simulates the parent's CPU.
            unsafe {
                let lease = read
                    .admit_resident(
                        page,
                        base,
                        Access::Write,
                        HardwareActors::Verified,
                        anonymous_storage,
                        |_| unreachable!(),
                        |_| unreachable!(),
                    )
                    .unwrap();
                lease.owner.pointer().write(17);
            }
        }
        let mut child = parent.try_fork().unwrap();
        child.prepare_hardware().unwrap();
        let mut recalled = None;
        for fail in [true, false] {
            let read = child.owner.mm.read_root().ok().unwrap();
            let Some(FaultPage::Sparse(page)) = read.fault_page(base, Some(Access::Write)).unwrap()
            else {
                unreachable!()
            };
            assert!(page.fork_shared && page.can_split);
            let original = page.bytes.identity;
            // SAFETY: the original is stable and the single mock CPU is
            // stopped through withdrawal of the inherited translation.
            let result = unsafe {
                read.admit_resident(
                    page,
                    base,
                    Access::Write,
                    HardwareActors::Verified,
                    |bytes| {
                        if fail {
                            Err(MemoryError::BackingIo(12))
                        } else {
                            anonymous_storage(bytes)
                        }
                    },
                    |_| unreachable!(),
                    |at| {
                        assert_eq!(
                            parent
                                .owner
                                .anonymous
                                .containing(at)
                                .unwrap()
                                .1
                                .template
                                .store
                                .lookup(at)
                                .unwrap()
                                .owner_count(),
                            2
                        );
                        recalled = Some(at);
                    },
                )
            };
            if fail {
                assert_eq!(result.err(), Some(MemoryError::BackingIo(12)));
                assert!(recalled.is_none());
            } else {
                let grant = result.unwrap();
                assert_eq!(recalled, Some(base));
                assert!(grant.info.writable);
                assert_ne!(grant.info.storage_id, original);
                // SAFETY: private stopped CPU, no borrowers.
                unsafe {
                    assert_eq!(grant.owner.pointer().read(), 17);
                    grant.owner.pointer().write(42);
                }
            }
        }
        assert!(parent.owner.software_cache.is_none() && child.owner.software_cache.is_none());
        assert_eq!(parent.read_array::<1>(base).unwrap(), [17]);
        assert_eq!(child.read_array::<1>(base).unwrap(), [42]);
    }

    #[test]
    fn competing_sparse_faults_share_storage_and_leave_failed_neighbors_cold() {
        use crate::{Access, Memory, MemoryError, Permissions};
        use std::sync::Barrier;
        const BASE: u64 = 0x8000_0000;
        let mut mm = Memory::new(PAGE_SIZE as usize);
        mm.map(BASE, 512 * PAGE_SIZE, Permissions::RX).unwrap();
        mm.prepare_hardware().unwrap();

        let main = mm.task_memory().unwrap();
        let actors = 4;
        let enter = Arc::new(Barrier::new(actors));
        let allocations = Arc::new(AtomicUsize::new(0));
        let workers: Vec<_> = (0..actors)
            .map(|i| {
                let peer = main.clone();
                let enter = enter.clone();
                let allocations = allocations.clone();
                std::thread::spawn(move || {
                    enter.wait();
                    // SAFETY: actors share the mapping reader and the same
                    // guarded page exporter. No mapping runs before joining.
                    peer.mm()
                        .with_hosted_root(|root| unsafe {
                            root.resolve_hosted(
                                &peer.fault(),
                                BASE + i as u64,
                                Access::Execute,
                                |_| {
                                    allocations.fetch_add(1, Ordering::Relaxed);
                                    Ok(Arc::new(Storage {
                                        bytes: Box::new(UnsafeCell::new([0; PAGE_SIZE as usize])),
                                        borrows: AtomicUsize::new(0),
                                    }))
                                },
                                |_| panic!("anonymous import"),
                            )
                        })
                        .unwrap()
                })
            })
            .collect();
        let leases: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        assert_eq!(allocations.load(Ordering::Relaxed), 1);
        let info = main.mm().hosted_root().page_info(BASE).unwrap();
        assert_eq!(info.permissions, Permissions::RX);
        assert_eq!(
            info.instruction_revision.0,
            mm.owner.anonymous.page(BASE).unwrap().instruction_revision
        );
        for lease in &leases {
            assert!(Arc::ptr_eq(&leases[0].owner, &lease.owner));
            assert_eq!(lease.info, info);
            assert!(lease.write.is_none());
        }
        let second = BASE + PAGE_SIZE;
        // SAFETY: there is no writer and an over-quota page cannot reach storage.
        let failed = main.mm().with_hosted_root(|root| unsafe {
            root.resolve_hosted(
                &main.fault(),
                second,
                Access::Read,
                |_| panic!("quota must precede export"),
                |_| panic!("anonymous import"),
            )
        });
        assert_eq!(failed.err(), Some(MemoryError::Limit));
        assert!(main
            .mm()
            .hosted_root()
            .retained_hardware_page(second)
            .is_none());
        assert_eq!(mm.resident_bytes(), PAGE_SIZE as usize);
        for base in [BASE, second] {
            assert!(mm.owner.software_cache.is_none());
            assert!(!mm.owner.pages.contains_key(&base));
        }
        drop((leases, main));
        mm.publish_joined().unwrap();
        mm.unmap(BASE, 512 * PAGE_SIZE).unwrap();
        assert_eq!(mm.resident_bytes(), 0);
    }
    #[test]
    fn sparse_hardware_uses_the_original_resident_until_the_last_mapping_retires() {
        use crate::{Access, CpuMemory, Memory, MemoryError, Permissions};
        const BASE: u64 = 0x4000_0000;
        let mut memory = Memory::default();
        memory.prepare_hardware().unwrap();

        let view = memory.task_memory().unwrap();
        assert!(memory.map_anonymous_live(BASE, 512 * PAGE_SIZE).unwrap());
        let cold = BASE + PAGE_SIZE;
        let storage = Arc::new(Storage {
            bytes: Box::new(UnsafeCell::new([0; PAGE_SIZE as usize])),
            borrows: AtomicUsize::new(0),
        });
        let weak = Arc::downgrade(&storage);
        let before = view.mm().hosted_root().page_info(BASE).unwrap();
        assert!(!before.writable);
        assert_eq!(memory.resident_bytes(), 0);
        let backing = memory
            .owner
            .anonymous
            .containing(BASE)
            .unwrap()
            .1
            .template
            .store
            .clone();
        let original = backing.lookup(BASE).unwrap();
        assert_eq!(
            original.with_anonymous(|bytes, _| bytes.identity),
            before.storage_id
        );
        let unframed = |memory: &Memory| {
            assert!(memory.owner.software_cache.is_none());
            assert!(!memory.owner.pages.contains_key(&BASE));
            assert!(backing.lookup(cold).is_none());
        };
        unframed(&memory);
        let (admitted, around) = view
            .mm()
            .read_root()
            .map(|v| {
                // SAFETY: one actor with no outstanding byte borrows. The
                // same loan covers admission and the whole speculative window.
                unsafe {
                    let admitted = v
                        .resolve_fault(
                            &view.guest_fault(),
                            BASE + 41,
                            Access::Write,
                            |_| Ok(storage.clone()),
                            |_| panic!("private import"),
                            |_| unreachable!(),
                        )
                        .unwrap();
                    let mut window = [None, None];
                    for (address, access) in [
                        (u64::MAX, Access::Read),
                        (cold + 19, Access::Read),
                        (BASE, Access::Write),
                        (BASE, Access::Execute),
                    ] {
                        assert_eq!(v.resolve_resident_prefix(address, access, &mut window), 0);
                        assert!(window.iter().all(Option::is_none));
                    }
                    assert_eq!(
                        v.resolve_resident_prefix(BASE + 11, Access::Read, &mut window),
                        1
                    );
                    assert!(window[1].is_none());
                    let (at, around) = window[0].take().unwrap();
                    assert_eq!(at, BASE);
                    (admitted, around)
                }
            })
            .ok()
            .unwrap();
        assert_eq!(admitted.info, around.info);
        assert!(Arc::ptr_eq(&admitted.owner, &around.owner));
        assert_eq!(admitted.info.storage_id, before.storage_id);
        assert_eq!(
            admitted.info,
            view.mm().hosted_root().page_info(BASE).unwrap()
        );
        assert_eq!(
            view.mm()
                .hosted_root()
                .retained_hardware_page(BASE)
                .unwrap()
                .0
                .pointer(),
            storage.pointer()
        );
        let token = admitted.write.unwrap();
        assert!(!token.needs_publication());
        assert_eq!(
            view.mm()
                .hosted_root()
                .hardware_write_frame(BASE + 17)
                .unwrap()
                .storage,
            token.storage
        );
        view.mm()
            .hosted_root()
            .hardware_write_frame(BASE + 17)
            .and_then(|t| view.mm().hosted_root().publish_dirty(&t))
            .unwrap();
        view.mm()
            .hosted_root()
            .publish_dirty(&token.clone())
            .unwrap();
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
        unframed(&memory);
        // SAFETY: the only mapping belongs to this stopped CPU.
        unsafe {
            storage.pointer().write(91);
        }
        drop((view, original, backing, storage, around));
        memory.publish_joined().unwrap();
        assert_eq!(memory.read_array::<1>(BASE), Ok([91]));
        memory.unmap(BASE, 512 * PAGE_SIZE).unwrap();
        memory.map(BASE, 512 * PAGE_SIZE, Permissions::RW).unwrap();
        let view = memory.task_memory().unwrap();
        assert_eq!(
            view.mm().hosted_root().publish_dirty(&token),
            Err(MemoryError::InvalidRange)
        );
        assert!(memory
            .owner
            .anonymous
            .containing(BASE)
            .unwrap()
            .1
            .template
            .store
            .lookup(BASE)
            .is_none());
        assert!(
            weak.upgrade().is_some(),
            "backend still owns the old mapping"
        );
        drop(admitted.owner);
        assert!(weak.upgrade().is_none());
        assert_eq!(view.read_array::<1>(BASE), Ok([0]));
    }
    #[test]
    fn retained_neighbor_batches_preserve_order_overrides_permissions_and_live_gaps() {
        use crate::{Access, Memory, Permissions};
        const BASE: u64 = 0x200000;
        let mut memory = Memory::default();
        memory.map(BASE, 8 * PAGE_SIZE, Permissions::RW).unwrap();
        let _pin = memory.pin_rw(BASE + 2 * PAGE_SIZE, 1).unwrap();
        memory
            .protect(BASE + 3 * PAGE_SIZE, PAGE_SIZE, Permissions::R)
            .unwrap();
        memory.unmap(BASE + 5 * PAGE_SIZE, PAGE_SIZE).unwrap();
        memory.prepare_hardware().unwrap();

        let view = memory.task_memory().unwrap();
        memory
            .map_anonymous_live(BASE + 8 * PAGE_SIZE, 2 * PAGE_SIZE)
            .unwrap();
        let mut owners = alloc::collections::BTreeMap::new();
        for index in [0, 1, 2, 3, 6, 7, 8, 9] {
            let owner = Arc::new(Storage {
                bytes: Box::new(UnsafeCell::new([0; PAGE_SIZE as usize])),
                borrows: AtomicUsize::new(0),
            });
            let address = BASE + index * PAGE_SIZE;
            // SAFETY: hardware-only View, fresh original canonical storage.
            unsafe {
                view.mm()
                    .hosted_root()
                    .resolve_hosted(
                        &view.fault(),
                        address,
                        if index == 3 {
                            Access::Read
                        } else {
                            Access::Write
                        },
                        |_| Ok(owner.clone()),
                        |_| unreachable!("unexpected import"),
                    )
                    .map(|grant| (grant.owner, grant.info))
            }
            .unwrap();
            owners.insert(address, owner);
        }
        let resident = memory.resident_bytes();
        let collect = |lo: u64, hi: u64, back, permissions, limit| {
            let mut addresses = Vec::new();
            view.mm()
                .read_root()
                .ok()
                .unwrap()
                .retained_hardware_neighbors(
                    BASE + lo * PAGE_SIZE,
                    BASE + hi * PAGE_SIZE,
                    back,
                    permissions,
                    |address, owner, info| {
                        assert_eq!(owner.pointer(), owners[&address].pointer());
                        let (single, expected) = view
                            .mm()
                            .hosted_root()
                            .retained_hardware_page(address)
                            .unwrap();
                        assert_eq!(single.pointer(), owner.pointer());
                        assert_eq!(info, expected);
                        if permissions.write {
                            view.mm()
                                .hosted_root()
                                .hardware_write_frame(address)
                                .unwrap();
                        }
                        addresses.push((address - BASE) / PAGE_SIZE);
                        addresses.len() < limit
                    },
                );
            addresses
        };
        assert_eq!(collect(0, 3, false, Permissions::RW, 99), [0, 1, 2]);
        assert_eq!(collect(0, 3, true, Permissions::RW, 99), [2, 1, 0]);
        assert_eq!(collect(0, 4, false, Permissions::RW, 99), [0, 1, 2]);
        assert!(collect(0, 4, true, Permissions::RW, 99).is_empty());
        assert_eq!(collect(3, 4, false, Permissions::R, 99), [3]);
        assert!(collect(4, 10, false, Permissions::RW, 99).is_empty());
        assert_eq!(collect(4, 10, true, Permissions::RW, 99), [9, 8, 7, 6]);
        assert_eq!(collect(6, 10, false, Permissions::RW, 99), [6, 7, 8, 9]);
        assert_eq!(collect(6, 10, false, Permissions::RW, 2), [6, 7]);
        // One read loan covers an anonymous run, a pinned explicit page
        // and a read-only neighbor. Stop at the first cold or missing byte.
        view.mm()
            .read_root()
            .map(|read| {
                for (at, limit, count) in [(0, 10, 4), (1, 2, 2), (4, 6, 0), (5, 5, 0), (6, 4, 4)] {
                    let mut window = [const { None }; 10];
                    let start = BASE + at * PAGE_SIZE;
                    // SAFETY: no other actor, all grants remain inside this scope.
                    let actual = unsafe {
                        read.resolve_resident_prefix(start, Access::Read, &mut window[..limit])
                    };
                    assert_eq!(actual, count);
                    for (i, slot) in window[..actual].iter().enumerate() {
                        let (address, grant) = slot.as_ref().unwrap();
                        assert_eq!(*address, start + i as u64 * PAGE_SIZE);
                        assert_eq!(grant.owner.pointer(), owners[address].pointer());
                        assert_eq!(
                            grant.info,
                            read.mm().hosted_root().page_info(*address).unwrap()
                        );
                        assert_eq!(grant.info.writable, *address != BASE + 3 * PAGE_SIZE);
                    }
                    assert!(window[actual..].iter().all(Option::is_none));
                }
            })
            .ok()
            .unwrap();
        assert_eq!(memory.resident_bytes(), resident);
        for base in [BASE + 8 * PAGE_SIZE, BASE + 9 * PAGE_SIZE] {
            assert!(memory.owner.software_cache.is_none());
            assert!(!memory.owner.pages.contains_key(&base));
        }
        assert!(
            owners
                .values()
                .all(|owner| owner.borrows.load(Ordering::Relaxed) == 0),
            "no hardware byte gate is entered by metadata batching"
        );
    }
}
