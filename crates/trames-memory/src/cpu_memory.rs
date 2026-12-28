// SPDX-License-Identifier: GPL-3.0-or-later
//! The interpreter's checked memory contract. Both views use the same CPU engine.
use crate::{Access, Memory, MemoryError, PAGE_SIZE};
use core::sync::atomic::Ordering;
use trames_shared::prelude::*;

/// Cold write capability, retained only while the owning Memory/View is pinned.
/// CPU caches call begin/end exactly once per installed writable row. Ordinary
/// stores perform neither an RMW nor a fence for this observation protocol.
#[derive(Clone, Copy, Debug)]
pub struct PageWriter {
    pub active: *const core::sync::atomic::AtomicU32,
    pub version: *const core::sync::atomic::AtomicU64,
}
// SAFETY: this is inert atomic metadata, not a byte reference or an RAII owner.
// Access requires the unsafe begin/end lifetime contract. A View may move its
// outstanding grants with its retained physical pages to the next worker.
unsafe impl Send for PageWriter {}
unsafe impl Sync for PageWriter {}
impl PageWriter {
    pub const NONE: Self = Self {
        active: core::ptr::null(),
        version: core::ptr::null(),
    };
    /// # Safety
    /// Both metadata words belong to the live page owner until matching end().
    pub unsafe fn begin(self) {
        if !self.active.is_null() {
            unsafe {
                (*self.active).fetch_add(1, Ordering::Acquire);
            }
        }
    }
    /// # Safety
    /// Matches one begin; all stores have ended before the owner can retire.
    pub unsafe fn end(self) {
        if !self.active.is_null() {
            unsafe {
                (*self.version).fetch_add(1, Ordering::Release);
                (*self.active).fetch_sub(1, Ordering::Release);
            }
        }
    }
}

/// A software-checked page loan; no executable memory or MMU alias is needed.
/// Pointers retain allocation provenance and are usable only in a CPU slice.
/// Stable read values may stay dormant for interpreter_scope revalidation.
#[derive(Clone, Copy, Debug)]
pub struct InterpreterPage {
    pub base: u64,
    pub read: *const u8,
    pub write: *mut u8,
    pub stable: bool,
    pub writer: PageWriter,
}

/// Opaque identity of one View's admitted software execution lifetime.
/// Equality permits reusing stable read addresses on re-entry, never a write
/// grant or a dereference while the provider is not borrowed. Live providers
/// additionally require mapping-epoch reconciliation. It owns no bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterpreterScope(u64);
impl InterpreterScope {
    #[cfg(any(feature = "software-execution", test))]
    pub(crate) fn new() -> Self {
        static NEXT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);
        Self(
            NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .expect("interpreter execution identities exhausted"),
        )
    }
}
#[cfg(any(feature = "software-execution", test))]
static INTERPRETER_ZERO: [u8; PAGE_SIZE as usize] = [0; PAGE_SIZE as usize];

pub enum CpuSlice<'a, M> {
    Direct(&'a mut M),
    Shared(crate::SharedMemoryWrite<'a, M>),
}
impl<M> core::ops::Deref for CpuSlice<'_, M> {
    type Target = M;
    fn deref(&self) -> &M {
        match self {
            Self::Direct(m) => m,
            Self::Shared(m) => m,
        }
    }
}
impl<M> core::ops::DerefMut for CpuSlice<'_, M> {
    fn deref_mut(&mut self) -> &mut M {
        match self {
            Self::Direct(m) => m,
            Self::Shared(m) => m,
        }
    }
}

/// Live instruction-change counters borrowed for one CPU entry. The last
/// covers executable file providers registered by the current mm. Mapping
/// custody and immutable space identity stay with the borrowed Memory/View.
pub struct InstructionEpochs<'a>(pub [Option<&'a core::sync::atomic::AtomicU64>; 4]);

/// Mapping and storage identities for a single observed instruction page.
pub type InstructionProof = ((u64, u64, u64), (u64, u64, u64));

#[cfg(feature = "native-code")]
fn atomic_transport<M: CpuMemory + ?Sized, T>(
    memory: &mut M,
    address: u64,
    len: usize,
    release: bool,
    acquire: bool,
    operation: impl FnOnce(&mut [u8]) -> (T, bool),
) -> Result<(T, bool), MemoryError> {
    #[repr(align(16))]
    struct Operand([u8; 16]);
    // An exceptional provider transaction may stage. Ordering surrounds the
    // canonical publication, rather than only the instruction's temporary.
    if release {
        memory.fence(Ordering::Release);
    }
    let value = memory.atomic_update(address, len, |bytes| {
        let mut operand = Operand([0; 16]);
        operand.0[..len].copy_from_slice(bytes);
        let (result, written) = operation(&mut operand.0[..len]);
        if written {
            bytes.copy_from_slice(&operand.0[..len]);
        }
        (result, written)
    })?;
    if acquire {
        memory.fence(Ordering::Acquire);
    }
    Ok((value, false))
}

/// Memory/View retain all protected aliases across metadata-only page exports.
/// # Safety
/// Caller proves this stability for the original MMU, not arbitrary embeddings.
#[cfg(feature = "native-code")]
pub(crate) unsafe fn native_span<M: CpuMemory + ?Sized>(
    memory: &mut M,
    address: u64,
    len: usize,
    read: bool,
    write: bool,
) -> Option<usize> {
    unsafe { page_span::<M, false>(memory, address, len, read, write) }
}
#[cfg(feature = "native-code")]
pub(crate) unsafe fn direct_span<M: CpuMemory + ?Sized>(
    memory: &mut M,
    address: u64,
    len: usize,
    read: bool,
    write: bool,
) -> Option<usize> {
    unsafe { page_span::<M, true>(memory, address, len, read, write) }
}
#[cfg(feature = "native-code")]
unsafe fn page_span<M: CpuMemory + ?Sized, const DIRECT: bool>(
    memory: &mut M,
    address: u64,
    len: usize,
    read: bool,
    write: bool,
) -> Option<usize> {
    let address = address & 0x00ff_ffff_ffff_ffff;
    let end = address.checked_add(len as u64)?;
    if len == 0 || end > crate::ADDRESS_LIMIT {
        return None;
    }
    let mut first = None;
    let mut page = address & !(PAGE_SIZE - 1);
    while page < end {
        let exported = if DIRECT {
            unsafe { memory.cpu_direct_page(page, write) }
        } else {
            unsafe { memory.cpu_native_page(page, write) }.map(Into::into)
        }?;
        let pointer = if write { exported.write } else { exported.read };
        if pointer == 0 || (read && exported.read != pointer) || exported.base != page {
            return None;
        }
        let start = *first.get_or_insert(pointer);
        if pointer != start.checked_add((page - (address & !(PAGE_SIZE - 1))) as usize)? {
            return None;
        }
        page += PAGE_SIZE;
    }
    first?.checked_add((address & (PAGE_SIZE - 1)) as usize)
}

pub trait CpuMemory {
    /// Begin a new CPU/native syscall access scope after ending all borrowed
    /// capabilities. Frozen worker Views consume pending mapping publications;
    /// original owners and providers without live edits have nothing to do.
    #[cfg(any(feature = "software-execution", test))]
    fn refresh_mappings(&mut self) {}
    /// None keeps legacy embeddings unchanged. Poll only at bounded instruction
    /// or native boundaries, never on individual guest loads/stores.
    #[cfg(any(feature = "software-execution", test))]
    fn interpreter_mapping_epoch(&self) -> Option<u64> {
        None
    }
    /// End CPU write grants before calling. The callback discards affected
    /// dormant loans (None means all) before the provider acknowledges/reclaims.
    /// Acknowledge only the generation actually passed to the invalidator.
    #[cfg(any(feature = "software-execution", test))]
    fn refresh_interpreter_mappings(
        &mut self,
        _previous: u64,
        _invalidate: impl FnOnce(Option<&[core::ops::Range<u64>]>),
    ) -> u64 {
        0
    }
    /// After an accepted mapping edit, park until all older users have
    /// retired. Resume with refresh_mappings, without repeating the edit.
    #[must_use]
    fn request_mapping_completion(&mut self) -> Option<alloc::sync::Arc<crate::PageWait>> {
        None
    }
    #[cfg(not(target_os = "none"))]
    fn finish_mapping_edit(&mut self) {}
    /// Automatic guest VA placement bound, used at cold ABI boundaries such as
    /// signal return. Custom providers retain the full architectural layout.
    fn guest_va_limit(&self) -> u64 {
        crate::ADDRESS_LIMIT
    }
    /// Pure ABI range admission before an operation may consume input. Legacy
    /// providers retain their existing range checks; typed user views refine it.
    #[inline(always)]
    fn check_user_range(&self, _address: u64, _len: usize) -> Result<(), MemoryError> {
        Ok(())
    }
    #[inline(always)]
    fn user_pointer(&self, address: u64) -> u64 {
        address & 0x00ff_ffff_ffff_ffff
    }

    /// Cold admission for the current slice, not a per-instruction check.
    fn interpreter_available(&self) -> bool {
        false
    }

    /// Frozen-provider eligibility survives ordinary checked scalar accesses.
    fn interpreter_stable(&self) -> bool {
        false
    }
    /// Revalidate dormant stable read addresses once at CPU entry. Returning the
    /// same scope, after reconciling interpreter_mapping_epoch when present,
    /// guarantees storage, permission and admitted ownership for surviving
    /// byte loans. Page-reader metadata stays live in the
    /// same scope, but its accessor still checks dynamic residency/byte storage.
    /// A different View, storage backend admission or ownership transition must
    /// use a different scope.
    /// Unknown providers retain strictly slice-local loans.
    fn interpreter_scope(&self) -> Option<InterpreterScope> {
        None
    }
    /// Export only after a checked read or completed checked store. Software checks must prove
    /// the complete operand lies in this 4KiB page before using either pointer.
    /// # Safety
    /// End all write grants before leaving this slice. Read pointers may remain
    /// dormant only when interpreter_scope and the optional mapping epoch can
    /// revalidate them at next entry;
    /// never dereference them outside a live CPU borrow. Discard all loans before
    /// invoking an arbitrary callback,
    /// or executing an exclusive operation. Before any checked access discard
    /// unstable loans; stable loans survive only ordinary scalar accesses and
    /// immutable instruction fetch. Live providers also require bounded mapping
    /// polls; end write grants before their invalidation callback/acknowledgement.
    /// Never lend executable pages for writing.
    unsafe fn interpreter_page(&mut self, _address: u64, _write: bool) -> Option<InterpreterPage> {
        None
    }
    /// Cache a reached read's page metadata when a raw byte loan is unavailable.
    /// The accessor still applies the provider's live read-admission and byte
    /// ownership rules; failure must re-enter the canonical checked read.
    /// # Safety
    /// Same live slice/scope-revalidation contract as interpreter_page. No
    /// accessor may run after the provider lifetime or ownership scope changes.
    #[cfg(any(feature = "software-execution", test))]
    unsafe fn interpreter_read(&mut self, _address: u64) -> Option<crate::InterpreterRead> {
        None
    }

    /// Cold embedding capability: RAM and publication obey the host memory model.
    /// Unknown embeddings retain their existing abstract fence/transaction path.
    #[cfg(feature = "native-code")]
    fn cpu_hardware_ordering(&self) -> bool {
        false
    }
    /// Native RMW over the same canonical storage/transaction as the CPU.
    /// The callback executes the actual instruction and reports whether CAS
    /// wrote; it does not implement an RMW algorithm in Rust. `len` is 1/2/4/8/16.
    #[cfg(feature = "native-code")]
    fn cpu_atomic_chunk<T>(
        &mut self,
        address: u64,
        len: usize,
        release: bool,
        acquire: bool,
        operation: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<(T, bool), MemoryError> {
        atomic_transport(self, address, len, release, acquire, operation)
    }
    #[cfg(feature = "native-code")]
    fn cpu_acquire_chunk<T>(
        &self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        if !crate::ordered::valid(len) || len as u64 > PAGE_SIZE - address % PAGE_SIZE {
            return Err(MemoryError::InvalidRange);
        }
        let mut bytes = crate::ordered::Operand([0; 8]);
        self.read(address, &mut bytes.0[..len])?;
        // The embedding orders its canonical read, not only the temporary.
        self.fence(Ordering::Acquire);
        Ok((operation(&bytes.0[..len]), false))
    }
    #[cfg(feature = "native-code")]
    fn cpu_release_chunk<T>(
        &mut self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        if !crate::ordered::valid(len) || len as u64 > PAGE_SIZE - address % PAGE_SIZE {
            return Err(MemoryError::InvalidRange);
        }
        let mut bytes = crate::ordered::Operand([0; 8]);
        let result = operation(&mut bytes.0[..len]);
        // Original publication/fault authority stays with write; no preflight.
        self.fence(Ordering::Release);
        self.write(address, &bytes.0[..len])?;
        Ok((result, false))
    }
    /// Native load at the original exclusive read/monitor boundary. Fixed
    /// widths are 1/2/4/8/16 bytes; no byte pointer or hardware monitor escapes.
    #[cfg(feature = "native-code")]
    fn cpu_exclusive_read<T>(
        &mut self,
        address: u64,
        len: usize,
        acquire: bool,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, u128, bool), MemoryError> {
        let mut bytes = crate::native_exclusive::Operand([0; 16]);
        let token = self.exclusive_read(address, &mut bytes.0[..len])?;
        if acquire {
            self.fence(Ordering::Acquire);
        }
        Ok((operation(&bytes.0[..len]), token, false))
    }
    /// Conditional native store at the same monitor/version transaction.
    /// The callback reports actual success; failed stores never publish bytes.
    #[cfg(feature = "native-code")]
    fn cpu_exclusive_write(
        &mut self,
        address: u64,
        len: usize,
        token: Option<u128>,
        release: bool,
        operation: impl FnOnce(&mut [u8]) -> bool,
    ) -> Result<(bool, bool), MemoryError> {
        if release {
            self.fence(Ordering::Release);
        }
        if token.is_none() {
            return Ok((false, false));
        }
        let mut bytes = crate::native_exclusive::Operand([0; 16]);
        if !operation(&mut bytes.0[..len]) {
            return Ok((false, false));
        }
        Ok((
            self.exclusive_write(address, &bytes.0[..len], token)?,
            false,
        ))
    }
    /// Cold entry capability, separate from CPU instruction support. A false
    /// result keeps the existing checked lowering without inline cache probes.
    #[cfg(feature = "native-code")]
    fn cpu_native_available(&self) -> bool {
        false
    }
    /// A frozen hardware View whose page owners carry host-borrow revocation.
    /// Persistent CPU aliases use its mapping journal, never entry-scoped loans.
    #[cfg(feature = "native-code")]
    fn fastmem_view(&mut self) -> Option<&mut crate::parallel::View> {
        None
    }
    /// Whether exported aliases/ownership survive further checked scalar
    /// reads/stores, further exports and metadata-only observations (including
    /// instruction identity) on this same frozen View. Never permits mapping operations,
    /// atomics, native callbacks or retaining exports beyond this CPU entry.
    #[cfg(feature = "native-code")]
    fn cpu_native_stable(&self) -> bool {
        false
    }
    /// Cold capability: frozen RAM can use the same region ownership as checked
    /// CPU/native accesses, including a View without private-epoch admission.
    #[cfg(feature = "native-code")]
    fn cpu_native_shared_available(&self) -> bool {
        false
    }
    /// # Safety
    /// Borrowed only within the same CPU slice as cpu_native_page. Each byte
    /// access acquires its complete region mask, without Rust byte references.
    /// On a single-bit fetch_or conflict the caller owns nothing and must not
    /// clear another actor's bit. Stores recheck unmonitored under ownership;
    /// a false value requires the canonical monitor-aware write path. Exports
    /// never span mapping/hardware migrations, syscalls or borrowed slice ends.
    #[cfg(feature = "native-code")]
    unsafe fn cpu_native_shared_page(
        &mut self,
        _address: u64,
        _write: bool,
    ) -> Option<crate::SharedNativePage> {
        None
    }
    /// Run one bounded native batch under physically ordered RawGuards. The
    /// provider owns all guards until the callback returns or unwinds. Known
    /// write regions must have no software monitor; separately guarded read-only
    /// source regions can contain monitors without invalidating their tokens.
    /// # Safety
    /// At most 256 guest iterations; each actual byte access stays within its
    /// declared read/write interval. Do not create guest byte references, retain
    /// pointers or reenter this provider from the callback. Fault retry starts
    /// only after the callback has returned and released every guard.
    #[cfg(feature = "native-code")]
    unsafe fn cpu_native_shared_batch<T>(
        &mut self,
        _ranges: &[crate::NativeBatchRange],
        _operation: impl FnOnce(&[usize]) -> T,
    ) -> Option<T> {
        None
    }
    /// Export an existing, resident protected alias after a successful checked
    /// access. `write` admits further stores and publishes private-page dirty
    /// and reservation metadata once for this entry, never for a read alone.
    ///
    /// # Safety
    /// All earlier exports must be discarded before ANY other CpuMemory call,
    /// except further exports, metadata-only observations and checked scalar reads/stores when
    /// cpu_native_stable() admits them.
    /// The caller may access only this guest page through the returned alias,
    /// with the admitted read/write rights until its next non-admitted call. No
    /// guest exclusive operation or native callback may overlap that interval.
    /// Read-only instruction fetch in an immutable instruction scope (no code,
    /// backing or external-change epoch) also preserves exports: it cannot
    /// relocate already resident data storage. Native-capable implementations
    /// must keep that read-only fetch contract.
    /// Never retain an export across CPU entries, mapping edits or a syscall.
    #[cfg(feature = "native-code")]
    unsafe fn cpu_native_page(&mut self, _address: u64, _write: bool) -> Option<crate::NativePage> {
        None
    }
    /// Software-checked page access. Hardware aliases remain a distinct API:
    /// NativeOperand and fault-recovered variable-length operations use only
    /// cpu_native_page/cpu_native_span. Custom providers preserve their old path.
    ///
    /// # Safety
    /// Retain only within the CPU loan, check page-contained bounds and rights
    /// before dereference, and retire before non-admitted provider operations.
    #[cfg(feature = "native-code")]
    unsafe fn cpu_direct_page(&mut self, address: u64, write: bool) -> Option<crate::DirectPage> {
        unsafe { self.cpu_native_page(address, write) }.map(Into::into)
    }
    /// Exact-length software-bounded span; never a hardware remapping source.
    /// # Safety
    /// The direct-page loan and exact admitted extent govern every access.
    #[cfg(feature = "native-code")]
    unsafe fn cpu_direct_span(&mut self, address: u64, len: usize, write: bool) -> Option<usize> {
        unsafe { self.cpu_native_span(address, len, write) }
    }
    /// Combined read/write software-bounded span.
    /// # Safety
    /// Same direct span ownership, permissions and exact extent contract.
    #[cfg(feature = "native-code")]
    unsafe fn cpu_direct_read_write_span(&mut self, address: u64, len: usize) -> Option<usize> {
        unsafe { self.cpu_native_read_write_span(address, len) }
    }
    /// Export one contiguous resident protected span. This composes the existing
    /// page loans without allocation, population, permission changes or callbacks.
    /// Fragmented/opaque/shared storage declines to the original checked path.
    ///
    /// # Safety
    /// The cpu_native_page loan contract applies to the entire returned span.
    /// Further exports are permitted. A declined attempt discards its partial
    /// span; in a frozen cpu_native_stable View existing page exports remain
    /// valid. Otherwise discard earlier exports before checked provider access.
    /// No span survives a mapping change, syscall or slice exit.
    #[cfg(feature = "native-code")]
    unsafe fn cpu_native_span(
        &mut self,
        _address: u64,
        _len: usize,
        _write: bool,
    ) -> Option<usize> {
        None
    }
    /// Export one resident contiguous span with both guest read and prepared
    /// write rights. The same protected alias must satisfy both permissions.
    ///
    /// # Safety
    /// The cpu_native_span loan contract applies unchanged to this span.
    #[cfg(feature = "native-code")]
    unsafe fn cpu_native_read_write_span(&mut self, _address: u64, _len: usize) -> Option<usize> {
        None
    }
    /// Admit one closed, same-address native LL/SC window on already resident
    /// private or cohort-admitted raw RW RAM, preserving natural alignment
    /// once for the whole window. `len` is the decoded width 1/2/4/8/16.
    /// No ownership/permission changes or allocation on decline.
    /// Publication precedes the window; no software monitor is live across it.
    ///
    /// # Safety
    /// Discard all prior loans first. Until this loan ends, access only this
    /// exact decoded operand through this CPU pointer, without a CpuMemory call, helper,
    /// callback, slice exit or escaping hardware reservation. No byte reference
    /// may overlap the window. Concurrent guest accesses require the provider's
    /// existing raw-cohort admission and retain hardware LL/SC outcomes. Handle faults through
    /// the existing native-code recovery registry before returning to Rust.
    #[cfg(feature = "native-code")]
    unsafe fn cpu_exclusive_page(
        &mut self,
        _address: u64,
        _len: usize,
    ) -> Option<crate::DirectPage> {
        None
    }
    /// Optional cold capability for chaining derived executable code. Every
    /// instruction-identity change possible during this borrow must be covered
    /// by these counters. None keeps the ordinary per-block interpreter/cache
    /// boundary. This adds no checks to guest memory reads/writes.
    fn instruction_epochs(&self) -> Option<InstructionEpochs<'_>> {
        None
    }

    /// User-only missing faults need an execution-origin scope. Ordinary mm's
    /// do not touch thread-local origin state on each CPU/native entry.
    fn userfaults_active(&self) -> bool {
        false
    }
    /// Cold VMA observation for exception classification: whether a mapping
    /// covers or follows this address, irrespective of permissions/residency.
    /// It must not fault in bytes, allocate pages or edit mapping ownership.
    fn mapped_at_or_after(&self, address: u64) -> bool;
    /// A user copy can suspend for a backing source, page admission or
    /// contention. False guarantees that no copy will return Pending.
    fn async_faults_possible(&self) -> bool {
        true
    }
    /// Optional address-specific policy metadata. Small CPU embeddings with
    /// no placement controls expose the guest default on their mapped pages.
    fn numa_mode_at(&self, _address: u64) -> u32 {
        0
    }
    /// Structural syscalls can edit the original mm only after existing CPU
    /// views have returned. A worker View declines before any side effects.
    fn mapping_owner(&mut self) -> Option<&mut Memory> {
        None
    }
    /// VMA inheritance changes require original mapping custody. A worker View
    /// declines before effects and uses the existing affected-mm transaction.
    fn range_locked(&self, _address: u64, _length: u64) -> bool {
        false
    }
    fn advise_fork(
        &mut self,
        _address: u64,
        _len: u64,
        _advice: u32,
    ) -> Option<Result<(), MemoryError>> {
        None
    }
    /// Capture original mapped writeback resources, without reading/faulting
    /// bytes. An embedding missing this capability defers before effects.
    fn prepare_sync(
        &self,
        _address: u64,
        _len: u64,
    ) -> Option<Result<crate::SyncRange, MemoryError>> {
        None
    }
    /// Read-only VMA/residency observations. Missing embedding capabilities defer
    /// before effects; neither hook may fault in bytes or allocate observed pages.
    fn validate_mapped(&self, _address: u64, _len: u64) -> Option<Result<(), MemoryError>> {
        None
    }
    fn resident(&self, _address: u64, _len: u64) -> Option<Result<Vec<u8>, MemoryError>> {
        None
    }
    /// Immutable original mm identity, independent of decoder revision wraps.
    /// This is only consulted by accepted proc reads, never ordinary accesses.
    fn proc_address_space(&self) -> Option<u64> {
        None
    }
    /// Proc image bytes accept anonymous pages (including private COW), as
    /// Linux FOLL_ANON does. None means this backend has no such capability;
    /// it must defer before exposing bytes or changing an OFD offset.
    fn proc_read_chunk(&self, _address: u64, _out: &mut [u8]) -> Option<Result<(), MemoryError>> {
        None
    }
    /// Kernel resource registration may require this mm's structural owner to
    /// stabilize/relocate pages. Ordinary byte access never queries this hook.
    fn pin_buffer_rw(
        &mut self,
        _address: u64,
        _length: usize,
    ) -> Option<Result<crate::PinnedBuffer, MemoryError>> {
        None
    }

    /// Structural replacement requires the original mapping authority, as mmap
    /// does. A worker View defers to its affected-mm checkpoint before effects.
    fn can_import_mapping(&self) -> bool {
        false
    }
    fn import_mapping(
        &mut self,
        _address: u64,
        _len: u64,
        _mapping: crate::SharedMapping,
    ) -> Result<(), MemoryError> {
        Err(MemoryError::BackingIo(95))
    }
    /// A slice-scoped local borrow; no guard survives its owned CPU outcome.
    #[inline]
    fn begin_cpu(&mut self) {
        // Never inherit another task's host reservation on this worker. A
        // scheduling boundary may cause architectural spurious SC failure.
        #[cfg(target_arch = "aarch64")]
        unsafe {
            core::arch::asm!("clrex", options(nostack, preserves_flags));
        }
    }
    fn cpu_slice(&mut self) -> CpuSlice<'_, Self>
    where
        Self: Sized,
    {
        self.begin_cpu();
        CpuSlice::Direct(self)
    }
    /// Bounded NUL-terminated guest bytes, read once per page fragment.
    fn read_c_string(&self, address: u64, limit: usize) -> Result<Vec<u8>, MemoryError>
    where
        Self: Sized,
    {
        c_string(self, self.user_pointer(address), limit)
    }
    fn read(&self, address: u64, out: &mut [u8]) -> Result<(), MemoryError>;
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), MemoryError>;
    fn check(&self, address: u64, len: usize, access: Access) -> Result<(), MemoryError>;
    fn check_translation(&self, address: u64) -> Result<(), MemoryError>;
    /// Guest IC maintenance publishes code written through a different alias.
    fn invalidate_instruction_cache(&mut self) {}
    fn fetch_u32(&self, address: u64) -> Result<u32, MemoryError>;
    /// Fetch a bounded prefix of instruction words from the reached code page.
    /// Providers may return more than one word only when the additional bytes
    /// cannot cause an earlier fault or observable provider operation. All words
    /// share the reached page's execute permission and instruction identity;
    /// callers must still execute each decoded instruction at its original PC.
    /// Unknown providers fetch exactly one word, preserving their side effects.
    fn fetch_instruction_words(
        &self,
        address: u64,
        words: &mut [u32],
    ) -> Result<usize, MemoryError> {
        if words.is_empty() {
            return Ok(0);
        }
        words[0] = self.fetch_u32(address)?;
        Ok(1)
    }

    /// Compare an already-derived contiguous instruction span at a cold cache
    /// boundary. This is a byte check, not an immutable/shared decode identity.
    /// Unknown providers retain their scalar fetch effects and first mismatch.
    fn instruction_words_equal(&self, address: u64, words: &[u32]) -> Result<bool, MemoryError> {
        for (i, &word) in words.iter().enumerate() {
            if self.fetch_u32(address.wrapping_add(i as u64 * 4))? != word {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Optional physical full-page code identity for immutable decoded metadata.
    /// Equal keys name identical 4KiB instruction bytes, independent of virtual
    /// address/mm. Opt in only for read-only executable normalized pages where
    /// fetch_instruction_words can return the whole page without extra faults or
    /// provider effects. All original code-write epochs/revisions still apply.
    /// Mutable allocations must also distinguish intervening writable epochs
    /// whose ordinary stores may omit the executable byte-version counter.
    fn instruction_sharing_identity(&self, _address: u64) -> Option<(u64, u64, u64)> {
        None
    }
    /// Resolve both halves of a code proof together. The slot is an optional
    /// lookup hint, never evidence of ownership, content or permissions.
    /// Providers without stable slots retain the original pair of queries.
    fn instruction_proof(
        &self,
        address: u64,
        _slot: &mut Option<usize>,
    ) -> Option<InstructionProof> {
        self.instruction_page_identity(address)
            .ok()
            .zip(self.instruction_sharing_identity(address))
    }
    fn instruction_identity(&self) -> (u64, u64, u64);
    fn instruction_page_identity(&self, address: u64) -> Result<(u64, u64, u64), MemoryError>;
    /// Optional unchanged-page observation at a native checkpoint, after CPU
    /// write exports retire. Every writer of an admitted page must be reflected
    /// in its token. Shared/coalesced or hardware providers decline by default;
    /// callers must keep the ordinary access/permission checks and byte path.
    fn data_page_identity(&mut self, _address: u64) -> Option<(u64, u64, u64)> {
        None
    }
    /// Immutable shared-backing identity for futexes. Ordinary anonymous/private
    /// memory falls back to the caller's VM + virtual address, without a fence.
    fn shared_futex_key(&self, _address: u64) -> Result<Option<(u64, u64, u64)>, MemoryError> {
        Ok(None)
    }
    fn read_array<const N: usize>(&self, address: u64) -> Result<[u8; N], MemoryError> {
        let mut bytes = [0; N];
        self.read(address, &mut bytes)?;
        Ok(bytes)
    }
    fn write_array<const N: usize>(
        &mut self,
        address: u64,
        bytes: [u8; N],
    ) -> Result<(), MemoryError> {
        self.write(address, &bytes)
    }
    /// Checked page-fragment borrow for an external/native consumer. The
    /// callback is synchronous and cannot retain guest pointers or page guards.
    /// Implementations without resident borrowing use bounded staging.
    fn cpu_read_chunk<T>(
        &self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        if len > (crate::PAGE_SIZE - address % crate::PAGE_SIZE) as usize {
            return Err(MemoryError::InvalidRange);
        }
        let mut bytes = vec![0; len];
        self.read(address, &mut bytes)?;
        Ok((operation(&bytes), false))
    }
    fn cpu_write_chunk<T>(
        &mut self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        if len > (crate::PAGE_SIZE - address % crate::PAGE_SIZE) as usize {
            return Err(MemoryError::InvalidRange);
        }
        self.check(address, len, Access::Write)?;
        let mut bytes = vec![0; len];
        self.read(address, &mut bytes)?;
        let result = operation(&mut bytes);
        self.write(address, &bytes)?;
        Ok((result, false))
    }
    /// Full-overwrite fragment: prior contents are unspecified. Unlike the
    /// read/modify/write borrow, a staging-only embedding needs no guest read
    /// permission. Production Memory/View reuse their existing write borrow.
    fn cpu_store_chunk<T>(
        &mut self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        if len > (crate::PAGE_SIZE - address % crate::PAGE_SIZE) as usize {
            return Err(MemoryError::InvalidRange);
        }
        let mut bytes = vec![0; len];
        let result = operation(&mut bytes);
        self.write(address, &bytes)?;
        Ok((result, false))
    }
    fn read_u64(&self, address: u64) -> Result<u64, MemoryError> {
        Ok(u64::from_le_bytes(self.read_array(address)?))
    }
    /// Pure typed operations may retry a hardware LL/SC transaction. Opaque
    /// callbacks remain once-only and are never speculatively replayed.
    fn atomic_op(
        &mut self,
        address: u64,
        len: usize,
        operation: crate::AtomicOp,
    ) -> Result<u128, MemoryError> {
        if !matches!(len, 1 | 2 | 4 | 8 | 16) {
            return Err(MemoryError::InvalidRange);
        }
        if !address.is_multiple_of(len as u64) {
            return Err(MemoryError::Alignment(address));
        }
        self.atomic_update(address, len, |bytes| {
            let mut value = [0; 16];
            value[..len].copy_from_slice(bytes);
            let old = u128::from_le_bytes(value);
            let (new, written) = operation.apply(old, len);
            if written {
                bytes.copy_from_slice(&new.to_le_bytes()[..len]);
            }
            (old, written)
        })
    }
    fn raw_concurrent(&self, _address: u64) -> bool {
        false
    }
    /// A single-copy read/modify/write, including 128-bit paired atomics.
    /// The callback reports whether a write actually happened (CAS may fail).
    fn atomic_update<T>(
        &mut self,
        address: u64,
        len: usize,
        update: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<T, MemoryError>;
    fn exclusive_read(&mut self, address: u64, out: &mut [u8]) -> Result<u128, MemoryError>;
    fn exclusive_write(
        &mut self,
        address: u64,
        bytes: &[u8],
        token: Option<u128>,
    ) -> Result<bool, MemoryError>;
    /// The local coordinator is quiescent; parallel views implement host fences.
    fn fence(&self, _order: Ordering) {}
}

impl Memory {
    #[cfg(any(feature = "software-execution", test))]
    fn export_software_page<const PUBLISH: bool>(
        &mut self,
        address: u64,
        write: bool,
    ) -> Option<InterpreterPage> {
        if self.owner.shared().is_some() || self.userfaults_active() {
            return None;
        }
        let base = address & 0x00ff_ffff_ffff_f000;
        let entry = self.translation(base)?;
        let page = self.translated_page(entry);
        if page.backing.is_some()
            || page.bytes.shared().is_some()
            || (write
                && (!page.permissions.write
                    || page.permissions.execute
                    || !page.charge.write_ready()
                    || alloc::sync::Arc::strong_count(&page.bytes) != 1))
            || (!write && !page.permissions.read)
        {
            return None;
        }
        if !write {
            page.charge.read_anonymous().ok()?;
        }
        let pointer = match &*page.bytes {
            crate::mmu::PageBytes::Zero if !write => INTERPRETER_ZERO.as_ptr().cast_mut(),
            crate::mmu::PageBytes::Heap(bytes) => bytes.as_ptr().cast_mut(),
            crate::mmu::PageBytes::Mapped { owner, offset, .. } => {
                owner.kernel.as_ptr().wrapping_add(*offset)
            }
            _ => return None,
        };
        let readable = page.permissions.read;
        // Interpreter stores already published their revision. A native span
        // can be admitted before its first store, so that policy publishes once
        // at admission using this same resolved page (no repeated translation).
        if PUBLISH && write {
            let page = self.translated_page_mut(entry);
            page.data_revision = page.data_revision.wrapping_add(1);
            self.owner.revision = self.owner.revision.wrapping_add(1);
            #[cfg(any(feature = "software-execution", test))]
            self.note_parallel_write(entry.frame);
        }
        Some(InterpreterPage {
            base,
            read: if readable {
                pointer.cast_const()
            } else {
                core::ptr::null()
            },
            write: if write {
                pointer
            } else {
                core::ptr::null_mut()
            },
            stable: false,
            writer: PageWriter::NONE,
        })
    }

    #[cfg(feature = "native-code")]
    fn export_native_page(
        &mut self,
        address: u64,
        write: bool,
        exclusive: bool,
    ) -> Option<crate::NativePage> {
        if !self.cpu_native_available() {
            return None;
        }
        let base = (address & 0x00ff_ffff_ffff_ffff) & !(PAGE_SIZE - 1);
        let entry = self.translation(base)?;
        let page = self.translated_page(entry);
        // No fork owner, concurrent/native borrower, provider, executable store,
        // unpaid zero page, userfault or software-only 16K permission group.
        if entry.cpu == 0
            || page.backing.is_some()
            || (page.permissions.execute && (write || exclusive))
            || !page.charge.write_ready()
            || alloc::sync::Arc::strong_count(&page.bytes) != 1
            || page
                .bytes
                .shared()
                .is_some_and(|bytes| !exclusive || alloc::sync::Arc::strong_count(bytes) != 1)
            || exclusive && !(page.permissions.read && page.permissions.write)
        {
            return None;
        }
        let read = if page.permissions.read { entry.cpu } else { 0 };
        let writable = write && page.permissions.write;
        if writable {
            if let Some(storage) = page.bytes.shared() {
                // Unique serial owner: publish the same 16-byte reservation
                // domain before the raw window; no region guard spans it.
                let mut guard = storage.request(0, PAGE_SIZE as usize, 0).ok()?;
                storage.changed(&mut guard, 0, PAGE_SIZE as usize);
            }
            let page = self.translated_page_mut(entry);
            page.data_revision = page.data_revision.wrapping_add(1);
            self.owner.revision = self.owner.revision.wrapping_add(1);
            #[cfg(any(feature = "software-execution", test))]
            self.note_parallel_write(entry.frame);
        }
        Some(crate::NativePage {
            writer: if writable {
                self.translated_page(entry)
                    .bytes
                    .shared()
                    .map_or(PageWriter::NONE, |b| b.writer())
            } else {
                PageWriter::NONE
            },
            base,
            read,
            write: if writable { entry.cpu } else { 0 },
        })
    }
    pub(crate) fn with_exclusive_read<T>(
        &mut self,
        a: u64,
        len: usize,
        acquire: bool,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, u128, bool), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared
                .borrow_mut()
                .with_exclusive_read(a, len, acquire, operation);
        }
        let a = a & 0x00ffffffffffffff;
        self.check(a, len, Access::Read)?;
        self.materialize_descriptors(a, len);
        let page = self.page_for_access(a, len, Access::Read)?;
        if page
            .backing
            .as_ref()
            .is_none_or(|b| !b.shared && (b.private_copy || page.permissions.write))
            && (page.bytes.shared().is_none() || alloc::sync::Arc::strong_count(&page.bytes) > 1)
        {
            // Give serial LL/SC the same 16-byte reservation domain as workers.
            // A global memory revision makes a compiler's unrelated stack spill
            // between LDAXR/STLXR fail every retry. Only atomic pages are promoted;
            // non-atomic pages acquire no new monitor bookkeeping.
            let base = a & !(crate::PAGE_SIZE - 1);
            let frame = self.frame(base).expect("checked exclusive page");
            let page = self.owner.frames[frame].as_mut().unwrap();
            // Private file reads may borrow the page cache; an exclusive store
            // must instead reserve private COW bytes, never the file's bytes.
            page.detach_private()?;
            let old = core::mem::replace(
                &mut page.bytes,
                alloc::sync::Arc::new(crate::mmu::PageBytes::Zero),
            );
            #[cfg_attr(not(any(feature = "software-execution", test)), allow(unused_mut))]
            let mut owned = alloc::sync::Arc::try_unwrap(old).unwrap_or_else(|old| {
                if page.charge.retains_contents() {
                    (*old).clone()
                } else {
                    crate::mmu::PageBytes::Zero
                }
            });
            #[cfg(any(feature = "software-execution", test))]
            if owned.is_zero() {
                if let Some(bytes) = self.owner.mmu.as_ref().and_then(|mmu| mmu.page(base)) {
                    owned = alloc::sync::Arc::try_unwrap(bytes)
                        .unwrap_or_else(|_| unreachable!("fresh MMU page"));
                }
            }
            let storage = crate::SharedPage::from_owned(owned);
            self.owner.frames[frame].as_mut().unwrap().bytes =
                alloc::sync::Arc::new(crate::mmu::PageBytes::Concurrent(storage));
            if self.owner.projected() || self.owner.mm.tracking_mappings() {
                self.owner.edits.explicit.insert(base);
            }
            self.owner.revision = self.owner.revision.wrapping_add(1);
            self.invalidate_translations();
        }
        let page = self.page_for_access(a, len, Access::Read)?;
        if let Some(storage) = page.shared_storage() {
            let offset = (a % crate::PAGE_SIZE) as usize;
            let guard = storage.request(offset, len, a)?;
            let value = operation(guard.read(offset, len));
            return Ok((
                value,
                (storage.identity as u128) << 64 | guard.reservation(offset / 16) as u128,
                true,
            ));
        }
        let (value, direct) = self.with_read_chunk(a, len, operation)?;
        if !direct && acquire {
            self.fence(Ordering::Acquire);
        }
        Ok((value, self.revision() as u128, direct))
    }
    pub(crate) fn with_exclusive_write(
        &mut self,
        a: u64,
        len: usize,
        token: Option<u128>,
        release: bool,
        operation: impl FnOnce(&mut [u8]) -> bool,
    ) -> Result<(bool, bool), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared
                .borrow_mut()
                .with_exclusive_write(a, len, token, release, operation);
        }
        let a = a & 0x00ffffffffffffff;
        if token.is_none() {
            return Ok((false, true));
        }
        self.check(a, len, Access::Write)?;
        self.prepare_kernel_write(a, len)?;
        let page = self.page_for_access(a, len, Access::Write)?;
        if let Some(storage) = page.shared_write_storage() {
            let offset = (a % crate::PAGE_SIZE) as usize;
            let backing = page
                .backing
                .as_ref()
                .filter(|b| b.shared)
                .map(|b| b.object.clone());
            let mut guard = storage.request(offset, len, a)?;
            if token
                != Some((storage.identity as u128) << 64 | guard.reservation(offset / 16) as u128)
            {
                return Ok((false, true));
            }
            if !operation(guard.write(offset, len)) {
                return Ok((false, true));
            }
            storage.changed(&mut guard, offset, len);
            drop(guard);
            if let Some(backing) = backing {
                backing.publish_write(offset, len)?;
            }
            let frame = self
                .frame(a & !(crate::PAGE_SIZE - 1))
                .expect("checked exclusive");
            self.mark_native_write(frame);
            return Ok((true, true));
        }
        if token != Some(self.revision() as u128) {
            return Ok((false, false));
        }
        let mut small = [0; 16];
        let mut large = Vec::new();
        let bytes = if len <= small.len() {
            &mut small[..len]
        } else {
            large
                .try_reserve_exact(len)
                .map_err(|_| MemoryError::Limit)?;
            large.resize(len, 0);
            &mut large[..]
        };
        if !operation(bytes) {
            return Ok((false, false));
        }
        if release {
            self.fence(Ordering::Release);
        }
        self.write(a, bytes)?;
        Ok((true, false))
    }
}

impl CpuMemory for Memory {
    fn guest_va_limit(&self) -> u64 {
        self.va_limit()
    }
    #[cfg(any(feature = "software-execution", test))]
    fn interpreter_available(&self) -> bool {
        self.owner.shared().is_none() && !self.userfaults_active()
    }

    #[cfg(any(feature = "software-execution", test))]
    unsafe fn interpreter_page(&mut self, address: u64, write: bool) -> Option<InterpreterPage> {
        self.export_software_page::<false>(address, write)
    }

    #[cfg(feature = "native-code")]
    fn cpu_exclusive_read<T>(
        &mut self,
        address: u64,
        len: usize,
        acquire: bool,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, u128, bool), MemoryError> {
        let ((value, aligned), token, direct) =
            self.with_exclusive_read(address, len, acquire, |bytes| {
                crate::native_exclusive::read(bytes, acquire, operation)
            })?;
        Ok((value, token, direct && aligned))
    }
    #[cfg(feature = "native-code")]
    fn cpu_exclusive_write(
        &mut self,
        address: u64,
        len: usize,
        token: Option<u128>,
        release: bool,
        operation: impl FnOnce(&mut [u8]) -> bool,
    ) -> Result<(bool, bool), MemoryError> {
        let mut aligned = true;
        let (written, direct) =
            self.with_exclusive_write(address, len, token, release, |bytes| {
                let (result, is_aligned) =
                    crate::native_exclusive::write(bytes, release, operation);
                aligned = is_aligned;
                result
            })?;
        Ok((written, direct && aligned))
    }

    #[cfg(feature = "native-code")]
    fn cpu_atomic_chunk<T>(
        &mut self,
        address: u64,
        len: usize,
        release: bool,
        acquire: bool,
        operation: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<(T, bool), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared
                .borrow_mut()
                .cpu_atomic_chunk(address, len, release, acquire, operation);
        }
        let address = address & 0x00ff_ffff_ffff_ffff;
        let page = self.page_for_access(address, len, Access::Write)?;
        self.check(address, len, Access::Read)?;
        if page.shared_write_storage().is_some() {
            // Existing region transaction and conditional publication, on real
            // storage. The instruction itself supplies the required ordering.
            return self.atomic_update(address, len, |bytes| {
                let (value, written) = operation(bytes);
                ((value, true), written)
            });
        }
        if page.backing.as_ref().is_none_or(|b| !b.shared) {
            // Quiescent Memory owns ordinary RAM/COW. Write intent prepares
            // COW/permissions and existing metadata before native execution,
            // including a failed CAS (architecturally allowed monitor loss).
            return self.with_write_chunk(address, len, |bytes| operation(bytes).0);
        }
        atomic_transport(self, address, len, release, acquire, operation)
    }
    #[cfg(feature = "native-code")]
    fn cpu_hardware_ordering(&self) -> bool {
        true
    }
    #[cfg(feature = "native-code")]
    fn cpu_acquire_chunk<T>(
        &self,
        a: u64,
        n: usize,
        f: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        self.with_acquire_chunk(a, n, f)
    }
    #[cfg(feature = "native-code")]
    fn cpu_release_chunk<T>(
        &mut self,
        a: u64,
        n: usize,
        f: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        self.with_release_chunk(a, n, f)
    }
    #[cfg(feature = "native-code")]
    fn cpu_native_available(&self) -> bool {
        self.owner.shared().is_none() && !self.async_faults_possible() && !self.userfaults_active()
    }
    #[cfg(feature = "native-code")]
    unsafe fn cpu_native_page(&mut self, address: u64, write: bool) -> Option<crate::NativePage> {
        self.export_native_page(address, write, false)
    }
    #[cfg(feature = "native-code")]
    unsafe fn cpu_direct_page(&mut self, address: u64, write: bool) -> Option<crate::DirectPage> {
        if !crate::acceleration::fast_paths() {
            return unsafe { self.cpu_native_page(address, write) }.map(Into::into);
        }
        self.export_software_page::<true>(address, write)
            .map(Into::into)
    }
    #[cfg(feature = "native-code")]
    unsafe fn cpu_direct_span(&mut self, address: u64, len: usize, write: bool) -> Option<usize> {
        unsafe { direct_span(self, address, len, !write, write) }
    }
    #[cfg(feature = "native-code")]
    unsafe fn cpu_direct_read_write_span(&mut self, address: u64, len: usize) -> Option<usize> {
        unsafe { direct_span(self, address, len, true, true) }
    }

    #[cfg(feature = "native-code")]
    unsafe fn cpu_native_span(&mut self, address: u64, len: usize, write: bool) -> Option<usize> {
        unsafe { native_span(self, address, len, !write, write) }
    }
    #[cfg(feature = "native-code")]
    unsafe fn cpu_native_read_write_span(&mut self, address: u64, len: usize) -> Option<usize> {
        unsafe { native_span(self, address, len, true, true) }
    }
    #[cfg(feature = "native-code")]
    unsafe fn cpu_exclusive_page(&mut self, address: u64, len: usize) -> Option<crate::DirectPage> {
        // The existing guest alignment contract is admitted once for both
        // instructions. Some hosts accept misaligned exclusives in hardware.
        if !address.is_multiple_of(len as u64) {
            return None;
        }
        if let Some(shared) = self.owner.shared() {
            return unsafe { shared.borrow_mut().cpu_exclusive_page(address, len) };
        }
        self.export_native_page(address, true, true).map(Into::into)
    }
    #[inline]
    fn userfaults_active(&self) -> bool {
        self.owner.shared().map_or_else(
            || self.owner.mm.userfaults_active(),
            |shared| shared.borrow().userfaults_active(),
        )
    }
    fn mapped_at_or_after(&self, address: u64) -> bool {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().mapped_at_or_after(address);
        }
        let address = address & 0x00ff_ffff_ffff_ffff;
        self.owner
            .mm
            .region_layout
            .read()
            .index
            .bounds()
            .is_some_and(|(_, end)| address < end)
    }
    fn async_faults_possible(&self) -> bool {
        if let Some(root) = self.owner.shared() {
            return root.borrow().async_faults_possible();
        }
        self.owner.mm.async_faults_possible()
    }
    fn numa_mode_at(&self, address: u64) -> u32 {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().numa_mode_at(address);
        }
        self.owner.mm.numa_mode_at(address)
    }
    fn mapping_owner(&mut self) -> Option<&mut Memory> {
        Some(self)
    }
    fn advise_fork(
        &mut self,
        address: u64,
        len: u64,
        advice: u32,
    ) -> Option<Result<(), MemoryError>> {
        Some(Memory::advise_fork(self, address, len, advice))
    }
    fn range_locked(&self, address: u64, length: u64) -> bool {
        self.locked_bytes_in(address, length) != 0
    }
    fn prepare_sync(
        &self,
        address: u64,
        len: u64,
    ) -> Option<Result<crate::SyncRange, MemoryError>> {
        Some(Memory::prepare_sync(self, address, len))
    }
    fn validate_mapped(&self, address: u64, len: u64) -> Option<Result<(), MemoryError>> {
        Some(Memory::validate_mapped(self, address, len))
    }
    fn resident(&self, address: u64, len: u64) -> Option<Result<Vec<u8>, MemoryError>> {
        Some(Memory::resident(self, address, len))
    }
    fn proc_address_space(&self) -> Option<u64> {
        self.owner.shared().map_or_else(
            || Some(self.owner.mm.identity),
            |m| m.borrow().proc_address_space(),
        )
    }
    fn proc_read_chunk(&self, address: u64, out: &mut [u8]) -> Option<Result<(), MemoryError>> {
        Some(self.read_proc_chunk(address, out))
    }
    fn pin_buffer_rw(
        &mut self,
        address: u64,
        length: usize,
    ) -> Option<Result<crate::PinnedBuffer, MemoryError>> {
        Some(Memory::pin_rw(self, address, length))
    }

    fn can_import_mapping(&self) -> bool {
        true
    }
    fn import_mapping(
        &mut self,
        address: u64,
        len: u64,
        mapping: crate::SharedMapping,
    ) -> Result<(), MemoryError> {
        self.import_mapping(address, len, mapping)
    }
    fn shared_futex_key(&self, address: u64) -> Result<Option<(u64, u64, u64)>, MemoryError> {
        Memory::shared_futex_key(self, address)
    }
    fn cpu_read_chunk<T>(
        &self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        self.with_read_chunk(address, len, operation)
    }
    fn cpu_write_chunk<T>(
        &mut self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        self.with_write_chunk(address, len, operation)
    }
    fn cpu_store_chunk<T>(
        &mut self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        self.with_store_chunk(address, len, operation)
    }
    #[inline]
    fn cpu_slice(&mut self) -> CpuSlice<'_, Self> {
        if self
            .owner
            .shared()
            .is_some_and(|m| m.borrow().owner.cpu_borrow_safe)
        {
            CpuSlice::Shared(self.owner.shared().expect("shared space").borrow_mut())
        } else {
            CpuSlice::Direct(self)
        }
    }
    #[inline]
    fn read_c_string(&self, address: u64, limit: usize) -> Result<Vec<u8>, MemoryError> {
        Memory::read_c_string(self, address, limit)
    }
    #[inline]
    fn read(&self, a: u64, b: &mut [u8]) -> Result<(), MemoryError> {
        Memory::read(self, a, b)
    }
    #[inline]
    fn write(&mut self, a: u64, b: &[u8]) -> Result<(), MemoryError> {
        Memory::write(self, a, b)
    }
    #[inline]
    fn check(&self, a: u64, n: usize, x: Access) -> Result<(), MemoryError> {
        Memory::check(self, a, n, x)
    }
    #[inline]
    fn check_translation(&self, a: u64) -> Result<(), MemoryError> {
        Memory::check_translation(self, a)
    }
    #[inline]
    fn invalidate_instruction_cache(&mut self) {
        Memory::invalidate_instruction_cache(self);
    }
    fn fetch_u32(&self, a: u64) -> Result<u32, MemoryError> {
        Memory::fetch_u32(self, a)
    }
    fn fetch_instruction_words(
        &self,
        address: u64,
        words: &mut [u32],
    ) -> Result<usize, MemoryError> {
        Memory::fetch_instruction_words(self, address, words)
    }
    #[inline]
    fn instruction_identity(&self) -> (u64, u64, u64) {
        Memory::instruction_identity(self)
    }
    fn instruction_epochs(&self) -> Option<InstructionEpochs<'_>> {
        if self.owner.shared().is_some() {
            return None;
        }
        Some(InstructionEpochs([
            #[cfg(not(any(feature = "software-execution", test)))]
            None,
            #[cfg(any(feature = "software-execution", test))]
            self.owner
                .software_cache
                .as_ref()
                .and_then(|cache| cache.instruction_epoch()),
            self.owner.has_backings.then(crate::backing::revision_epoch),
            self.owner
                .has_external_code
                .then(crate::backing::external_epoch),
            Some(&self.owner.mm.file_code_epoch),
        ]))
    }

    #[inline]
    fn instruction_page_identity(&self, a: u64) -> Result<(u64, u64, u64), MemoryError> {
        Memory::instruction_page_identity(self, a)
    }
    fn data_page_identity(&mut self, address: u64) -> Option<(u64, u64, u64)> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().data_page_identity(address);
        }
        if self.userfaults_active() {
            return None;
        }
        let entry = self.translation(address & 0x00ff_ffff_ffff_f000)?;
        let page = self.translated_page(entry);
        if !page.permissions.read || page.backing.is_some() {
            return None;
        }
        if page.bytes.shared().is_none() {
            // Promote one uniquely owned allocation, preserving its bytes and
            // charge. Fork-shared serial allocations decline until normal COW.
            if alloc::sync::Arc::strong_count(&page.bytes) != 1 {
                return None;
            }
            let page = self.translated_page_mut(entry);
            let old = core::mem::replace(
                &mut page.bytes,
                alloc::sync::Arc::new(crate::mmu::PageBytes::Zero),
            );
            let owned = match alloc::sync::Arc::try_unwrap(old) {
                Ok(owned) => owned,
                Err(old) => {
                    page.bytes = old;
                    return None;
                }
            };
            page.bytes = alloc::sync::Arc::new(crate::mmu::PageBytes::Concurrent(
                crate::SharedPage::from_owned(owned),
            ));
        }
        self.translated_page(entry).bytes.shared()?.data_token()
    }
    #[inline]
    fn read_array<const N: usize>(&self, a: u64) -> Result<[u8; N], MemoryError> {
        Memory::read_array(self, a)
    }
    #[inline]
    fn write_array<const N: usize>(&mut self, a: u64, b: [u8; N]) -> Result<(), MemoryError> {
        Memory::write_array(self, a, b)
    }
    fn atomic_op(
        &mut self,
        address: u64,
        len: usize,
        operation: crate::AtomicOp,
    ) -> Result<u128, MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().atomic_op(address, len, operation);
        }
        if !matches!(len, 1 | 2 | 4 | 8 | 16) {
            return Err(MemoryError::InvalidRange);
        }
        if !address.is_multiple_of(len as u64) {
            return Err(MemoryError::Alignment(address));
        }
        self.atomic_update(address, len, |bytes| {
            let mut value = [0; 16];
            value[..len].copy_from_slice(bytes);
            let old = u128::from_le_bytes(value);
            let (new, written) = operation.apply(old, len);
            if written {
                bytes.copy_from_slice(&new.to_le_bytes()[..len]);
            }
            (old, written)
        })
    }
    fn atomic_update<T>(
        &mut self,
        a: u64,
        n: usize,
        f: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<T, MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().atomic_update(a, n, f);
        }
        let a = a & 0x00ffffffffffffff;
        self.check(a, n, Access::Write)?;
        self.check(a, n, Access::Read)?;
        if n == 0 || n > 16 {
            return Err(MemoryError::InvalidRange);
        }
        self.prepare_kernel_write(a, n)?;
        let page = self.page_for_access(a, n, Access::Write)?;
        if let Some(storage) = page.shared_write_storage() {
            let offset = (a % crate::PAGE_SIZE) as usize;
            let backing = page
                .backing
                .as_ref()
                .filter(|b| b.shared)
                .map(|b| b.object.clone());
            let mut guard = storage.request(offset, n, a)?;
            let (value, write) = f(guard.write(offset, n));
            if write {
                storage.changed(&mut guard, offset, n);
                drop(guard);
                if let Some(backing) = backing {
                    backing.publish_write(offset, n)?;
                }
                let frame = self
                    .frame(a & !(crate::PAGE_SIZE - 1))
                    .expect("checked atomic");
                self.mark_native_write(frame);
            }
            return Ok(value);
        }
        let mut bytes = [0; 16];
        if n > bytes.len() {
            return Err(MemoryError::InvalidRange);
        }
        self.read(a, &mut bytes[..n])?;
        let (result, write) = f(&mut bytes[..n]);
        if write {
            self.write(a, &bytes[..n])?;
        }
        Ok(result)
    }
    fn exclusive_read(&mut self, a: u64, b: &mut [u8]) -> Result<u128, MemoryError> {
        self.with_exclusive_read(a, b.len(), false, |bytes| b.copy_from_slice(bytes))
            .map(|(_, token, _)| token)
    }
    fn exclusive_write(
        &mut self,
        a: u64,
        b: &[u8],
        token: Option<u128>,
    ) -> Result<bool, MemoryError> {
        self.with_exclusive_write(a, b.len(), token, false, |bytes| {
            bytes.copy_from_slice(b);
            true
        })
        .map(|(written, _)| written)
    }
    fn fence(&self, order: Ordering) {
        core::sync::atomic::fence(order);
    }
}

/// Shared string scan; callers apply guest address tagging once.
pub(crate) fn c_string(
    memory: &impl CpuMemory,
    address: u64,
    limit: usize,
) -> Result<Vec<u8>, MemoryError> {
    let mut bytes = Vec::new();
    while bytes.len() < limit {
        let current = address
            .checked_add(bytes.len() as u64)
            .ok_or(MemoryError::InvalidRange)?;
        let offset = (current & (PAGE_SIZE - 1)) as usize;
        let length = (limit - bytes.len()).min(PAGE_SIZE as usize - offset);
        // Borrow resident bytes directly. Live backings retain the scoped
        // snapshot and EOF checks; only the returned owned string allocates.
        let (terminated, _) = memory.cpu_read_chunk(current, length, |part| {
            let end = part.iter().position(|&byte| byte == 0);
            bytes.extend_from_slice(&part[..end.unwrap_or(part.len())]);
            end.is_some()
        })?;
        if terminated {
            return Ok(bytes);
        }
    }
    Err(MemoryError::Limit)
}

/// The output is initialized host-owned storage, never a guest byte loan.
pub(crate) fn instruction_bytes(words: &mut [u32]) -> &mut [u8] {
    // SAFETY: u32 accepts every bit pattern; the exclusive output slice supplies
    // the complete allocation and no reference to its words is used concurrently.
    unsafe {
        core::slice::from_raw_parts_mut(words.as_mut_ptr().cast(), core::mem::size_of_val(words))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PageBacking, Permissions, PAGE_SIZE};
    use alloc::sync::{Arc, Weak};
    #[test]
    fn known_instruction_comparison_preserves_cross_page_execute_faults_and_first_mismatch() {
        let mut memory = Memory::default();
        memory.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        memory
            .write_array(0x1ffc, 0xd503201fu32.to_le_bytes())
            .unwrap();
        memory
            .write_array(0x2000, 0xd4000001u32.to_le_bytes())
            .unwrap();
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        memory.protect(0x2000, PAGE_SIZE, Permissions::R).unwrap();
        let mut registry = crate::parallel::Registry::default();
        {
            let view = memory.parallel_view(&mut registry).unwrap();
            assert!(view.instruction_words_equal(3, &[]).unwrap());
            assert!(matches!(
                view.instruction_words_equal(0x1ffd, &[0]),
                Err(MemoryError::Alignment(0x1ffd))
            ));
            assert!(!view
                .instruction_words_equal(0x1ffc, &[0, 0xd4000001])
                .unwrap());
            assert!(matches!(
                view.instruction_words_equal(0x1ffc, &[0xd503201f, 0xd4000001]),
                Err(MemoryError::Permission {
                    address: 0x2000,
                    access: Access::Execute
                })
            ));
        }
        memory.publish_joined().unwrap();
        memory.protect(0x2000, PAGE_SIZE, Permissions::RX).unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert!(view
            .instruction_words_equal(0x1ffc, &[0xd503201f, 0xd4000001])
            .unwrap());
    }
    #[test]
    fn instruction_comparison_checks_short_long_and_mixed_runs_to_their_last_word() {
        let mut memory = Memory::default();
        memory.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        let mut words: [u32; 2048] = core::array::from_fn(|i| 0x1234_5678 + i as u32);
        for (i, word) in words.iter().enumerate() {
            memory
                .write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        memory
            .protect(0x1000, 2 * PAGE_SIZE, Permissions::RX)
            .unwrap();
        let mut registry = crate::parallel::Registry::default();
        let view = memory.parallel_view(&mut registry).unwrap();
        for (start, n) in [
            (0, 1),
            (3, 63),
            (55, 64),
            (4, 65),
            (0, 1024),
            (1023, 1025),
            (0, 1026),
            (958, 193),
        ] {
            let address = 0x1000 + 4 * start as u64;
            let span = &mut words[start..start + n];
            assert!(view.instruction_words_equal(address, span).unwrap());
            span[n - 1] ^= 0x100;
            assert!(!view.instruction_words_equal(address, span).unwrap());
            span[n - 1] ^= 0x100;
        }
    }
    #[test]
    fn instruction_prefixes_keep_page_execute_and_writable_boundaries() {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        for n in 0..1024u32 {
            memory
                .write_array(0x1000 + n as u64 * 4, n.to_le_bytes())
                .unwrap();
        }
        let mut words = [u32::MAX; 16];
        assert!(matches!(
            memory.fetch_instruction_words(0x1000, &mut words),
            Err(MemoryError::Permission { .. })
        ));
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
        assert_eq!(
            memory.fetch_instruction_words(0x1004, &mut words).unwrap(),
            16
        );
        assert_eq!(words, core::array::from_fn(|i| i as u32 + 1));
        assert_eq!(
            memory.fetch_instruction_words(0x1ffc, &mut words).unwrap(),
            1
        );
        assert_eq!(words[0], 1023);
        assert!(matches!(
            memory.fetch_instruction_words(0x1001, &mut words),
            Err(MemoryError::Alignment(0x1001))
        ));
        let view = memory.parallel_view(&mut Default::default()).unwrap();
        assert_eq!(
            view.fetch_instruction_words(0x1004, &mut words).unwrap(),
            16
        );
        assert_eq!(words, core::array::from_fn(|i| i as u32 + 1));
        assert_eq!(view.fetch_instruction_words(0x1ffc, &mut words).unwrap(), 1);
        assert!(matches!(
            view.fetch_instruction_words(0x2000, &mut words),
            Err(MemoryError::Unmapped(0x2000))
        ));
        drop(view);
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
        assert_eq!(
            memory.fetch_instruction_words(0x1000, &mut words).unwrap(),
            1
        );
        let view = memory.parallel_view(&mut Default::default()).unwrap();
        assert_eq!(view.fetch_instruction_words(0x1000, &mut words).unwrap(), 1);
    }
    #[test]
    fn instruction_prefixes_do_not_expand_live_backing_callbacks() {
        use core::sync::atomic::AtomicUsize;
        struct Source(AtomicUsize);
        impl PageBacking for Source {
            fn parallel_key(&self) -> Option<(u64, u64)> {
                Some((0xdec0de, 0))
            }
            fn cpu_borrow_safe(&self) -> bool {
                true
            }
            fn check(&self, _: u64) -> Result<(), MemoryError> {
                Ok(())
            }
            fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
                self.0.store(out.len(), Ordering::Relaxed);
                for (n, byte) in out.iter_mut().enumerate() {
                    let at = offset + n;
                    *byte = ((at / 4) as u32).to_le_bytes()[at % 4];
                }
                Ok(())
            }
            fn write(&self, _: usize, _: &[u8]) -> Result<(), MemoryError> {
                Err(MemoryError::BackingIo(13))
            }
            fn sync(&self) -> Result<(), MemoryError> {
                Ok(())
            }
            fn version(&self) -> u64 {
                0
            }
            fn writable(&self) -> bool {
                false
            }
            fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
                Err(MemoryError::InvalidRange)
            }
        }
        let source = Arc::new(Source(AtomicUsize::new(0)));
        let mut memory = Memory::default();
        memory
            .map_backed(0x1000, vec![source.clone()], false, Permissions::RX, false)
            .unwrap();
        let mut words = [u32::MAX; 16];
        assert_eq!(
            memory.fetch_instruction_words(0x1004, &mut words).unwrap(),
            1
        );
        assert_eq!(words[0], 1);
        assert_eq!(source.0.load(Ordering::Relaxed), 4);
        let view = memory.parallel_view(&mut Default::default()).unwrap();
        source.0.store(0, Ordering::Relaxed);
        assert_eq!(
            view.fetch_instruction_words(0x1004, &mut words).unwrap(),
            16
        );
        assert_eq!(words, core::array::from_fn(|i| i as u32 + 1));
        assert_eq!(
            source.0.load(Ordering::Relaxed),
            0,
            "the View already owns complete page storage"
        );
    }
    #[test]
    fn data_observation_separates_page_writes_replacement_and_shared_execution() {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE * 2, crate::Permissions::RW)
            .unwrap();
        m.write_array(0x1003, [1]).unwrap();
        let first = m.data_page_identity(0x1003).unwrap();
        assert_eq!(Some(first), m.data_page_identity(0x1fff));
        m.write_array(0x2000, [2]).unwrap();
        assert_eq!(Some(first), m.data_page_identity(0x1003));
        let first = m.data_page_identity(0x1003).unwrap();
        m.write_array(0x1003, [3]).unwrap();
        assert_ne!(Some(first), m.data_page_identity(0x1003));
        let before = m.data_page_identity(0x1003).unwrap();
        m.unmap(0x1000, PAGE_SIZE).unwrap();
        m.map(0x1000, PAGE_SIZE, crate::Permissions::RW).unwrap();
        m.write_array(0x1003, [4]).unwrap();
        assert_ne!(Some(before), m.data_page_identity(0x1003));
        m.protect(0x1000, PAGE_SIZE, crate::Permissions::NONE)
            .unwrap();
        assert!(m.data_page_identity(0x1003).is_none());
        m.protect(0x1000, PAGE_SIZE, crate::Permissions::RW)
            .unwrap();
        let mut view = m.parallel_view(&mut Default::default()).unwrap();
        let before = view.data_page_identity(0x1003).unwrap();
        view.write_array(0x1003, [5]).unwrap();
        assert_ne!(Some(before), view.data_page_identity(0x1003));
        drop(view);
        m.publish_joined().unwrap();
        assert_eq!(m.read_array::<1>(0x1003).unwrap(), [5]);
    }
    #[cfg(feature = "native-code")]
    #[test]
    fn page_token_rearms_without_consuming_commit_dirty_and_rejects_live_raw_writers() {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE * 2, Permissions::RW).unwrap();
        m.write_array(0x1000, [1u8; 8]).unwrap();
        let mut registry = crate::parallel::Registry::default();
        let mut first = m.parallel_view(&mut registry).unwrap();
        let mut second = m.parallel_view(&mut registry).unwrap();
        let old = first.data_page_identity(0x1000).unwrap();
        second.write_array(0x2000, [2u8]).unwrap();
        assert_eq!(Some(old), first.data_page_identity(0x1000));
        second.write_array(0x1000, [3u8]).unwrap();
        let next = first.data_page_identity(0x1000).unwrap();
        assert_ne!(old, next);
        assert_eq!(Some(next), first.data_page_identity(0x1000));
        let export = unsafe { second.cpu_native_shared_page(0x1000, true) }.unwrap();
        unsafe {
            export.writer.begin();
        }
        assert!(first.data_page_identity(0x1000).is_none());
        unsafe {
            crate::raw::write_array(export.write as *mut u8, [7u8; 8]);
            export.writer.end();
        }
        assert_ne!(Some(next), first.data_page_identity(0x1000));
        drop((first, second));
        m.publish_joined().unwrap();
        assert_eq!(m.read_array::<8>(0x1000).unwrap(), [7u8; 8]);
        assert_eq!(m.read_array::<1>(0x2000).unwrap(), [2]);
    }
    #[test]
    fn external_chunks_share_worker_reservations_permissions_and_dirty_publication() {
        let mut memory = Memory::default();
        memory.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        memory.write_array(0x1000, 7u64.to_le_bytes()).unwrap();
        memory.protect(0x2000, PAGE_SIZE, Permissions::R).unwrap();
        let mut view = memory.parallel_view(&mut Default::default()).unwrap();
        let mut old = [0; 8];
        let token = view.exclusive_read(0x1000, &mut old).unwrap();
        assert!(
            view.cpu_write_chunk(0x1000, 8, |b| b.copy_from_slice(&9u64.to_le_bytes()))
                .unwrap()
                .1
        );
        assert!(!view.exclusive_write(0x1000, &[3; 8], Some(token)).unwrap());
        assert_eq!(
            view.cpu_read_chunk(0x1000, 8, |b| b.to_vec()).unwrap(),
            (9u64.to_le_bytes().to_vec(), true)
        );
        assert!(view
            .cpu_write_chunk(0x2000, 1, |_| panic!("read-only callback"))
            .is_err());
        assert!(view
            .cpu_read_chunk(0x1fff, 2, |_| panic!("cross-page callback"))
            .is_err());
        drop(view);
        memory.publish_joined().unwrap();
        assert_eq!(memory.read_array::<8>(0x1000).unwrap(), 9u64.to_le_bytes());
    }

    #[test]
    fn serial_reservations_track_granules_aba_native_writes_and_fork_cow() {
        let base = 0x40000;
        let mut memory = Memory::default();
        memory.map(base, 65536, Permissions::RW).unwrap();
        memory.write_array(base, 1u64.to_le_bytes()).unwrap();
        let mut old = [0; 8];
        let token = memory.exclusive_read(base, &mut old).unwrap();
        memory.write_array(base + 16, [7; 8]).unwrap();
        assert!(memory
            .exclusive_write(base, &2u64.to_le_bytes(), Some(token))
            .unwrap());
        let token = memory.exclusive_read(base, &mut old).unwrap();
        memory.write_array(base + 8, [8; 8]).unwrap();
        memory.write_array(base + 8, [0; 8]).unwrap();
        assert!(!memory.exclusive_write(base, &[3; 8], Some(token)).unwrap());
        let token = memory.exclusive_read(base, &mut old).unwrap();
        memory.with_write_chunk(base, 8, |b| b.fill(5)).unwrap();
        assert!(!memory.exclusive_write(base, &[3; 8], Some(token)).unwrap());
        let mut child = memory.clone();
        let mut stored = false;
        for _ in 0..3 {
            let token = child.exclusive_read(base, &mut old).unwrap();
            stored = child.exclusive_write(base, &[9; 8], Some(token)).unwrap();
            if stored {
                break;
            }
        }
        assert!(stored);
        assert_eq!(child.read_array::<8>(base), Ok([9; 8]));
        assert_eq!(memory.read_array::<8>(base), Ok([5; 8]));
        let token = memory.exclusive_read(base, &mut old).unwrap();
        memory.unmap(base, PAGE_SIZE).unwrap();
        memory.map(base, PAGE_SIZE, Permissions::RW).unwrap();
        assert!(!memory.exclusive_write(base, &[3; 8], Some(token)).unwrap());
    }

    #[test]
    fn serial_exclusive_zero_load_preserves_demand_zero_accounting_and_cpu_alias() {
        let base = 0x40000;
        let mut memory = Memory::default();
        memory.map(base, 65536, Permissions::RW).unwrap();
        let mut old = [0; 8];
        let token = memory.exclusive_read(base, &mut old).unwrap();
        assert_eq!(old, [0; 8]);
        assert_eq!(memory.resident_bytes(), 0);
        assert!(memory.exclusive_write(base, &[7; 8], Some(token)).unwrap());
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
        assert_eq!(memory.read_array::<8>(base), Ok([7; 8]));
        memory.write_array(base, [9; 8]).unwrap();
        assert_eq!(memory.read_array::<8>(base), Ok([9; 8]));
    }

    #[test]
    fn trusted_backings_borrow_once_and_unknown_read_callbacks_can_reenter() {
        let mut memory = Memory::default();
        memory
            .map_shared_anonymous(0x1000, PAGE_SIZE, Permissions::RW, false)
            .unwrap();
        let mut peer = memory.share();
        {
            let mut slice = peer.cpu_slice();
            assert!(matches!(slice, CpuSlice::Shared(_)));
            slice.write(0x1000, &[7; 8]).unwrap();
            assert_eq!(slice.read_array::<8>(0x1000).unwrap(), [7; 8]);
        }
        // Slice scope is finished before any coordinator or native callback.
        memory.write(0x1000, &[8; 8]).unwrap();

        struct Reentrant {
            owner: Weak<crate::root::Root<Memory>>,
        }
        impl PageBacking for Reentrant {
            fn check(&self, _: u64) -> Result<(), MemoryError> {
                assert!(
                    self.owner.upgrade().unwrap().borrow().mapped_bytes() >= PAGE_SIZE as usize
                );
                Ok(())
            }
            fn read(&self, _: usize, out: &mut [u8]) -> Result<(), MemoryError> {
                assert!(
                    self.owner.upgrade().unwrap().borrow().mapped_bytes() >= PAGE_SIZE as usize
                );
                out.fill(9);
                Ok(())
            }
            fn write(&self, _: usize, _: &[u8]) -> Result<(), MemoryError> {
                Err(MemoryError::BackingIo(13))
            }
            fn sync(&self) -> Result<(), MemoryError> {
                Ok(())
            }
            fn version(&self) -> u64 {
                0
            }
            fn writable(&self) -> bool {
                false
            }
            fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
                Err(MemoryError::InvalidRange)
            }
        }
        let object = Arc::new(Reentrant {
            owner: Arc::downgrade(memory.owner.shared().unwrap()),
        });
        memory
            .map_backed(0x3000, vec![object], false, Permissions::R, false)
            .unwrap();
        let slice = peer.cpu_slice();
        assert!(matches!(slice, CpuSlice::Direct(_)));
        assert_eq!(slice.read_array::<8>(0x3000).unwrap(), [9; 8]);
    }
}

#[cfg(test)]
mod interpreter_page_tests {
    use super::*;
    use crate::Permissions;
    #[test]
    fn read_retention_scopes_belong_to_each_admitted_view_lifetime() {
        let mut memory = Memory::default();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        assert!(memory.interpreter_scope().is_none());
        let mut first = memory.parallel_view(&mut Default::default()).unwrap();
        let mut second = first.clone();
        assert!(first.interpreter_scope().is_none());
        assert!(unsafe {
            crate::parallel::View::try_private_epoch(&mut [&mut first, &mut second])
        });
        let before = first.interpreter_scope();
        assert!(before.is_some());
        assert_ne!(before, second.interpreter_scope());
        assert_eq!(before, first.interpreter_scope());
        drop(second);
        assert!(unsafe { first.try_exclusive_private() });
        assert_ne!(before, first.interpreter_scope());
        assert!(first.clone().interpreter_scope().is_none());
        first.enable_fastmem();
        assert!(first.interpreter_scope().is_none());
    }
    #[test]
    fn software_loans_keep_zero_cow_and_execute_rights_separate() {
        let mut memory = Memory::default();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        let revision = memory.revision();
        {
            let page = unsafe { memory.interpreter_page(0x2000, false) }.unwrap();
            assert!(!page.stable && page.write.is_null());
            assert_eq!(unsafe { page.read.read() }, 0);
        }
        assert_eq!(memory.revision(), revision);
        memory.write_array(0x2000, [7u8]).unwrap();
        let peer = memory.clone();
        assert!(unsafe { memory.interpreter_page(0x2000, true) }.is_none());
        memory.write_array(0x2000, [9u8]).unwrap();
        {
            let page = unsafe { memory.interpreter_page(0x2000, true) }.unwrap();
            unsafe { page.write.write(11) };
        }
        assert_eq!(peer.read_array::<1>(0x2000).unwrap(), [7]);
        assert_eq!(memory.read_array::<1>(0x2000).unwrap(), [11]);
        memory.protect(0x2000, PAGE_SIZE, Permissions::RX).unwrap();
        assert!(unsafe { memory.interpreter_page(0x2000, true) }.is_none());
        assert!(unsafe { memory.interpreter_page(0x2000, false) }.is_some());
    }
    #[test]
    fn writable_static_zero_loans_expire_before_materialization() {
        let mut memory = Memory::default();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut view = memory.parallel_view(&mut Default::default()).unwrap();
        assert!(unsafe { crate::parallel::View::try_private_epoch(&mut [&mut view]) });
        assert_eq!(view.read_array::<8>(0x2000).unwrap(), [0; 8]);
        {
            let page = unsafe { view.interpreter_page(0x2000, false) }.unwrap();
            assert!(!page.stable);
        }
        view.write_array(0x2000, 7u64.to_le_bytes()).unwrap();
        let page = unsafe { view.interpreter_page(0x2000, true) }.unwrap();
        assert!(page.stable);
        assert_eq!(unsafe { page.read.cast::<u64>().read_unaligned() }, 7);
    }
    #[test]
    fn private_view_software_pointers_do_not_need_a_4k_hardware_alias() {
        let mut memory = Memory::default();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write_array(0x2000, [3u8]).unwrap();
        let mut view = memory.parallel_view(&mut Default::default()).unwrap();
        assert!(!view.interpreter_available());
        assert!(unsafe { view.interpreter_page(0x2000, true) }.is_none());
        assert!(unsafe { crate::parallel::View::try_private_epoch(&mut [&mut view]) });
        view.write_array(0x2000, [5u8]).unwrap();
        {
            let page = unsafe { view.interpreter_page(0x2000, true) }.unwrap();
            assert!(page.stable);
            unsafe { page.write.write(13) };
        }
        assert_eq!(view.read_array::<1>(0x2000).unwrap(), [13]);
    }
}

#[cfg(all(test, feature = "native-code"))]
mod direct_page_tests {
    use super::*;
    use crate::{parallel::Registry, Permissions};
    #[test]
    fn serial_direct_writes_publish_revision_and_preserve_readonly_cow() {
        if !crate::acceleration::fast_paths() {
            return;
        }
        let mut m = Memory::default();
        m.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write_array(0x2000, 42u64.to_le_bytes()).unwrap();
        let before = m.owner.revision;
        {
            let mut s = m.cpu_slice();
            let p = unsafe { s.cpu_direct_page(0x2000, true) }.unwrap();
            assert_ne!(p.read, 0);
            assert_eq!(p.read, p.write);
            // SAFETY: exclusive serial loan, checked writable resident page.
            unsafe {
                core::ptr::copy_nonoverlapping(99u64.to_le_bytes().as_ptr(), p.write as *mut u8, 8);
            }
        }
        assert!(m.owner.revision > before);
        assert_eq!(m.read_array::<8>(0x2000).unwrap(), 99u64.to_le_bytes());
        let child = m.clone();
        assert!(unsafe { m.cpu_direct_page(0x2000, true) }.is_none());
        m.write_array(0x2000, 100u64.to_le_bytes()).unwrap();
        assert_eq!(child.read_array::<8>(0x2000).unwrap(), 99u64.to_le_bytes());
        m.protect(0x2000, PAGE_SIZE, Permissions::R).unwrap();
        let page = unsafe { m.cpu_direct_page(0x2000, false) }.unwrap();
        assert_ne!(page.read, 0);
        assert_eq!(page.write, 0);
        assert!(unsafe { m.cpu_direct_page(0x2000, true) }.is_none());
        if crate::host_mapping_granule() > PAGE_SIZE as usize {
            assert!(unsafe { m.cpu_native_page(0x2000, false) }.is_none());
        }
    }
    #[test]
    fn software_view_spans_keep_protected_exports_separate_and_reject_holes() {
        if !crate::acceleration::fast_paths() {
            return;
        }
        let mut m = Memory::default();
        m.map(0x2000, 32 * PAGE_SIZE, Permissions::RW).unwrap();
        let mut v = m.parallel_view(&mut Registry::default()).unwrap();
        // SAFETY: sole view, idle source, no hardware/backed byte actors.
        assert!(unsafe { v.try_exclusive_private() });
        for page in 0..32 {
            v.write_array(0x2000 + page * PAGE_SIZE, (42 + page).to_le_bytes())
                .unwrap();
        }
        {
            let mut s = v.cpu_slice();
            let p = unsafe { s.cpu_direct_page(0x2000, true) }.unwrap();
            assert_eq!(p.read, p.write);
            if crate::host_mapping_granule() > PAGE_SIZE as usize {
                // The software pointer cannot acquire the protected API's certificate.
                assert!(unsafe { s.cpu_native_page(0x2000, true) }.is_none());
            }
            if crate::acceleration::fast_paths() {
                assert!(
                    unsafe { s.cpu_direct_span(0x2000, 2 * PAGE_SIZE as usize, true) }.is_some()
                );
            }
            assert!(unsafe { s.cpu_direct_span(0x2000, 33 * PAGE_SIZE as usize, true) }.is_none());
        }
        drop(v);
        m.publish_joined().unwrap();
    }
    #[test]
    fn zero_read_export_does_not_retain_a_stale_bias_after_materialization() {
        let mut m = Memory::default();
        m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut v = m.parallel_view(&mut Registry::default()).unwrap();
        // SAFETY: complete sole actor; source remains idle.
        assert!(unsafe { v.try_exclusive_private() });
        {
            let mut s = v.cpu_slice();
            assert!(s.cpu_native_stable());
            let p = unsafe { s.cpu_direct_page(0x4000, false) };
            s.write_array(0x4000, 77u64.to_le_bytes()).unwrap();
            if let Some(p) = p {
                let mut bytes = [0u8; 8];
                // SAFETY: stable native loans explicitly permit checked scalar stores.
                unsafe {
                    core::ptr::copy_nonoverlapping(p.read as *const u8, bytes.as_mut_ptr(), 8);
                }
                assert_eq!(bytes, 77u64.to_le_bytes());
            }
            assert_eq!(s.read_array::<8>(0x4000).unwrap(), 77u64.to_le_bytes());
        }
        drop(v);
        m.publish_joined().unwrap();
    }
    #[test]
    fn readonly_worker_direct_export_never_grants_write_permission() {
        if !crate::acceleration::fast_paths() {
            return;
        }
        let mut m = Memory::default();
        m.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write_array(0x2000, 42u64.to_le_bytes()).unwrap();
        m.protect(0x2000, PAGE_SIZE, Permissions::R).unwrap();
        let mut a = m.parallel_view(&mut Registry::default()).unwrap();
        let mut b = a.clone();
        // SAFETY: complete immutable view set and idle source.
        assert!(unsafe { crate::parallel::View::try_private_epoch(&mut [&mut a, &mut b]) });
        let p = unsafe { a.cpu_direct_page(0x2000, false) }.unwrap();
        assert_ne!(p.read, 0);
        assert_eq!(p.write, 0);
        assert!(unsafe { a.cpu_direct_page(0x2000, true) }.is_none());
        drop((a, b));
        m.publish_joined().unwrap();
    }
}
