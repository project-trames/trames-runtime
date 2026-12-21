// SPDX-License-Identifier: GPL-3.0-or-later
//! CPU/native views between quiescent kernel checkpoints. Scoped page guards
//! stay on workers; mapping preparation shares original backing identities.
//! Mutable byte cells have an audited region-guard Sync boundary in page.rs.
mod access;
pub(super) mod anonymous;
mod commit;
mod edit;
use commit::prepare_frame;
pub use edit::{MappingRead, Remap};
#[cfg(test)]
mod exclusive;
mod hardware;
use crate::hardware::HardwareActors;
use crate::HardwareAdmission;
#[cfg(test)]
mod layout_tests;
mod mapping;
mod native;
#[cfg(feature = "native-code")]
mod native_shared;
mod observation;
mod operands;
pub(super) mod page;
#[cfg(test)]
mod readonly;
mod registry;
#[cfg(test)]
mod retirement;
#[cfg(test)]
mod scalar_tests;
#[cfg(test)]
mod sharing;
mod snapshot;
mod translation;
use translation::Entry as Translation;
mod raw_access;
mod read_pointer;
use super::*;
use alloc::sync::{Arc, Weak};

#[derive(Default)]
pub struct Registry {
    hardware: bool,
    hardware_cow: bool,
    shared: registry::SharedPages,
    code_epoch: Arc<AtomicU64>,
    pub metrics: Metrics,
}
#[derive(Default, Debug, Clone, Copy)]
pub struct Metrics {
    pub cache_hits: u64,
    pub dirty_refreshes: u64,
    pub full_rebuilds: u64,
    pub full_rebuild_pages: u64,
    pub backing_invalidations: u64,
    /// Joined checks of backing change domains and individual backing pages.
    pub backing_domain_checks: u64,
    pub backing_page_checks: u64,
    pub code_invalidations: u64,
    pub source_page_reads: u64,
    pub incremental_updates: u64,
    /// Content-only direct frames refreshed without rebuilding mapping metadata.
    pub direct_frame_refreshes: u64,
    pub incremental_pages: u64,
    /// Frames sharing the coordinator allocation, without byte transport.
    pub shared_frames: u64,
    pub copied_publish_bytes: u64,
    pub cow_detach_bytes: u64,
    /// Quiescent dispatches with one execution owner for private VM bytes.
    pub exclusive_private_views: u64,
    /// Dispatches sharing immutable private pages across CPUs of one VM.
    pub readonly_private_views: u64,
}
impl Metrics {
    pub fn merge(&mut self, other: Self) {
        self.cache_hits += other.cache_hits;
        self.dirty_refreshes += other.dirty_refreshes;
        self.full_rebuilds += other.full_rebuilds;
        self.full_rebuild_pages += other.full_rebuild_pages;
        self.backing_invalidations += other.backing_invalidations;
        self.backing_domain_checks += other.backing_domain_checks;
        self.backing_page_checks += other.backing_page_checks;
        self.code_invalidations += other.code_invalidations;
        self.source_page_reads += other.source_page_reads;
        self.incremental_updates += other.incremental_updates;
        self.direct_frame_refreshes += other.direct_frame_refreshes;
        self.incremental_pages += other.incremental_pages;
        self.shared_frames += other.shared_frames;
        self.copied_publish_bytes += other.copied_publish_bytes;
        self.cow_detach_bytes += other.cow_detach_bytes;
        self.exclusive_private_views += other.exclusive_private_views;
        self.readonly_private_views += other.readonly_private_views;
    }
}

// A descriptor holds at most one export, deferred source, or fork.
// A slot fork borrows the original charge's one first-store decision.
// A sparse fork uses the resident's existing withdrawal protocol.
enum Loaded {
    Source(crate::residency::Resolution),
    Constant(crate::residency::Resolution),
    Fork(Arc<SharedPage>, Arc<crate::residency::Resolution>),
    Sparse(Arc<SharedPage>, crate::residency::Resolution),
}
impl Default for Loaded {
    fn default() -> Self {
        Self::Source(Default::default())
    }
}
impl Loaded {
    fn original(&self) -> Option<&Arc<SharedPage>> {
        match self {
            Self::Fork(original, _) | Self::Sparse(original, _) => Some(original),
            _ => None,
        }
    }
    fn get(&self) -> Option<&Arc<SharedPage>> {
        match self {
            Self::Constant(_) => None,
            Self::Source(bytes) | Self::Sparse(_, bytes) => bytes.get(),
            Self::Fork(_, bytes) => bytes.get(),
        }
    }
    fn exported(&self) -> Option<&Arc<SharedPage>> {
        match self {
            Self::Constant(bytes) => bytes.get(),
            _ => None,
        }
    }
    fn publish_original(&self, bytes: &Arc<SharedPage>) {
        let slot = match self {
            Self::Fork(_, slot) => &**slot,
            Self::Sparse(_, slot) => slot,
            _ => unreachable!(),
        };
        slot.get_or_publish(|| bytes.clone());
    }
}
pub(super) struct ConcurrentPage {
    identity: u64,
    constant: Option<Arc<PageBytes>>,
    bytes: Option<Arc<page::MutablePage>>,
    loaded: Loaded,
    source: Option<Arc<dyn PageSource>>,
    source_generation: u64,
    private_source: bool,
    version: AtomicU64,
    executable: core::sync::atomic::AtomicBool,
    code_epoch: Arc<AtomicU64>,
}
impl Drop for ConcurrentPage {
    fn drop(&mut self) {
        if *self.executable.get_mut() {
            if let Some(storage) = self.bytes.as_ref() {
                storage.unwatch_code();
            }
        }
    }
}
impl ConcurrentPage {
    fn observe_code(&self) {
        if !self.executable.swap(true, Ordering::Relaxed) {
            if let Some(storage) = self.bytes.as_ref() {
                storage.watch_code();
            }
        }
    }
    fn shared(bytes: Arc<SharedPage>, code_epoch: Arc<AtomicU64>) -> Self {
        Self {
            identity: bytes.identity,
            bytes: Some(bytes),
            loaded: Default::default(),
            source: None,
            source_generation: 0,
            private_source: false,
            constant: None,
            version: AtomicU64::new(0),
            executable: core::sync::atomic::AtomicBool::new(false),
            code_epoch,
        }
    }
    fn deferred(
        identity: u64,
        source: Arc<dyn PageSource>,
        private_source: bool,
        code_epoch: Arc<AtomicU64>,
    ) -> Self {
        let source_generation = source.generation();
        Self {
            identity,
            constant: None,
            bytes: None,
            loaded: Default::default(),
            source: Some(source),
            source_generation,
            private_source,
            version: AtomicU64::new(0),
            executable: core::sync::atomic::AtomicBool::new(false),
            code_epoch,
        }
    }
    fn forked(
        original: Arc<SharedPage>,
        epoch: Arc<AtomicU64>,
        resolution: Option<Arc<crate::residency::Resolution>>,
    ) -> Self {
        // The read-only physical owner stays pinned, including across a
        // failing allocation. Only this mm can publish a private successor.
        let mut page = Self::from_storage(None, None, epoch);
        page.identity = original.identity;
        page.loaded = match resolution {
            Some(split) => Loaded::Fork(original, split),
            None => Loaded::Sparse(original, Default::default()),
        };
        page
    }
    pub(super) fn mutable(&self) -> Option<&Arc<page::MutablePage>> {
        self.bytes
            .as_ref()
            .or_else(|| self.loaded.get())
            .or_else(|| self.loaded.original())
    }
    fn load(&self) -> Result<(), MemoryError> {
        if self.source.is_none() {
            return Ok(());
        }
        if self.loaded.get().is_none() {
            if let Some(source) = &self.source {
                let page = source.load()?;
                let page = if self.private_source {
                    Arc::new(if page.unmaterialized_zero() {
                        SharedPage::zero()
                    } else {
                        SharedPage::new(page.snapshot())
                    })
                } else {
                    page
                };
                // One retained winner; losing first-access proposals are simply
                // dropped. No coordinator or busy-wait service is introduced.
                let Loaded::Source(slot) = &self.loaded else {
                    unreachable!()
                };
                let _ = slot.set(page);
            }
        }
        Ok(())
    }
    fn dirty(&self) -> u64 {
        self.mutable()
            .map_or(0, |page| page.dirty.load(Ordering::Relaxed))
    }
    fn version(&self) -> &AtomicU64 {
        self.mutable().map_or(&self.version, |bytes| &bytes.version)
    }
    fn instruction_revision(&self) -> u64 {
        self.mutable()
            .map_or_else(
                || self.version.load(Ordering::Acquire),
                |bytes| bytes.revision(),
            )
            .wrapping_add(if self.private_source {
                0
            } else {
                self.source
                    .as_ref()
                    .map_or(0, |source| source.instruction_revision())
            })
    }
    fn new(
        bytes: [u8; PAGE_SIZE as usize],
        zero: bool,
        constant: bool,
        code_epoch: Arc<AtomicU64>,
        slot: Option<Arc<mmu::Slot>>,
    ) -> Self {
        let immutable = if constant {
            Some(Arc::new(if let Some(slot) = &slot {
                if zero {
                    slot.initialize_zero();
                } else {
                    slot.initialize(&bytes);
                }
                PageBytes::from_slot(slot.clone())
            } else if zero {
                PageBytes::Zero
            } else {
                PageBytes::new(bytes)
            }))
        } else {
            None
        };
        let mutable = if constant {
            None
        } else {
            Some(Arc::new(if zero {
                page::MutablePage::new_zero(slot)
            } else if let Some(slot) = slot {
                page::MutablePage::new_mapped(bytes, slot)
            } else {
                page::MutablePage::new(bytes)
            }))
        };
        Self::from_storage(immutable, mutable, code_epoch)
    }
    fn from_storage(
        immutable: Option<Arc<PageBytes>>,
        mutable: Option<Arc<page::MutablePage>>,
        code_epoch: Arc<AtomicU64>,
    ) -> Self {
        Self {
            identity: new_backing_identity(),
            loaded: if immutable.is_some() {
                Loaded::Constant(Default::default())
            } else {
                Loaded::default()
            },
            constant: immutable,
            bytes: mutable,
            source: None,
            source_generation: 0,
            private_source: false,
            version: AtomicU64::new(0),
            executable: core::sync::atomic::AtomicBool::new(false),
            code_epoch,
        }
    }
    fn changed(
        &self,
        state: &mut page::Guard<'_>,
        offset: usize,
        len: usize,
        preserve_version: bool,
    ) {
        if len == 0 {
            return;
        }
        let storage = self.mutable().expect("writable physical bytes");
        storage.observed_write();
        // One bit per 64-byte fragment. No unrelated clean bytes are written
        // back over an alias; full-page snapshots would lose concurrent edits.
        let first = offset / 64;
        let last = (offset + len - 1) / 64;
        let mask = (u64::MAX >> (63 - (last - first))) << first;
        // Backing/hardware byte-version consumers retain their original token.
        // Anonymous data with no code or monitor observer needs no per-store RMW.
        if preserve_version
            || self.executable.load(Ordering::Relaxed)
            || state.has_reservations_in(mask)
        {
            let version = if state.is_exclusive() {
                let next = self.version().load(Ordering::Relaxed).wrapping_add(1);
                // One private actor; the epoch/channel handoff publishes metadata
                // with the bytes. No per-store inter-CPU fence or RMW is required.
                self.version().store(next, Ordering::Relaxed);
                next
            } else {
                self.version()
                    .fetch_add(1, Ordering::Release)
                    .wrapping_add(1)
            };
            state.invalidate(offset, len, version);
        }
        // Only the joined coordinator clears dirty bits. Once this region is
        // dirty in an epoch, another RMW per store/copy adds no information.
        if storage.dirty.load(Ordering::Relaxed) & mask != mask {
            if state.is_exclusive() {
                storage.dirty.store(
                    storage.dirty.load(Ordering::Relaxed) | mask,
                    Ordering::Relaxed,
                );
            } else {
                storage.dirty.fetch_or(mask, Ordering::Relaxed);
            }
        }
        if self.executable.load(Ordering::Relaxed) {
            self.code_epoch.fetch_add(1, Ordering::Release);
        }
    }
    fn refresh(&self, bytes: &[u8; PAGE_SIZE as usize]) -> Result<(), MemoryError> {
        if self.constant.is_some() {
            return Ok(());
        }
        // A joined content refresh may reach a deferred page that no worker
        // touched. Materialize via its original source/COW contract first.
        self.load()?;
        let mut guard = self
            .mutable()
            .expect("mutable page")
            .lock(0, PAGE_SIZE as usize);
        {
            // A coordinator ABA write invalidates reservations even if bytes match.
            guard.write(0, PAGE_SIZE as usize).copy_from_slice(bytes);
            let version = self
                .version()
                .fetch_add(1, Ordering::Release)
                .wrapping_add(1);
            guard.invalidate(0, PAGE_SIZE as usize, version);
            if self.executable.load(Ordering::Relaxed) {
                self.code_epoch.fetch_add(1, Ordering::Release);
            }
        }
        Ok(())
    }
}
// A write has one destination. A fork source is retained by the original
// COW owners. A shared alias names the actual provider without keeping it
// mapped after withdrawal. Only a shared provider can reject a VMA write.
#[derive(Clone)]
enum WriteTarget {
    Private,
    Fork(Weak<PageBytes>),
    Shared(Weak<dyn PageBacking>),
    Denied(MemoryError),
}
impl WriteTarget {
    fn fork(&self) -> Option<&Weak<PageBytes>> {
        match self {
            Self::Fork(source) => Some(source),
            _ => None,
        }
    }
    fn shared(&self) -> bool {
        matches!(self, Self::Shared(_) | Self::Denied(_))
    }
    fn error(&self) -> Option<&MemoryError> {
        match self {
            Self::Denied(error) => Some(error),
            _ => None,
        }
    }
}

// Keep actual access facts in the first cache line, independently of Rust's
// default field reordering. No extra alignment/padding allocation is required.
#[repr(C)]
pub(super) struct Frame {
    pub(super) bytes: Arc<ConcurrentPage>,
    pub(super) charge: Arc<Charge>,
    base: u64,
    root_frame: usize,
    permissions: Permissions,
    private_access: u8,
    direct: bool,
    backed: bool,
    has_backing: bool,
    dynamic_code: bool,
    code_revision: u64,
    data_revision: AtomicU64,
    backing_version: AtomicU64,
    native_retryable: core::sync::atomic::AtomicBool,
    native_one_shot: core::sync::atomic::AtomicBool,
    native_live_private: core::sync::atomic::AtomicBool,
    proc_anonymous: core::sync::atomic::AtomicBool,
    backing_domain: Option<(u64, u64)>,
    error: Option<MemoryError>,
    target: WriteTarget,
    #[cfg(feature = "native-code")]
    lazy_cpu: trames_shared::Published<Option<mmu::LazyPage>>,
}

impl Frame {
    // The original page already owns ordinary anonymous and resident
    // shared bytes. Retain only a split or temporary write buffer which
    // has not yet reached its destination. Pin before publishing the bit.
    #[inline]
    fn hold_write(&self) {
        if let Some(source) = self.write_source() {
            self.charge
                .hold_write(self.bytes.mutable().expect("writer storage"), source);
        }
    }
    #[inline]
    fn write_source(&self) -> Option<crate::residency::WriteSource> {
        use crate::residency::WriteSource;
        if !self.direct {
            Some(WriteSource::Copy)
        } else if self.target.fork().is_some() {
            Some(WriteSource::Split)
        } else if self.bytes.source.is_some() {
            Some(WriteSource::Deferred)
        } else {
            None
        }
    }
    #[inline]
    fn pending_fork(&self) -> bool {
        self.target.fork().is_some() && self.bytes.loaded.get().is_none()
    }
    #[inline]
    fn admits_write(&self) -> bool {
        !self.pending_fork() && self.target.error().is_none()
    }
    /// Same VM/storage, changed software permissions. Retain the old storage
    /// protocol and private bits: an old raw writer or guarded reader can still
    /// finish its admitted scope. In particular do not infer physical sharing
    /// from the additional old-cohort Arcs, or promote RW -> R to Rust immutability.
    fn with_permissions(&self, permissions: Permissions) -> Self {
        Self {
            bytes: self.bytes.clone(),
            charge: self.charge.clone(),
            base: self.base,
            root_frame: self.root_frame,
            permissions,
            private_access: self.private_access,
            direct: self.direct,
            backed: self.backed,
            has_backing: self.has_backing,
            dynamic_code: false,
            code_revision: self.code_revision,
            data_revision: AtomicU64::new(self.data_revision.load(Ordering::Relaxed)),
            backing_version: AtomicU64::new(self.backing_version.load(Ordering::Relaxed)),
            native_retryable: core::sync::atomic::AtomicBool::new(permissions.write),
            native_one_shot: core::sync::atomic::AtomicBool::new(true),
            native_live_private: core::sync::atomic::AtomicBool::new(false),
            proc_anonymous: core::sync::atomic::AtomicBool::new(true),
            backing_domain: self.backing_domain,
            error: self.error.clone(),
            target: self.target.clone(),
            #[cfg(feature = "native-code")]
            lazy_cpu: trames_shared::Published::new(),
        }
    }
    /// # Safety
    /// Every actor of this VM is idle under try_private_epoch's original contract.
    unsafe fn prepare_stripes(&self) -> bool {
        if self.permissions.write && self.private_access & PrivateMode::Exclusive as u8 != 0 {
            if let Some(page) = self.bytes.mutable() {
                // SAFETY: original physical uniqueness excludes other VMs,
                // backing providers and retained byte capabilities.
                return unsafe { page.prepare_stripes() };
            }
        }
        false
    }
    unsafe fn prepare_raw(&self) -> bool {
        if cfg!(target_arch = "aarch64")
            && self.permissions.write
            && !self.permissions.execute
            && !self.has_backing
            && self.direct
            && self.private_access & PrivateMode::Exclusive as u8 != 0
        {
            if let Some(page) = self.bytes.mutable() {
                if page.raw_compatible() && page.has_reservations() {
                    return true;
                }
                return unsafe { page.prepare_raw() };
            }
        }
        false
    }
    fn lazy_cpu_address(&self) -> usize {
        #[cfg(feature = "native-code")]
        {
            self.lazy_cpu
                .get()
                .and_then(Option::as_ref)
                .map_or(0, mmu::LazyPage::address)
        }
        #[cfg(not(feature = "native-code"))]
        {
            0
        }
    }
    fn refresh_content_metadata(&self, page: &Page) {
        self.proc_anonymous
            .store(page.proc_anonymous(), Ordering::Relaxed);
        self.native_retryable
            .store(page.native_retryable(), Ordering::Relaxed);
        self.native_one_shot
            .store(page.native_one_shot(), Ordering::Relaxed);
        self.native_live_private.store(
            page.backing
                .as_ref()
                .is_some_and(|backing| !backing.shared && !backing.private_copy && !self.direct),
            Ordering::Relaxed,
        );
        self.data_revision
            .store(page.data_revision, Ordering::Relaxed);
        self.backing_version.store(
            page.backing
                .as_ref()
                .map_or(0, |backing| backing.object.version()),
            Ordering::Relaxed,
        );
    }
}
fn shared_futex_page_key(page: &Page) -> Option<(u64, u64)> {
    page.backing
        .as_ref()
        .filter(|b| b.shared)
        .and_then(|b| b.object.parallel_key())
}
fn direct_matches(page: &Page, frame: &Frame) -> bool {
    let backing = page
        .backing
        .as_ref()
        .filter(|b| b.shared || !b.private_current());
    // A deferred shared source may first become resident on a worker. The
    // original root Page still owns that source, rather than a resident byte
    // alias. Joining those writes must not demand a second materialization.
    if !frame.bytes.private_source
        && frame.bytes.source.as_ref().is_some_and(|source| {
            backing
                .and_then(|b| b.object.page_source())
                .is_some_and(|original| {
                    Arc::ptr_eq(&original, source)
                        && original.generation() == frame.bytes.source_generation
                })
        })
    {
        return true;
    }
    let storage = backing.and_then(|b| b.object.shared_page());
    storage
        .as_ref()
        .or_else(|| page.bytes.shared())
        .zip(frame.bytes.mutable())
        .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
}

use trames_execution::memory::dirty::DirtyPages;

pub(super) struct Snapshot {
    va_limit: u64,
    pub(super) anonymous: anonymous::Anonymous,
    interpreter: Option<Box<operands::Interpreter>>,
    hardware_cow: bool,
    dynamic_code: bool,
    dynamic_code_pages: usize,
    external_code: bool,
    backings: snapshot::BackingIndex,
    backing_revision: u64,
    code_identity: u64,
    code_revision: u64,
    frames: crate::slots::Sparse<Frame>,
    // One bit per virtual frame, independent of the physical dirty fragments.
    // Workers mark reached frames; only the joined coordinator clears bits.
    dirty_pages: Arc<DirtyPages>,
    translations: trames_shared::Published<Box<translation::Translations>>,
    // Last field: retire the generation after all its cached capabilities.
    users: Generation,
}
pub(super) struct SnapshotCache {
    pub(super) snapshot: Arc<Snapshot>,
    source_revision: u64,
    source_fork_epoch: u64,
    source_backing_revision: u64,
}
impl SnapshotCache {
    pub(super) fn hardware(&self) -> bool {
        self.snapshot.hardware()
    }
    pub(super) fn instruction_epoch(&self) -> Option<&AtomicU64> {
        self.snapshot
            .dynamic_code
            .then_some(self.snapshot.anonymous.code_epoch().as_ref())
    }

    #[cfg(test)]
    pub(super) fn anonymous_frame_cached(&self, address: u64) -> bool {
        self.snapshot.anonymous.cached(address).is_some()
    }
    pub(super) fn shrink_joined_hardware_cache(&mut self) {
        if let Some(snapshot) = Arc::get_mut(&mut self.snapshot).filter(|s| s.hardware()) {
            debug_assert!(!snapshot.dirty_pages.pending());
            snapshot.invalidate_tlb_epoch();
            snapshot.anonymous.shrink_hardware_cache();
        }
    }
    pub(super) fn code_epoch(&self) -> u64 {
        if self.snapshot.dynamic_code {
            self.snapshot.anonymous.code_epoch().load(Ordering::Acquire)
        } else {
            0
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum PrivateMode {
    Guarded = 0,
    Exclusive = 1,
    ReadOnly = 2,
}

/// A previously checked worker page, read through its original residency and
/// byte-ownership rules. This is metadata, never a borrowed guest byte pointer.
#[derive(Clone, Copy, Debug)]
pub struct InterpreterRead {
    frame: core::ptr::NonNull<Frame>,
    mode: PrivateMode,
    raw: bool,
    direct_read: Option<core::ptr::NonNull<ReadLease>>,
}
#[derive(Default)]
struct ReadLease {
    // Worker-local, initialized only after the zero has materialized. None is a
    // permanent opaque/hardware decline, not an empty logical zero pointer.
    reader: core::cell::OnceCell<Option<Arc<page::ReadDescriptor>>>,
}
impl ReadLease {
    fn pointer(&self, storage: &page::MutablePage) -> Option<*const u8> {
        self.reader
            .get_or_init(|| storage.read_descriptor())
            .as_ref()?
            .pointer()
    }
}
/// The original mm's all-generation View lifetime and optional idle waiters.
/// The readiness object is allocated only when a real retirement must wait.
#[derive(Default)]
pub(super) struct Users {
    generations: core::sync::atomic::AtomicUsize,
    count: core::sync::atomic::AtomicUsize,
    idle: trames_shared::Published<Arc<trames_shared::Readiness>>,
}
/// One token per immutable execution generation, not per task. A live
/// edit holds the current snapshot and the original Memory exclusively.
/// Older snapshots can disappear concurrently, but a new one cannot
/// appear until the original Memory is released. Two independent View
/// counters could spuriously compare equal during a concurrent drop.
struct Generation(Arc<Users>);
impl Generation {
    fn new(users: &Arc<Users>) -> Self {
        users.generations.fetch_add(1, Ordering::Relaxed);
        Self(users.clone())
    }
    fn sole(&self) -> bool {
        self.0.generations.load(Ordering::Acquire) == 1
    }
}
impl core::ops::Deref for Generation {
    type Target = Users;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl Drop for Generation {
    fn drop(&mut self) {
        self.0.generations.fetch_sub(1, Ordering::Release);
    }
}
// A loan from an active anonymous mapping keeps the exact Frame until its
// caller crosses a mutable boundary. Metadata borrows can coexist across
// revisions at the same address, so retain those by allocation identity.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
enum Pin {
    Anonymous(u64),
    Metadata(usize),
}

/// An admitted user mapping. Only software execution owns operand
/// translations and interpreter leases. Send, never Sync.
// Place the snapshot, operand base and access modes together. Hardware
// mapping tokens are never needed for a software operand hit.
#[repr(C)]
pub struct View {
    snapshot: Arc<Snapshot>,
    operands: Option<translation::ActiveOperands>,
    mm: Option<Arc<Mm>>,
    private_mode: PrivateMode,
    hardware_mode: bool,
    hardware_actors: HardwareActors,
    raw_enabled: bool,
    stack_limits: Option<Arc<regions::MemoryPolicy>>,
    nodes: vma_policy::NodePolicies,
    publication: Option<Arc<layout::Publication>>,
    // Cold borrowed metadata survives row collisions until the mutable scope
    // boundary. Hot rows own their exact anonymous Frames, not the whole mm.
    scoped_frames: core::cell::RefCell<trames_shared::collections::HashMap<Pin, Arc<Frame>>>,
}
/// Clone a worker-local view over the same frozen address space, with its own
/// translation cells. This is a shared-VM view, not a process fork.
impl Clone for View {
    fn clone(&self) -> Self {
        let mut view = Self::from_mapping(
            self.mm.as_ref().expect("live mm"),
            self.snapshot.clone(),
            self.publication.clone(),
            self.nodes.clone(),
            self.operands.is_some(),
        );
        view.stack_limits.clone_from(&self.stack_limits);
        view.hardware_mode = self.hardware_mode;
        view
    }
}
impl Drop for View {
    fn drop(&mut self) {
        self.retire_raw_writes();
        self.scoped_frames.get_mut().clear();
        self.retire_tlb();
        // A waiter observing the final release must be able to replace the
        // backend immediately, even if this generation remains cached.
        drop(self.mm.take());
        if self.snapshot.users.count.fetch_sub(1, Ordering::Release) == 1 {
            if let Some(idle) = self.snapshot.users.idle.get() {
                idle.notify_atomic();
            }
        }
    }
}
impl View {
    pub fn mm(&self) -> &Mm {
        self.mm.as_deref().expect("live mm")
    }
    pub fn bind_stack_limits(&mut self, limits: Arc<regions::MemoryPolicy>) {
        self.stack_limits = Some(limits);
    }
    /// Cold scheduler metadata, with no guest byte access or provider callback.
    /// VMs sharing a mapped backing must quiesce together before consuming its
    /// dirty publication. Private anonymous VMs remain independent.
    pub fn commit_domains(&self) -> BTreeSet<(u8, u64)> {
        self.snapshot.backings.commit_domains()
    }
    fn new(
        mm: &Arc<Mm>,
        snapshot: Arc<Snapshot>,
        publication: Option<Arc<layout::Publication>>,
        nodes: vma_policy::NodePolicies,
    ) -> Self {
        // The backing format alone does not grant CPU execution rights.
        let software = !snapshot.hardware();
        Self::from_mapping(mm, snapshot, publication, nodes, software)
    }
    fn from_mapping(
        mm: &Arc<Mm>,
        snapshot: Arc<Snapshot>,
        publication: Option<Arc<layout::Publication>>,
        nodes: vma_policy::NodePolicies,
        software: bool,
    ) -> Self {
        snapshot.users.count.fetch_add(1, Ordering::Relaxed);
        let operands = software.then(|| translation::ActiveOperands::acquire(&snapshot));
        Self {
            stack_limits: None,
            mm: Some(mm.clone()),
            snapshot,
            nodes,
            publication,
            private_mode: PrivateMode::Guarded,
            hardware_mode: false,
            operands,
            hardware_actors: HardwareActors::Unverified,
            raw_enabled: false,
            scoped_frames: Default::default(),
        }
    }
    /// Bind layout-stop readiness before publishing this execution actor.
    /// A writer already accepted before subscription latches this signal too.
    pub fn subscribe_layouts(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Vec<trames_shared::IoSubscription> {
        self.publication
            .as_ref()
            .map_or_else(Vec::new, |p| p.subscribe(signal))
    }
    pub fn layout_requested(&self) -> bool {
        self.publication.as_ref().is_some_and(|p| p.pending())
    }
    /// A complete hardware cohort may restore write access to the same
    /// physical page. Replacing the page still requires exclusive custody.
    ///
    /// # Safety
    /// All original mm owners must be stopped and admitted together. Do
    /// not fork, clone views or access the original mm until the cohort
    /// rejoins. Views from earlier generations disqualify this admission.
    pub unsafe fn admit_hardware_epoch(views: &mut [&mut Self]) {
        let Some(first) = views.first() else { return };
        if !first.hardware_mode || !first.snapshot.hardware_cow {
            return;
        }
        let actors = if first.snapshot.users.count.load(Ordering::Acquire) != views.len()
            || views
                .iter()
                .any(|v| !v.hardware_mode || !Arc::ptr_eq(&v.snapshot, &first.snapshot))
        {
            HardwareActors::Unverified
        } else if views.len() == 1 {
            HardwareActors::One
        } else {
            HardwareActors::Multiple
        };
        for view in views {
            view.hardware_actors = actors;
        }
    }
    /// Admit the private-page fast path for one joined runtime epoch.
    /// Returns false if any other View of this VM survives, across generations.
    ///
    /// # Safety
    /// Until this View returns/drops, at most one thread may access its private
    /// byte storage/monitor metadata at a time. The caller must not clone the
    /// View, dispatch another CPU in this VM, fork, or access
    /// coordinator private bytes concurrently. A stopped caller may transfer
    /// this very View to a service thread and back, after ending its borrows.
    /// Mapping changes require joined custody, except edit_anonymous_live on an
    /// opted-in software backend with bounded loan-revocation polls and syscall
    /// completion through finish_mapping_edit.
    /// Shared/custom backings and physically shared fork pages never qualify.
    pub unsafe fn try_exclusive_private(&mut self) -> bool {
        if let Some(operands) = &mut self.operands {
            operands.loans.scope = None;
        }
        self.private_mode = PrivateMode::Guarded;
        if self.operands.is_none() || self.hardware_mode {
            return false;
        }
        if self.snapshot.users.count.load(Ordering::Acquire) != 1 {
            return false;
        }
        self.private_mode = PrivateMode::Exclusive;
        self.operands.as_mut().unwrap().loans.scope = Some(crate::InterpreterScope::new());
        true
    }
    pub fn exclusive_private_enabled(&self) -> bool {
        self.private_mode == PrivateMode::Exclusive
    }
    /// Admit all dispatched Views of one frozen VM as a single epoch.
    /// One View receives private read/write ownership; multiple Views can read
    /// immutable private pages without region locks, while RW pages stay guarded.
    ///
    /// # Safety
    /// Every coordinator Memory handle of this VM must be controlled by the
    /// caller. No coordinate byte/monitor access, fork or View
    /// cloning may occur until all these Views are dropped. Parked service
    /// actors may move their caller's same View, after ending scoped borrows.
    /// This set must contain every execution actor of the VM. Admission checks
    /// identical snapshots and the all-generations View count, not host aliases.
    /// Mapping edits use joined custody or the same explicitly admitted live
    /// protocol described by try_exclusive_private; arbitrary source edits are
    /// still forbidden. The live index retains the cohort's storage protocol.
    pub unsafe fn try_private_epoch(views: &mut [&mut Self]) -> bool {
        unsafe { Self::admit_epoch::<false>(views) }
    }
    /// # Safety
    /// Same complete-cohort custody as try_private_epoch. Additionally every
    /// CPU/kernel/native atomic uses atomic_op/exclusive_read/exclusive_write;
    /// no opaque atomic_update or native exclusive byte callback can run until
    /// the cohort is retired. No new View or external page owner may appear.
    pub unsafe fn try_shared_raw_epoch(views: &mut [&mut Self]) -> bool {
        unsafe { Self::admit_epoch::<true>(views) }
    }
    unsafe fn admit_epoch<const RAW: bool>(views: &mut [&mut Self]) -> bool {
        for view in views.iter_mut() {
            if let Some(operands) = &mut view.operands {
                operands.loans.scope = None;
            }
            view.retire_raw_writes();
            view.raw_enabled = false;
            view.private_mode = PrivateMode::Guarded;
        }
        let Some(first) = views.first() else {
            return false;
        };
        if views
            .iter()
            .any(|v| v.operands.is_none() || v.hardware_mode)
            || first.snapshot.users.count.load(Ordering::Acquire) != views.len()
            || views
                .iter()
                .any(|v| !Arc::ptr_eq(&first.snapshot, &v.snapshot))
        {
            return false;
        }
        let mut reset_epoch = None;
        let snapshot = &first.snapshot;
        if let Some(interpreter) = snapshot
            .interpreter
            .as_ref()
            .filter(|i| views.len() > 1 && i.fast_reads)
        {
            let translations = snapshot.translations();
            let anonymous_epoch = interpreter.anonymous.frame_generation();
            let epoch = translations.tlb_epoch.load(Ordering::Relaxed);
            let full = interpreter.striped_tlb_epoch.load(Ordering::Relaxed) != epoch
                || interpreter.prepared_raw.load(Ordering::Relaxed) != RAW;
            if full
                || interpreter.striped_anonymous_epoch.load(Ordering::Relaxed) != anonymous_epoch
            {
                let mut changed = false;
                let mut invalidate = |base| {
                    changed = true;
                    // Only affected cells, not whole 64KiB tables. All these
                    // worker-local Cells belong to this complete idle cohort.
                    for view in views.iter() {
                        view.clear_cached_page(base);
                    }
                };
                // SAFETY: original complete idle/physical-private admission.
                unsafe {
                    if full {
                        for frame in snapshot.frames.iter() {
                            if if RAW {
                                frame.prepare_raw()
                            } else {
                                frame.prepare_stripes()
                            } {
                                invalidate(frame.base);
                            }
                        }
                    }
                    interpreter.anonymous.prepare_backend::<RAW>(
                        &snapshot.anonymous,
                        full,
                        &mut invalidate,
                    );
                }
                let epoch = if changed {
                    // SAFETY: every affected active cell was cleared; cached
                    // epochs below retag all actors before releasing the cohort.
                    let epoch = unsafe { translations.invalidate_admitted_tlb_epoch() };
                    reset_epoch = Some(epoch);
                    epoch
                } else {
                    epoch
                };
                interpreter.prepared_raw.store(RAW, Ordering::Relaxed);
                interpreter
                    .striped_tlb_epoch
                    .store(epoch, Ordering::Relaxed);
                interpreter
                    .striped_anonymous_epoch
                    .store(anonymous_epoch, Ordering::Relaxed);
            }
        }
        if let Some(epoch) = reset_epoch {
            for view in views.iter_mut() {
                let active = view.operands.as_mut().unwrap();
                active.loans.epoch = epoch;
                active.actor.acknowledge(epoch);
            }
        }
        let mode = if views.len() == 1 {
            PrivateMode::Exclusive
        } else {
            PrivateMode::ReadOnly
        };
        for view in views {
            view.private_mode = mode;
            view.operands.as_mut().unwrap().loans.scope = Some(crate::InterpreterScope::new());
            view.raw_enabled = RAW
                && view.snapshot.fast_reads()
                && cfg!(target_arch = "aarch64")
                && !view.userfaults_active();
        }
        true
    }
    pub fn readonly_private_enabled(&self) -> bool {
        self.private_mode == PrivateMode::ReadOnly
    }
}

impl Registry {
    pub fn use_hardware(&mut self) {
        self.hardware = true;
    }
    /// The backend supports local fork faults and synchronous withdrawal
    /// of inactive roots. All other backends keep their existing admission.
    pub fn use_hardware_cow(&mut self) {
        self.use_hardware();
        self.hardware_cow = true;
    }
}
impl Memory {
    /// Cold filesystem-layout ownership only. This walks mapped provider
    /// metadata, never guest bytes or an ordinary CPU/data path.
    pub fn uses_backing_domains(&self, domains: &alloc::collections::BTreeSet<u64>) -> bool {
        if domains.is_empty() {
            return false;
        }
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().uses_backing_domains(domains);
        }
        self.owner.frames.iter().flatten().any(|page| {
            page.backing.as_ref().is_some_and(|backing| {
                backing
                    .object
                    .parallel_change_domain()
                    .is_some_and(|(id, _)| domains.contains(&id))
                    || backing
                        .object
                        .parallel_metadata_domain()
                        .is_some_and(|(id, _)| domains.contains(&id))
            })
        })
    }
    pub fn prepare_hardware(&mut self) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().prepare_hardware();
        }
        // Pins retain the original SharedPage, never a cached byte pointer.
        // Its complete region guard serializes cold storage transfer, and each
        // later pin access enters the existing HardwareStorage borrow gate.
        if !self.parallel_views_quiescent() {
            return Err(MemoryError::BackingIo(95));
        }
        if self.owner.parallel_cache.is_none() && !self.owner.pages.is_empty() {
            self.write_set().ok_or(MemoryError::BackingIo(11))?;
        }
        // The original address space can prepare and reconcile an
        // installed hardware root without any execution projection.
        self.prepare_mappings();
        // No live views. Discard any software projection inherited from a
        // standalone embedding before canonical storage can move to RAM.
        self.owner.mmu = None;
        if let Some(cache) = &mut self.owner.parallel_cache {
            if let Some(snapshot) = Arc::get_mut(&mut cache.snapshot) {
                // No live View: retire derived canonical read addresses before
                // Heap -> Hardware can free their allocation. Keep spare table
                // allocations; the next borrower clears their old-generation rows.
                snapshot.invalidate_tlb_epoch();
            } else if let Some(translations) = cache.snapshot.translations.get() {
                // A retained non-View snapshot may still own metadata. At this
                // quiescent boundary no worker can return another stale table.
                drop(translations.tlbs.replace(Vec::new()));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

// Cold manual-benchmark controls. These change only this View's derived cache;
// no production field, branch or per-access instrumentation is added.
#[cfg(feature = "bench-internals")]
impl View {
    pub fn benchmark_disable_cached_alias(&mut self, address: u64) -> Result<usize, MemoryError> {
        let base = address & !(PAGE_SIZE - 1);
        if self.operands.is_none() {
            return Err(MemoryError::InvalidRange);
        }
        let mut entry = self.operand_translation(address, Access::Read)?;
        let original = entry.cpu;
        entry.cpu = 0;
        self.operands().entry(base).set(entry);
        Ok(original)
    }
    pub fn benchmark_private_access(&self, address: u64) -> Result<u8, MemoryError> {
        Ok(self.private_mode as u8 & self.frame(address, Access::Read)?.private_access)
    }
    pub fn benchmark_cached_alias(&self, address: u64) -> Option<usize> {
        let base = address & !(PAGE_SIZE - 1);
        let entry = self.operands.as_ref()?.entry(base).get();
        entry.matches(base, Translation::VALID).then_some(entry.cpu)
    }
}
