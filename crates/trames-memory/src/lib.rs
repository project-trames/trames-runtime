// SPDX-License-Identifier: GPL-3.0-or-later
//! Sparse, bounded guest address spaces. Guest addresses are never host pointers.
#![recursion_limit = "512"]
#![no_std]
#![cfg_attr(target_os = "none", feature(allocator_api))]
extern crate alloc;
// Hosted adapters still depend on std explicitly. No implicit std prelude.
#[cfg(not(target_os = "none"))]
extern crate std;
use trames_shared::prelude::*;
#[cfg(any(feature = "software-execution", test))]
mod acceleration;
mod anonymous;
mod attachments;
mod backing;
pub use attachments::SegmentAttachment;
pub use backing::{SharedAnonymousPages, SharedQueue};
pub use trames_execution::memory::mapping::AnonymousEdit;
mod atomic;
#[cfg(feature = "bench-internals")]
pub mod benchmark;
pub use atomic::AtomicOp;
mod charge_cell;
mod cpu_memory;
mod user_abi;
pub use user_abi::{UserAbi, UserMemoryAccess, X86_64UserMemory};
mod fault_accounting;
mod fork;
mod page_fault;
pub use fault_accounting::{FaultCounts, FaultScope};
#[cfg(test)]
mod page_fault_tests;
pub use page_fault::{PageFault, PageWait};
mod hardware;
pub use hardware::{
    HardwareAdmission, HardwareFault, HardwarePageInfo, HardwarePublication, HardwareWriteFrame,
};
pub use trames_execution::memory::revocation::HardwareMappingReset;
#[cfg(not(target_os = "none"))]
mod hardware_tlb;
#[cfg(not(target_os = "none"))]
pub use hardware_tlb::{visit_table_edits, TlbDomain, TlbLease};
pub use trames_execution::memory::tlb::{
    Pending as TlbPending, Registry as TlbRegistry, TlbInterrupt,
};
mod hardware_users;
pub use hardware_users::HardwareUsers;
mod hardware_writes;
pub mod shmem;
pub use hardware_writes::{HardwareWriteEntry, HardwareWrites};
mod hardware_shared;
mod imported;
pub mod layout;
pub use hardware_shared::{
    anonymous_file, HardwareRange, HardwareStorage, HardwareWait, SharedMapping,
};
pub fn host_mapping_granule() -> usize {
    mmu::host_mapping_granule()
}
mod locking;
mod mapping_cleanup;
pub use mapping_cleanup::{MappingCleanup, MappingCleanupStatus, MappingLease};
#[cfg(all(
    feature = "native-code",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
mod fastmem;
mod mm;
mod providers;
pub use mm::{Mm, RootRead};
mod mmu;
#[cfg(feature = "native-code")]
mod native_code;
#[cfg(all(
    feature = "native-code",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
pub use fastmem::{
    FastmemAllocation, FastmemAllocator, FastmemBlock, FastmemCode, FastmemFault, FastmemMapping,
    FastmemReservation, FastmemStorage, FastmemWrite,
};
use mmu::PageBytes;
#[cfg(feature = "native-code")]
pub use native_code::{DirectPage, NativeBatchRange, NativePage, SharedNativePage};
#[cfg(all(feature = "native-code", unix))]
pub use native_code::{NativeCodeFixups, NativeOperand};
/// Sanitizer-only compile policy. Production native instruction streams do not
/// contain tracing calls or a runtime feature check.
#[cfg(feature = "native-code")]
pub const NATIVE_THREAD_SANITIZER: bool = cfg!(trames_thread_sanitizer);
mod native_access;
#[cfg(feature = "native-code")]
mod native_exclusive;
#[cfg(feature = "native-code")]
mod ordered;
pub mod parallel;
mod task;
mod task_access;
pub use parallel::page::MutablePage as SharedPage;
#[cfg(any(feature = "software-execution", test))]
pub use parallel::InterpreterRead;
pub use parallel::Metrics as MemoryStats;
pub use task::{AccessContext, PublishedAccess, TaskAccess, TaskMemory};
mod pinned;
pub use pinned::{PinnedBuffer, ReadBuffer};
// CPU-visible file aliases are a host device import capability.
// The normal pinned-page and physical export APIs are shared.
#[cfg(any(unix, windows))]
mod native_buffer;
#[cfg(any(unix, windows))]
pub use native_buffer::NativeBuffer;
mod mm_control;
pub mod pressure;
mod process_release;
pub use pressure::{MemoryPressure, PressureMemory, PressureSource, PressureTask};
pub mod userfault;
pub use mm_control::{ControlError, MmControl};
mod process_transfer;
mod raw;
pub use process_transfer::{
    TransferError, TransferProgress, TransferRequest, TransferTarget, TRANSFER_WINDOW,
};
mod read_export;
pub use read_export::MemoryRead;
mod proc_maps;
mod smaps;
pub use backing::MappedResidents;
mod region_layout;
pub mod regions;
pub use region_layout::{MappingFileInfo, MappingRoot, VmSizes};
pub use smaps::{SmapsRead, SmapsResult};
mod cgroup_memory;
mod map_count;
mod report;
mod reservations;
mod residency;
pub use cgroup_memory::{
    CgroupMemoryContext, CgroupMemoryEvents, CgroupMemoryKind, CgroupMemoryScope,
    CgroupMemoryTarget, CgroupPageCharge, CgroupReclaim, CgroupReservation, CgroupWriteback,
    MemoryCgroup,
};
pub use report::{ExecutableRanges, ImageRanges, MemoryReport};
#[cfg(test)]
mod ownership_tests;
mod root;
mod slots;
mod user_copy;
mod vma_policy;
mod writeback;
use alloc::{collections::BTreeMap, collections::BTreeSet, sync::Arc};
use backing::Backed;
pub use backing::{
    backing_changed, backing_invalidated, external_memory_changed, FilePublication, JoinedWrites,
    MappingRemap, PageBacking, PageSource, SyncCompletion, SyncExecutor, SyncRange, SyncResource,
    WriteDomain, WriteTracking,
};
use core::{cell::Cell, fmt, sync::atomic::AtomicU64, sync::atomic::Ordering};
pub use cpu_memory::{
    CpuMemory, CpuSlice, InstructionEpochs, InstructionProof, InterpreterPage, InterpreterScope,
    PageWriter,
};
pub use native_access::{NativeAccessError, NativeMemory, Transfer};
use residency::{Account, Charge};
use root::Root;
pub use root::{MemoryAdmission, Write as SharedMemoryWrite};
use slots::Slots;
pub use trames_shared::memory::MapCount;
pub use user_copy::{CopiedInput, CopiedOutput};

pub const PAGE_SIZE: u64 = 4096;
/// Extent of a contiguous hardware block or large page.
pub const HARDWARE_MAPPING_CHUNK_SIZE: u64 = 512 * PAGE_SIZE;
pub const ADDRESS_LIMIT: u64 = 1 << 48;
/// No lower resident quota unless the embedding explicitly supplies one.
/// The VA boundary is checked separately and this reserves no pages.
pub const DEFAULT_MEMORY_LIMIT: usize = ADDRESS_LIMIT as usize;
static NEXT_SPACE: AtomicU64 = AtomicU64::new(1);
static NEXT_BACKING: AtomicU64 = AtomicU64::new(1);
/// Opaque identity shared by aliases of one backing page, never a host pointer.
pub fn new_backing_identity() -> u64 {
    NEXT_BACKING.fetch_add(1, Ordering::Relaxed)
}

pub use trames_execution::memory::{Access, Permissions};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemoryError {
    InvalidRange,
    AddressRange(u64),
    Alignment(u64),
    UnalignedMapping,
    Overlap(u64),
    Limit,
    Unmapped(u64),
    Bus(u64),
    /// The instruction has not completed; its original page source is waiting.
    Pending(PageFault),
    BackingIo(u32),
    Permission {
        address: u64,
        access: Access,
    },
}

impl MemoryError {
    // A page provider knows its file offset. The address space knows which
    // virtual alias and byte actually faulted.
    fn at_access(self, address: u64) -> Self {
        match self {
            Self::Bus(_) => Self::Bus(address),
            Self::Pending(fault) => Self::Pending(fault.at(address)),
            error => error,
        }
    }
}
impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "guest memory: {self:?}")
    }
}
impl core::error::Error for MemoryError {}

#[derive(Clone)]
struct Page {
    // This Arc counts address-space COW owners only. Execution Views retain
    // the inner SharedPage instead, so they never cause false COW. Atomic
    // ownership lets distinct original mms retire or detach their page bytes
    // independently; the remaining root/backing graph is still owner-local.
    bytes: Arc<PageBytes>,
    charge: alloc::sync::Arc<Charge>,
    permissions: Permissions,
    instruction_revision: u64,
    backing: Option<Backed>,
    mapping: u64,
    data_revision: u64,
    #[cfg(any(feature = "software-execution", test))]
    translation_dirty: bool,
}

#[cfg(any(feature = "software-execution", test))]
const TRANSLATION_SLOTS: usize = 256;
/// Single-level direct-mapped page TLB: guest tag, stable frame ID, and an
/// optional hardware-protected CPU page address. Local mapping/COW mutations
/// invalidate entries before alias retirement; worker snapshots are immutable.
#[derive(Clone, Copy, Debug)]
struct Translation {
    tag: u64,
    frame: usize,
    #[cfg(any(feature = "software-execution", test))]
    cpu: usize,
}
impl Translation {
    const VALID: u64 = 16;
    const BACKED: u64 = 8;
    #[cfg(any(feature = "software-execution", test))]
    const RESIDENT: u64 = 32;
    #[cfg(any(feature = "software-execution", test))]
    const EMPTY: Self = Self {
        tag: 0,
        frame: 0,
        cpu: 0,
    };
    fn new(
        base: u64,
        frame: usize,
        permissions: Permissions,
        backed: bool,
        #[cfg(any(feature = "software-execution", test))] cpu: usize,
    ) -> Self {
        debug_assert!(base < ADDRESS_LIMIT && base.is_multiple_of(PAGE_SIZE));
        Self {
            tag: base | Self::VALID | permissions.bits() | if backed { Self::BACKED } else { 0 },
            frame,
            #[cfg(any(feature = "software-execution", test))]
            cpu,
        }
    }
    #[inline]
    #[cfg(any(feature = "software-execution", test))]
    fn matches(self, base: u64, access_bit: u64) -> bool {
        self.tag & (!(PAGE_SIZE - 1) | access_bit) == base | access_bit
    }
    #[inline]
    fn access_bit(access: Access) -> u64 {
        access.bit()
    }
    #[inline]
    #[cfg(any(feature = "software-execution", test))]
    fn slot(base: u64) -> usize {
        // Fold the next VPN bits into the set index: aligned buffers one MiB
        // apart must not evict each other on every access. Full tags and rights
        // still decide hits; capacity, storage and invalidation stay unchanged.
        let mixed = base ^ (base >> TRANSLATION_SLOTS.trailing_zeros());
        (mixed / PAGE_SIZE) as usize & (TRANSLATION_SLOTS - 1)
    }
    /// # Safety
    /// This entry is from the caller's live TLB, and offset..offset+N is inside
    /// its guest page. Worker callers hold the same physical byte-region guard.
    #[inline(always)]
    #[cfg(any(feature = "software-execution", test))]
    unsafe fn read<const N: usize>(self, offset: usize) -> Option<[u8; N]> {
        let mut bytes = [0; N];
        if self.cpu != 0
            && self.tag & Self::RESIDENT != 0
            && unsafe {
                mmu::access::access::<N>(
                    false,
                    self.cpu.wrapping_add(offset) as *mut u8,
                    bytes.as_mut_ptr(),
                )
            }
        {
            Some(bytes)
        } else {
            None
        }
    }
    /// # Safety
    /// Same lifetime/range contract as read, with exclusive region ownership.
    #[inline(always)]
    #[cfg(any(feature = "software-execution", test))]
    unsafe fn write<const N: usize>(self, offset: usize, mut bytes: [u8; N]) -> bool {
        self.cpu != 0
            && self.tag
                & (Self::access_bit(Access::Write)
                    | Self::access_bit(Access::Execute)
                    | Self::RESIDENT)
                == (Self::access_bit(Access::Write) | Self::RESIDENT)
            && unsafe {
                mmu::access::access::<N>(
                    true,
                    self.cpu.wrapping_add(offset) as *mut u8,
                    bytes.as_mut_ptr(),
                )
            }
    }
}

/// The original mapping is already changed. Complete the backend request
/// outside the writer and, if necessary, suspend only the issuing task.
/// The hardware, not the task or its subscription, retains revoked pages.
pub struct MappingWithdrawal {
    pub generation: u64,
    pub wait: MappingCompletion,
}
pub type MappingCompletion = Option<Arc<PageWait>>;

/// Whether the original syscall can still be retried. A committed edit
/// must only wait for its acknowledgement, even if the task is cancelled.
pub enum MappingProgress<T = ()> {
    Retry(Arc<PageWait>),
    Committed {
        value: T,
        completion: MappingCompletion,
    },
}
impl<T> MappingProgress<T> {
    pub fn ready(value: T) -> Self {
        Self::Committed {
            value,
            completion: None,
        }
    }

    /// Transform only an accepted result. Side effects such as advancing
    /// the program break or the mmap cursor cannot run on a retry.
    pub fn map<U>(self, apply: impl FnOnce(T) -> U) -> MappingProgress<U> {
        match self {
            Self::Retry(wait) => MappingProgress::Retry(wait),
            Self::Committed { value, completion } => MappingProgress::Committed {
                value: apply(value),
                completion,
            },
        }
    }
}
impl From<u64> for MappingWithdrawal {
    fn from(generation: u64) -> Self {
        Self {
            generation,
            wait: None,
        }
    }
}

/// Address-space backend ownership and architectural instruction-cache publication.
/// The state must not own Memory or its execution snapshots.
pub trait ExecutionState: core::any::Any + Send + Sync {
    /// A short current-mm transfer. A successful result of false means
    /// there was no active hardware context, and no byte was consumed.
    /// The active CPU owns its translation until revocation. Ordinary
    /// transfers use the CPU directly. Only a fault or a restartable
    /// multi-page store needs to stabilize the mapping.
    #[cfg(target_os = "none")]
    fn read_current(
        &self,
        _: &HardwareFault<'_>,
        _: u64,
        _: &mut [u8],
    ) -> Result<bool, MemoryError> {
        Ok(false)
    }
    #[cfg(target_os = "none")]
    fn write_current(&self, _: &HardwareFault<'_>, _: u64, _: &[u8]) -> Result<bool, MemoryError> {
        Ok(false)
    }
    /// Single-copy update on an active, writable hardware translation.
    /// None means no operation was performed (remote or unsupported width).
    #[cfg(target_os = "none")]
    fn atomic_current(
        &self,
        _: &HardwareFault<'_>,
        _: u64,
        _: usize,
        _: AtomicOp,
    ) -> Result<Option<u128>, MemoryError> {
        Ok(None)
    }
    fn invalidate_instructions(&self);
    /// At an mm join all hardware actors are stopped. Report dirty virtual
    /// pages for backends using HardwareWrites::with_dirty_tracking. They
    /// must also arrange invalidation before any processor re-enters.
    /// Return true if multiple reported VAs may refer to the same physical
    /// page. Backends without an exact grant count must return true.
    fn harvest_hardware_writes(&self, _mark: &mut dyn FnMut(u64)) -> bool {
        false
    }
    /// Notify the owner of a joined mapping edit before journal eviction.
    /// Only installed translations may need a durable invalidation marker.
    /// A live edit already goes through invalidate_mappings and acknowledgement.
    fn note_joined_mappings(&self, _generation: u64, _ranges: &[core::ops::Range<u64>]) {}
    /// Release cached pins of evicted pages after all execution views of
    /// this mm have returned and committed. No live mapping edit or remote
    /// wait is permitted here. Other backends revalidate via the journal.
    fn release_joined_mappings(&self, _range: core::ops::Range<u64>) {}
    /// Drop reconstructible translation caches under physical pressure.
    /// Called after dirty harvesting with all workers joined. Return true
    /// only when no cached translation can still pin a reclaimed mapping.
    fn reclaim_joined_translations(&self) -> bool {
        false
    }
    /// Backends opt in only after implementing live PTE withdrawal and the
    /// mandatory reentry/flush handshake. Software engines opt in separately.
    fn concurrent_mappings(&self) -> bool {
        false
    }
    /// Software execution acknowledges revoked capabilities at bounded polls.
    fn software_mappings(&self) -> bool {
        false
    }
    /// Under exclusive installer admission. A backend that admits separate
    /// hardware readers must additionally rule out any other active user.
    fn sole_hardware_user(&self) -> bool {
        true
    }
    /// Called under the original mm writer. Keep old owners until either
    /// synchronous confirmation or the final deferred acknowledgement.
    fn invalidate_mappings(
        &self,
        _: &[core::ops::Range<u64>],
    ) -> Result<MappingWithdrawal, MemoryError> {
        unreachable!("backend did not opt into concurrent mappings")
    }
    /// Called after releasing the mapping writer, so peers can finish faults.
    fn complete_mapping_edit(&self, _: u64) -> Result<(), MemoryError> {
        unreachable!("backend did not opt into concurrent mappings")
    }
}

// A shared handle owns the original structural root. Looking up the
// current mm requires custody of that root, including for a backend switch.
// Do not keep a second (possibly stale) mm pointer on the handle.
enum Owner {
    // A task that handed off its mm has no state to release. Only an
    // actual reuse of that vacant handle needs a fresh address space.
    Local(core::cell::OnceCell<Box<Original>>),
    Shared(Arc<Root<Memory>>),
}
impl Owner {
    #[inline]
    fn shared(&self) -> Option<&Arc<Root<Memory>>> {
        match self {
            Self::Shared(root) => Some(root),
            Self::Local(_) => None,
        }
    }
}
// Only the original entered under task or shared-root custody can access
// structural fields. Keep deref private to the implementation. A public
// handle delegates to the root before borrowing any of its fields.
impl core::ops::Deref for Owner {
    type Target = Original;
    #[inline]
    fn deref(&self) -> &Original {
        let Self::Local(slot) = self else {
            unreachable!("borrow the shared memory root first")
        };
        slot.get_or_init(Memory::new_vacant)
    }
}
impl core::ops::DerefMut for Owner {
    #[inline]
    fn deref_mut(&mut self) -> &mut Original {
        let Self::Local(slot) = self else {
            unreachable!("borrow the shared memory root first")
        };
        slot.get_or_init(Memory::new_vacant);
        slot.get_mut().expect("initialized above")
    }
}
/// A task's handle to its address space. Structural ownership is either
/// exclusive or shared by CLONE_VM, independent of the executing backend.
pub struct Memory {
    owner: Owner,
}
/// Structural edits are consumed once by the installed translation
/// owner. In particular an anonymous range costs one interval regardless
/// of its virtual length. No new replicas are made when spawning tasks.
#[derive(Default)]
struct MappingEdits {
    explicit: BTreeSet<u64>,
    ranges: Vec<core::ops::Range<u64>>,
    sparse: bool,
}

struct Original {
    mm: Arc<Mm>,
    providers: providers::Providers,
    // Placement policy for automatically allocated guest mappings. Fixed guest
    // addresses retain architectural validation and may use a checked backend.
    va_limit: u64,
    max_map_count: Option<MapCount>,
    // Only an address space with a software CPU owns translation rows
    // and protected process-local aliases. Shared handles have neither.
    #[cfg(any(feature = "software-execution", test))]
    mmu: Option<Box<mmu::Arena>>,
    // Ordered mappings serve mmap and procfs; stable frame indices serve the
    // interpreter. The translation cache owns no bytes, so it cannot trigger
    // false COW or retain an old allocation after a write.
    // One ordered VA -> original slot index. An observer holds only
    // its immutable root. Hardware PFNs are resolved by the RAM owner.
    pages: trames_shared::intervals::Index<usize>,
    attachments: attachments::Mappings,
    future_lock: Option<bool>,
    anonymous: anonymous::Anonymous,
    edits: MappingEdits,
    anonymous_retired: Vec<anonymous::Retirement>,
    retiring_layouts: BTreeSet<u64>,
    frames: slots::Pages,
    free_frames: Slots<usize>,
    limit: usize,
    revision: u64,
    code_revision: u64,
    // A subset of code_revision for persistent fastmem proofs. Only
    // edits to non-executable VMAs can leave this secondary stamp alone.
    #[cfg(feature = "native-code")]
    executable_revision: u64,
    // Proc/layout observers follow virtual ownership and permissions, not JIT
    // writes or physical-page materialization. Keep their publication separate.
    layout_revision: u64,
    // Only instruction-cache keys change at revision wrap. Linux mm
    // identity and the owners of a grant or callback remain stable.
    code_identity: u64,
    has_backings: bool,
    private_invalidation_revision: u64,
    has_external_code: bool,
    closed_resources: BTreeMap<u64, Arc<dyn SyncResource>>,
    mm_close_resources: BTreeMap<u64, Arc<dyn SyncResource>>,
    mapping_cleanup: Option<Arc<mapping_cleanup::Cleanup>>,
    cpu_borrow_safe: bool,
    // Lifetime of the remaining execution views, not the hardware roots.
    // Only the structural owner creates a counter or subscribes to it.
    task_users: core::cell::OnceCell<Arc<parallel::Users>>,
    #[cfg(any(feature = "software-execution", test))]
    software_cache: Option<parallel::SnapshotCache>,
    layout_cold_revision: Option<u64>,
    layout_index: Option<layout::Inventory>,
    layout_wait: Vec<Arc<layout::Layout>>,
    fork_epoch: Cell<u64>,
    fork_view: Option<pressure::ForkView>,
    #[cfg(any(feature = "software-execution", test))]
    translation_dirty: Vec<usize>,
}
impl Clone for Memory {
    fn clone(&self) -> Self {
        self.try_fork()
            .expect("Memory::clone exhausted resident budget; use try_fork for guest forks")
    }
}
impl Default for Memory {
    fn default() -> Self {
        Self::new(DEFAULT_MEMORY_LIMIT)
    }
}

/// Coordinator-local weak custody of an original CLONE_VM graph. Capturing it
/// neither adds an address-space owner nor retains guest RAM after final exit.
pub struct SharedRoot(alloc::sync::Weak<Root<Memory>>);
impl SharedRoot {
    /// Existing lifecycle executors may reap cancelled mapping allocations on
    /// a still-shared old mm. Weak custody cannot extend its owner count.
    pub fn try_reap_mapping_cleanup(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Result<MappingCleanupStatus, MemoryError> {
        let Some(root) = self.0.upgrade() else {
            return Ok(MappingCleanupStatus {
                finished: true,
                subscriptions: Vec::new(),
                resources: Vec::new(),
            });
        };
        let mut subscriptions = Vec::new();
        let permit = match root.try_admit() {
            Some(permit) => permit,
            None => {
                let subscription = root.subscribe(signal);
                let Some(permit) = root.try_admit() else {
                    return Ok(MappingCleanupStatus {
                        finished: false,
                        subscriptions: vec![subscription],
                        resources: Vec::new(),
                    });
                };
                drop(subscription);
                permit
            }
        };
        // Custody is already ours. Do not subscribe to our own unlock: it
        // would make a cleanup waiting for live Views continuously ready.
        let _permit = permit;
        let mut memory = root.borrow_mut();
        subscriptions.push(memory.subscribe_last_task(signal));
        let finished = memory.reap_mapping_cleanup()?;
        let resources = if finished {
            memory.take_closed_resources()
        } else {
            Vec::new()
        };
        Ok(MappingCleanupStatus {
            finished,
            subscriptions,
            resources,
        })
    }
    /// The workers have returned. Another task or host owner may
    /// still retain the graph even when its dispatched task already exited.
    pub fn publish_joined(&self) -> Result<(), MemoryError> {
        if let Some(memory) = self.0.upgrade() {
            memory.borrow_mut().publish_joined()?;
        }
        Ok(())
    }
}

impl Memory {
    /// Move a handle into execution or retirement. A vacated task
    /// allocates no new mm unless the caller subsequently reuses it.
    pub fn take_address_space(&mut self) -> Self {
        core::mem::replace(
            self,
            Self {
                owner: Owner::Local(core::cell::OnceCell::new()),
            },
        )
    }

    /// CLONE_VM shares mappings, protections, bytes and the decoder revision.
    /// The inner address space remains private. A local CPU slice may borrow it
    /// once; no guard crosses a scheduler turn or native/host callback.
    pub fn share(&mut self) -> Self {
        let root = match self.owner.shared() {
            Some(root) => root.clone(),
            None => {
                let root = Arc::new(Root::new(self.take_address_space()));
                self.owner = Owner::Shared(root.clone());
                root
            }
        };
        Self {
            owner: Owner::Shared(root),
        }
    }
    /// Address-space identity and number of original `Memory` owners.
    /// A scheduler can compare the count with its own handles before admitting
    /// exclusive worker access. This includes aliases retained by host callbacks;
    /// published worker Views are counted separately across all generations.
    pub fn coordinator_ownership(&self) -> (u64, usize) {
        match self.owner.shared() {
            Some(root) => (root.borrow().owner.mm.identity, Arc::strong_count(root)),
            None => (self.owner.mm.identity, 1),
        }
    }
    pub fn shared_root(&self) -> Option<SharedRoot> {
        self.owner
            .shared()
            .map(|memory| SharedRoot(Arc::downgrade(memory)))
    }
    pub fn limit(&self) -> usize {
        self.owner
            .shared()
            .map_or_else(|| self.owner.limit, |shared| shared.borrow().limit())
    }
    pub fn set_limit(&mut self, limit: usize) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().set_limit(limit);
        }
        let native_policy_changed =
            (self.owner.limit >= ADDRESS_LIMIT as usize) != (limit >= ADDRESS_LIMIT as usize);
        if native_policy_changed && self.has_accessors() {
            return Err(MemoryError::InvalidRange);
        }
        if self.resident_bytes() > limit {
            return Err(MemoryError::Limit);
        }
        self.update_resident_limit(limit, native_policy_changed)
    }
    /// Standalone software CPU embedding, including protected host aliases.
    pub fn new(limit: usize) -> Self {
        #[cfg(any(feature = "software-execution", test))]
        {
            let mut memory = Self::unprojected(limit);
            memory.owner.mmu = Some(Box::default());
            memory
        }
        #[cfg(not(any(feature = "software-execution", test)))]
        Self::unprojected(limit)
    }
    /// An mm before any software CPU has been selected. ELF construction,
    /// hardware execution and CLONE_VM handles need no CPU projection.
    pub fn unprojected(limit: usize) -> Self {
        Self::local(Self::allocate(limit))
    }
    fn local(original: Box<Original>) -> Self {
        Self {
            owner: Owner::Local(original.into()),
        }
    }
    #[cold]
    fn new_vacant() -> Box<Original> {
        Self::allocate(DEFAULT_MEMORY_LIMIT)
    }
    fn allocate(limit: usize) -> Box<Original> {
        let code_identity = NEXT_SPACE.fetch_add(1, Ordering::Relaxed);
        let mm = Arc::new(Mm::new(
            code_identity,
            Account::new(limit),
            Arc::default(),
            false,
        ));
        Box::new(Original {
            mm,
            providers: Default::default(),
            va_limit: ADDRESS_LIMIT,
            max_map_count: None,
            #[cfg(any(feature = "software-execution", test))]
            mmu: None,
            pages: Default::default(),
            attachments: Default::default(),
            future_lock: None,
            anonymous: anonymous::Anonymous::default(),
            edits: Default::default(),
            anonymous_retired: Vec::new(),
            retiring_layouts: Default::default(),
            frames: slots::Pages::new(),
            free_frames: Slots::new(),
            limit,
            revision: 0,
            code_revision: 0,
            #[cfg(feature = "native-code")]
            executable_revision: 0,
            layout_revision: 0,
            code_identity,
            has_backings: false,
            private_invalidation_revision: backing::private_invalidation_revision(),
            has_external_code: false,
            closed_resources: BTreeMap::new(),
            mm_close_resources: BTreeMap::new(),
            mapping_cleanup: None,
            cpu_borrow_safe: true,
            task_users: Default::default(),
            #[cfg(any(feature = "software-execution", test))]
            software_cache: None,
            layout_cold_revision: None,
            layout_index: None,
            layout_wait: Vec::new(),
            fork_epoch: Cell::new(0),
            fork_view: None,
            #[cfg(any(feature = "software-execution", test))]
            translation_dirty: Vec::new(),
        })
    }
    pub fn invalidate_instruction_cache(&mut self) {
        if let Some(shared) = self.owner.shared() {
            shared.borrow_mut().invalidate_instruction_cache();
            return;
        }
        self.advance_code_revision();
        self.owner.mm.invalidate_instructions();
    }
    pub fn mapped_bytes(&self) -> usize {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().mapped_bytes();
        }
        self.owner.pages.len() * PAGE_SIZE as usize + self.owner.anonymous.bytes()
    }

    /// Contiguous guest mappings for procfs; no native address is exposed.
    pub fn regions(&self) -> Vec<(u64, u64, Permissions)> {
        #[cfg(test)]
        anonymous::note_region_list();
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().regions();
        }
        self.owner.mm.region_layout.read().index.regions()
    }

    fn invalidate_translations(&self) {
        #[cfg(any(feature = "software-execution", test))]
        if let Some(mmu) = &self.owner.mmu {
            mmu.invalidate();
        }
    }

    #[inline]
    #[cfg(any(feature = "software-execution", test))]
    fn cached_translation(&self, base: u64) -> Option<Translation> {
        Some(self.owner.mmu.as_ref()?.translations[Translation::slot(base)].get())
    }

    #[inline]
    fn frame(&self, base: u64) -> Option<usize> {
        #[cfg(any(feature = "software-execution", test))]
        if self.owner.mmu.is_some() {
            return self
                .translation(base)
                .filter(|entry| entry.frame & anonymous::TOKEN == 0)
                .map(|e| e.frame);
        }
        self.owner.pages.get(&base).copied()
    }

    #[inline]
    fn translation(&self, base: u64) -> Option<Translation> {
        #[cfg(any(feature = "software-execution", test))]
        if let Some(entry) = self
            .cached_translation(base)
            .filter(|e| e.matches(base, Translation::VALID))
        {
            return Some(entry);
        }
        self.fill_translation(base)
    }

    #[cold]
    #[inline(never)]
    fn fill_translation(&self, base: u64) -> Option<Translation> {
        let (frame, page) = if let Some(&frame) = self.owner.pages.get(&base) {
            (
                frame,
                self.owner.frames[frame].as_ref().expect("mapped frame"),
            )
        } else {
            let mut page = self.owner.anonymous.page(base)?;
            if page.backing.is_some() {
                page = self.sparse_page(base);
            }
            (anonymous::TOKEN | (base / PAGE_SIZE) as usize, page)
        };
        let mut permissions = page.permissions;
        if self
            .owner
            .mm
            .userfaults
            .as_ref()
            .is_some_and(|faults| faults.missing(base))
        {
            permissions = Permissions::NONE;
        }
        permissions = permissions.admitted(page.write_fault(base).is_none());
        let entry = Translation::new(
            base,
            frame,
            permissions,
            page.backing.is_some(),
            #[cfg(any(feature = "software-execution", test))]
            self.owner
                .mmu
                .as_ref()
                .map_or(0, |mmu| mmu.page_alias(base, &page.bytes)),
        );
        #[cfg(any(feature = "software-execution", test))]
        let mut entry = entry;
        #[cfg(any(feature = "software-execution", test))]
        if page.charge.write_ready() {
            entry.tag |= Translation::RESIDENT;
        }
        #[cfg(any(feature = "software-execution", test))]
        if let Some(mmu) = &self.owner.mmu {
            mmu.translations[Translation::slot(base)].set(entry);
        }
        Some(entry)
    }

    #[inline]
    fn access_translation(
        &self,
        address: u64,
        len: usize,
        access: Access,
    ) -> Result<Translation, MemoryError> {
        #[cfg(any(feature = "software-execution", test))]
        let base = address & !(PAGE_SIZE - 1);
        // A matching mapped page proves the 48-bit range. Callers normally
        // already established the single-page bound, allowing LLVM to fold it.
        #[cfg(any(feature = "software-execution", test))]
        if len <= (PAGE_SIZE - (address & (PAGE_SIZE - 1))) as usize {
            if let Some(entry) = self
                .cached_translation(base)
                .filter(|entry| entry.matches(base, Translation::access_bit(access)))
            {
                return Ok(entry);
            }
        }
        self.access_translation_slow(address, len, access)
    }

    #[cold]
    #[inline(never)]
    fn access_translation_slow(
        &self,
        address: u64,
        len: usize,
        access: Access,
    ) -> Result<Translation, MemoryError> {
        Self::end(address, len as u64)?;
        if self
            .owner
            .mm
            .observed()
            .is_some_and(MemoryReport::process_reaped)
            && self
                .page_for_access_unchecked(address)
                .is_some_and(|p| p.backing.as_ref().is_none_or(|b| !b.shared))
        {
            return Err(MemoryError::Bus(address));
        }
        if self
            .page_for_access_unchecked(address)
            .is_some_and(|p| p.permissions.allows(access))
        {
            self.owner.mm.check_userfault(address, access)?;
            #[cfg(any(feature = "software-execution", test))]
            if let Some(mmu) = self
                .owner
                .mmu
                .as_ref()
                .filter(|_| self.owner.mm.userfaults_active())
            {
                mmu.translations[Translation::slot(address & !(PAGE_SIZE - 1))]
                    .set(Translation::EMPTY);
            }
        }
        let entry = self
            .translation(address & !(PAGE_SIZE - 1))
            .ok_or_else(|| self.missing_page(address, access))?;
        if entry.tag & Translation::access_bit(access) == 0 {
            let page = self.translated_page(entry);
            if access == Access::Write && page.permissions.write {
                if let Some(error) = page.write_fault(address) {
                    return Err(error);
                }
            }
            return Err(MemoryError::Permission { address, access });
        }
        Ok(entry)
    }

    // VMA attributes never require a physical page, a charge or provider I/O.
    fn mapping_attributes(&self, address: u64) -> Option<&Page> {
        let base = address & !(PAGE_SIZE - 1);
        if let Some(&slot) = self.owner.pages.get(&base) {
            return self.owner.frames[slot].as_ref();
        }
        self.owner.anonymous.page(base)
    }

    #[inline]
    fn page_for_access_unchecked(&self, address: u64) -> Option<&Page> {
        let base = address & !(PAGE_SIZE - 1);
        if let Some(&i) = self.owner.pages.get(&base) {
            return self.owner.frames[i].as_ref();
        }
        let page = self.owner.anonymous.page(base)?;
        Some(if page.backing.is_some() {
            self.sparse_page(base)
        } else {
            page
        })
    }
    fn translated_page(&self, entry: Translation) -> &Page {
        // SAFETY: entries are filled only from pages -> live slab slots. Every
        // mapping mutation flushes translations before another access, and no
        // callback/mutation occurs between translation and dereference. This
        // Memory is !Sync; shared roots hold structural custody for the borrow.
        // Moving an exclusively owned Memory cannot mutate it during this read.
        if entry.frame & anonymous::TOKEN != 0 {
            // SAFETY: immutable anonymous range metadata owns this Page. Every
            // mapping/descriptor mutation clears the TLB before dropping it.
            return self.sparse_page(entry.tag & !(PAGE_SIZE - 1));
        }
        debug_assert!(self
            .owner
            .frames
            .get(entry.frame)
            .is_some_and(Option::is_some));
        unsafe {
            self.owner
                .frames
                .get_unchecked(entry.frame)
                .as_ref()
                .unwrap_unchecked()
        }
    }

    #[inline]
    fn translated_page_mut(&mut self, entry: Translation) -> &mut Page {
        // SAFETY: same live-slot invariant as translated_page, with exclusive
        // access to this coordinator Memory. The entry owns no byte allocation.
        assert_eq!(
            entry.frame & anonymous::TOKEN,
            0,
            "write descriptor must be materialized"
        );
        debug_assert!(self
            .owner
            .frames
            .get(entry.frame)
            .is_some_and(Option::is_some));
        unsafe {
            self.owner
                .frames
                .get_unchecked_mut(entry.frame)
                .as_mut()
                .unwrap_unchecked()
        }
    }

    pub fn highest_mapped_end(&self) -> u64 {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().highest_mapped_end();
        }
        self.owner
            .mm
            .region_layout
            .read()
            .index
            .bounds()
            .map_or(0, |(_, end)| end)
    }
    // Original Memory, after resolving CLONE_VM. No file can affect a
    // purely anonymous mm. Keep externally invalidatable providers on the
    // conservative epoch until their own layout protocol supplies a stamp.
    fn backing_epoch(&self) -> u64 {
        if self.owner.has_backings {
            backing::backing_revision()
        } else {
            0
        }
    }
    pub fn revision(&self) -> u64 {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().revision();
        }
        self.owner.revision.wrapping_add(self.backing_epoch())
    }
    /// Decode-cache epoch: data stores preserve checked executable blocks.
    /// Mapping/protection changes and writes into executable pages invalidate.
    pub fn instruction_revision(&self) -> u64 {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().instruction_revision();
        }
        self.owner.code_revision
    }
    /// A decoder must also distinguish independent spaces with equal epochs.
    pub fn instruction_identity(&self) -> (u64, u64, u64) {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().instruction_identity();
        }
        (
            self.owner.code_identity,
            self.owner.code_revision,
            self.backing_epoch()
                .wrapping_add(self.owner.mm.ic_epoch.load(Ordering::Acquire))
                .wrapping_add(self.owner.mm.file_code_epoch.load(Ordering::Acquire))
                .wrapping_add({
                    #[cfg(any(feature = "software-execution", test))]
                    {
                        self.owner
                            .software_cache
                            .as_ref()
                            .map_or(0, |c| c.code_epoch())
                    }
                    #[cfg(not(any(feature = "software-execution", test)))]
                    {
                        0
                    }
                })
                .wrapping_add(if self.owner.has_external_code {
                    backing::external_revision()
                } else {
                    0
                }),
        )
    }

    /// Checked identity of the reached executable page. Unrelated mappings and
    /// code writes keep this token, while replacement/protection changes do not.
    pub fn instruction_page_identity(&self, address: u64) -> Result<(u64, u64, u64), MemoryError> {
        if !address.is_multiple_of(4) {
            return Err(MemoryError::Alignment(address));
        }
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().instruction_page_identity(address);
        }
        let page = self.page_for_access(address, 4, Access::Execute)?;
        Ok((
            self.owner.code_identity,
            page.instruction_revision,
            page.backing
                .as_ref()
                .filter(|b| b.shared || !b.private_current())
                .map_or(0, |b| b.object.version())
                .wrapping_add(page.bytes.shared().map_or(0, |bytes| bytes.revision())),
        ))
    }

    fn advance_code_revision(&mut self) {
        self.bump_instruction_revision(true);
    }

    fn advance_vma_code(&mut self, start: u64, end: u64, permissions: Option<Permissions>) {
        // Inspect the old VMA index before replacement. An executable
        // mapping can lose X even if no page has been faulted in yet.
        let affects_code = !cfg!(feature = "native-code")
            || permissions.is_some_and(|p| p.execute)
            || self
                .owner
                .mm
                .region_layout
                .read()
                .index
                .overlapping(start, end)
                .any(|(_, _, p)| p.execute);
        self.bump_instruction_revision(affects_code);
    }

    fn bump_instruction_revision(&mut self, _affects_code: bool) {
        self.owner.code_revision = self.owner.code_revision.wrapping_add(1);
        if self.owner.code_revision == 0 {
            // Repeated page tokens after wrap must belong to a new space key.
            self.owner.code_identity = NEXT_SPACE.fetch_add(1, Ordering::Relaxed);
        }
        #[cfg(feature = "native-code")]
        if _affects_code || self.owner.code_revision == 0 {
            // Start a fresh subsequence on wrap, even for a data edit:
            // the old value could match the next executable edit.
            self.owner.executable_revision = self.owner.code_revision;
        }
    }

    fn advance_mapping_revision(&mut self, start: u64, end: u64, permissions: Option<Permissions>) {
        self.advance_vma_code(start, end, permissions);
        self.publish_layout(|layout| layout.replace(start, end, permissions));
    }

    // The original mm is the only structural writer. Publish the revision
    // together with its permission and origin edits, including remap rollback.
    fn publish_layout(&mut self, edit: impl FnOnce(&mut region_layout::RegionLayout)) {
        self.owner.layout_revision = self.owner.layout_revision.wrapping_add(1);
        let rev = self.owner.layout_revision;
        let apply = |layout: &mut region_layout::RegionLayout| {
            edit(layout);
            layout.revision = rev;
        };
        if let Some(region_layout) =
            Arc::get_mut(&mut self.owner.mm).and_then(|mm| Arc::get_mut(&mut mm.region_layout))
        {
            region_layout.edit_exclusive(apply);
        } else {
            self.owner.mm.region_layout.edit(apply);
        }
        if self.owner.layout_revision == 0 {
            self.invalidate_report_layout_cache();
        }
    }

    pub fn is_free(&self, address: u64, len: u64) -> bool {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().is_free(address, len);
        }
        Self::mapping_end(address, len).is_ok_and(|end| {
            self.owner
                .mm
                .region_layout
                .read()
                .index
                .vacant(address..end)
        })
    }
    /// Upper bound for automatic guest VA placement, independent of RAM quota.
    pub fn va_limit(&self) -> u64 {
        self.owner
            .shared()
            .map_or_else(|| self.owner.va_limit, |shared| shared.borrow().va_limit())
    }
    /// Configure before loading the image/stack. Explicit fixed guest addresses
    /// still use the architecture's address range; they can fall back outside a
    /// JIT arena. Ordinary allocations never silently wrap around this bound.
    pub fn set_va_limit(&mut self, limit: u64) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().set_va_limit(limit);
        }
        if !(1 << 32..=ADDRESS_LIMIT).contains(&limit)
            || !limit.is_power_of_two()
            || self.highest_mapped_end() > limit
        {
            return Err(MemoryError::InvalidRange);
        }
        self.owner.va_limit = limit;
        Ok(())
    }
    pub fn find_free(&self, start: u64, len: u64) -> Option<u64> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().find_free(start, len);
        }
        let mut candidate = start.checked_add(PAGE_SIZE - 1)? & !(PAGE_SIZE - 1);
        let layout = self.owner.mm.region_layout.read().index.clone();
        loop {
            let end = Self::mapping_end(candidate, len).ok()?;
            if end > self.owner.va_limit {
                return None;
            }
            match layout.preceding(end) {
                Some((_, stop, _)) if candidate < stop => candidate = stop,
                _ => return Some(candidate),
            }
        }
    }

    /// Atomic anonymous MAP_FIXED: account for replaced pages before changing data.
    pub fn map_fixed(
        &mut self,
        address: u64,
        len: u64,
        permissions: Permissions,
    ) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().map_fixed(address, len, permissions);
        }
        let end = Self::mapping_end(address, len)?;
        self.admit_region(address, end, Some(permissions), None)?;
        self.unmap_inner(address, end)?;
        self.publish_anonymous(address, end, permissions, |_| {});
        Ok(())
    }

    /// Linux munmap permits holes; validate the range before removing mapped pages.
    pub fn unmap(&mut self, address: u64, len: u64) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().unmap(address, len);
        }
        let end = Self::mapping_end(address, len)?;
        self.admit_region(address, end, None, None)?;
        self.unmap_inner(address, end)
    }

    fn unmap_inner(&mut self, address: u64, end: u64) -> Result<(), MemoryError> {
        self.remove_mapping(address, end, None)
    }
    fn remove_mapping(
        &mut self,
        address: u64,
        end: u64,
        moved: Option<core::ops::Range<u64>>,
    ) -> Result<(), MemoryError> {
        #[cfg(any(feature = "software-execution", test))]
        let len = end - address;
        self.check_mapping_boundary(address)?;
        self.check_mapping_boundary(end)?;
        self.flush_before_edit()?;
        self.owner.attachments.remove(address, end);
        self.owner.mm.locks.remove(address, end);
        self.invalidate_proc_reads(address, end);
        self.invalidate_sparse_translations();
        {
            let original = &mut *self.owner;
            for (_, range) in original.anonymous.overlapping(address, end) {
                if let Some(b) = &range.template.page.backing {
                    if b.shared {
                        backing::capture_close(&mut original.closed_resources, &b.object);
                    }
                    if moved.is_none() {
                        b.object.unmapped();
                    }
                }
            }
        }
        self.retire_anonymous_move(address, end, moved.as_ref());
        if self.owner.anonymous.overlaps(address, end) {
            self.note_anonymous_change(address, end);
            self.owner.anonymous.remove(address, end);
        }

        let keys: Vec<_> = self
            .owner
            .pages
            .range(address..end)
            .map(|(&base, _)| base)
            .collect();
        for base in keys {
            if self.owner.projected() || self.owner.mm.tracking_mappings() {
                self.owner.edits.explicit.insert(base);
            }
            let frame = self.owner.pages.remove(&base).expect("mapped frame");
            let original = &mut *self.owner;
            if let Some(p) = original.frames[frame].as_ref() {
                if let Some(backing) = &p.backing {
                    backing.detach(&p.charge);
                    if backing.shared {
                        backing::capture_close(&mut original.closed_resources, &backing.object);
                    }
                    if moved.is_none() {
                        backing.object.unmapped();
                    }
                }
            }
            original.frames[frame] = None;
            original.free_frames.push(frame);
        }
        if let Some(faults) = self.owner.mm.userfaults.as_ref() {
            faults.remove(address, end, true, None);
        }
        self.owner.revision = self.owner.revision.wrapping_add(1);
        self.advance_mapping_revision(address, end, None);
        #[cfg(any(feature = "software-execution", test))]
        self.refresh_mapping_mmu(address, len);
        self.invalidate_translations();
        self.reclaim_unused();
        Ok(())
    }

    /// Read a bounded NUL-terminated byte string, without UTF-8 assumptions.
    pub fn read_c_string(&self, address: u64, limit: usize) -> Result<Vec<u8>, MemoryError> {
        let address = address & 0x00ffffffffffffff;
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().read_c_string(address, limit);
        }
        cpu_memory::c_string(self, address, limit)
    }

    fn end(address: u64, len: u64) -> Result<u64, MemoryError> {
        let end = address
            .checked_add(len)
            .ok_or(MemoryError::AddressRange(address))?;
        if address >= ADDRESS_LIMIT || end > ADDRESS_LIMIT {
            return Err(MemoryError::AddressRange(address));
        }
        Ok(end)
    }

    fn mapping_end(address: u64, len: u64) -> Result<u64, MemoryError> {
        if len == 0 || !address.is_multiple_of(PAGE_SIZE) || !len.is_multiple_of(PAGE_SIZE) {
            return Err(MemoryError::UnalignedMapping);
        }
        Self::end(address, len)
    }

    /// Validate the entire operation before changing any page.
    pub fn map(
        &mut self,
        address: u64,
        len: u64,
        permissions: Permissions,
    ) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().map(address, len, permissions);
        }
        let end = Self::mapping_end(address, len)?;
        if !self.is_free(address, len) {
            return Err(MemoryError::Overlap(address));
        }
        self.admit_region(address, end, Some(permissions), None)?;
        self.publish_anonymous(address, end, permissions, |_| {});
        Ok(())
    }
    fn publish_anonymous(
        &mut self,
        address: u64,
        end: u64,
        permissions: Permissions,
        origin: impl FnOnce(&mut region_layout::RegionLayout),
    ) {
        self.publish_vma(address, end, permissions, origin, |mm| {
            let page = mm.anonymous_page(permissions);
            let original = &mut *mm.owner;
            original
                .anonymous
                .insert(address, end, page, &original.mm.account);
            mm.note_anonymous_change(address, end);
        });
        #[cfg(any(feature = "software-execution", test))]
        let len = end - address;
        #[cfg(any(feature = "software-execution", test))]
        if self.project_small_mapping(address, len) {
            #[cfg(any(feature = "software-execution", test))]
            self.refresh_mapping_mmu(address, len);
        }
    }

    // Finish the template before publishing the range. No eager software
    // projection or provisional zero page may hide a transferred owner.
    fn publish_vma(
        &mut self,
        address: u64,
        end: u64,
        permissions: Permissions,
        origin: impl FnOnce(&mut region_layout::RegionLayout),
        install: impl FnOnce(&mut Self),
    ) {
        self.invalidate_proc_reads(address, end);
        self.advance_vma_code(address, end, Some(permissions));
        install(self);
        self.publish_layout(|layout| {
            layout.replace(address, end, Some(permissions));
            origin(layout);
        });
        self.owner.revision = self.owner.revision.wrapping_add(1);
        self.invalidate_translations();
    }

    /// Commit pure anonymous PROT_NONE reservations without revoking any live
    /// translation. Destructive/file/executable changes retain joined custody.
    pub fn protect_additive(
        &mut self,
        address: u64,
        len: u64,
        permissions: Permissions,
    ) -> Result<bool, MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared
                .borrow_mut()
                .protect_additive(address, len, permissions);
        }
        if !permissions.read
            || permissions.execute
            || len == 0
            || !address.is_multiple_of(PAGE_SIZE)
            || !len.is_multiple_of(PAGE_SIZE)
        {
            return Ok(false);
        }
        let Ok(end) = Self::mapping_end(address, len) else {
            return Ok(false);
        };
        if end > self.owner.va_limit
            || self.owner.mm.userfaults_active()
            || self.mapping_cleanup_pending()
            || !self.reservation(address, end)
            || self.owner.mm.locks.overlaps(address, end)
        {
            return Ok(false);
        }
        self.owner
            .mm
            .region_layout
            .read()
            .origins
            .check_vvar_protection(address, end, permissions)?;
        self.owner
            .attachments
            .check_protect(address, end, permissions)?;
        let observing = self.owner.live_mappings();
        if observing.is_none() && self.has_accessors() {
            return Ok(false);
        }
        // Fork, dump and NUMA policy belongs to these original VMA addresses.
        // Committing ordinary anonymous bytes preserves that policy unchanged.
        self.admit_protection(address, end, permissions)?;
        self.invalidate_proc_reads(address, end);
        self.advance_mapping_revision(address, end, Some(permissions));
        let page = self.anonymous_page(permissions);
        let original = &mut *self.owner;
        original
            .anonymous
            .insert(address, end, page, &original.mm.account);
        self.note_anonymous_change(address, end);
        if let Some(reader) = observing {
            let original = &mut *self.owner;
            original.anonymous.publish(&reader, &original.mm);
        }
        self.owner.revision = self.owner.revision.wrapping_add(1);
        self.invalidate_translations();
        Ok(true)
    }
    pub fn protect(
        &mut self,
        address: u64,
        len: u64,
        permissions: Permissions,
    ) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().protect(address, len, permissions);
        }
        let end = Self::mapping_end(address, len)?;
        self.owner
            .mm
            .region_layout
            .read()
            .origins
            .check_vvar_protection(address, end, permissions)?;
        self.protect_range(address, end, permissions)
    }

    /// Update the original special mapping while the session owns its mm.
    pub fn update_vvar(&mut self, address: u64, bytes: &[u8; 32]) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().update_vvar(address, bytes);
        }
        let end = Self::mapping_end(address, PAGE_SIZE)?;
        if !self.owner.mm.region_layout.read().origins.vvar_at(address)
            || self.check(address, 1, Access::Read).is_err()
        {
            return Ok(());
        }
        self.protect_range(address, end, Permissions::RW)?;
        let written = self.write(address, bytes);
        self.protect_range(address, end, Permissions::R)?;
        written
    }

    /// VMA checks include cold provider templates. Walking page slots alone
    /// misses untouched file and shared ranges.
    fn mapping_descriptors(&self, address: u64, end: u64) -> impl Iterator<Item = (u64, &Page)> {
        self.owner
            .pages
            .range(address..end)
            .map(move |(&base, &frame)| (base, self.owner.frames[frame].as_ref().expect("page")))
            .chain(
                self.owner
                    .anonymous
                    .overlapping(address, end)
                    .map(move |(base, r)| (base.max(address), &r.template.page)),
            )
    }
    fn protect_range(
        &mut self,
        address: u64,
        end: u64,
        permissions: Permissions,
    ) -> Result<(), MemoryError> {
        #[cfg(any(feature = "software-execution", test))]
        let len = end - address;
        self.check_mapped_range(address, end)?;
        // An unchanged protection does not split a Linux VMA. Changed perf
        // boundaries must still pass its may_split policy before any effects.
        for boundary in [address, end] {
            if self
                .mapping_attributes(boundary)
                .is_none_or(|page| page.permissions != permissions)
            {
                self.check_mapping_boundary(boundary)?;
            }
        }
        self.owner
            .attachments
            .check_protect(address, end, permissions)?;
        let mut external_code = false;
        for (base, p) in self.mapping_descriptors(address, end) {
            let Some(b) = &p.backing else { continue };
            if permissions.execute {
                if !b.object.executable() {
                    return Err(MemoryError::Permission {
                        address: base,
                        access: Access::Execute,
                    });
                }
                external_code |= b.object.external_code_updates();
            }
            if permissions.write && !b.object.may_write(b.shared) {
                return Err(MemoryError::Permission {
                    address: base,
                    access: Access::Write,
                });
            }
        }
        self.admit_protection(address, end, permissions)?;
        self.flush_before_edit()?;
        let guards: Vec<_> = if permissions != Permissions::NONE
            && self
                .owner
                .mm
                .region_layout
                .read()
                .index
                .overlapping(address, end)
                .any(|(_, _, p)| p == Permissions::NONE)
        {
            self.unbacked_intervals(address, end).collect()
        } else {
            Vec::new()
        };
        self.invalidate_proc_reads(address, end);
        self.invalidate_sparse_translations();
        self.advance_mapping_revision(address, end, Some(permissions));
        for (a, mut r) in self.owner.anonymous.extract(address, end) {
            let template = Arc::make_mut(&mut r.template);
            template.writable_aliases |= permissions.write;
            template.page.permissions = permissions;
            template.page.instruction_revision = self.owner.code_revision;
            self.owner.anonymous.insert_template(a, r.end, r.template);
        }
        for (a, b) in guards {
            let page = self.anonymous_page(permissions);
            let original = &mut *self.owner;
            original.anonymous.insert(a, b, page, &original.mm.account);
        }
        self.note_anonymous_change(address, end);
        let original = &mut *self.owner;
        for (&base, &frame) in original.pages.range(address..end) {
            if original.projected() || original.mm.tracking_mappings() {
                original.edits.explicit.insert(base);
            }
            let page = original.frames[frame].as_mut().expect("validated page");
            page.permissions = permissions;
            page.instruction_revision = original.code_revision;
        }
        original.has_external_code |= external_code;
        original.revision = original.revision.wrapping_add(1);
        #[cfg(any(feature = "software-execution", test))]
        self.refresh_mapping_mmu(address, len);
        self.invalidate_translations();
        Ok(())
    }

    /// Cache maintenance translates a virtual address without doing a data read.
    pub fn check_translation(&self, address: u64) -> Result<(), MemoryError> {
        let address = address & 0x00ffffffffffffff;
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().check_translation(address);
        }
        Self::end(address, 1)?;
        if self
            .owner
            .mm
            .region_layout
            .read()
            .index
            .at(address)
            .is_some()
        {
            Ok(())
        } else {
            Err(MemoryError::Unmapped(address))
        }
    }

    pub fn check(&self, address: u64, len: usize, access: Access) -> Result<(), MemoryError> {
        let address = if access == Access::Execute {
            address
        } else {
            address & 0x00ffffffffffffff
        };
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().check(address, len, access);
        }
        self.checked_pages(address, len, access, |_| true)
            .map(|_| ())
    }

    /// Validate every page once, retaining the first precise fault, while
    /// collecting native admission facts. The caller handles tagged/shared VMs.
    fn checked_pages(
        &self,
        address: u64,
        len: usize,
        access: Access,
        mut eligible: impl FnMut(&Page) -> bool,
    ) -> Result<bool, MemoryError> {
        if len == 0 {
            return Ok(true);
        }
        let end = Self::end(address, len as u64)?;
        let first = address & !(PAGE_SIZE - 1);
        let mut allowed = true;
        for base in (first..end).step_by(PAGE_SIZE as usize) {
            let fault_address = base.max(address);
            let page = self.page_for_access(fault_address, 1, access)?;
            // Kernel/native output preflight must reserve capacity before a
            // read consumes a queue or advances an open-file description.
            if access == Access::Write {
                page.prepare_source(fault_address)?;
                page.access_charge().ensure_write()?;
            }
            allowed &= eligible(page);
        }
        Ok(allowed)
    }

    fn copy_read(&self, mut address: u64, mut out: &mut [u8]) -> Result<(), MemoryError> {
        while !out.is_empty() {
            let base = address & !(PAGE_SIZE - 1);
            let offset = (address - base) as usize;
            let len = out.len().min(PAGE_SIZE as usize - offset);
            self.page_for_access(address, len, Access::Read)?
                .read_bytes(offset, &mut out[..len])
                .map_err(|e| e.at_access(address))?;
            address += len as u64;
            out = &mut out[len..];
        }
        Ok(())
    }

    // Callers handle shared memory and ensure the range fits within one page.
    #[inline]
    fn page_for_access(
        &self,
        address: u64,
        len: usize,
        access: Access,
    ) -> Result<&Page, MemoryError> {
        let entry = self.access_translation(address, len, access)?;
        let page = self.translated_page(entry);
        if entry.tag & Translation::BACKED != 0 {
            page.check_backing(address)?;
        }
        Ok(page)
    }

    pub fn read(&self, address: u64, out: &mut [u8]) -> Result<(), MemoryError> {
        let address = address & 0x00ffffffffffffff;
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().read(address, out);
        }
        if out.is_empty() {
            return Ok(());
        }
        let offset = (address & (PAGE_SIZE - 1)) as usize;
        if out.len() <= PAGE_SIZE as usize - offset {
            let page = self.page_for_access(address, out.len(), Access::Read)?;
            page.read_bytes(offset, out)
                .map_err(|e| e.at_access(address))?;
            return Ok(());
        }
        self.check(address, out.len(), Access::Read)?;
        self.copy_read(address, out)?;
        Ok(())
    }

    pub fn write(&mut self, mut address: u64, mut input: &[u8]) -> Result<(), MemoryError> {
        address &= 0x00ffffffffffffff;
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().write(address, input);
        }
        if input.is_empty() {
            return Ok(());
        }
        let offset = (address & (PAGE_SIZE - 1)) as usize;
        if input.len() <= PAGE_SIZE as usize - offset {
            let mut entry = self.access_translation(address, input.len(), Access::Write)?;
            self.prepare_kernel_write(address, input.len())?;
            if entry.frame & anonymous::TOKEN != 0 {
                entry = self.access_translation(address, input.len(), Access::Write)?;
            }
            #[cfg(any(feature = "software-execution", test))]
            let frame = entry.frame;
            let next_code_revision = self.owner.code_revision.wrapping_add(1);
            let page = self.translated_page_mut(entry);
            if entry.tag & Translation::BACKED != 0 {
                page.check_backing(address)?;
            }
            page.write_bytes(offset, input)
                .map_err(|e| e.at_access(address))?;
            let executable = entry.tag & Translation::access_bit(Access::Execute) != 0;
            if executable {
                page.instruction_revision = next_code_revision;
            }
            self.owner.revision = self.owner.revision.wrapping_add(1);
            if executable {
                self.advance_code_revision();
            }
            #[cfg(any(feature = "software-execution", test))]
            self.note_parallel_write(frame);
            return Ok(());
        }
        self.check(address, input.len(), Access::Write)?;
        if !input.is_empty() {
            self.owner.revision = self.owner.revision.wrapping_add(1);
        }
        self.prepare_kernel_write(address, input.len())?;
        let mut executable = false;
        while !input.is_empty() {
            let base = address & !(PAGE_SIZE - 1);
            let offset = (address - base) as usize;
            let len = input.len().min(PAGE_SIZE as usize - offset);
            let frame = self.frame(base).expect("validated page");
            let original = &mut *self.owner;
            let page = original.frames[frame].as_mut().expect("mapped frame");
            executable |= page.permissions.execute;
            if page.permissions.execute {
                page.instruction_revision = original.code_revision.wrapping_add(1);
            }
            page.write_bytes(offset, &input[..len])
                .map_err(|e| e.at_access(address))?;
            #[cfg(any(feature = "software-execution", test))]
            self.note_parallel_write(frame);
            address += len as u64;
            input = &input[len..];
        }
        if executable {
            self.advance_code_revision();
        }
        Ok(())
    }

    /// Bounded, page-contained instruction prefetch for ordinary resident RAM.
    /// Live backing callbacks retain their exact one-word fetch behavior.
    pub fn fetch_instruction_words(
        &self,
        address: u64,
        words: &mut [u32],
    ) -> Result<usize, MemoryError> {
        if words.is_empty() {
            return Ok(0);
        }
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().fetch_instruction_words(address, words);
        }
        if !address.is_multiple_of(4) {
            return Err(MemoryError::Alignment(address));
        }
        let page = self.page_for_access(address, 4, Access::Execute)?;
        let offset = (address & (PAGE_SIZE - 1)) as usize;
        let count = if page.permissions.write || page.backing.is_some() || self.userfaults_active()
        {
            1
        } else {
            words.len().min((PAGE_SIZE as usize - offset) / 4)
        };
        page.read_bytes(offset, cpu_memory::instruction_bytes(&mut words[..count]))
            .map_err(|e| e.at_access(address))?;
        for word in &mut words[..count] {
            *word = u32::from_le(*word);
        }
        Ok(count)
    }

    pub fn fetch_u32(&self, address: u64) -> Result<u32, MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().fetch_u32(address);
        }
        if !address.is_multiple_of(4) {
            return Err(MemoryError::Alignment(address));
        }
        // An aligned A64 instruction cannot straddle a 4 KiB page.
        let page = self.page_for_access(address, 4, Access::Execute)?;
        let offset = (address & (PAGE_SIZE - 1)) as usize;
        let mut bytes = [0; 4];
        page.read_bytes(offset, &mut bytes)
            .map_err(|e| e.at_access(address))?;
        Ok(u32::from_le_bytes(bytes))
    }

    /// Fixed-size interpreter operands avoid a variable-size memcpy. The slow
    /// path still validates a complete cross-page operation before any effect.
    #[inline]
    pub fn read_array<const N: usize>(&self, address: u64) -> Result<[u8; N], MemoryError> {
        let address = address & 0x00ffffffffffffff;
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().read_array(address);
        }
        if N == 0 {
            return Ok([0; N]);
        }
        let offset = (address & (PAGE_SIZE - 1)) as usize;
        if N <= PAGE_SIZE as usize - offset {
            let entry = self.access_translation(address, N, Access::Read)?;
            #[cfg(any(feature = "software-execution", test))]
            if entry.cpu != 0 && matches!(N, 1 | 2 | 4 | 8 | 16) {
                // SAFETY: live owning TLB, page-contained operand, no callbacks
                // or mutation before the guarded CPU load.
                let page = self.translated_page(entry);
                let _guard = page.bytes.shared().map(|b| b.lock(offset, N));
                if let Some(bytes) = unsafe { entry.read::<N>(offset) } {
                    return Ok(bytes);
                }
            }
            let page = self.translated_page(entry);
            if entry.tag & Translation::BACKED != 0 {
                page.check_backing(address)?;
            }
            let mut bytes = [0; N];
            page.read_bytes(offset, &mut bytes)
                .map_err(|e| e.at_access(address))?;
            return Ok(bytes);
        }
        let mut bytes = [0; N];
        self.read(address, &mut bytes)?;
        Ok(bytes)
    }

    #[inline]
    pub fn write_array<const N: usize>(
        &mut self,
        address: u64,
        bytes: [u8; N],
    ) -> Result<(), MemoryError> {
        let address = address & 0x00ffffffffffffff;
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().write_array(address, bytes);
        }
        if N == 0 {
            return Ok(());
        }
        let offset = (address & (PAGE_SIZE - 1)) as usize;
        if N > PAGE_SIZE as usize - offset {
            return self.write(address, &bytes);
        }
        let entry = self.access_translation(address, N, Access::Write)?;
        // SAFETY: same owning-TLB/lifetime bound as read, exclusive coordinator
        // access and one guest page. Failed protected stores have no effects.
        #[cfg(any(feature = "software-execution", test))]
        let stored = if entry.cpu != 0 && matches!(N, 1 | 2 | 4 | 8 | 16) {
            let page = self.translated_page(entry);
            let mut guard = page.bytes.shared().map(|b| b.lock(offset, N));
            let stored = unsafe { entry.write(offset, bytes) };
            if stored {
                if let (Some(shared), Some(guard)) = (page.bytes.shared(), guard.as_mut()) {
                    shared.changed(guard, offset, N);
                }
            }
            stored
        } else {
            false
        };
        #[cfg(any(feature = "software-execution", test))]
        if stored {
            self.owner.revision = self.owner.revision.wrapping_add(1);
            self.note_parallel_write(entry.frame);
            return Ok(());
        }
        let mut entry = entry;
        self.prepare_kernel_write(address, N)?;
        if entry.frame & anonymous::TOKEN != 0 {
            entry = self.access_translation(address, N, Access::Write)?;
        }
        #[cfg(any(feature = "software-execution", test))]
        let frame = entry.frame;
        let next_code_revision = self.owner.code_revision.wrapping_add(1);
        let page = self.translated_page_mut(entry);
        if entry.tag & Translation::BACKED != 0 {
            page.check_backing(address)?;
        }
        page.write_bytes(offset, &bytes)
            .map_err(|e| e.at_access(address))?;
        let executable = entry.tag & Translation::access_bit(Access::Execute) != 0;
        if executable {
            page.instruction_revision = next_code_revision;
        }
        self.owner.revision = self.owner.revision.wrapping_add(1);
        if executable {
            self.advance_code_revision();
        }
        #[cfg(any(feature = "software-execution", test))]
        self.note_parallel_write(frame);
        Ok(())
    }

    pub fn read_u64(&self, address: u64) -> Result<u64, MemoryError> {
        Ok(u64::from_le_bytes(self.read_array(address)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execution_state_initializes_once_across_clone_vm_but_not_fork() {
        struct State;
        impl crate::ExecutionState for State {
            fn invalidate_instructions(&self) {}
        }
        let mut memory = crate::Memory::default();
        let state = memory
            .get_or_init_execution_state(|| Ok(alloc::sync::Arc::new(State)))
            .unwrap();
        let mut same = memory.share();
        let again = same
            .get_or_init_execution_state(
                || -> Result<alloc::sync::Arc<State>, crate::MemoryError> {
                    panic!("CLONE_VM must reuse its original backend")
                },
            )
            .unwrap();
        assert!(alloc::sync::Arc::ptr_eq(&state, &again));
        let child = same.try_fork().unwrap();
        assert!(child.execution_state::<State>().is_none());
        let mut other = crate::Memory::default();
        assert!(other
            .get_or_init_execution_state(|| Err::<alloc::sync::Arc<State>, _>(
                crate::MemoryError::Limit
            ))
            .is_err());
        assert!(other.execution_state::<State>().is_none());
    }

    #[cfg(feature = "native-code")]
    #[test]
    fn discard_always_advances_mapping_tokens_but_only_code_ranges_expire_native_proofs() {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.map(0x2000, PAGE_SIZE, Permissions::RX).unwrap();
        memory.write_array(0x1000, [42u8]).unwrap();
        let code = memory.owner.executable_revision;
        let before = memory.instruction_revision();
        memory.discard(0x1000, PAGE_SIZE).unwrap();
        assert_eq!(memory.read_array::<1>(0x1000).unwrap(), [0]);
        assert_ne!(memory.instruction_revision(), before);
        assert_eq!(memory.owner.executable_revision, code);
        memory.discard(0x1000, 2 * PAGE_SIZE).unwrap();
        assert_ne!(memory.owner.executable_revision, code);
    }

    #[cfg(feature = "native-code")]
    #[test]
    fn executable_stamp_tracks_cold_mappings_holes_fork_and_data_wrap() {
        let mut memory = Memory::default();
        memory.map(0x3000, PAGE_SIZE, Permissions::RX).unwrap();
        let stamp = memory.owner.executable_revision;
        assert_eq!(stamp, 1);
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        assert_eq!(memory.owner.executable_revision, stamp);
        let mut child = memory.try_fork().unwrap();
        assert_ne!(child.owner.code_identity, memory.owner.code_identity);
        assert_eq!(child.owner.executable_revision, stamp);
        child.unmap(0x1000, 3 * PAGE_SIZE).unwrap();
        assert_ne!(child.owner.executable_revision, stamp);
        assert_eq!(memory.owner.executable_revision, stamp);

        let before = memory.owner.code_identity;
        memory.owner.code_revision = u64::MAX;
        memory.map(0x5000, PAGE_SIZE, Permissions::RW).unwrap();
        assert_ne!(memory.owner.code_identity, before);
        assert_eq!(memory.owner.executable_revision, 0);
        memory.protect(0x3000, PAGE_SIZE, Permissions::R).unwrap();
        assert_eq!(memory.owner.executable_revision, 1);
    }

    #[test]
    fn page_code_tokens_preserve_unrelated_code_and_track_wrap_shared_and_failed_writes() {
        let mut memory = Memory::default();
        let rwx = Permissions {
            execute: true,
            ..Permissions::RW
        };
        memory.map(0x1000, PAGE_SIZE * 2, rwx).unwrap();
        let first = memory.instruction_page_identity(0x1000).unwrap();
        let second = memory.instruction_page_identity(0x2000).unwrap();
        memory.map(0x9000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write_array(0x9000, [7; 8]).unwrap();
        assert_eq!(memory.instruction_page_identity(0x1000).unwrap(), first);
        memory.write_array(0x2000, [8; 8]).unwrap();
        assert_eq!(memory.instruction_page_identity(0x1000).unwrap(), first);
        assert_ne!(memory.instruction_page_identity(0x2000).unwrap(), second);
        memory.write_array(0x1ffc, [9; 8]).unwrap();
        let updated = memory.instruction_page_identity(0x1000).unwrap();
        assert_ne!(updated, first);
        assert_eq!(updated, memory.instruction_page_identity(0x2000).unwrap());
        memory.protect(0x2000, PAGE_SIZE, Permissions::RX).unwrap();
        assert!(memory.write_array(0x1ffc, [10; 8]).is_err());
        assert_eq!(memory.instruction_page_identity(0x1000).unwrap(), updated);
        assert!(memory
            .protect(0x1000, PAGE_SIZE * 3, Permissions::R)
            .is_err());
        assert_eq!(memory.instruction_page_identity(0x1000).unwrap(), updated);
        // Wrap invalidates the space key, including otherwise unchanged pages.
        memory.owner.code_revision = u64::MAX;
        memory.map(0xa000, PAGE_SIZE, Permissions::RW).unwrap();
        assert_ne!(
            memory.instruction_page_identity(0x1000).unwrap().0,
            updated.0
        );
        let mut shared = memory.share();
        shared.write_array(0x1000, [11; 4]).unwrap();
        assert_eq!(
            memory.instruction_page_identity(0x1000),
            shared.instruction_page_identity(0x1000)
        );
        assert_ne!(
            memory.clone().instruction_page_identity(0x1000).unwrap().0,
            memory.instruction_page_identity(0x1000).unwrap().0
        );
    }
    #[test]
    fn fixed_operands_match_generic_access_across_pages_and_faults() {
        fn compare<const N: usize>(memory: &Memory, address: u64) {
            let mut fast = memory.clone();
            let mut generic = memory.clone();
            let mut bytes = [0; N];
            let expected = generic.read(address, &mut bytes).map(|_| bytes);
            assert_eq!(fast.read_array::<N>(address), expected);
            let bytes = [0x5a; N];
            assert_eq!(
                fast.write_array(address, bytes),
                generic.write(address, &bytes)
            );
            assert_eq!(fast.revision(), generic.revision());
            assert_eq!(fast.instruction_revision(), generic.instruction_revision());
            let mut a = [0; 8192];
            let mut b = [0; 8192];
            fast.read(0x1000, &mut a).unwrap();
            generic.read(0x1000, &mut b).unwrap();
            assert_eq!(a, b);
        }
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE * 2, Permissions::RW).unwrap();
        for address in [0x1000, 0x1ff8, 0x1fff, 0x2ff8, ADDRESS_LIMIT - 4, u64::MAX] {
            compare::<0>(&memory, address);
            compare::<1>(&memory, address);
            compare::<2>(&memory, address);
            compare::<4>(&memory, address);
            compare::<8>(&memory, address);
            compare::<16>(&memory, address);
            compare::<32>(&memory, address);
        }
        memory.protect(0x2000, PAGE_SIZE, Permissions::R).unwrap();
        compare::<8>(&memory, 0x1ffc);
        compare::<32>(&memory, 0x1ff8);
        let mut thread = memory.share();
        thread.write_array(0x1000, 42u64.to_le_bytes()).unwrap();
        assert_eq!(memory.read_array::<8>(0x1000).unwrap(), 42u64.to_le_bytes());
        assert!(thread.write_array::<8>(0x1ffc, [0; 8]).is_err());
    }
    #[test]
    fn cached_frames_reuse_slots_without_stale_bytes_permissions_or_false_cow() {
        let mut memory = Memory::default();
        memory.map(0, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0, b"first").unwrap();
        let mut bytes = [0; 5];
        memory.read(0, &mut bytes).unwrap();
        let frame = memory.owner.pages[&0];
        assert_eq!(
            Arc::strong_count(&memory.owner.frames[frame].as_ref().unwrap().bytes),
            1
        );
        let mut child = memory.clone();
        child.write(0, b"child").unwrap();
        memory.read(0, &mut bytes).unwrap();
        assert_eq!(&bytes, b"first");
        // A colliding translation and a reused slab index cannot alias an old mapping.
        assert_eq!(
            Translation::slot(0),
            Translation::slot(PAGE_SIZE * (TRANSLATION_SLOTS as u64 + 1))
        );
        memory
            .map(
                PAGE_SIZE * (TRANSLATION_SLOTS as u64 + 1),
                PAGE_SIZE,
                Permissions::RW,
            )
            .unwrap();
        memory
            .write(PAGE_SIZE * (TRANSLATION_SLOTS as u64 + 1), b"other")
            .unwrap();
        memory.read(0, &mut bytes).unwrap();
        assert_eq!(&bytes, b"first");
        memory.unmap(0, PAGE_SIZE).unwrap();
        memory.map(PAGE_SIZE, PAGE_SIZE, Permissions::RW).unwrap();
        assert!(matches!(
            memory.read(0, &mut bytes),
            Err(MemoryError::Unmapped(0))
        ));
        memory
            .map_fixed(PAGE_SIZE, PAGE_SIZE, Permissions::R)
            .unwrap();
        assert_eq!(memory.read_u64(PAGE_SIZE).unwrap(), 0);
        assert!(memory.write(PAGE_SIZE, b"x").is_err());
        for _ in 0..100 {
            memory.unmap(PAGE_SIZE, PAGE_SIZE).unwrap();
            memory.map(PAGE_SIZE, PAGE_SIZE, Permissions::RW).unwrap();
        }
        assert_eq!(memory.owner.frames.len(), 2);
        memory
            .protect(
                PAGE_SIZE,
                PAGE_SIZE,
                Permissions {
                    read: false,
                    write: false,
                    execute: false,
                },
            )
            .unwrap();
        assert!(memory.read(PAGE_SIZE, &mut bytes).is_err());
        memory
            .protect(PAGE_SIZE, PAGE_SIZE, Permissions::RW)
            .unwrap();
        assert!(memory.write(PAGE_SIZE, b"x").is_ok());
    }
    #[test]
    fn optimized_access_preserves_fault_atomicity_and_execute_only_pages() {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE * 2, Permissions::RW).unwrap();
        memory.write(0x1ffc, &0xd503201fu32.to_le_bytes()).unwrap();
        memory.protect(0x2000, PAGE_SIZE, Permissions::R).unwrap();
        let revision = memory.revision();
        let code_revision = memory.instruction_revision();
        assert!(matches!(
            memory.write(0x1fff, &[1, 2]),
            Err(MemoryError::Permission {
                address: 0x2000,
                access: Access::Write
            })
        ));
        assert!(matches!(
            memory.write(0x2000, &[1]),
            Err(MemoryError::Permission {
                address: 0x2000,
                access: Access::Write
            })
        ));
        assert_eq!(memory.revision(), revision);
        assert_eq!(memory.instruction_revision(), code_revision);
        let mut output = [0xaa; 8];
        assert!(memory.read(0x2ffc, &mut output).is_err());
        assert_eq!(output, [0xaa; 8]);
        memory
            .protect(
                0x1000,
                PAGE_SIZE,
                Permissions {
                    read: false,
                    write: false,
                    execute: true,
                },
            )
            .unwrap();
        assert_eq!(memory.fetch_u32(0x1ffc).unwrap(), 0xd503201f);
        assert!(memory.read(0x1ffc, &mut output[..4]).is_err());
        assert_eq!(output, [0xaa; 8]);
        assert!(memory.read(ADDRESS_LIMIT, &mut output[..1]).is_err());
        assert!(memory.write(ADDRESS_LIMIT, &[1]).is_err());
        assert!(memory.fetch_u32(ADDRESS_LIMIT).is_err());
        assert!(memory.read(u64::MAX, &mut []).is_ok());
        assert!(memory.write(u64::MAX, &[]).is_ok());
    }
    #[test]
    fn cross_page_write_is_atomic_on_fault() {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write(0x1fff, &[7]).unwrap();
        assert!(matches!(
            m.write(0x1fff, &[1, 2]),
            Err(MemoryError::Unmapped(0x2000))
        ));
        let mut byte = [0];
        m.read(0x1fff, &mut byte).unwrap();
        assert_eq!(byte, [7]);
    }
    #[test]
    fn permissions_are_separate_and_protection_is_atomic() {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        assert!(m.fetch_u32(0x1000).is_err());
        assert!(m.protect(0x1000, PAGE_SIZE * 2, Permissions::RX).is_err());
        m.write(0x1000, &[0; 4]).unwrap();
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        assert_eq!(m.fetch_u32(0x1000).unwrap(), 0);
        assert!(m.write(0x1000, &[0]).is_err());
    }
    #[test]
    fn overflow_overlap_and_limit_are_rejected() {
        let mut m = Memory::new(PAGE_SIZE as usize * 2);
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        assert!(matches!(
            m.map(0x1000, PAGE_SIZE, Permissions::RW),
            Err(MemoryError::Overlap(_))
        ));
        m.map(0x2000, 16_u64 << 30, Permissions::RW).unwrap();
        assert_eq!(m.mapped_bytes(), (16_usize << 30) + PAGE_SIZE as usize);
        assert_eq!(m.resident_bytes(), 0);
        assert!(m.check(u64::MAX, 2, Access::Read).is_err());
        assert!(m.check(ADDRESS_LIMIT - 1, 2, Access::Read).is_err());
        assert!(m.check(u64::MAX, 0, Access::Read).is_ok());
    }
    #[test]
    fn mapped_pages_are_zeroed_and_reads_cross_boundaries() {
        let mut m = Memory::default();
        m.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        assert_eq!(m.read_u64(0x1ffc).unwrap(), 0);
        m.write(0x1ffc, &42u64.to_le_bytes()).unwrap();
        assert_eq!(m.read_u64(0x1ffc).unwrap(), 42);
    }

    #[test]
    fn unmap_holes_and_remapping_zeroes_old_data() {
        let mut m = Memory::new(8192);
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write(0x1000, b"old").unwrap();
        assert!(!m.is_free(0x1000, PAGE_SIZE));
        assert!(m.unmap(0x1001, PAGE_SIZE).is_err());
        assert_eq!(m.mapped_bytes(), 4096);
        m.unmap(0x1000, PAGE_SIZE * 2).unwrap();
        assert!(m.is_free(0x1000, PAGE_SIZE));
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        assert_eq!(m.read_u64(0x1000).unwrap(), 0);
    }

    #[test]
    fn c_strings_obey_bounds_and_accept_non_utf8() {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write(0x1ffe, &[0xff, 0]).unwrap();
        assert_eq!(m.read_c_string(0x1ffe, 2).unwrap(), [0xff]);
        assert_eq!(m.read_c_string(0x1ffe, 1), Err(MemoryError::Limit));
        m.write(0x1fff, &[1]).unwrap();
        assert!(m.read_c_string(0x1ffe, 4).is_err());
    }
    #[test]
    fn borrowed_c_strings_keep_page_boundaries_tags_and_shared_vm_permissions() {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE * 2, Permissions::RW).unwrap();
        m.write(0x1ffe, b"ab\xff\0").unwrap();
        assert_eq!(
            m.read_c_string(0xab00_0000_0000_1ffe, 4).unwrap(),
            b"ab\xff"
        );
        assert_eq!(m.read_c_string(0x1ffe, 3), Err(MemoryError::Limit));
        let mut thread = m.share();
        thread.write(0x2fff, &[0]).unwrap();
        assert_eq!(m.read_c_string(0x2fff, 65536).unwrap(), b"");
        thread
            .protect(
                0x2000,
                PAGE_SIZE,
                Permissions {
                    read: false,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        assert_eq!(
            m.read_c_string(0x2000, 1),
            Err(MemoryError::Permission {
                address: 0x2000,
                access: Access::Read
            })
        );
        assert_eq!(m.read_c_string(u64::MAX, 0), Err(MemoryError::Limit));
    }

    #[test]
    fn fixed_mapping_failure_preserves_existing_bytes() {
        let mut m = Memory::new(4096);
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write(0x1000, b"data").unwrap();
        assert_eq!(
            m.map_fixed(0x1000, ADDRESS_LIMIT, Permissions::R),
            Err(MemoryError::AddressRange(0x1000))
        );
        let mut bytes = [0; 4];
        m.read(0x1000, &mut bytes).unwrap();
        assert_eq!(&bytes, b"data");
        m.map_fixed(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        assert_eq!(m.read_u64(0x1000).unwrap(), 0);
        assert!(m.write(0x1000, b"x").is_err());
    }

    #[test]
    fn free_range_search_skips_only_conflicting_pages() {
        let mut m = Memory::default();
        m.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        m.map(0x5000, PAGE_SIZE, Permissions::RW).unwrap();
        assert_eq!(m.find_free(0x1000, PAGE_SIZE), Some(0x1000));
        assert_eq!(m.find_free(0x1000, PAGE_SIZE * 2), Some(0x3000));
        assert_eq!(m.find_free(ADDRESS_LIMIT - PAGE_SIZE, PAGE_SIZE * 2), None);
    }
}

#[cfg(test)]
mod fork_tests {
    use super::*;
    #[test]
    fn instruction_revision_tracks_shared_code_but_not_data_writes() {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        memory
            .protect(
                0x1000,
                PAGE_SIZE,
                Permissions {
                    read: true,
                    write: true,
                    execute: true,
                },
            )
            .unwrap();
        let mut thread = memory.share();
        let code = memory.instruction_revision();
        let all = memory.revision();
        thread.write(0x2000, b"data").unwrap();
        assert_eq!(memory.instruction_revision(), code);
        assert!(memory.revision() > all);
        thread.write(0x1000, &0xd503201fu32.to_le_bytes()).unwrap();
        assert!(memory.instruction_revision() > code);
        let code = memory.instruction_revision();
        assert!(thread
            .protect(0x2000, PAGE_SIZE * 2, Permissions::RX)
            .is_err());
        assert_eq!(memory.instruction_revision(), code);
        thread.unmap(0x1000, PAGE_SIZE).unwrap();
        assert!(memory.instruction_revision() > code);
    }
    #[test]
    fn shared_vm_updates_mappings_bytes_and_revision_but_fork_is_private() {
        let mut parent = Memory::default();
        parent.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut thread = parent.share();
        let revision = parent.revision();
        thread.write(0x1000, b"thread").unwrap();
        assert!(parent.revision() > revision);
        let mut bytes = [0; 6];
        parent.read(0x1000, &mut bytes).unwrap();
        assert_eq!(&bytes, b"thread");
        let mut fork = thread.clone();
        fork.write(0x1000, b"forked").unwrap();
        parent.read(0x1000, &mut bytes).unwrap();
        assert_eq!(&bytes, b"thread");
        thread.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        assert!(parent.write(0x1000, b"x").is_err());
        assert!(fork.write(0x1000, b"x").is_ok());
        parent.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        assert_eq!(thread.mapped_bytes(), PAGE_SIZE as usize * 2);
        thread.unmap(0x1000, PAGE_SIZE).unwrap();
        assert!(parent.read(0x1000, &mut bytes).is_err());
        assert!(fork.read(0x1000, &mut bytes).is_ok());
    }
    #[test]
    fn fork_copies_pages_on_write_and_keeps_protection_independent() {
        let mut parent = Memory::default();
        parent.map(0x1000, PAGE_SIZE * 2, Permissions::RW).unwrap();
        parent.write(0x1fff, b"ab").unwrap();
        let mut child = parent.clone();
        child.write(0x1fff, b"XY").unwrap();
        let mut bytes = [0; 2];
        parent.read(0x1fff, &mut bytes).unwrap();
        assert_eq!(&bytes, b"ab");
        child.read(0x1fff, &mut bytes).unwrap();
        assert_eq!(&bytes, b"XY");
        child.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        assert!(parent.write(0x1000, b"z").is_ok());
        assert!(child.write(0x1000, b"z").is_err());
        child.unmap(0x1000, PAGE_SIZE).unwrap();
        assert!(parent.read(0x1000, &mut bytes).is_ok());
    }
}

/// # Safety
/// Current CPU page/extent loan covers N initialized bytes; no Rust guest byte
/// reference exists. Other architectures require the original exclusive guard.
/// AArch64 read-only pinned observations may use the guarded-writer exception
/// documented in docs/architecture/ordinary-reads.md; no guest reference is made.
#[inline(always)]
pub unsafe fn read_guest_array<const N: usize>(pointer: *const u8) -> [u8; N] {
    unsafe { raw::read_array(pointer) }
}
/// # Safety
/// Same retained loan and exact bounds, with original writable permission.
#[inline(always)]
pub unsafe fn write_guest_array<const N: usize>(pointer: *mut u8, bytes: [u8; N]) {
    unsafe { raw::write_array(pointer, bytes) }
}
