// SPDX-License-Identifier: GPL-3.0-or-later
//! Sparse, non-executable hardware-protected views of ordinary guest RAM.
#[cfg(unix)]
#[cfg(any(feature = "software-execution", test))]
pub(super) mod access;
#[cfg(any(feature = "software-execution", test))]
mod cache;
#[cfg(any(feature = "software-execution", test))]
pub(crate) use cache::Cache;
#[cfg(all(unix, feature = "bench-internals", target_arch = "aarch64"))]
pub(crate) mod benchmark;
#[cfg(unix)]
#[cfg(any(feature = "software-execution", test))]
mod fault;
#[cfg(all(unix, feature = "native-code"))]
pub(crate) use fault::NativeDataRange;
#[cfg(not(unix))]
#[cfg(any(feature = "software-execution", test))]
pub(super) use host::access;
#[cfg_attr(not(unix), path = "checked.rs")]
#[cfg(any(feature = "software-execution", test))]
pub(crate) mod host;
#[cfg(any(feature = "software-execution", test))]
mod physical;
#[cfg(any(feature = "software-execution", test))]
mod worker;
use super::*;
#[cfg(any(feature = "software-execution", test))]
use host::WINDOW;
#[cfg(unix)]
pub(super) fn page_size() -> Option<usize> {
    static PAGE_SIZE: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *PAGE_SIZE.get_or_init(|| {
        // The host mapping granule is constant for this process.
        let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let size = usize::try_from(size).ok()?;
        (size.is_power_of_two() && (4096..=65536).contains(&size)).then_some(size)
    })
}
pub(super) fn host_mapping_granule() -> usize {
    #[cfg(unix)]
    {
        page_size().unwrap_or(PAGE_SIZE as usize)
    }
    #[cfg(not(unix))]
    {
        PAGE_SIZE as usize
    }
}
use alloc::sync::Arc;
#[cfg(any(feature = "software-execution", test))]
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize};
#[cfg(any(feature = "software-execution", test))]
use core::{cell::RefCell, ptr::NonNull};
use core::{ops::Deref, ops::DerefMut};
#[cfg(any(feature = "software-execution", test))]
pub(crate) use physical::Pool;
#[cfg(any(feature = "software-execution", test))]
pub(crate) use physical::Slot;
#[cfg(any(feature = "software-execution", test))]
pub(crate) use worker::Frozen;
#[cfg(feature = "native-code")]
pub(crate) use worker::{Lazy, LazyPage};
// Unix signal/CPU-alias probes apply only to the protected software arena.
#[cfg(all(test, unix))]
mod tests;

#[cfg(any(feature = "software-execution", test))]
const ELIGIBLE: u8 = 4;
#[cfg(any(feature = "software-execution", test))]
const CODE: u8 = 8;
#[cfg(any(feature = "software-execution", test))]
const READ: u8 = 1;
#[cfg(any(feature = "software-execution", test))]
const WRITE: u8 = 2;
// A mapping boundary already proved this host group software-only. Ordinary
// stores cannot fill holes or change permissions/backing, so do not retry its
// preparation until the next map/protect/unmap/discard/remap or fork boundary.
#[cfg(any(feature = "software-execution", test))]
const SOFTWARE: u8 = 16;
const P: usize = PAGE_SIZE as usize;

/// Kernel/native alias; never changes protection while a Rust slice exists.
/// A clone copies bytes instead of aliasing writable pages: Arc::make_mut keeps
/// the existing fork-COW contract even when the physical storage is mapped.
pub(super) enum PageBytes {
    Zero,
    Concurrent(Arc<crate::SharedPage>),
    Heap(Box<[u8; P]>),
    #[cfg(any(feature = "software-execution", test))]
    Mapped {
        owner: Arc<host::Mapping>,
        offset: usize,
        _lease: Option<Arc<Slot>>,
    },
}
impl PageBytes {
    pub(crate) fn shared(&self) -> Option<&Arc<crate::SharedPage>> {
        if let Self::Concurrent(bytes) = self {
            Some(bytes)
        } else {
            None
        }
    }
    pub(crate) fn snapshot(&self) -> [u8; P] {
        if let Some(bytes) = self.shared() {
            bytes.snapshot()
        } else {
            **self
        }
    }
    pub(crate) fn with_read<T>(&self, offset: usize, len: usize, f: impl FnOnce(&[u8]) -> T) -> T {
        if let Some(bytes) = self.shared() {
            bytes.with_read(offset, len, f)
        } else {
            f(&self[offset..offset + len])
        }
    }
    pub(crate) fn with_write<T>(
        &mut self,
        offset: usize,
        len: usize,
        f: impl FnOnce(&mut [u8]) -> T,
    ) -> T {
        if let Self::Concurrent(bytes) = self {
            bytes.with_write(offset, len, f)
        } else {
            f(&mut self[offset..offset + len])
        }
    }
    pub(crate) fn copy_read(&self, offset: usize, out: &mut [u8]) {
        if let Some(bytes) = self.shared() {
            bytes.copy_read(offset, out);
        } else {
            out.copy_from_slice(&self[offset..offset + out.len()]);
        }
    }
    pub(crate) fn copy_write(&mut self, offset: usize, input: &[u8]) {
        if let Self::Concurrent(bytes) = self {
            bytes.copy_write(offset, input);
        } else {
            self[offset..offset + input.len()].copy_from_slice(input);
        }
    }
    pub fn is_zero(&self) -> bool {
        matches!(self, Self::Zero)
    }
    pub fn new(bytes: [u8; P]) -> Self {
        Self::Heap(Box::new(bytes))
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn from_slot(slot: Arc<Slot>) -> Self {
        Self::Mapped {
            owner: slot.owner.clone(),
            offset: slot.offset,
            _lease: Some(slot),
        }
    }
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn physical(&self) -> Option<(&Arc<host::Mapping>, usize)> {
        match self {
            Self::Mapped { owner, offset, .. } => Some((owner, *offset)),
            Self::Concurrent(bytes) => bytes.physical(),
            _ => None,
        }
    }
    #[cfg(any(feature = "software-execution", test))]
    fn belongs(&self, owner: &Arc<host::Mapping>, offset: usize) -> bool {
        self.physical()
            .is_some_and(|(old, at)| Arc::ptr_eq(owner, old) && at == offset)
    }
}
impl Clone for PageBytes {
    fn clone(&self) -> Self {
        if self.is_zero() {
            Self::Zero
        } else {
            Self::new(self.snapshot())
        }
    }
}
impl Deref for PageBytes {
    type Target = [u8; P];
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Concurrent(_) => panic!("shared bytes require a scoped region guard"),
            Self::Zero => &[0; P],
            Self::Heap(bytes) => bytes,
            // SAFETY: offset denotes one complete, initialized, 4KiB page of
            // this live RW kernel mapping. Original-mm access is exclusively
            // borrowed (with root custody for CLONE_VM); no direct CPU write
            // occurs while a shared byte borrow is live.
            #[cfg(any(feature = "software-execution", test))]
            Self::Mapped { owner, offset, .. } => unsafe {
                &*owner.kernel.as_ptr().add(*offset).cast()
            },
        }
    }
}
impl DerefMut for PageBytes {
    fn deref_mut(&mut self) -> &mut Self::Target {
        if self.is_zero() {
            *self = Self::new([0; P]);
        }
        match self {
            Self::Concurrent(_) => panic!("shared bytes require a scoped region guard"),
            Self::Zero => unreachable!(),
            Self::Heap(bytes) => bytes,
            // SAFETY: Arc::make_mut detached any fork peers. Different page
            // objects cover disjoint subranges; this exclusive borrow excludes
            // CPU access, native callbacks and mapping mutation on the owner.
            #[cfg(any(feature = "software-execution", test))]
            Self::Mapped { owner, offset, .. } => unsafe {
                &mut *owner.kernel.as_ptr().add(*offset).cast()
            },
        }
    }
}

#[cfg(any(feature = "software-execution", test))]
pub(crate) struct Window {
    base: u64,
    // Workers need only the CPU view. Coordinator windows additionally own
    // physical bytes; PageBytes retain that owner independently of this view.
    mapping: Option<Arc<host::Mapping>>,
    cpu: host::CpuMapping,
    flags: Box<[AtomicU8]>,
    frames: Box<[AtomicUsize]>,
    initialized: Box<[AtomicBool]>,
    zeroed: Box<[AtomicBool]>,
    granule: usize,
    shift: u32,
}
#[cfg(any(feature = "software-execution", test))]
impl Window {
    fn new(base: u64, granule: usize) -> Option<Self> {
        let mapping = Arc::new(host::Mapping::new()?);
        let cpu = host::CpuMapping::new()?;
        if !cpu.alias(0, &mapping, 0, WINDOW) || !cpu.protect(0, WINDOW, false, false) {
            return None;
        }
        Some(Self::with_view(base, granule, cpu, Some(mapping)))
    }
    fn for_workers(base: u64, granule: usize) -> Option<Self> {
        Some(Self::with_view(
            base,
            granule,
            host::CpuMapping::new()?,
            None,
        ))
    }
    fn with_view(
        base: u64,
        granule: usize,
        cpu: host::CpuMapping,
        mapping: Option<Arc<host::Mapping>>,
    ) -> Self {
        Self {
            base,
            mapping,
            cpu,
            granule,
            shift: granule.trailing_zeros(),
            flags: (0..WINDOW / granule).map(|_| AtomicU8::new(0)).collect(),
            frames: (0..WINDOW / P)
                .map(|_| AtomicUsize::new(usize::MAX))
                .collect(),
            initialized: (0..WINDOW / P).map(|_| AtomicBool::new(false)).collect(),
            zeroed: (0..WINDOW / P).map(|_| AtomicBool::new(true)).collect(),
        }
    }
    fn page(&self, offset: usize, zero: bool) -> Arc<PageBytes> {
        let mapping = self.mapping.as_ref().expect("coordinator physical storage");
        let lease = Slot::new(mapping.clone(), offset, false);
        if zero
            && self.initialized[offset / P].swap(true, Ordering::Relaxed)
            && !self.zeroed[offset / P].load(Ordering::Relaxed)
        {
            // SAFETY: a newly installed private anonymous page has no existing
            // byte borrows. Fork retires the complete CPU arena before sharing.
            unsafe {
                core::ptr::write_bytes(mapping.kernel.as_ptr().add(offset), 0, P);
            }
        } else {
            self.initialized[offset / P].store(true, Ordering::Relaxed);
        }
        self.zeroed[offset / P].store(false, Ordering::Relaxed);
        Arc::new(PageBytes::Mapped {
            owner: mapping.clone(),
            offset,
            _lease: Some(lease),
        })
    }
    fn zero_page(&self, offset: usize) {
        self.initialized[offset / P].store(true, Ordering::Relaxed);
        if !self.zeroed[offset / P].swap(true, Ordering::Relaxed) {
            // SAFETY: mapping checkpoint, no CPU or byte borrow is live. A
            // previously used slot must be cleared before exposing a zero page.
            unsafe {
                core::ptr::write_bytes(
                    self.mapping.as_ref().unwrap().kernel.as_ptr().add(offset),
                    0,
                    P,
                );
            }
        }
    }
    fn protect_run(&self, begin: usize, end: usize, state: u8) {
        let ok = self.cpu.protect(
            begin * self.granule,
            (end - begin) * self.granule,
            state & READ != 0,
            state & WRITE != 0,
        );
        for index in begin..end {
            self.flags[index].store(if ok { state } else { SOFTWARE }, Ordering::Relaxed);
        }
    }
}

#[cfg(any(feature = "software-execution", test))]
pub(super) struct Arena {
    pub(super) translations: [Cell<Translation>; TRANSLATION_SLOTS],
    windows: RefCell<BTreeMap<u64, Arc<Window>>>,
    unavailable: RefCell<BTreeSet<u64>>,
    cache: Cache,
    granule: usize,
    #[cfg(test)]
    preparations: Cell<usize>,
}
#[cfg(any(feature = "software-execution", test))]
impl Default for Arena {
    fn default() -> Self {
        Self {
            translations: core::array::from_fn(|_| Cell::new(Translation::EMPTY)),
            windows: RefCell::new(BTreeMap::new()),
            unavailable: RefCell::default(),
            cache: Cache::default(),
            granule: host::page_size().unwrap_or(0),
            #[cfg(test)]
            preparations: Cell::new(0),
        }
    }
}
#[cfg(any(feature = "software-execution", test))]
impl Arena {
    pub(super) fn invalidate(&self) {
        for entry in &self.translations {
            entry.set(Translation::EMPTY);
        }
    }
    fn window(&self, address: u64, create: bool) -> Option<Arc<Window>> {
        if self.granule == 0 {
            return None;
        }
        let base = address & !(WINDOW as u64 - 1);
        if let Some(window) = self.windows.borrow().get(&base) {
            return Some(window.clone());
        }
        if !create {
            return None;
        }
        let Some(window) = Window::new(base, self.granule) else {
            self.unavailable.borrow_mut().insert(base);
            self.cache.absent(base);
            return None;
        };
        self.unavailable.borrow_mut().remove(&base);
        let window = Arc::new(window);
        self.windows.borrow_mut().insert(base, window.clone());
        self.cache.insert(base, NonNull::from(window.as_ref()));
        Some(window)
    }
    #[inline]
    fn reached(&self, address: u64) -> Option<&Window> {
        let base = address & !(WINDOW as u64 - 1);
        if let Some(pointer) = self.cache.get(base) {
            // SAFETY: retire clears all entries before dropping pinned windows.
            return Some(unsafe { pointer?.as_ref() });
        }
        self.reached_slow(base)
    }
    #[cold]
    fn reached_slow(&self, base: u64) -> Option<&Window> {
        let windows = self.windows.borrow();
        let Some(window) = windows.get(&base) else {
            self.cache.absent(base);
            return None;
        };
        let pointer = NonNull::from(window.as_ref());
        self.cache.insert(base, pointer);
        // SAFETY: the map retains this allocation after the temporary RefCell
        // borrow ends. No callback or map mutation occurs during this access.
        Some(unsafe { pointer.as_ref() })
    }
    pub fn page(&self, base: u64) -> Option<Arc<PageBytes>> {
        if self
            .unavailable
            .borrow()
            .contains(&(base & !(WINDOW as u64 - 1)))
        {
            return None;
        }
        let window = self.window(base, true)?;
        Some(window.page((base - window.base) as usize, true))
    }
    /// Fork stops using old CPU aliases before publishing another byte owner.
    /// Retired kernel aliases stay alive through their PageBytes. New mapping
    /// windows are populated lazily; fork does not eagerly copy guest RAM.
    fn retire(&self) {
        // Cached CPU addresses may point anywhere in the retired windows,
        // including pages unrelated to the operation that triggered retirement.
        self.invalidate();
        self.cache.clear();
        self.unavailable.borrow_mut().clear();
        for window in self.windows.borrow().values() {
            for flag in &window.flags {
                flag.store(0, Ordering::Relaxed);
            }
            window.cpu.protect(0, WINDOW, false, false);
        }
        self.windows.borrow_mut().clear();
    }
    /// Cached only in the owning Memory's page TLB. Mapping edits and arena
    /// retirement flush that TLB before any alias can be replaced or unmapped.
    pub fn page_alias(&self, base: u64, bytes: &PageBytes) -> usize {
        let Some(window) = self.reached(base) else {
            return 0;
        };
        let offset = (base - window.base) as usize;
        // A logical zero may have acquired software shared storage on its
        // first worker write. The old coordinator window still contains zeros;
        // only expose an alias when it addresses this page's actual bytes.
        // This runs on TLB fill, never on a warmed ordinary operand.
        if !bytes.belongs(window.mapping.as_ref().unwrap(), offset) {
            return 0;
        }
        if window.flags[offset >> window.shift].load(Ordering::Relaxed) & ELIGIBLE == 0 {
            return 0;
        }
        window.cpu.cpu.as_ptr().wrapping_add(offset) as usize
    }
    #[inline]
    fn prepared(&self, address: u64) -> bool {
        self.granule == 0
            || match self.reached(address) {
                Some(window) => {
                    window.flags[(address - window.base) as usize >> window.shift]
                        .load(Ordering::Relaxed)
                        & (ELIGIBLE | SOFTWARE)
                        != 0
                }
                // Optional VA pressure is not a reason to retry a host mapping
                // on every store. Mapping boundaries retry once per window.
                None => self
                    .unavailable
                    .borrow()
                    .contains(&(address & !(WINDOW as u64 - 1))),
            }
    }
    #[inline]
    #[cfg(test)]
    pub fn read<const N: usize>(&self, address: u64) -> Option<[u8; N]> {
        if !matches!(N, 1 | 2 | 4 | 8 | 16) || N > P - (address as usize & (P - 1)) {
            return None;
        }
        let window = self.reached(address)?;
        Self::read_at(
            window,
            (window.cpu.cpu.as_ptr() as usize).wrapping_sub(window.base as usize),
            address,
        )
    }
    #[inline(always)]
    #[cfg(test)]
    fn read_at<const N: usize>(window: &Window, bias: usize, address: u64) -> Option<[u8; N]> {
        if !matches!(N, 1 | 2 | 4 | 8 | 16) || N > P - (address as usize & (P - 1)) {
            return None;
        }
        let offset = (address - window.base) as usize;
        if window.flags[offset >> window.shift].load(Ordering::Relaxed) & ELIGIBLE == 0 {
            return None;
        }
        let mut bytes = [0; N];
        // SAFETY: the target remains inside our registered CPU alias and one
        // host page; the asm fixup returns false without touching the output.
        if unsafe {
            access::access::<N>(
                false,
                bias.wrapping_add(address as usize) as *mut u8,
                bytes.as_mut_ptr(),
            )
        } {
            Some(bytes)
        } else {
            None
        }
    }
    #[inline]
    #[cfg(test)]
    pub fn write<const N: usize>(&self, address: u64, bytes: [u8; N]) -> Option<usize> {
        if !matches!(N, 1 | 2 | 4 | 8 | 16) || N > P - (address as usize & (P - 1)) {
            return None;
        }
        let window = self.reached(address)?;
        Self::write_at(
            window,
            (window.cpu.cpu.as_ptr() as usize).wrapping_sub(window.base as usize),
            address,
            bytes,
        )
    }
    #[inline(always)]
    #[cfg(test)]
    fn write_at<const N: usize>(
        window: &Window,
        bias: usize,
        address: u64,
        mut bytes: [u8; N],
    ) -> Option<usize> {
        if !matches!(N, 1 | 2 | 4 | 8 | 16) || N > P - (address as usize & (P - 1)) {
            return None;
        }
        let offset = (address - window.base) as usize;
        let state = window.flags[offset >> window.shift].load(Ordering::Relaxed);
        if state & (ELIGIBLE | CODE) != ELIGIBLE {
            return None;
        }
        // SAFETY: same bounded target invariant as read. A rejected store is
        // wholly inside one hardware page, so it has no partial guest effects.
        if unsafe {
            access::access::<N>(
                true,
                bias.wrapping_add(address as usize) as *mut u8,
                bytes.as_mut_ptr(),
            )
        } {
            Some(window.frames[offset / P].load(Ordering::Relaxed))
        } else {
            None
        }
    }
}

// Eager direct indexing is a software CPU policy, independent of
// whether a particular execution has started, yielded or dropped its cache.
#[cfg(any(feature = "software-execution", test))]
pub(super) const DIRECT_MAPPING_BYTES: u64 = 64 * 1024;

impl Memory {
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn project_small_mapping(&mut self, address: u64, len: u64) -> bool {
        if self.owner.mmu.is_none()
            || len > DIRECT_MAPPING_BYTES
            || self
                .owner
                .mm
                .state
                .as_ref()
                .is_some_and(|backend| !backend.software_mappings())
        {
            return false;
        }
        self.materialize_descriptors(address, len as usize);
        true
    }

    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn retire_cpu_aliases(&self) {
        if let Some(mmu) = &self.owner.mmu {
            mmu.retire();
        }
    }
    pub(super) fn prepare_kernel_write(
        &mut self,
        address: u64,
        len: usize,
    ) -> Result<(), MemoryError> {
        #[cfg(any(feature = "software-execution", test))]
        {
            let granule = self.owner.mmu.as_ref().map_or(0, |mmu| mmu.granule as u64);
            let base = address & !(PAGE_SIZE - 1);
            if granule > PAGE_SIZE
                && !self.has_accessors()
                && len <= (PAGE_SIZE - address % PAGE_SIZE) as usize
                && self.cached_translation(base).is_some_and(|cached| {
                    cached.matches(base, Translation::VALID) && cached.frame & anonymous::TOKEN != 0
                })
            {
                // The software CPU aliases protect a host granule at a time. Only
                // reached granules need descriptors; untouched neighbors stay zero
                // and uncharged. Hardware-only executors have no CPU projection.
                let begin = address & !(granule - 1);
                self.materialize_descriptors(begin, granule as usize);
            } else {
                self.materialize_descriptors(address, len);
            }
        }
        #[cfg(not(any(feature = "software-execution", test)))]
        self.materialize_descriptors(address, len);
        if self.prepare_joined_store(address, len)? {
            self.invalidate_translations();
        }
        #[cfg(any(feature = "software-execution", test))]
        {
            let Some(mmu) = &self.owner.mmu else {
                return Ok(());
            };
            if len <= P - (address as usize & (P - 1)) {
                if mmu.prepared(address) {
                    return Ok(());
                }
                // Backings always retain the software path (including live EOF
                // checks after private COW). Rebuilding host groups on every file
                // store can never make this page eligible.
                let base = address & !(PAGE_SIZE - 1);
                if self.frame(base).is_some_and(|frame| {
                    self.owner.frames[frame]
                        .as_ref()
                        .is_some_and(|page| page.backing.is_some())
                }) {
                    return Ok(());
                }
            }
            if self.refresh_mmu(address, len as u64) {
                self.invalidate_translations();
            }
        }
        Ok(())
    }
    /// A safe external caller can retain a View across mapping changes. Retire
    /// old source CPU windows before any slot is cleared/reused, so the view's
    /// physical owners remain frozen. Track all snapshot generations, not just
    /// strong references to the current cached Snapshot. Runtime joined paths
    /// normally have no users and retain their existing source windows.
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn refresh_mapping_mmu(&mut self, address: u64, len: u64) -> bool {
        let Some(mmu) = &self.owner.mmu else {
            return false;
        };
        if self.has_accessors() {
            mmu.retire();
        }
        self.refresh_mmu(address, len)
    }
    /// Called only at quiescent mapping/COW boundaries. Hardware groups with
    /// holes, mixed permissions or backing I/O stay on the shared software path.
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn refresh_mmu(&mut self, address: u64, len: u64) -> bool {
        let original = &mut *self.owner;
        let Some(mmu) = &original.mmu else {
            return false;
        };
        #[cfg(test)]
        mmu.preparations.set(mmu.preparations.get() + 1);
        let granule = mmu.granule;
        if granule == 0 || len == 0 {
            return false;
        }
        let mut changed = false;
        let begin = address & !(granule as u64 - 1);
        let end = address
            .saturating_add(len)
            .saturating_add(granule as u64 - 1)
            & !(granule as u64 - 1);
        let window_mask = !(WINDOW as u64 - 1);
        let mut windows: BTreeSet<_> = original
            .pages
            .range(begin..end)
            .map(|(&base, _)| base & window_mask)
            .collect();
        windows.extend(
            mmu.windows
                .borrow()
                .range((begin & window_mask)..end)
                .map(|(&base, _)| base),
        );
        windows.extend(
            mmu.unavailable
                .borrow()
                .range((begin & window_mask)..end)
                .copied(),
        );
        for window_base in windows {
            let mut at = begin.max(window_base);
            let stop = end.min(window_base + WINDOW as u64);
            let Some(window) = mmu.window(at, original.pages.range(at..stop).next().is_some())
            else {
                let base = at & !(WINDOW as u64 - 1);
                if original
                    .pages
                    .range(base..base + WINDOW as u64)
                    .next()
                    .is_none()
                {
                    mmu.unavailable.borrow_mut().remove(&base);
                }
                // Huge reserved/hole ranges own no physical windows. Skip the
                // entire sparse window instead of inspecting every 4KiB page.
                continue;
            };
            if original
                .pages
                .range(window.base..window.base + WINDOW as u64)
                .next()
                .is_none()
            {
                // Quiescent unmap/fixed-replacement boundary. Byte owners in a
                // fork or retained snapshot may live on, but not this CPU VA.
                mmu.cache.clear();
                mmu.windows.borrow_mut().remove(&window.base);
                changed = true;
                continue;
            }
            let mapping = window
                .mapping
                .as_ref()
                .expect("coordinator physical storage");
            let mut run: Option<(usize, usize, u8)> = None;
            while at < stop {
                let first = (at - window.base) as usize;
                let group = first / granule;
                let mut frames = Vec::new();
                let mut permissions = None;
                for base in (at..at + granule as u64).step_by(P) {
                    let Some(&frame) = original.pages.get(&base) else {
                        break;
                    };
                    let page = original.frames[frame].as_ref().expect("mapped page");
                    // Physical pins must survive regrouping, mprotect and
                    // arena retirement. Keep only affected host groups on the
                    // software path instead of rehoming pinned byte owners.
                    if page.backing.is_some()
                        || page.bytes.shared().is_some_and(|storage| storage.pinned())
                        || permissions.is_some_and(|p| p != page.permissions)
                    {
                        break;
                    }
                    permissions = Some(page.permissions);
                    frames.push(frame);
                }
                let mut state = SOFTWARE;
                if frames.len() == granule / P
                    && permissions.is_some_and(|p: Permissions| p.read || !p.write)
                {
                    let permissions = permissions.expect("complete group");
                    // A worker/retired fork alias is storage, not proof that
                    // this anonymous page was ever written. Promoting every
                    // uncharged alias through snapshot()+memcpy materializes
                    // sparse BSS/heap zeros at mapping and 16KiB regrouping
                    // boundaries. Preserve native bytes even if the host
                    // has paged them out and their RSS ticket is deferred.
                    for (index, &frame) in frames.iter().enumerate() {
                        let page = original.frames[frame].as_mut().expect("mapped page");
                        if !page.charge.retains_contents() && !page.bytes.is_zero() {
                            page.bytes = Arc::new(PageBytes::Zero);
                            if original.projected() || original.mm.tracking_mappings() {
                                original
                                    .edits
                                    .explicit
                                    .insert(at + index as u64 * PAGE_SIZE);
                            }
                            changed = true;
                        }
                    }
                    if frames.iter().enumerate().any(|(index, &frame)| {
                        let page = original.frames[frame].as_ref().expect("mapped page");
                        !page.bytes.is_zero()
                            && (Arc::strong_count(&page.bytes) != 1
                                || !page.bytes.belongs(mapping, first + index * P))
                    }) {
                        changed = true;
                        // Capture the complete group before writing: remap may
                        // move overlapping ranges within an existing window.
                        let data: Vec<_> = frames
                            .iter()
                            .map(|&frame| {
                                let page = original.frames[frame].as_ref().unwrap();
                                (!page.bytes.is_zero()).then(|| page.bytes.snapshot())
                            })
                            .collect();
                        for (index, (&frame, bytes)) in frames.iter().zip(&data).enumerate() {
                            let Some(bytes) = bytes else {
                                continue;
                            };
                            let offset = first + index * P;
                            // Reactivate reusable storage before writing it;
                            // no page becomes visible until the copy finishes.
                            let replacement = window.page(offset, false);
                            // SAFETY: private destination, all old sources were
                            // captured; no Rust references alias this write.
                            unsafe {
                                core::ptr::copy_nonoverlapping(
                                    bytes.as_ptr(),
                                    mapping.kernel.as_ptr().add(offset),
                                    P,
                                );
                            }
                            // One guest mapping edit can relocate every page in
                            // its host group. Refresh those neighbors too: a
                            // cached worker frame must not retain their old
                            // SharedPage after the coordinator replaces it.
                            if original.projected() || original.mm.tracking_mappings() {
                                original
                                    .edits
                                    .explicit
                                    .insert(at + index as u64 * PAGE_SIZE);
                            }
                            original.frames[frame].as_mut().unwrap().bytes = replacement;
                        }
                    }
                    for (index, &frame) in frames.iter().enumerate() {
                        if original.frames[frame].as_ref().unwrap().bytes.is_zero() {
                            window.zero_page(first + index * P);
                        }
                        window.frames[first / P + index].store(frame, Ordering::Relaxed);
                    }
                    state = ELIGIBLE
                        | if permissions.read { READ } else { 0 }
                        | if permissions.write && !permissions.execute {
                            WRITE
                        } else {
                            0
                        }
                        | if permissions.execute { CODE } else { 0 };
                }
                if state != window.flags[group].load(Ordering::Relaxed) {
                    changed = true;
                    match run {
                        Some((start, last, previous)) if last == group && previous == state => {
                            run = Some((start, group + 1, state))
                        }
                        previous => {
                            if let Some((start, last, state)) = previous {
                                window.protect_run(start, last, state);
                            }
                            run = Some((group, group + 1, state));
                        }
                    }
                } else if let Some((start, last, state)) = run.take() {
                    window.protect_run(start, last, state);
                }
                at += granule as u64;
            }
            if let Some((start, last, state)) = run {
                window.protect_run(start, last, state);
            }
        }
        changed
    }
}
