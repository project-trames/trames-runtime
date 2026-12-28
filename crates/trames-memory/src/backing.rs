// SPDX-License-Identifier: GPL-3.0-or-later
//! Page-sized virtual backing objects, with no host pointers exposed to guests.
use super::*;
use trames_shared::state::{Slot, WeakSet};
static BACKING_REVISION: AtomicU64 = AtomicU64::new(0);
static PRIVATE_INVALIDATION_REVISION: AtomicU64 = AtomicU64::new(0);
static EXTERNAL_REVISION: AtomicU64 = AtomicU64::new(0);
pub fn external_memory_changed() {
    EXTERNAL_REVISION.fetch_add(1, Ordering::Relaxed);
}
pub(super) fn external_revision() -> u64 {
    EXTERNAL_REVISION.load(Ordering::Relaxed)
}
/// Notify decoder caches and exclusive monitors about externally visible changes.
pub fn backing_changed() {
    BACKING_REVISION.fetch_add(1, Ordering::Relaxed);
}
/// Whole-page truncation invalidates private PTEs. This cold notification lets
/// joined reclamation skip page-table scans after unrelated file changes.
pub fn backing_invalidated() {
    PRIVATE_INVALIDATION_REVISION.fetch_add(1, Ordering::Relaxed);
    backing_changed();
}
pub(super) fn private_invalidation_revision() -> u64 {
    PRIVATE_INVALIDATION_REVISION.load(Ordering::Relaxed)
}
pub(super) fn backing_revision() -> u64 {
    BACKING_REVISION.load(Ordering::Relaxed)
}
/// Thread-safe cold page-in capability. Namespace/OFD metadata stays in VFS;
/// this handle retains only the byte resource needed by a reached CPU page.
pub trait PageSource: Send + Sync {
    /// A guest cache miss which actually needs file I/O, rather than a PTE-only fault.
    fn requires_io(&self) -> bool {
        false
    }
    /// A missing asynchronous page returns MemoryError::Pending with its
    /// original PageWait. Never block a CPU worker or encode a guest errno.
    fn load(&self) -> Result<alloc::sync::Arc<SharedPage>, MemoryError>;
    /// Physical byte replacement, published with the provider's existing layout
    /// and version notification. Ordinary writes do not change this generation.
    fn generation(&self) -> u64 {
        0
    }
    /// Live byte changes made through the original file, independent of the
    /// exported page's own CPU-write version. Queried on decode-cache misses.
    fn instruction_revision(&self) -> u64 {
        0
    }
}
/// A file VMA's cold mremap hook. The caller owns original mm custody and
/// restores moved pages if the provider rejects the destination VMA.
pub trait MappingRemap: Send + Sync {
    fn remapped(&self, mm: u64, address: u64) -> Result<(), MemoryError>;
}

/// One accepted original writeback. A provider may finish on its existing
/// resource reply path; the caller keeps guest pointers and VM custody outside.
pub trait SyncCompletion: Send {
    fn complete(self: Box<Self>, result: Result<(), MemoryError>);
    /// Retry the same accepted resource after an inode transaction becomes
    /// available. Source executors reacquire original layout admission first.
    fn retry(self: Box<Self>) {
        self.complete(Err(MemoryError::BackingIo(5)));
    }
}
pub trait SyncExecutor: Send + Sync {
    fn submit(&self, resource: Arc<dyn SyncResource>, completion: Box<dyn SyncCompletion>);
}

/// A cold, accepted writeback resource, captured before leaving the caller's
/// actor scope. It owns no guest address, VMA lookup or running CPU view.
pub trait SyncResource: Send + Sync {
    fn layout(&self) -> Option<Arc<crate::layout::Layout>>;
    /// Pending retains this resource's accepted progress. An executor releases
    /// layout admission and its worker slot, then calls this same resource
    /// again; providers must not repeat already completed writeback phases.
    fn sync(&self) -> Result<(), MemoryError>;
    /// The accepted executor ended before this resource could complete. File
    /// providers retain the error on their original mapping/OFD, even for the
    /// void VMA-close path; this never retries a guest syscall.
    /// A provider which has already completed ignores retirement. Its terminal
    /// result and callbacks cannot be replaced or published a second time.
    fn failed(&self, _error: MemoryError) {}
    fn sync_async(
        &self,
        completion: Box<dyn SyncCompletion>,
    ) -> Result<(), Box<dyn SyncCompletion>> {
        Err(completion)
    }
}
struct BackingSync(Arc<dyn PageBacking>);
impl SyncResource for BackingSync {
    fn layout(&self) -> Option<Arc<crate::layout::Layout>> {
        self.0.layout()
    }
    fn sync(&self) -> Result<(), MemoryError> {
        self.0.sync()
    }
}
pub(super) struct BackingClose {
    pub(super) resource: Arc<dyn SyncResource>,
    pub(super) _backing: Arc<dyn PageBacking>,
}
impl SyncResource for BackingClose {
    fn layout(&self) -> Option<Arc<crate::layout::Layout>> {
        self.resource.layout()
    }
    fn sync(&self) -> Result<(), MemoryError> {
        self.resource.sync()
    }
    fn failed(&self, error: MemoryError) {
        self.resource.failed(error);
    }
    fn sync_async(
        &self,
        completion: Box<dyn SyncCompletion>,
    ) -> Result<(), Box<dyn SyncCompletion>> {
        self.resource.sync_async(completion)
    }
}

pub(super) fn capture_close(
    resources: &mut BTreeMap<u64, Arc<dyn SyncResource>>,
    object: &Arc<dyn PageBacking>,
) {
    let key = object.sync_key();
    if key.is_none_or(|k| !resources.contains_key(&k)) {
        if let Some(resource) = object.close_resource() {
            resources.insert(
                key.unwrap_or_else(new_backing_identity),
                Arc::new(BackingClose {
                    resource,
                    _backing: object.clone(),
                }),
            );
        }
    }
}

/// Accepted original writeback resources. No guest pointers, Memory borrow or
/// View survives capture; unmap/replacement cannot redirect a parked sync.
#[derive(Default)]
pub struct SyncRange {
    objects: Vec<Arc<dyn SyncResource>>,
}
impl SyncRange {
    pub(crate) fn capture<'a>(
        objects: impl Iterator<Item = &'a Arc<dyn PageBacking>>,
    ) -> Result<Self, MemoryError> {
        let mut synced = alloc::collections::BTreeSet::new();
        Ok(Self {
            objects: objects
                .filter(|b| b.sync_required() && b.sync_key().is_none_or(|key| synced.insert(key)))
                .map(|backing| {
                    backing.sync_resource().unwrap_or_else(|| {
                        Ok(Arc::new(BackingSync(backing.clone())) as Arc<dyn SyncResource>)
                    })
                })
                .collect::<Result<_, _>>()?,
        })
    }
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }
    pub(crate) fn source_scoped(&self) -> bool {
        self.objects.iter().all(|object| object.layout().is_some())
    }
    pub fn into_resources(self) -> Vec<Arc<dyn SyncResource>> {
        self.objects
    }
    pub fn run(self) -> Result<(), MemoryError> {
        for object in self.objects {
            object.sync()?;
        }
        Ok(())
    }
}

/// Joined file writes still publish page-local state individually. Only
/// contiguous, infallible notifications to the same owner may be combined.
pub trait WriteDomain {
    fn changed_range(&self, bytes: core::ops::Range<u64>);
}

/// An accepted file write can outlive the last writable mapping. The
/// publication owner only needs the original page and its change domain.
/// It cannot grant access, reopen a file or extend the VMA's write lease.
pub trait FilePublication: Send + Sync {
    fn dirty(&self, batch: &mut JoinedWrites);
}

#[derive(Default)]
pub struct JoinedWrites(Option<(Arc<dyn WriteDomain>, core::ops::Range<u64>)>);
impl JoinedWrites {
    pub fn append(&mut self, domain: Arc<dyn WriteDomain>, bytes: core::ops::Range<u64>) {
        if let Some((previous, run)) = &mut self.0 {
            if Arc::ptr_eq(previous, &domain) {
                if run.end == bytes.start {
                    run.end = bytes.end;
                    return;
                }
                // A detached file-write list is in reverse enqueue order.
                if bytes.end == run.start {
                    run.start = bytes.start;
                    return;
                }
            }
        }
        self.flush();
        self.0 = Some((domain, bytes));
    }
    fn flush(&mut self) {
        if let Some((domain, bytes)) = self.0.take() {
            domain.changed_range(bytes);
        }
    }
}
impl Drop for JoinedWrites {
    fn drop(&mut self) {
        // A later provider may have failed. Publish the accepted prefix.
        self.flush();
    }
}

/// What must outlive a writable mapping. File and RAM observers use
/// SharedPage::revision(), including live and retired hardware writers.
pub enum WriteTracking {
    /// Unknown providers need exact byte publication.
    Exact,
    /// The backing must receive dirty ranges even after the last unmap.
    File,
    /// Canonical shared RAM. Its bytes and version are the complete result.
    Ram,
    /// Imported memory whose versions and reservations include this epoch.
    Allocation(Arc<AtomicU64>),
}

/// Retained original mapping resources, movable with their address space.
/// Implementations synchronize their own metadata and physical byte owners;
/// Send + Sync does not authorize concurrent structural changes to a Memory.
pub trait PageBacking: Send + Sync {
    /// The linear, non-truncatable shared-anonymous mapping may promote
    /// its original page to a device alias at a joined mm checkpoint.
    /// Files and provider-owned pages have different retirement rules.
    fn device_anonymous(&self) -> bool {
        false
    }
    /// Cold pressure cleanup only: the provider already discarded canonical
    /// clean bytes under its original layout admission. Private COW is separate.
    fn reclaimed(&self, _group: &MemoryCgroup) -> bool {
        false
    }
    /// Opt in only if a retained page can reconstruct its neighbours with
    /// next_page after clean eviction. The key identifies the stable original
    /// owner and byte offset. No unmap or close is implied by dropping a
    /// redundant descriptor. Device mappings and unknown providers opt out.
    fn refault_extent(&self) -> Option<(u64, u64)> {
        None
    }
    /// Whole-page truncation invalidates private PTEs as well as shared cache
    /// aliases. Ordinary writes and cache storage replacement must keep COW.
    /// Changes also publish backing_invalidated() under original layout custody.
    fn invalidation_generation(&self) -> u64 {
        0
    }
    /// Physical file or shmem page membership used only at mapping transitions and by smaps.
    fn mapped_residents(&self) -> Option<&MappedResidents> {
        None
    }
    fn proc_dirty(&self) -> bool {
        false
    }
    fn proc_file(&self) -> Option<MappingFileInfo> {
        None
    }
    fn proc_shmem_inode(&self) -> Option<u64> {
        None
    }
    /// Cold fork policy for device mappings (Linux VM_DONTCOPY). Thread clones
    /// sharing the same mm keep the original mapping and never consult this.
    fn inherit_on_fork(&self) -> bool {
        true
    }
    /// Some device VMAs only install pages during mmap. DONTNEED
    /// removes those PTEs permanently, even when another alias survives.
    fn after_discard(&self) -> Option<Arc<dyn PageBacking>> {
        None
    }
    /// Cold VMA growth policy (Linux VM_DONTEXPAND). Byte access is unaffected.
    fn expandable(&self) -> bool {
        true
    }
    /// Optional immutable special VMA geometry: this page's byte offset and
    /// whole mapping length. Only cold mapping operations consult the span.
    fn indivisible_mapping(&self) -> Option<(u64, u64)> {
        None
    }
    fn dumpable(&self) -> bool {
        true
    }
    /// A file may reject a new address before the source moves, or update
    /// its live owner only after a successful move (e.g. an AIO context).
    fn mapping_remap(&self) -> Result<Option<Arc<dyn MappingRemap>>, MemoryError> {
        Ok(None)
    }
    /// Retained immutable Views of device pages may need the original VMA/OFD
    /// lifetime even without writeback. Kept in cold snapshot metadata only;
    /// ordinary CPU frames and accesses do not gain another backing lookup.
    fn retain_in_view(&self) -> bool {
        false
    }
    /// Publication admission for an original file's physical layout. Only
    /// mapping/snapshot construction consults this; CPU byte access does not.
    fn layout(&self) -> Option<Arc<crate::layout::Layout>> {
        None
    }
    /// Device publications can change executable bytes outside CPU write hooks.
    /// Only address spaces that map such storage executable watch its code epoch.
    fn external_code_updates(&self) -> bool {
        false
    }
    /// Cold executable-frame admission. A canonical file provider can notify
    /// this existing CPU code counter when original file IO changes its bytes,
    /// including while the CPU still owns a borrowed View. Retain it weakly;
    /// data-only mappings and ordinary byte accesses do not register a watcher.
    fn watch_instruction_epoch(&self, _epoch: &Arc<AtomicU64>) {}
    /// Anonymous shared zeros need a charge only on writes; file data is charged
    /// on the first actual read or write, never on VMA/permission metadata.
    fn charge_reads(&self) -> bool {
        true
    }

    /// Check/read/write/version and scoped native-span methods never re-enter
    /// their containing Memory or invoke an arbitrary host callback. Allows one
    /// local VM borrow per interpreter slice or native call; external/custom
    /// backings conservatively opt out. Span methods may invoke only the supplied
    /// memory operation, which cannot yield to guest code while bytes are borrowed.
    fn cpu_borrow_safe(&self) -> bool {
        false
    }
    /// Stable backing-page identity for quiescent parallel snapshots. External
    /// shared backings must opt in; this key describes their original byte owner.
    fn parallel_key(&self) -> Option<(u64, u64)> {
        None
    }
    /// Linux shared waiters follow the object and byte offset. The physical
    /// storage identity is sufficient unless the backing has its own extent.
    fn futex_key(&self) -> Option<(u64, u64)> {
        self.parallel_key()
    }
    /// Share resident physical bytes with workers. Provider metadata has its own
    /// synchronization; byte access keeps the existing SharedPage protocol.
    fn shared_page(&self) -> Option<alloc::sync::Arc<SharedPage>> {
        None
    }
    /// No byte read/allocation: a stable resource handle for deferred page-in.
    fn page_source(&self) -> Option<alloc::sync::Arc<dyn PageSource>> {
        None
    }
    /// Joined snapshot metadata is unchanged when version() and check() match.
    /// Opt-in providers must version every physical-storage/key replacement as
    /// well as byte changes; their native-span capabilities must remain stable.
    /// Unknown/custom providers retain full per-epoch preparation.
    fn parallel_versioned(&self) -> bool {
        false
    }
    /// The allocation, bounds and access rights of this mapping cannot
    /// change until the mapping itself is removed. Ordinary data stores
    /// are directly visible to every alias. Files with a live EOF may
    /// never opt into this even when they currently have resident bytes.
    fn fixed_storage(&self) -> bool {
        false
    }
    /// Optional change domain for versioned providers at joined checkpoints.
    /// The identity is stable for the mapping lifetime and shared by all pages
    /// covered by the generation. An unchanged generation guarantees unchanged
    /// version/check results, storage identities and native-span capabilities
    /// for every page in that domain. Notify backing_changed() on changes too.
    /// Unknown providers retain individual page checks at mapping preparation.
    fn parallel_change_domain(&self) -> Option<(u64, u64)> {
        None
    }
    /// Data-frame metadata may have a cheaper stable domain than byte versions.
    /// An unchanged generation guarantees infallible unchanged check results,
    /// the same retained canonical shared_page, keys and native capabilities.
    /// Byte writes must remain visible through that shared page and its live
    /// version. This override is never used for executable mappings. Unknown
    /// providers retain the original version/check domain above.
    fn parallel_metadata_domain(&self) -> Option<(u64, u64)> {
        self.parallel_change_domain()
    }
    /// Hardware tracks backing replacement, permissions and EOF separately
    /// from software frame availability. Notify the actual changed offsets
    /// on replacement. Filling an absent page cannot revoke a translation.
    fn mapping_events(&self) -> Option<(u64, &trames_shared::ChangeSource)> {
        None
    }
    /// Local mapping commits may run while other address spaces retain this
    /// provider's exported pages. Opt-in requires retained physical owners and
    /// guarded coordinator byte access: check/version/publish/drop and local
    /// mapping preparation cannot invalidate another View's storage or bypass
    /// its byte/monitor ownership. Layout-changing file operations still join.
    /// Unknown providers retain transitive backing-domain quiescence.
    fn parallel_commit_isolated(&self) -> bool {
        false
    }
    /// Stable, page-aligned byte offset within parallel_change_domain(). Used
    /// only to index mapping metadata, never to translate a guest byte access.
    fn parallel_domain_offset(&self) -> Option<u64> {
        None
    }
    /// Conservative changed byte ranges since a previously observed domain
    /// generation. Some must cover EVERY version/check/storage/capability change
    /// in that interval. None requests the existing complete domain scan (also
    /// on layout/EOF changes or expired history). No byte-publication fence.
    fn parallel_changes_since(&self, _generation: u64) -> Option<Vec<core::ops::Range<u64>>> {
        None
    }
    /// Range hints use the selected metadata domain's token. Providers with a
    /// separate metadata generation must not interpret it as a byte generation.
    fn parallel_metadata_changes_since(
        &self,
        generation: u64,
    ) -> Option<Vec<core::ops::Range<u64>>> {
        self.parallel_changes_since(generation)
    }
    /// Publish dirty metadata after this address space's workers have joined,
    /// without copying bytes. Isolated providers may have live other-VM users.
    /// Called only for a provider that returned shared_page().
    fn publish_write(&self, _offset: usize, _len: usize) -> Result<(), MemoryError> {
        Err(MemoryError::BackingIo(95))
    }
    /// Sparse file grants may separate infallible whole-page notifications
    /// from the VMA. Other providers retain their exact range/error contract.
    fn file_publication(&self) -> Option<alloc::sync::Weak<dyn FilePublication>> {
        None
    }
    /// Default providers retain the original ordering and error contract.
    fn publish_joined_write(
        &self,
        offset: usize,
        len: usize,
        batch: &mut JoinedWrites,
    ) -> Result<(), MemoryError> {
        batch.flush();
        self.publish_write(offset, len)
    }
    /// Stable over the mapping lifetime. Only opt out of writeback when
    /// neither persistence nor device state requires a per-page callback.
    fn write_tracking(&self) -> WriteTracking {
        WriteTracking::Exact
    }
    fn check(&self, address: u64) -> Result<(), MemoryError>;
    /// Immutable shared-mapping write-fault policy, distinct from VMA access
    /// permissions. Device control mappings can admit PROT_WRITE while some
    /// pages fault with SIGBUS on stores. Translation preparation caches this;
    /// changing it requires replacing the original backing/mapping.
    fn write_fault(&self, _address: u64) -> Option<MemoryError> {
        None
    }
    fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError>;
    fn write(&self, offset: usize, bytes: &[u8]) -> Result<(), MemoryError>;
    /// Resident operations cannot perform fallible backing I/O after complete
    /// permission/EOF preflight. External backings must explicitly opt in.
    fn native_resident(&self) -> bool {
        false
    }
    /// Invoke once on a coherent resident fragment, or return false without
    /// invoking. Implementations retain the backing borrow for the callback.
    /// The caller holds original-mm custody; retained Views keep their existing
    /// physical-byte protocol. This call does not transfer structural custody.
    fn with_read(
        &self,
        _offset: usize,
        _len: usize,
        _f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, MemoryError> {
        Ok(false)
    }
    /// As above, publishing version/dirty metadata when the write completes.
    fn with_write(
        &self,
        _offset: usize,
        _len: usize,
        _f: &mut dyn FnMut(&mut [u8]),
    ) -> Result<bool, MemoryError> {
        Ok(false)
    }
    fn sync(&self) -> Result<(), MemoryError>;
    /// Capture daemon identity/credentials at the accepted syscall, rather than
    /// looking them up on a later native file worker. Ordinary providers keep
    /// the default retained-backing resource without an actor-dependent path.
    fn sync_resource(&self) -> Option<Result<Arc<dyn SyncResource>, MemoryError>> {
        None
    }
    /// Cold writeback selection only. Providers whose sync body is a no-op
    /// need no retained job or backing publication. Never queried by byte I/O.
    fn sync_required(&self) -> bool {
        true
    }
    fn sync_key(&self) -> Option<u64> {
        None
    }
    fn version(&self) -> u64;
    fn writable(&self) -> bool;
    /// Maximum private/COW permission for special device mappings. Ordinary
    /// read-only files may still create writable private copies.
    fn private_writable(&self) -> bool {
        true
    }
    /// Original VMA removal, before retained byte snapshots are reclaimed.
    fn unmapped(&self) {}
    /// VMA-close writeback, separate from msync/FSYNC. Capture before removing
    /// the original page; the caller waits after releasing mapping custody.
    fn close_resource(&self) -> Option<Arc<dyn SyncResource>> {
        None
    }
    /// Maximum mapping permission, sampled by mmap/mprotect, never CPU loads.
    fn executable(&self) -> bool {
        true
    }
    /// The source resolves every offset of its admitted VMA independently.
    /// A device validates the whole geometry before handing over the source.
    fn linear_mapping(&self) -> bool {
        false
    }
    /// Return an existing, resident file offset with this mapping's rights.
    /// No allocation of file contents, provider I/O, or first-write action.
    fn resident_alias(&self, _offset: u64) -> Option<Arc<dyn PageBacking>> {
        None
    }
    /// Stable shared storage under the original layout admission.
    fn shmem(&self) -> Option<&dyn crate::shmem::ShmemMapping> {
        None
    }
    fn range_residents(&self) -> usize {
        0
    }
    /// Prepaid shmem can supply a frame without file IO or charging a hole.
    fn prepaid_shmem(&self, _offset: u64) -> bool {
        false
    }
    /// A shared read may install a writable leaf if hardware reports dirty
    /// stores. Providers requiring a write fault must keep the default.
    /// With file_publication(), this also promises canonical resident bytes
    /// and infallible dirty notification during live mapping withdrawal.
    fn shared_dirty_tracking(&self) -> bool {
        false
    }
    fn next_page(&self, pages: u64) -> Result<Arc<dyn PageBacking>, MemoryError>;
}
impl dyn PageBacking {
    pub(super) fn may_write(&self, shared: bool) -> bool {
        if shared {
            self.writable()
        } else {
            self.private_writable()
        }
    }
    /// Explicit consumers (e.g. CPU image readback) need a complete vector.
    /// A VMA keeps just the source and uses next_page at the faulting offset.
    pub fn pages(self: &Arc<Self>, len: u64) -> Result<Vec<Arc<Self>>, MemoryError> {
        let count = usize::try_from(len.div_ceil(PAGE_SIZE)).map_err(|_| MemoryError::Limit)?;
        let mut pages = Vec::new();
        pages
            .try_reserve_exact(count)
            .map_err(|_| MemoryError::Limit)?;
        if count != 0 {
            pages.push(self.clone());
            for i in 1..count {
                pages.push(self.next_page(i as u64)?);
            }
        }
        Ok(pages)
    }
}
/// A physical backing page may appear in several guest page tables. Execution
/// pins and file-cache references do not constitute additional mappings.
#[derive(Default)]
pub struct MappedResidents(WeakSet<Charge>, Arc<crate::cgroup_memory::SharedCharge>);
impl MappedResidents {
    pub fn with_kind(kind: crate::CgroupMemoryKind) -> Self {
        Self(
            Default::default(),
            Arc::new(crate::cgroup_memory::SharedCharge::new(kind)),
        )
    }
    /// A non-mmap cache fill reserves its physical owner on the requesting
    /// worker, before IO. Later aliases acquire only their own RSS tickets;
    /// a daemon delivering the bytes cannot become the physical owner.
    pub fn reserve_cache(&self) -> Result<(), MemoryError> {
        self.1.get().map(|_| ())
    }
    /// Reuse retired cache metadata only when no original mapping/charge
    /// handle, including Weak handles, can still observe this charge cell.
    /// Old byte/physical-lease pins retain their independent original owner.
    pub fn reset_cache(&mut self) -> bool {
        let Some(charge) = Arc::get_mut(&mut self.1) else {
            return false;
        };
        self.0 = WeakSet::default();
        charge.reset();
        true
    }
    pub fn cache_charge(&self) -> Result<crate::CgroupPageCharge, MemoryError> {
        self.1.get().map(crate::CgroupPageCharge::existing)
    }
    /// Adopt an already allocated zero-extent slice before publishing bytes.
    pub fn adopt_cache(&self, charge: &crate::CgroupPageCharge) {
        self.1.adopt(charge);
    }
    /// Publish a physical lease with its actual bytes, so retained executor or
    /// provider pins keep accounting after cache/VMA invalidation.
    pub fn bind_cache(&self, bytes: &Arc<SharedPage>) {
        self.1.bind(bytes);
    }
    /// Atomically associate the delivered page and its admitted physical lease.
    pub fn bind_and_publish_cache(&self, bytes: &Arc<SharedPage>) -> Result<(), MemoryError> {
        self.1.bind_and_publish(bytes)
    }
    pub fn publish_cache(&self, bytes: &Arc<SharedPage>) -> Result<(), MemoryError> {
        self.1.publish(bytes)
    }
    /// A provider which admitted IO earlier can bind its delivered bytes without
    /// attributing any allocation to the daemon/completion thread.
    pub fn retain_cache(&self, bytes: &Arc<SharedPage>) {
        self.1.retain_existing(bytes);
    }
    /// The caller holds the original layout mutation admission. Detached COW
    /// pages keep their private leases; file aliases fault a new cache identity.
    pub fn invalidate_cache(&self) {
        self.invalidate_members(false);
    }
    /// Under the provider's layout admission, after mark_reclaimed and
    /// detachment. New aliases must never inherit this retirement request.
    pub fn invalidate_evicted_cache(&self) {
        self.invalidate_members(true);
    }
    fn invalidate_members(&self, evicted: bool) {
        let members: Vec<_> = self.0.inspect(|members| {
            members
                .iter()
                .filter_map(alloc::sync::Weak::upgrade)
                .collect()
        });
        for member in members {
            member.invalidate_cache(&self.1, evicted);
        }
        self.1.invalidate();
    }
    pub fn register_reclaimer(&self, resource: &Arc<dyn crate::CgroupReclaim>) {
        self.1.register_reclaimer(resource);
    }
    pub fn charged_within(&self, group: &crate::MemoryCgroup) -> bool {
        self.1.is_within(group)
    }
    pub fn physical_owner(&self) -> Option<Arc<crate::MemoryCgroup>> {
        self.1.physical_owner()
    }
    /// Count a reconstructible mapped allocation only when its final physical
    /// lease is released, including byte pins surviving the layout checkpoint.
    pub fn mark_reclaimed(&self) -> bool {
        self.1.mark_reclaimed()
    }
    /// Undo failed page-in admission only when no mapping owns that lease.
    pub fn cancel_cache(&self) {
        if self.resident_count() == 0 {
            self.1.cancel_unused();
        }
    }
    fn attach(&self, charge: &Arc<Charge>, private: bool, base: u64) {
        charge.attach_cache(self.1.clone(), private, base);
        self.0.insert(charge);
    }
    fn detach(&self, charge: &Arc<Charge>) {
        self.0.remove(charge);
    }
    pub fn resident_count(&self) -> usize {
        self.0.inspect(|members| {
            members
                .iter()
                .filter(|w| w.upgrade().is_some_and(|c| c.resident()))
                .count()
        })
    }
}
// A truncated private copy needs a fresh RSS ticket. A mapping still
// attached to a file can instead have one in-flight page-in. Neither
// obligation is inherited across fork or held by a VMA template.
#[derive(Clone, Default)]
enum FaultState {
    #[default]
    Empty,
    Refault(Arc<(u64, Arc<Charge>)>),
    Source(Arc<FileFault>),
    // A reached sparse descriptor is already the binding. Its first
    // shared store installs the publication link before exposing bytes.
    Writer(Arc<crate::writeback::FileWrite>),
    // A coalesced private fault can pay for its charge on the submitting
    // CPU, then run out of allocation space while the last reader leaves.
    CopyFailed(MemoryError),
}

// A shared provider must name its canonical storage. Only a private
// mapping can populate from a byte-only provider.
pub(super) enum FileInput {
    Page(Arc<dyn PageSource>),
    Private(Arc<dyn PageBacking>),
}
impl FileInput {
    pub(super) fn new(provider: &Arc<dyn PageBacking>, shared: bool) -> Option<Self> {
        provider
            .page_source()
            .map(Self::Page)
            .or_else(|| (!shared).then(|| Self::Private(provider.clone())))
    }
    pub(super) fn generation(&self) -> u64 {
        match self {
            Self::Page(source) => source.generation(),
            Self::Private(provider) => provider.version(),
        }
    }
    pub(super) fn requires_io(&self) -> bool {
        matches!(self,Self::Page(source) if source.requires_io())
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn instruction_revision(&self) -> u64 {
        match self {
            Self::Page(source) => source.instruction_revision(),
            Self::Private(provider) => provider.version(),
        }
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn matches(&self, original: &Arc<dyn PageSource>) -> bool {
        matches!(self,Self::Page(source) if Arc::ptr_eq(source,original))
    }
    fn fetch(&self, private: bool) -> Result<Arc<SharedPage>, MemoryError> {
        match self {
            Self::Page(source) => {
                let page = source.load()?;
                if private {
                    Ok(Arc::new(if page.unmaterialized_zero() {
                        SharedPage::zero()
                    } else {
                        SharedPage::new(page.snapshot())
                    }))
                } else {
                    Ok(page)
                }
            }
            Self::Private(provider) => {
                if !private {
                    if let Some(bytes) = provider.shared_page() {
                        return Ok(bytes);
                    }
                }
                let mut bytes = [0; PAGE_SIZE as usize];
                provider.read(0, &mut bytes)?;
                Ok(Arc::new(SharedPage::new(bytes)))
            }
        }
    }
}

pub(super) struct FileFault {
    pub source: FileInput,
    pub generation: u64,
    pub private: bool,
    bytes: crate::residency::Resolution,
    observers: Slot<usize>,
}
impl FileFault {
    pub(super) fn new(source: FileInput, private: bool) -> Arc<Self> {
        Arc::new(Self {
            generation: source.generation(),
            source,
            private,
            bytes: Default::default(),
            observers: Default::default(),
        })
    }
    pub(super) fn split(&self, bytes: Arc<SharedPage>) -> Result<Arc<Self>, MemoryError> {
        let source = match &self.source {
            FileInput::Page(page) => FileInput::Page(page.clone()),
            FileInput::Private(provider) => FileInput::Private(provider.clone()),
        };
        let file = Self::new(source, true);
        file.bytes
            .set(bytes)
            .map_err(|_| MemoryError::InvalidRange)?;
        Ok(file)
    }
    pub(super) fn current(&self) -> bool {
        self.source.generation() == self.generation
    }
    pub(super) fn get(&self) -> Option<&Arc<SharedPage>> {
        self.bytes.get()
    }
    // First access can block or fail. Only a complete allocation is
    // published. Concurrent loaders all return the same winning bytes.
    pub(super) fn load(&self) -> Result<&Arc<SharedPage>, MemoryError> {
        if let Some(bytes) = self.get() {
            return Ok(bytes);
        }
        let bytes = self.source.fetch(self.private)?;
        // Registration can precede first load or race it. Only the
        // winner contributes one watch on the actual allocation. The
        // slow provider and losing allocation drop outside this loan.
        let mut proposal = Some(bytes);
        self.observers.with(|readers| {
            if self.get().is_none() {
                let bytes = proposal.take().unwrap();
                if *readers != 0 {
                    bytes.watch_code();
                }
                assert!(self.bytes.set(bytes).is_ok());
            }
        });
        Ok(self.bytes.get().expect("published file bytes"))
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn watch_code(&self) {
        self.observers.with(|readers| {
            if *readers == 0 {
                if let Some(bytes) = self.get() {
                    bytes.watch_code();
                }
            }
            *readers += 1;
        });
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn unwatch_code(&self) {
        self.observers.with(|readers| {
            *readers -= 1;
            if *readers == 0 {
                if let Some(bytes) = self.get() {
                    bytes.unwatch_code();
                }
            }
        });
    }
}

pub(super) struct Backed {
    pub object: Arc<dyn PageBacking>,
    pub shared: bool,
    pub private_copy: bool,
    // A sparse template keeps the origin for provider offsets across splits.
    // A materialized descriptor names the actual virtual alias in this mm.
    template: bool,
    base: u64,
    private_generation: u64,
    // An immutable kernel-output preflight may reach a truncated private page
    // before the next joined snapshot. Retain that admission for the actual
    // write; never consume input against the old, already resident COW charge.
    fault: Slot<FaultState>,
}
impl Clone for Backed {
    fn clone(&self) -> Self {
        Self {
            object: self.object.clone(),
            shared: self.shared,
            private_copy: self.private_copy,
            template: self.template,
            base: self.base,
            private_generation: self.private_generation,
            // A fork has its own RSS account, installed by the caller. An
            // unmaterialized parent preflight is not a shared physical page.
            fault: Default::default(),
        }
    }
}
impl Backed {
    /// Only providers that support clean eviction can recreate a leaf from
    /// its original mapping. An existing private copy belongs to the parent
    /// and child even if its current bytes happen to match the file.
    pub(super) fn clean_file_extent(&self) -> Option<(u64, u64)> {
        if self.shared || self.private_copy {
            return None;
        }
        self.object.refault_extent()
    }

    pub(super) fn reconstructs(&self, base: u64, leaf: &Self) -> bool {
        self.template
            && !leaf.template
            && self
                .clean_file_extent()
                .zip(leaf.clean_file_extent())
                .is_some_and(|((owner, start), (other, offset))| {
                    owner == other
                        && base
                            .checked_sub(self.base)
                            .and_then(|n| start.checked_add(n))
                            == Some(offset)
                })
    }

    pub(super) fn same_origin(&self, other: &Self) -> bool {
        self.base == other.base && Arc::ptr_eq(&self.object, &other.object)
    }
    pub(super) fn file_offset(&self, base: u64) -> Option<u64> {
        let offset = self.object.parallel_domain_offset()?;
        if self.template {
            offset.checked_add(base.checked_sub(self.base)?)
        } else {
            // A resolved provider names one file page even after mremap.
            Some(offset)
        }
    }
    pub(super) fn mapped_address(&self) -> u64 {
        debug_assert!(!self.template);
        self.base
    }
    fn new(object: Arc<dyn PageBacking>, shared: bool, base: u64) -> Self {
        Self {
            object,
            shared,
            private_copy: false,
            template: false,
            base,
            private_generation: 0,
            fault: Default::default(),
        }
    }
    fn provider(object: Arc<dyn PageBacking>, shared: bool, base: u64) -> Self {
        Self {
            template: true,
            ..Self::new(object, shared, base)
        }
    }
    fn relocated(&self, start: u64, old: u64, new: u64) -> Result<Self, MemoryError> {
        let mut b = self.clone();
        if b.base < old {
            b.try_resolve(start)?;
        }
        Ok(Self::provider(b.object, b.shared, new + (b.base - old)))
    }
    pub(super) fn bind_resident(&mut self, base: u64, object: Arc<dyn PageBacking>) {
        self.object = object;
        self.template = false;
        self.base = base;
    }
    pub(super) fn try_resolve(&mut self, base: u64) -> Result<(), MemoryError> {
        if self.template {
            let start = self.base;
            if base != start {
                self.object = self.object.next_page((base - start) / PAGE_SIZE)?;
            }
            self.template = false;
            self.base = base;
        }
        Ok(())
    }
    pub(super) fn resolve(&mut self, base: u64) {
        if self.try_resolve(base).is_err() {
            self.template = false;
            self.base = base;
            // A provider unable to supply a mapped page faults on access.
            self.object = Arc::new(BeyondAnonymousEnd {
                object: new_backing_identity(),
                index: 0,
                may_write: self.object.writable(),
            });
        }
    }
    pub(super) fn into_template(mut self, base: u64) -> Self {
        debug_assert!(!self.private_copy && !self.shared && self.base == base);
        self.template = true;
        self
    }
    pub(super) fn account_rebound(&mut self) {
        drop(self.fault.replace(FaultState::Empty));
    }
    pub(super) fn copy_failed(&self, error: MemoryError) {
        drop(self.fault.replace(FaultState::CopyFailed(error)));
    }
    pub(super) fn take_copy_error(&self) -> Result<(), MemoryError> {
        self.fault.with(|state| {
            if matches!(state, FaultState::CopyFailed(_)) {
                let FaultState::CopyFailed(error) = core::mem::take(state) else {
                    unreachable!()
                };
                return Err(error);
            }
            Ok(())
        })
    }
    pub(super) fn writer(
        &self,
        mm: &Mm,
        bytes: &Arc<SharedPage>,
        create: bool,
    ) -> Result<Option<Arc<crate::writeback::FileWrite>>, MemoryError> {
        let current = |state: &mut FaultState| match state {
            FaultState::Writer(w) if w.matches(mm, bytes) => Some(w.clone()),
            _ => None,
        };
        if let Some(writer) = self.fault.with(current) {
            return Ok(Some(writer));
        }
        if !create {
            return Ok(None);
        }
        let link = crate::writeback::FileWrite::new(mm, &self.object, bytes)?;
        let mut candidate = FaultState::Writer(link.clone());
        let winner = self.fault.with(|state| {
            if let Some(w) = current(state) {
                return Ok(w);
            }
            match state {
                FaultState::Empty | FaultState::Writer(_) => {
                    core::mem::swap(state, &mut candidate);
                    Ok(link)
                }
                _ => Err(MemoryError::InvalidRange),
            }
        })?;
        Ok(Some(winner))
    }
    pub(super) fn file_fault(&self) -> Option<Arc<FileFault>> {
        self.fault.with(|s| match s {
            FaultState::Source(f) => Some(f.clone()),
            _ => None,
        })
    }
    // Joined replacement. Any prior actor holds its original allocation.
    pub(super) fn bind_file_fault(&mut self, next: Option<Arc<FileFault>>) {
        drop(
            self.fault
                .replace(next.map_or(FaultState::Empty, FaultState::Source)),
        );
    }
    // Under a mapping loan, swap the observed generation only. Release
    // superseded objects after the caller drops its short slot loan.
    pub(super) fn install_file_fault(
        &self,
        observed: Option<&Arc<FileFault>>,
        next: &Arc<FileFault>,
    ) -> bool {
        self.fault.with(|s| {
            let same = match (&*s, observed) {
                (FaultState::Empty, None) => true,
                (FaultState::Source(f), Some(old)) => Arc::ptr_eq(f, old),
                _ => false,
            };
            if same {
                *s = FaultState::Source(next.clone());
            }
            same
        })
    }
    pub(super) fn private_current(&self) -> bool {
        self.private_copy && self.private_generation == self.object.invalidation_generation()
    }
    fn private_stale(&self) -> bool {
        self.private_copy && !self.private_current()
    }
    fn refault_charge(&self, original: &Arc<Charge>) -> Arc<Charge> {
        loop {
            let observed = self.fault.with(|slot| slot.clone());
            let generation = self.object.invalidation_generation();
            if let FaultState::Refault(ticket) = &observed {
                let (previous, charge) = &**ticket;
                if *previous == generation {
                    return charge.clone();
                }
            }
            // Retirement is idempotent. Prepare an absent ticket (no RSS
            // or physical admission) outside publication. A late initializer
            // must never overwrite a subsequent generation's winning ticket.
            original.retire_mapping();
            let charge = original.fresh();
            let owners = self.object.mapped_residents();
            if let Some(owners) = owners {
                owners.attach(&charge, true, self.base);
            }
            let mut prepared = FaultState::Refault(Arc::new((generation, charge.clone())));
            if self.fault.with(|slot| {
                let unchanged = match (&*slot, &observed) {
                    (FaultState::Empty, FaultState::Empty) => true,
                    (FaultState::Refault(a), FaultState::Refault(b)) => Arc::ptr_eq(a, b),
                    (FaultState::Source(a), FaultState::Source(b)) => Arc::ptr_eq(a, b),
                    (FaultState::Writer(a), FaultState::Writer(b)) => Arc::ptr_eq(a, b),
                    (FaultState::CopyFailed(_), FaultState::CopyFailed(_)) => true,
                    _ => false,
                };
                if unchanged {
                    core::mem::swap(slot, &mut prepared);
                }
                unchanged
            }) {
                return charge;
            }
            if let Some(owners) = owners {
                owners.detach(&charge);
            }
        }
    }
    pub(super) fn attach(&self, charge: &Arc<Charge>) {
        if !self.private_copy {
            if let Some(owners) = self.object.mapped_residents() {
                debug_assert!(!self.template);
                owners.attach(charge, !self.shared, self.base);
            } else {
                // A provider without membership publishes no eviction hints.
                // Preserve its original cold reclaimed(group) query.
                charge.observe_untracked();
            }
        }
    }
    pub(super) fn detach(&self, charge: &Arc<Charge>) {
        if self.private_copy {
            return;
        }
        if let Some(owners) = self.object.mapped_residents() {
            owners.detach(charge);
        }
    }
    pub(super) fn detached_copy(&mut self, charge: &Arc<Charge>) {
        self.detach(charge);
        self.bind_file_fault(None);
        self.private_copy = true;
        self.private_generation = self.object.invalidation_generation();
    }
}
impl Page {
    pub(super) fn inherit_on_fork(&self) -> bool {
        self.backing
            .as_ref()
            .is_none_or(|b| b.object.inherit_on_fork())
    }
    pub(super) fn access_charge(&self) -> alloc::borrow::Cow<'_, Arc<Charge>> {
        if let Some(backing) = self.backing.as_ref().filter(|b| b.private_stale()) {
            alloc::borrow::Cow::Owned(backing.refault_charge(&self.charge))
        } else {
            alloc::borrow::Cow::Borrowed(&self.charge)
        }
    }
    /// Original mm custody only. Old Views and byte pins keep their original
    /// physical lease; the root PTE rejoins the live backing with a fresh charge.
    pub(super) fn refresh_private_backing(&mut self) -> bool {
        let Some(backing) = self.backing.as_mut().filter(|b| b.private_stale()) else {
            return false;
        };
        let charge = backing.refault_charge(&self.charge);
        backing.account_rebound();
        backing.private_copy = false;
        self.charge = charge;
        self.bytes = Arc::new(PageBytes::Zero);
        self.data_revision = self.data_revision.wrapping_add(1);
        self.instruction_revision = self.instruction_revision.wrapping_add(1);
        true
    }
    pub(super) fn write_fault(&self, address: u64) -> Option<MemoryError> {
        self.backing
            .as_ref()
            .filter(|backing| backing.shared)
            .and_then(|backing| backing.object.write_fault(address))
    }
    pub(super) fn register_backing(&self) {
        if let Some(b) = &self.backing {
            b.attach(&self.charge);
        }
    }
    pub(super) fn parallel_changes_since(
        &self,
        generation: u64,
    ) -> Option<Vec<core::ops::Range<u64>>> {
        let backing = self.backing.as_ref()?.object.as_ref();
        if self.permissions.execute {
            backing.parallel_changes_since(generation)
        } else {
            backing.parallel_metadata_changes_since(generation)
        }
    }
    pub(super) fn parallel_domain(&self) -> Option<(u64, u64)> {
        let backing = self.backing.as_ref()?.object.as_ref();
        if !backing.parallel_versioned() {
            return None;
        }
        if self.permissions.execute {
            backing.parallel_change_domain()
        } else {
            backing.parallel_metadata_domain()
        }
    }
    #[inline]
    pub(super) fn check_backing(&self, address: u64) -> Result<(), MemoryError> {
        if let Some(b) = &self.backing {
            b.object.check(address)?;
        }
        Ok(())
    }
    /// An asynchronous provider must finish page-in before this mm records a
    /// resident page or starts COW. Resident/native providers keep their existing
    /// byte path; ordinary anonymous RAM never enters this backing-only branch.
    #[inline]
    pub(super) fn prepare_source(&self, address: u64) -> Result<(), MemoryError> {
        if let Some(b) = self
            .backing
            .as_ref()
            .filter(|b| b.shared || !b.private_current())
        {
            if !b.object.native_resident() {
                if let Some(source) = b.object.page_source() {
                    self.access_charge().check_available()?;
                    if source.requires_io() {
                        self.access_charge().major_fault();
                    }
                    source.load().map_err(|error| error.at_access(address))?;
                }
            }
        }
        Ok(())
    }
    pub(crate) fn shared_storage(&self) -> Option<alloc::sync::Arc<SharedPage>> {
        if let Some(b) = &self.backing {
            if b.shared || !b.private_current() {
                return b.object.shared_page();
            }
        }
        self.bytes.shared().cloned()
    }
    pub(super) fn shared_write_storage(&self) -> Option<alloc::sync::Arc<SharedPage>> {
        if self
            .backing
            .as_ref()
            .is_some_and(|b| !b.shared && !b.private_current())
        {
            return None;
        }
        self.shared_storage()
    }
    pub(super) fn detach_private(&mut self) -> Result<(), MemoryError> {
        self.refresh_private_backing();
        if let Some(b) = self
            .backing
            .as_mut()
            .filter(|b| !b.shared && !b.private_copy)
        {
            let mut page = [0; PAGE_SIZE as usize];
            b.object.read(0, &mut page)?;
            self.bytes = Arc::new(PageBytes::new(page));
            b.detached_copy(&self.charge);
        }
        Ok(())
    }
    // Fixed-size interpreter callers should compile resident copies to host
    // loads/stores. Live backing and COW checks still run on every access.
    #[inline]
    pub(super) fn read_bytes(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
        if let Some(b) = &self.backing {
            if b.shared || !b.private_current() {
                self.prepare_source(0)?;
                if b.object.charge_reads() {
                    self.access_charge().ensure()?;
                }
                return b.object.read(offset, out);
            }
        }
        self.charge.read_anonymous()?;
        self.bytes.copy_read(offset, out);
        Ok(())
    }
    #[inline]
    pub(super) fn write_bytes(&mut self, offset: usize, bytes: &[u8]) -> Result<(), MemoryError> {
        if let Some(b) = self.backing.as_ref().filter(|b| b.shared) {
            return b.object.write(offset, bytes);
        }
        self.detach_private()?;
        Arc::make_mut(&mut self.bytes).copy_write(offset, bytes);
        Ok(())
    }
}
// Only the anonymous mapping constructor owns the entire fixed-size
// shmem extent. Arbitrary vectors of named pages need not be contiguous.
enum MappingObjects {
    Linear(Arc<dyn PageBacking>),
    Pages(Vec<Arc<dyn PageBacking>>),
}
#[derive(Clone, Copy)]
enum Sharing {
    Private,
    Shared,
    Shmem(u64),
}
impl From<bool> for Sharing {
    fn from(shared: bool) -> Self {
        if shared {
            Self::Shared
        } else {
            Self::Private
        }
    }
}

impl Memory {
    pub fn mapping_expandable(&self, address: u64) -> bool {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().mapping_expandable(address);
        }
        self.mapping_attributes(address).is_none_or(|page| {
            page.backing
                .as_ref()
                .is_none_or(|backing| backing.object.expandable())
        })
    }
    pub(super) fn check_mapping_boundary(&self, address: u64) -> Result<(), MemoryError> {
        let base = address & !(PAGE_SIZE - 1);
        if let Some(page) = self.mapping_attributes(base) {
            if let Some((offset, _)) = page
                .backing
                .as_ref()
                .and_then(|b| b.object.indivisible_mapping())
            {
                if offset != 0
                    || address != base
                    || page
                        .backing
                        .as_ref()
                        .is_some_and(|b| b.template && b.base != base)
                {
                    return Err(MemoryError::InvalidRange);
                }
            }
        }
        Ok(())
    }
    pub fn mapping_dumpable(&self, address: u64) -> bool {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().mapping_dumpable(address);
        }
        !self
            .owner
            .mm
            .region_layout
            .read()
            .policy
            .nodump
            .contains(address)
            && self.backing_dumpable(address)
    }
    pub(super) fn backing_dumpable(&self, address: u64) -> bool {
        self.mapping_attributes(address)
            .and_then(|p| p.backing.as_ref())
            .is_none_or(|b| b.object.dumpable())
    }
    pub fn map_backed(
        &mut self,
        address: u64,
        objects: Vec<Arc<dyn PageBacking>>,
        shared_mapping: bool,
        permissions: Permissions,
        fixed: bool,
    ) -> Result<(), MemoryError> {
        let len = (objects.len() as u64)
            .checked_mul(PAGE_SIZE)
            .ok_or(MemoryError::Limit)?;
        self.install_backed(
            address,
            len,
            MappingObjects::Pages(objects),
            shared_mapping.into(),
            permissions,
            fixed,
        )
    }
    pub fn map_linear(
        &mut self,
        address: u64,
        len: u64,
        source: Arc<dyn PageBacking>,
        shared_mapping: bool,
        permissions: Permissions,
        fixed: bool,
    ) -> Result<(), MemoryError> {
        if !source.linear_mapping() {
            return Err(MemoryError::InvalidRange);
        }
        self.install_backed(
            address,
            len,
            MappingObjects::Linear(source),
            shared_mapping.into(),
            permissions,
            fixed,
        )
    }
    fn install_backed(
        &mut self,
        address: u64,
        len: u64,
        objects: MappingObjects,
        sharing: Sharing,
        permissions: Permissions,
        fixed: bool,
    ) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().install_backed(
                address,
                len,
                objects,
                sharing,
                permissions,
                fixed,
            );
        }
        let providers = match &objects {
            MappingObjects::Linear(source) => core::slice::from_ref(source),
            MappingObjects::Pages(pages) => pages.as_slice(),
        };
        let shared_mapping = !matches!(sharing, Sharing::Private);
        let end = Self::mapping_end(address, len)?;
        if permissions.execute && providers.iter().any(|backing| !backing.executable()) {
            return Err(MemoryError::Permission {
                address,
                access: Access::Execute,
            });
        }
        if permissions.write && providers.iter().any(|b| !b.may_write(shared_mapping)) {
            return Err(MemoryError::Permission {
                address,
                access: Access::Write,
            });
        }
        let cpu_safe = providers.iter().all(|object| object.cpu_borrow_safe());
        let external_code = permissions.execute
            && providers
                .iter()
                .any(|object| object.external_code_updates());
        let async_sources = providers
            .iter()
            .any(|object| object.page_source().is_some());
        let source = &providers[0];
        let origin = if let Sharing::Shmem(inode) = sharing {
            region_layout::Origin::SharedAnon(inode, Some(len))
        } else if let Some(info) = source.proc_file() {
            region_layout::Origin::File(info)
        } else if let Some(id) = source.proc_shmem_inode() {
            region_layout::Origin::SharedAnon(id, None)
        } else {
            region_layout::Origin::Other
        };
        let mapping = region_layout::Mapping {
            end,
            offset: source.parallel_domain_offset().unwrap_or(0),
            origin,
            shared: shared_mapping,
            write_only: false,
            may_write: source.may_write(shared_mapping),
            may_execute: source.executable(),
            name: None,
        };
        if !fixed && !self.is_free(address, len) {
            return Err(MemoryError::Overlap(address));
        }
        self.admit_region(address, end, Some(permissions), Some(&mapping))?;
        if fixed {
            self.unmap_inner(address, end)?;
        }
        self.publish_vma(
            address,
            end,
            permissions,
            |layout| layout.origins.insert(address, mapping),
            |mm| match objects {
                MappingObjects::Linear(source) => {
                    let mut page = mm.anonymous_page(permissions);
                    page.backing = Some(Backed::provider(source, shared_mapping, address));
                    let original = &mut *mm.owner;
                    original
                        .anonymous
                        .insert(address, end, page, &original.mm.account);
                    mm.note_anonymous_change(address, end);
                }
                MappingObjects::Pages(objects) => {
                    // A non-linear source already supplies the actual page
                    // objects. Install each mapping once, with a fresh ticket.
                    let zero = Arc::new(PageBytes::Zero);
                    for (i, object) in objects.into_iter().enumerate() {
                        let base = address + i as u64 * PAGE_SIZE;
                        let mut page = mm.mapping_page(permissions, zero.clone());
                        page.backing = Some(Backed::new(object, shared_mapping, base));
                        page.register_backing();
                        mm.insert_owned_page(base, page);
                    }
                }
            },
        );
        #[cfg(any(feature = "software-execution", test))]
        {
            self.project_small_mapping(address, len);
            self.refresh_mapping_mmu(address, len);
        }
        self.invalidate_translations();
        self.owner.has_backings = true;
        self.owner.cpu_borrow_safe &= cpu_safe;
        self.owner.has_external_code |= external_code;
        if async_sources {
            self.owner.mm.note_async_provider();
        }
        Ok(())
    }
    pub fn prepare_sync(&self, address: u64, len: u64) -> Result<SyncRange, MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().prepare_sync(address, len);
        }
        let end = Self::mapping_end(address, len)?;
        self.check_mapped_range(address, end)?;
        SyncRange::capture(
            self.owner
                .pages
                .range(address..end)
                .filter_map(|(_, &frame)| {
                    self.owner.frames[frame]
                        .as_ref()
                        .expect("page")
                        .backing
                        .as_ref()
                        .filter(|b| b.shared)
                        .map(|b| &b.object)
                })
                .chain(anonymous::shared_sources(
                    &self.owner.anonymous.ranges,
                    address,
                    end,
                )),
        )
    }
    pub fn sync_range(&self, address: u64, len: u64) -> Result<(), MemoryError> {
        self.prepare_sync(address, len)?.run()
    }
    /// Take only resources detached by completed structural edits. Failed
    /// edits and holes cannot redirect this work to a replacement mapping.
    pub fn take_closed_resources(&mut self) -> Vec<Arc<dyn SyncResource>> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().take_closed_resources();
        }
        core::mem::take(&mut self.owner.closed_resources)
            .into_values()
            .collect()
    }
    /// Attach an original mm resource to final retirement. Ordinary unmap and
    /// fork neither execute nor inherit it; shared-mm owners use the same root.
    pub fn retain_mm_close_resource(&mut self, key: u64, resource: Arc<dyn SyncResource>) {
        if let Some(shared) = self.owner.shared() {
            shared.borrow_mut().retain_mm_close_resource(key, resource);
            return;
        }
        self.owner.mm_close_resources.entry(key).or_insert(resource);
    }
    /// Final-mm close retains mm and inode resources before address-space
    /// destruction. Private COW mappings never write back to their files.
    pub fn close_resources(&self) -> Vec<Arc<dyn SyncResource>> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().close_resources();
        }
        let mut seen = BTreeSet::new();
        self.owner
            .mm_close_resources
            .values()
            .cloned()
            .chain(
                self.owner
                    .pages
                    .values()
                    .filter_map(|&frame| {
                        let backing = self.owner.frames[frame].as_ref()?.backing.as_ref()?;
                        backing.shared.then_some(&backing.object)
                    })
                    .chain(anonymous::shared_sources(
                        &self.owner.anonymous.ranges,
                        0,
                        ADDRESS_LIMIT,
                    ))
                    .filter_map(|object| {
                        let key = object.sync_key();
                        if key.is_some_and(|key| seen.contains(&key)) {
                            return None;
                        }
                        let resource = object.close_resource()?;
                        if let Some(key) = key {
                            seen.insert(key);
                        }
                        Some(resource)
                    }),
            )
            .collect()
    }
    pub fn resident(&self, address: u64, len: u64) -> Result<Vec<u8>, MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().resident(address, len);
        }
        let end = Self::mapping_end(address, len)?;
        let layout = self.owner.mm.region_layout.read().index.clone();
        anonymous::resident(
            &self.owner.anonymous.ranges,
            &layout,
            self.owner
                .pages
                .range(address..end)
                .map(|(&a, &slot)| (a, slot)),
            address,
            end,
            |base, frame| {
                let page = self.owner.frames[frame].as_ref().expect("page");
                if page.check_backing(base).is_ok() {
                    page.charge
                        .pte_present(page.bytes.shared().map(Arc::as_ref))
                } else {
                    Ok(0)
                }
            },
        )
    }
    pub fn discard(&mut self, address: u64, len: u64) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().discard(address, len);
        }
        self.discard_inner(address, len, false)
    }
    pub(crate) fn discard_for_reaper(&mut self, address: u64, len: u64) -> Result<(), MemoryError> {
        self.discard_inner(address, len, true)
    }
    fn discard_inner(&mut self, address: u64, len: u64, reaper: bool) -> Result<(), MemoryError> {
        let end = Self::mapping_end(address, len)?;
        self.check_mapped_range(address, end)?;
        if !reaper && self.owner.mm.locks.overlaps(address, end) {
            return Err(MemoryError::InvalidRange);
        }
        self.flush_before_edit()?;
        if let Some(faults) = self.owner.mm.userfaults.as_ref() {
            faults.remove(address, end, false, None);
        }
        self.invalidate_proc_reads(address, end);
        self.invalidate_sparse_translations();
        // Discard replaces contents without changing permissions. Include
        // executable templates even when the range has no resident pages.
        self.advance_vma_code(address, end, None);
        self.retire_anonymous_range(address, end);
        for (a, mut r) in self.owner.anonymous.extract(address, end) {
            let template = Arc::make_mut(&mut r.template);
            template.page.instruction_revision = self.owner.code_revision;
            if let Some(b) = &mut template.page.backing {
                if let Some(hole) = b.object.after_discard() {
                    *b = Backed::provider(hole, b.shared, a);
                }
            }
            template.store = anonymous::Store::new(self.owner.mm.account.clone());
            self.owner.anonymous.insert_template(a, r.end, r.template);
        }
        self.note_anonymous_change(address, end);
        let original = &mut *self.owner;
        let track = original.projected() || original.mm.tracking_mappings();
        for (&base, &frame) in original.pages.range(address..end) {
            let page = original.frames[frame].as_mut().expect("page");
            if let Some(backing) = &mut page.backing {
                if let Some(hole) = backing.object.after_discard() {
                    backing.detach(&page.charge);
                    backing.object = hole;
                    backing.private_copy = false;
                    backing.account_rebound();
                    page.charge.retire_mapping();
                    page.charge = page.charge.fresh();
                } else if backing.shared {
                    continue;
                }
            }
            if track {
                original.edits.explicit.insert(base);
            }
            page.bytes = Arc::new(PageBytes::Zero);
            if page.backing.as_ref().is_none_or(|b| b.private_copy) {
                page.charge.retire_mapping();
                page.charge = page.charge.fresh();
            }
            if let Some(b) = page.backing.as_mut().filter(|b| b.private_copy) {
                b.private_copy = false;
                b.attach(&page.charge);
            }
            page.instruction_revision = original.code_revision;
        }
        #[cfg(any(feature = "software-execution", test))]
        self.refresh_mapping_mmu(address, len);
        self.invalidate_translations();
        self.owner.revision = self.owner.revision.wrapping_add(1);
        self.reclaim_unused();
        Ok(())
    }
    /// An old_size of zero can duplicate only a shared mapping. Validate
    /// before RLIMIT_AS so a private source still reports EINVAL at the limit.
    pub fn validate_alias_source(&self, address: u64) -> Result<(), MemoryError> {
        if let Some(mm) = self.owner.shared() {
            return mm.borrow().validate_alias_source(address);
        }
        if self.is_reserved(address & !(PAGE_SIZE - 1), PAGE_SIZE) {
            return Err(MemoryError::InvalidRange);
        }
        self.alias_source(address).map(|_| ())
    }
    fn alias_source(&self, address: u64) -> Result<(&Backed, Permissions), MemoryError> {
        let page = self
            .mapping_attributes(address)
            .ok_or(MemoryError::Unmapped(address))?;
        let source = page
            .backing
            .as_ref()
            .filter(|b| b.shared)
            .ok_or(MemoryError::InvalidRange)?;
        if !source.object.expandable() {
            return Err(MemoryError::BackingIo(14));
        }
        Ok((source, page.permissions))
    }
    /// Linux old_size == 0 duplicates the source VMA's backing and file offset.
    /// The caller has already removed a fixed destination, even if that removed the source.
    pub fn alias_shared_mapping(
        &mut self,
        old: u64,
        new: u64,
        len: u64,
    ) -> Result<(), MemoryError> {
        if let Some(mm) = self.owner.shared() {
            return mm.borrow_mut().alias_shared_mapping(old, new, len);
        }
        Self::mapping_end(old, PAGE_SIZE)?;
        Self::mapping_end(new, len)?;
        let (source, permissions) = self.alias_source(old)?;
        if old == new {
            return Err(MemoryError::Overlap(new));
        }
        let mut source = source.clone();
        source.try_resolve(old)?;
        let source = source.object;
        self.flush_before_edit()?;
        let (origins, policy) = {
            let layout = self.owner.mm.region_layout.read();
            (
                layout.origins.moved(old, PAGE_SIZE, new, len),
                layout.policy.moved(old, PAGE_SIZE, new, len),
            )
        };
        let locks = self.owner.mm.locks.moved(old, PAGE_SIZE, new, len);
        let attachments = self.owner.attachments.moved(old, PAGE_SIZE, new, len);
        if source.linear_mapping() {
            self.map_linear(new, len, source, true, permissions, false)?;
        } else {
            self.map_backed(new, source.pages(len)?, true, permissions, false)?;
        }
        self.publish_layout(|layout| {
            layout.origins.extend(origins);
            layout.policy.extend(policy);
        });
        self.owner.attachments.0.extend(attachments);
        self.owner.mm.locks.finish_move(new, len, new, len, locks);
        Ok(())
    }
    /// Transactional page-table movement; page bytes/backing identity are retained.
    pub fn remap(
        &mut self,
        old: u64,
        old_len: u64,
        new: u64,
        new_len: u64,
        fixed: bool,
    ) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().remap(old, old_len, new, new_len, fixed);
        }
        Self::mapping_end(old, old_len)?;
        Self::mapping_end(new, new_len)?;
        self.check_mapping_boundary(old)?;
        self.check_mapping_boundary(old + old_len)?;
        if new_len < old_len {
            self.check_mapping_boundary(old + new_len)?;
        }
        if fixed && old != new {
            self.check_mapping_boundary(new)?;
            self.check_mapping_boundary(new + new_len)?;
        }
        self.flush_before_edit()?;
        let (origins, policy) = {
            let layout = self.owner.mm.region_layout.read();
            (
                layout.origins.moved(old, old_len, new, new_len),
                layout.policy.moved(old, old_len, new, new_len),
            )
        };
        let moved_locks = self.owner.mm.locks.moved(old, old_len, new, new_len);
        let moved = self.owner.attachments.moved(old, old_len, new, new_len);
        let callback = if old != new {
            self.mapping_attributes(old)
                .and_then(|page| page.backing.as_ref())
                .map_or(Ok(None), |b| b.object.mapping_remap())?
        } else {
            None
        };
        let restore = callback.as_ref().map(|_| {
            let layout = self.owner.mm.region_layout.read();
            (
                layout.origins.moved(old, old_len, old, new_len),
                layout.policy.moved(old, old_len, old, new_len),
                self.owner.attachments.moved(old, old_len, old, new_len),
                self.owner.mm.locks.moved(old, old_len, old, new_len),
            )
        });
        let userfault = (old == new)
            .then(|| {
                self.owner
                    .mm
                    .userfaults
                    .as_ref()
                    .map(|faults| faults.in_place(old, old + old_len, old + new_len))
            })
            .flatten();
        self.remap_inner(old, old_len, new, new_len, fixed)?;
        if let Some(saved) = userfault {
            self.owner
                .mm
                .userfaults
                .as_ref()
                .unwrap()
                .restore_in_place(saved);
        }
        if let Some(callback) = callback {
            if let Err(error) = callback.remapped(self.owner.mm.identity, new) {
                // Linux has already discarded a fixed destination and any
                // truncated tail when a file mremap hook fails. Move back the
                // surviving source pages, preserving that same failure boundary.
                self.remap_inner(new, new_len, old, new_len, false)?;
                let (origins, policy, attachments, locks) = restore.unwrap();
                self.publish_layout(|layout| {
                    layout.origins.extend(origins);
                    layout.policy.extend(policy);
                });
                self.owner.attachments.0.extend(attachments);
                self.owner
                    .mm
                    .locks
                    .finish_move(old, old_len, old, new_len, locks);
                return Err(error);
            }
        }
        self.publish_layout(|layout| {
            layout.origins.extend(origins);
            layout.policy.remove(old, old + old_len);
            layout.policy.remove(new, new + new_len);
            layout.policy.extend(policy);
        });
        self.owner.attachments.0.extend(moved);
        self.owner
            .mm
            .locks
            .finish_move(old, old_len, new, new_len, moved_locks);
        Ok(())
    }
    fn install_moved_page(&mut self, base: u64, mut page: Page) {
        if let Some(backing) = &mut page.backing {
            backing.base = base;
        }
        page.register_backing();
        page.instruction_revision = self.owner.code_revision;
        self.insert_owned_page(base, page);
    }
    fn remap_inner(
        &mut self,
        old: u64,
        old_len: u64,
        new: u64,
        new_len: u64,
        fixed: bool,
    ) -> Result<(), MemoryError> {
        let old_end = Self::mapping_end(old, old_len)?;
        let new_end = Self::mapping_end(new, new_len)?;
        if fixed && old == new {
            return Err(MemoryError::InvalidRange);
        }
        if old != new && new < old_end && old < new_end {
            return Err(MemoryError::InvalidRange);
        }
        if self.is_reserved(old, old_len) {
            if old == new && new_len > old_len && !self.is_free(old_end, new_len - old_len) {
                return Err(MemoryError::Overlap(old_end));
            }
            if old != new && !fixed && !self.is_free(new, new_len) {
                return Err(MemoryError::Overlap(new));
            }
            self.admit_move(old, old_end, new, new_end, Permissions::NONE)?;
            self.unmap_inner(old, old_end)?;
            if fixed {
                self.unmap_inner(new, new_end)?;
            }
            return self.install_reservation(new, new_end);
        }
        self.check_mapped_range(old, old_end)?;
        if new_len > old_len && !self.mapping_expandable(old) {
            return Err(MemoryError::BackingIo(14));
        }
        let first = self
            .mapping_attributes(old)
            .ok_or(MemoryError::Unmapped(old))?;
        let (permissions, mapping, backed) =
            (first.permissions, first.mapping, first.backing.is_some());
        let mismatched = |p: &Page| {
            p.backing.is_some() != backed || p.permissions != permissions || p.mapping != mapping
        };
        if self.unbacked_intervals(old, old_end).next().is_some()
            || self
                .owner
                .anonymous
                .overlapping(old, old_end)
                .any(|(_, r)| mismatched(&r.template.page))
            || self
                .owner
                .pages
                .range(old..old_end)
                .any(|(_, &i)| mismatched(self.owner.frames[i].as_ref().unwrap()))
        {
            return Err(MemoryError::BackingIo(14));
        }
        if old == new && new_len > old_len && !self.is_free(old_end, new_len - old_len) {
            return Err(MemoryError::Overlap(old_end));
        }
        if old != new && !fixed && !self.is_free(new, new_len) {
            return Err(MemoryError::Overlap(new));
        }
        self.admit_move(old, old_end, new, new_end, permissions)?;
        // A VMA can contain a mixture of explicit and sparse pages.
        // Transfer just the covered owners. No other VMA is a party
        // to this move, and hidden holes need no zero descriptors.
        let retained_end = old_end.min(old + new_len);
        let relocated = self
            .owner
            .anonymous
            .overlaps(old, retained_end)
            .then(|| {
                self.owner
                    .anonymous
                    .relocated_store(old, retained_end, new, &self.owner.mm.account)
            })
            .transpose()?;
        // Preserve distinct providers within the same mapping. In
        // particular, moving a discarded device span cannot recreate
        // the original pages, or discard its still-live neighbours.
        let mut spans = Vec::new();
        for (a, range) in self.owner.anonymous.overlapping(old, retained_end) {
            let start = a.max(old);
            let backing = range
                .template
                .page
                .backing
                .as_ref()
                .map(|b| b.relocated(start, old, new))
                .transpose()?;
            spans.push((
                new + (start - old),
                new + (range.end.min(retained_end) - old),
                backing,
            ));
        }
        let mut pages: Vec<_> = self
            .owner
            .pages
            .range(old..retained_end)
            .map(|(&base, &i)| {
                (
                    new + (base - old),
                    self.owner.frames[i].as_ref().unwrap().clone(),
                )
            })
            .collect();
        if new_len > old_len {
            let start = new + old_len;
            // Extend from the last provider, including an explicit tail
            // following a sparse prefix. Keep its original file offset.
            let tail = old_end - PAGE_SIZE;
            match &self.mapping_attributes(tail).unwrap().backing {
                None => spans.push((start, new_end, None)),
                Some(b) if b.object.linear_mapping() => {
                    spans.push((start, new_end, Some(b.relocated(tail, old, new)?)));
                }
                Some(last) => {
                    // A vector of unrelated providers has no common resolver.
                    // Validate every new object before moving any old page.
                    for base in (start..new_end).step_by(PAGE_SIZE as usize) {
                        let object = last.object.next_page(1 + (base - start) / PAGE_SIZE)?;
                        let mut page = self.anonymous_page(permissions);
                        page.mapping = mapping;
                        page.backing = Some(Backed::new(object, last.shared, base));
                        pages.push((base, page));
                    }
                }
            }
        }
        #[cfg(any(feature = "software-execution", test))]
        if !pages.is_empty() {
            self.retire_cpu_aliases();
        }
        if fixed {
            self.unmap_inner(new, new_end)?;
        }
        self.remove_mapping(old, old_end, Some(new..new_end))?;
        if old != new && backed {
            if let Some(store) = &relocated {
                store.relocate_cache_links();
            }
        }
        self.publish_vma(
            new,
            new_end,
            permissions,
            |_| {},
            |mm| {
                for (base, page) in pages {
                    if let Some(b) = &page.backing {
                        mm.owner.cpu_borrow_safe &= b.object.cpu_borrow_safe();
                    }
                    mm.install_moved_page(base, page);
                }
                if spans.is_empty() {
                    return;
                }
                for (start, end, backing) in spans {
                    let mut page = mm.anonymous_page(permissions);
                    page.mapping = mapping;
                    page.backing = backing;
                    let store = relocated
                        .clone()
                        .unwrap_or_else(|| anonymous::Store::new(mm.owner.mm.account.clone()));
                    mm.owner.anonymous.insert_template(
                        start,
                        end,
                        Arc::new(anonymous::Template::new(page, store)),
                    );
                }
                mm.note_anonymous_change(new, new_end);
            },
        );
        #[cfg(any(feature = "software-execution", test))]
        self.project_small_mapping(new, new_len);
        #[cfg(any(feature = "software-execution", test))]
        self.refresh_mapping_mmu(new, new_len);
        self.invalidate_translations();
        Ok(())
    }
}

struct AnonymousData {
    owners: MappedResidents,
    bytes: Arc<SharedPage>,
    identity: u64,
}
impl AnonymousData {
    fn zero() -> Self {
        Self {
            owners: Default::default(),
            bytes: Arc::new(SharedPage::zero()),
            identity: new_backing_identity(),
        }
    }
}

struct AnonymousExtent {
    inode: u64,
    pages: trames_shared::memory::SparsePages<AnonymousData>,
}
#[derive(Clone)]
enum Extent {
    Linear(Arc<AnonymousExtent>),
    // The segment and its attachments retain the directory. A detached
    // CPU pin keeps its data, never an inode or a cycle through that inode.
    Named(alloc::sync::Weak<NamedPages>, u64),
    Fixed(Arc<SharedQueue>),
}
struct AnonymousPage {
    extent: Extent,
    data: Arc<AnonymousData>,
    index: u64,
    may_write: bool,
}
impl core::ops::Deref for AnonymousPage {
    type Target = AnonymousData;
    fn deref(&self) -> &AnonymousData {
        &self.data
    }
}
impl AnonymousPage {
    fn first(count: u64, may_write: bool) -> Arc<Self> {
        let pages = trames_shared::memory::SparsePages::new(count);
        let data = pages
            .resolve(0, AnonymousData::zero)
            .expect("nonempty mapping");
        Arc::new(Self {
            extent: Extent::Linear(Arc::new(AnonymousExtent {
                inode: data.identity,
                pages,
            })),
            data,
            index: 0,
            may_write,
        })
    }
}
// A shared anonymous VMA has a fixed shmem object size. mremap may extend
// its virtual range past EOF, and only an actual access there raises SIGBUS.
struct BeyondAnonymousEnd {
    may_write: bool,
    object: u64,
    index: u64,
}
impl PageBacking for BeyondAnonymousEnd {
    fn fixed_storage(&self) -> bool {
        true
    }
    fn linear_mapping(&self) -> bool {
        true
    }
    fn parallel_key(&self) -> Option<(u64, u64)> {
        Some((self.object, self.index))
    }
    fn parallel_versioned(&self) -> bool {
        true
    }
    fn cpu_borrow_safe(&self) -> bool {
        true
    }
    fn check(&self, address: u64) -> Result<(), MemoryError> {
        Err(MemoryError::Bus(address))
    }
    fn read(&self, offset: usize, _: &mut [u8]) -> Result<(), MemoryError> {
        Err(MemoryError::Bus(offset as u64))
    }
    fn write(&self, offset: usize, _: &[u8]) -> Result<(), MemoryError> {
        Err(MemoryError::Bus(offset as u64))
    }
    fn sync(&self) -> Result<(), MemoryError> {
        Ok(())
    }
    fn sync_required(&self) -> bool {
        false
    }
    fn version(&self) -> u64 {
        0
    }
    fn writable(&self) -> bool {
        self.may_write
    }
    fn next_page(&self, pages: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
        Ok(Arc::new(Self {
            object: self.object,
            may_write: self.may_write,
            index: self
                .index
                .checked_add(pages)
                .ok_or(MemoryError::InvalidRange)?,
        }))
    }
}
/// A named segment shares the ordinary anonymous page provider across independent
/// attachments, and retains modified pages between detach and reattach.
#[derive(Default)]
pub struct SharedAnonymousPages(Arc<NamedPages>);
struct NamedPages {
    inode: u64,
    count: AtomicU64,
    pages: trames_shared::memory::RetainedIndex<AnonymousPage>,
}
impl Default for NamedPages {
    fn default() -> Self {
        Self {
            inode: new_backing_identity(),
            count: AtomicU64::new(0),
            pages: Default::default(),
        }
    }
}
impl NamedPages {
    fn page(self: &Arc<Self>, index: u64) -> Option<Arc<dyn PageBacking>> {
        if index >= self.count.load(Ordering::Relaxed) {
            return None;
        }
        Some(self.pages.get_or_insert_with(index.into(), || {
            Arc::new(AnonymousPage {
                extent: Extent::Named(Arc::downgrade(self), self.inode),
                data: Arc::new(AnonymousData::zero()),
                index,
                may_write: true,
            })
        }))
    }
}
/// A fixed shared queue has one physical page array. Kernel producers use
/// the bytes directly. Mapped consumers use the ordinary shmem provider.
pub struct SharedQueue {
    pages: Vec<Arc<AnonymousData>>,
    remap: Option<Arc<dyn MappingRemap>>,
}
impl SharedQueue {
    pub fn new(count: usize) -> Self {
        Self {
            pages: (0..count)
                .map(|_| Arc::new(AnonymousData::zero()))
                .collect(),
            remap: None,
        }
    }
    pub fn bind(mut self, owner: Arc<dyn MappingRemap>) -> Arc<Self> {
        self.remap = Some(owner);
        Arc::new(self)
    }
    pub fn page(self: &Arc<Self>, index: usize) -> Arc<dyn PageBacking> {
        Arc::new(AnonymousPage {
            extent: Extent::Fixed(self.clone()),
            data: self.pages[index].clone(),
            index: index as u64,
            may_write: true,
        })
    }
}
impl core::ops::Index<usize> for SharedQueue {
    type Output = SharedPage;
    fn index(&self, index: usize) -> &SharedPage {
        &self.pages[index].bytes
    }
}
impl SharedAnonymousPages {
    /// Shared kernel queue storage has a fixed extent even after mremap.
    pub fn fixed_mapping(count: usize) -> Vec<Arc<dyn PageBacking>> {
        let queue = Arc::new(SharedQueue::new(count));
        (0..count).map(|index| queue.page(index)).collect()
    }
    pub fn first(&self, count: u64) -> Option<Arc<dyn PageBacking>> {
        if count == 0 {
            return None;
        }
        self.0.count.fetch_max(count, Ordering::Relaxed);
        self.0.page(0)
    }
    pub fn mapping(&self, count: usize) -> Vec<Arc<dyn PageBacking>> {
        self.0.count.fetch_max(count as u64, Ordering::Relaxed);
        (0..count).map(|i| self.page(i).unwrap()).collect()
    }
    pub fn page(&self, index: usize) -> Option<Arc<dyn PageBacking>> {
        self.0.page(index as u64)
    }
    pub fn resident_pages(&self) -> u64 {
        let mut count = 0;
        self.0
            .pages
            .visit(|p| count += u64::from(!p.bytes.unmaterialized_zero()));
        count
    }
}
impl SharedPage {
    /// Keep a canonical page as a cold source. Private writable mappings
    /// should copy its bytes on first access, not when freezing the CPU view.
    pub fn retained_source(self: &Arc<Self>) -> Arc<dyn PageSource> {
        Arc::new(RetainedPageSource(self.clone()))
    }
}
struct RetainedPageSource(alloc::sync::Arc<SharedPage>);
impl PageSource for RetainedPageSource {
    fn load(&self) -> Result<alloc::sync::Arc<SharedPage>, MemoryError> {
        Ok(self.0.clone())
    }
}
impl PageBacking for AnonymousPage {
    fn device_anonymous(&self) -> bool {
        self.may_write
            && matches!(self.extent, Extent::Linear(_))
            && self.owners.0.inspect(|owners| {
                owners
                    .iter()
                    .filter(|v| v.strong_count() != 0)
                    .take(2)
                    .count()
                    <= 1
            })
    }
    fn fixed_storage(&self) -> bool {
        true
    }
    fn write_tracking(&self) -> WriteTracking {
        WriteTracking::Ram
    }
    fn parallel_commit_isolated(&self) -> bool {
        // A local VMA edit cannot replace a peer's retained allocation.
        // Coordinator access and workers use the same SharedPage guards.
        true
    }
    fn mapped_residents(&self) -> Option<&MappedResidents> {
        Some(&self.owners)
    }
    fn proc_dirty(&self) -> bool {
        !self.bytes.unmaterialized_zero()
    }
    fn proc_shmem_inode(&self) -> Option<u64> {
        Some(match &self.extent {
            Extent::Linear(e) => e.inode,
            Extent::Named(_, inode) => *inode,
            Extent::Fixed(q) => q.pages[0].identity,
        })
    }
    fn sync_required(&self) -> bool {
        false
    }
    fn parallel_versioned(&self) -> bool {
        // This provider never replaces its retained SharedPage allocation;
        // check() is infallible and version() already covers coordinator and
        // worker writes. Unrelated backing changes need no frame replacement.
        true
    }
    fn charge_reads(&self) -> bool {
        false
    }
    fn page_source(&self) -> Option<alloc::sync::Arc<dyn PageSource>> {
        Some(self.bytes.retained_source())
    }

    fn cpu_borrow_safe(&self) -> bool {
        true
    }
    fn native_resident(&self) -> bool {
        true
    }
    fn parallel_key(&self) -> Option<(u64, u64)> {
        Some((self.identity, 0))
    }
    fn futex_key(&self) -> Option<(u64, u64)> {
        match &self.extent {
            Extent::Linear(extent) => Some((extent.inode, self.index * PAGE_SIZE)),
            Extent::Named(_, inode) => Some((*inode, self.index * PAGE_SIZE)),
            Extent::Fixed(_) => self.parallel_key(),
        }
    }
    fn shared_page(&self) -> Option<alloc::sync::Arc<SharedPage>> {
        Some(self.bytes.clone())
    }
    fn publish_write(&self, _: usize, _: usize) -> Result<(), MemoryError> {
        self.bytes.version.fetch_add(1, Ordering::Relaxed);
        backing_changed();
        Ok(())
    }
    fn check(&self, _: u64) -> Result<(), MemoryError> {
        Ok(())
    }
    fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
        self.bytes
            .try_with_read(offset, out.len(), |bytes| out.copy_from_slice(bytes))?;
        Ok(())
    }
    fn write(&self, offset: usize, bytes: &[u8]) -> Result<(), MemoryError> {
        self.bytes
            .try_with_write(offset, bytes.len(), |out| out.copy_from_slice(bytes))?;
        backing_changed();
        Ok(())
    }
    fn with_read(
        &self,
        offset: usize,
        len: usize,
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, MemoryError> {
        self.bytes.try_with_read(offset, len, f)?;
        Ok(true)
    }
    fn with_write(
        &self,
        offset: usize,
        len: usize,
        f: &mut dyn FnMut(&mut [u8]),
    ) -> Result<bool, MemoryError> {
        self.bytes.try_with_write(offset, len, f)?;
        backing_changed();
        Ok(true)
    }
    fn sync(&self) -> Result<(), MemoryError> {
        Ok(())
    }
    fn version(&self) -> u64 {
        self.bytes.revision()
    }
    fn writable(&self) -> bool {
        self.may_write
    }
    fn mapping_remap(&self) -> Result<Option<Arc<dyn MappingRemap>>, MemoryError> {
        Ok(match &self.extent {
            Extent::Fixed(q) => q.remap.clone(),
            _ => None,
        })
    }
    fn expandable(&self) -> bool {
        !matches!(self.extent, Extent::Fixed(_))
    }
    fn executable(&self) -> bool {
        !matches!(&self.extent, Extent::Fixed(q) if q.remap.is_some())
    }
    fn linear_mapping(&self) -> bool {
        true
    }
    fn next_page(&self, pages: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
        let index = self
            .index
            .checked_add(pages)
            .ok_or(MemoryError::InvalidRange)?;
        // Only cold descriptor creation consults the extent. All aliases
        // subsequently use the same physical page without an index lock.
        let data = match &self.extent {
            Extent::Linear(e) => e.pages.resolve(index, AnonymousData::zero),
            Extent::Named(owner, _) => {
                let segment = owner.upgrade().ok_or(MemoryError::InvalidRange)?;
                if let Some(page) = segment.page(index) {
                    return Ok(page);
                }
                None
            }
            Extent::Fixed(q) => Some(
                q.pages
                    .get(index as usize)
                    .ok_or(MemoryError::BackingIo(14))?
                    .clone(),
            ),
        };
        let Some(data) = data else {
            return Ok(Arc::new(BeyondAnonymousEnd {
                object: self.proc_shmem_inode().unwrap(),
                may_write: self.may_write,
                index,
            }));
        };
        Ok(Arc::new(Self {
            extent: self.extent.clone(),
            data,
            index,
            may_write: self.may_write,
        }))
    }
}
impl Memory {
    pub fn map_shared_anonymous(
        &mut self,
        address: u64,
        len: u64,
        permissions: Permissions,
        fixed: bool,
    ) -> Result<(), MemoryError> {
        self.map_shared_anonymous_with_access(address, len, permissions, fixed, true)
    }
    pub fn map_shared_anonymous_with_access(
        &mut self,
        address: u64,
        len: u64,
        permissions: Permissions,
        fixed: bool,
        may_write: bool,
    ) -> Result<(), MemoryError> {
        Self::mapping_end(address, len)?;
        let source = AnonymousPage::first(len / PAGE_SIZE, may_write);
        let sharing = Sharing::Shmem(source.identity);
        self.install_backed(
            address,
            len,
            MappingObjects::Linear(source),
            sharing,
            permissions,
            fixed,
        )
    }
}

pub(super) fn revision_epoch() -> &'static AtomicU64 {
    &BACKING_REVISION
}
pub(super) fn external_epoch() -> &'static AtomicU64 {
    &EXTERNAL_REVISION
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn concurrent_named_attachments_keep_the_same_prefix() {
        let pages = SharedAnonymousPages::default();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for n in [1, 8, 4, 32, 17, 24, 16, 32] {
                let start = &start;
                let pages = &pages;
                scope.spawn(move || {
                    start.wait();
                    let mapping = pages.mapping(n);
                    assert_eq!(mapping.len(), n);
                    for (i, page) in mapping.iter().enumerate() {
                        assert!(Arc::ptr_eq(page, &pages.page(i).unwrap()));
                    }
                });
            }
        });
        assert!(pages.page(32).is_none());
        assert_eq!(pages.resident_pages(), 0);
    }
    #[test]
    fn rerun_shared_provider_requests_follow_the_live_mm() {
        let mut mm = Memory::default();
        let start = 1 << 34;
        mm.map_shared_anonymous(start, 1 << 36, Permissions::RW, false)
            .unwrap();
        let mut registry = crate::parallel::Registry::default();
        let previous = mm.memory_report();
        drop(mm.parallel_view(&mut registry).unwrap());
        mm.publish_joined().unwrap();
        mm.retire_memory_report();
        mm.renew_memory_report().unwrap();
        let live = mm.memory_report();
        assert!(!previous.alive());
        assert!(!live.same_resource(&previous));

        let view = mm.parallel_view(&mut registry).unwrap();
        let wait = match view.read_array::<1>(start) {
            Err(MemoryError::Pending(f)) => f.wait,
            other => panic!("new demand was not submitted: {other:?}"),
        };
        assert!(live.has_requested_reads());
        assert!(!previous.has_requested_reads());
        drop(view);
        mm.publish_joined().unwrap();
        assert!(mm.activate_proc_reads());
        assert!(wait.ready());
        assert_eq!(mm.read_array::<1>(start), Ok([0]));
    }

    #[test]
    fn sparse_worker_demand_joins_once_and_rejects_replaced_mappings() {
        let mut mm = Memory::default();
        let start = 1 << 34;
        let len = 1 << 36;
        let last = start + len - PAGE_SIZE;
        mm.map_shared_anonymous(start, len, Permissions::RW, false)
            .unwrap();
        assert!(mm.owner.pages.is_empty());
        assert_eq!(
            mm.advise_fork(start, len, 18),
            Err(MemoryError::InvalidRange)
        );
        let report = mm.memory_report();
        let mut registry = crate::parallel::Registry::default();
        let view = mm.parallel_view(&mut registry).unwrap();
        let demand = |at| match view.read_array::<1>(at) {
            Err(MemoryError::Pending(f)) => f.wait,
            other => panic!("{other:?}"),
        };
        let first = demand(last);
        let peer = demand(last + 17);
        assert!(Arc::ptr_eq(&first, &peer));
        let cancelled = demand(start);
        drop(cancelled);
        assert!(report.has_requested_reads());
        assert!(!mm.activate_proc_reads());
        drop(view);
        mm.publish_joined().unwrap();
        assert!(mm.activate_proc_reads());
        assert!(first.ready());
        assert_eq!(mm.owner.pages.len(), 1);
        let mut view = mm.parallel_view(&mut registry).unwrap();
        view.write_array(last, [11]).unwrap();
        let Err(MemoryError::Pending(stale)) = view.read_array::<1>(start) else {
            panic!()
        };
        drop(view);
        mm.publish_joined().unwrap();
        mm.map_shared_anonymous(start, len, Permissions::RW, true)
            .unwrap();
        assert!(mm.activate_proc_reads());
        assert!(stale.wait.ready());
        assert!(mm.owner.pages.is_empty());
        assert_eq!(mm.read_array::<1>(last), Ok([0]));
    }
    #[test]
    fn sparse_clusters_stop_at_protection_boundaries_without_charging_neighbors() {
        let mut mm = Memory::new(PAGE_SIZE as usize);
        let start = 1 << 28;
        let len = 1 << 34;
        mm.map_shared_anonymous(start, len, Permissions::RW, false)
            .unwrap();
        mm.protect(start + 32 * PAGE_SIZE, PAGE_SIZE, Permissions::NONE)
            .unwrap();
        let mut registry = crate::parallel::Registry::default();
        for offset in [0, PAGE_SIZE] {
            let v = mm.parallel_view(&mut registry).unwrap();
            let Err(MemoryError::Pending(f)) = v.read_array::<1>(start + offset) else {
                panic!()
            };
            drop(v);
            mm.publish_joined().unwrap();
            assert!(mm.activate_proc_reads());
            assert!(f.wait.ready());
        }
        assert_eq!(mm.owner.pages.len(), 32);
        assert_eq!(mm.resident_bytes(), 0);
        let mut v = mm.parallel_view(&mut registry).unwrap();
        v.write_array(start + 31 * PAGE_SIZE, [7]).unwrap();
        assert!(matches!(
            v.read_array::<1>(start + 32 * PAGE_SIZE),
            Err(MemoryError::Permission { .. })
        ));
        assert_eq!(mm.resident_bytes(), PAGE_SIZE as usize);
    }
    #[test]
    fn sparse_shared_split_alias_and_growth_keep_original_offsets() {
        let p = PAGE_SIZE;
        let (base, alias, len) = (1 << 36, 1 << 38, 1 << 35);
        let mut mm = Memory::default();
        mm.map_shared_anonymous_with_access(base, len, Permissions::R, false, false)
            .unwrap();
        assert!(matches!(
            mm.protect(base + p, len - p, Permissions::RW),
            Err(MemoryError::Permission { .. })
        ));
        mm.map_shared_anonymous(base, len, Permissions::RW, true)
            .unwrap();
        mm.unmap(base, p).unwrap();
        mm.alias_shared_mapping(base + p, alias, len).unwrap();
        let mut child = mm.clone();
        child.write_array(alias + len - 2 * p, [71]).unwrap();
        assert_eq!(mm.read_array::<1>(base + len - p), Ok([71]));
        assert_eq!(
            mm.shared_futex_key(alias + len - 2 * p),
            mm.shared_futex_key(base + len - p)
        );
        assert!(matches!(
            mm.read_array::<1>(alias + len - p),
            Err(MemoryError::Bus(_))
        ));
        mm.remap(base + p, len - p, base + p, 2 * len, false)
            .unwrap();
        assert_eq!(mm.read_array::<1>(base + len - p), Ok([71]));
        assert!(matches!(
            mm.read_array::<1>(base + len),
            Err(MemoryError::Bus(_))
        ));
        assert!(mm.owner.pages.len() < 10);
    }
    #[test]
    fn shared_anon_data_keeps_live_bytes_across_independent_commits() {
        let mut parent = Memory::default();
        parent
            .map_shared_anonymous(0x1000, 64 * PAGE_SIZE, Permissions::RW, false)
            .unwrap();
        let mut child = parent.clone();
        let mut registry = crate::parallel::Registry::default();
        // Fault in just the peer's slot before the independent writer runs.
        let cold = child.parallel_view(&mut registry).unwrap();
        let Err(MemoryError::Pending(fault)) = cold.read_array::<1>(0x2000) else {
            panic!("expected a cold software provider demand")
        };
        drop(cold);
        child.publish_joined().unwrap();
        assert!(child.activate_proc_reads());
        assert!(fault.wait.ready());
        assert_eq!(child.owner.pages.len(), 1);
        let peer = child.parallel_view(&mut registry).unwrap();
        assert_eq!(peer.read_array::<1>(0x2000), Ok([0]));
        assert!(peer.commit_domains().is_empty());
        drop(parent.parallel_view(&mut registry).unwrap());
        parent.publish_joined().unwrap();
        parent.write(0x2000, &[42]).unwrap();
        let view = parent.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<1>(0x2000).unwrap(), [42]);
        assert_eq!(peer.read_array::<1>(0x2000).unwrap(), [42]);
        drop(view);
        parent.publish_joined().unwrap();
        parent.unmap(0x2000, PAGE_SIZE).unwrap();
        assert_eq!(peer.read_array::<1>(0x2000).unwrap(), [42]);
    }
    #[test]
    fn fork_shares_anonymous_bytes_but_not_protections_or_mapping_table() {
        let mut m = Memory::default();
        m.map_shared_anonymous(0x1000, PAGE_SIZE, Permissions::RW, false)
            .unwrap();
        let mut child = m.clone();
        child.write_array(0x1000, [7; 8]).unwrap();
        assert_eq!(m.read_array::<8>(0x1000).unwrap(), [7; 8]);
        child.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        m.write_array(0x1000, [8; 8]).unwrap();
        assert_eq!(child.read_array::<8>(0x1000).unwrap(), [8; 8]);
        child.unmap(0x1000, PAGE_SIZE).unwrap();
        assert!(m.read_array::<8>(0x1000).is_ok());
    }
    #[test]
    fn shared_alias_retains_original_offset_bytes_and_mapping_locks() {
        let mut m = Memory::default();
        let base = 0x10000;
        let alias = 0x20000;
        let p = PAGE_SIZE;
        m.map_shared_anonymous(base, 3 * p, Permissions::RW, false)
            .unwrap();
        m.write_array(base + 2 * p, [37u8]).unwrap();
        m.set_range_lock(base + p, p, Some(true)).unwrap();
        m.alias_shared_mapping(base + p, alias, 3 * p).unwrap();
        assert_eq!(m.lock_mode_at(base + p), Some(true));
        assert_eq!(m.lock_mode_at(alias + 2 * p), Some(true));
        m.write_array(alias, [11u8]).unwrap();
        assert_eq!(m.read_array::<1>(base + p).unwrap(), [11]);
        m.unmap(base, 3 * p).unwrap();
        assert_eq!(m.read_array::<1>(alias + p).unwrap(), [37]);
        assert_eq!(
            m.read_array::<1>(alias + 2 * p),
            Err(MemoryError::Bus(alias + 2 * p))
        );
        m.map(base, p, Permissions::RW).unwrap();
        assert_eq!(
            m.alias_shared_mapping(base, base + p, p),
            Err(MemoryError::InvalidRange)
        );
    }
    #[test]
    fn failed_remap_is_atomic_and_success_preserves_bytes_and_zero_grows() {
        let mut m = Memory::new(PAGE_SIZE as usize * 4);
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.map(0x2000, PAGE_SIZE, Permissions::R).unwrap();
        m.write_array(0x1000, [3; 8]).unwrap();
        assert!(m
            .remap(0x1000, PAGE_SIZE, 0x1000, PAGE_SIZE * 2, false)
            .is_err());
        assert_eq!(m.read_array::<8>(0x1000).unwrap(), [3; 8]);
        assert!(m
            .remap(0x1000, PAGE_SIZE, 0x8000, ADDRESS_LIMIT, false)
            .is_err());
        assert!(m.is_free(0x8000, PAGE_SIZE * 3));
        m.remap(0x1000, PAGE_SIZE, 0x8000, PAGE_SIZE * 3, false)
            .unwrap();
        assert!(m.is_free(0x1000, PAGE_SIZE));
        assert_eq!(m.read_array::<8>(0x8000).unwrap(), [3; 8]);
        assert_eq!(m.read_array::<8>(0xa000).unwrap(), [0; 8]);
    }
}
