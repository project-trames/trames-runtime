// SPDX-License-Identifier: GPL-3.0-or-later
//! Non-executable fastmem VA and compact, signal-safe generated-code recovery.
//! Physical page ownership remains in CpuMemory; this module never grants RAM.
use core::{
    ptr::NonNull,
    sync::atomic::{AtomicPtr, AtomicUsize, Ordering},
};
use trames_shared::prelude::*;

#[path = "fastmem_storage.rs"]
mod storage;
pub use storage::{
    FastmemAllocation, FastmemAllocator, FastmemBlock, FastmemMapping, FastmemStorage, FastmemWrite,
};
pub(crate) use storage::{Installation, RunStorage};

const GUARD: usize = 65536;
// Preserve the guest's 2 MiB region alignment without leaving a nearly
// window-sized hole between neighbouring reservations and their guards.
const COMPACT_ALIGNMENT: usize = 2 << 20;
const BASE_BUDGET: usize = 128 * 1024 * 1024 * 1024;
static USED: AtomicUsize = AtomicUsize::new(0);
static MAPPED_END: AtomicUsize = AtomicUsize::new(0);

// A successful kernel-chosen user mapping gives a lower bound on the VA
// range, independent of the build host and of the CPU's maximum VA width.
// Keep the original budget on narrow or unknown hosts. For a 16 GiB
// window allow 256 MiB of host RAM and 4096 VMA slots, including slack
// over the observed fragmentation of a busy Android boot. These are
// sizing hints for a cache, not a promise about individual mappings.
fn expansion_capacity(physical: usize, map_count: Option<usize>) -> usize {
    let by_maps = map_count.unwrap_or(0).saturating_mul(4 * 1024 * 1024);
    physical.saturating_mul(64).min(by_maps)
}

fn budget(mapped_end: usize, limit: usize, capacity: usize) -> usize {
    // A finite soft limit must not disable an otherwise viable first
    // reservation. Limit expansion, preserving the old narrow-host cap.
    let expansion = (mapped_end.min(limit) / 4).min(capacity);
    BASE_BUDGET.max(expansion).min(limit)
}

// Android may hide max_map_count from apps. Keep the old half-range limit
// for naturally aligned windows. Compact windows can temporarily use up
// to four fifths of the observed VA, still allowing 512 MiB of physical RAM
// per 16 GiB window and respecting a quarter of any finite process limit.
#[cfg(any(test, target_os = "android"))]
fn mobile_budget(mapped_end: usize, limit: usize, physical: usize, compact: bool) -> usize {
    let address_space = if compact {
        mapped_end - mapped_end / 5
    } else {
        mapped_end / 2
    };
    let expansion = address_space
        .min(limit / 4)
        .min(physical.saturating_mul(32));
    BASE_BUDGET.max(expansion).min(limit)
}

fn reservation_budget(_compact: bool) -> usize {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes one live rlimit on success.
    if unsafe { libc::getrlimit(libc::RLIMIT_AS, &mut limit) } != 0 {
        return BASE_BUDGET;
    }
    static HOST: std::sync::OnceLock<(usize, Option<usize>)> = std::sync::OnceLock::new();
    let (physical, maps) = *HOST.get_or_init(|| {
        let physical = trames_shared::memory::native_source().map_or(0, |read| read().total);
        (physical, trames_platform::host_max_map_count())
    });
    let mapped_end = MAPPED_END.load(Ordering::Relaxed);
    let limit = limit.rlim_cur as usize;
    #[cfg(target_os = "android")]
    if maps.is_none() {
        return mobile_budget(mapped_end, limit, physical, _compact);
    }
    budget(mapped_end, limit, expansion_capacity(physical, maps))
}

// None allows ordinary growth. Some(n) asks the caller to try reusing a
// cold window and returning n more if they are also cold. This is a hint:
// the shared reservation counter independently enforces the hard ceiling.
#[cfg(any(test, target_os = "android"))]
fn idle_surplus(used: usize, limit: usize, length: usize) -> Option<usize> {
    let idle = (limit / 2).max(BASE_BUDGET);
    if idle >= limit || used.saturating_add(length) <= idle {
        return None;
    }
    Some((used / length).saturating_sub(idle / length))
}

pub struct FastmemReservation {
    pointer: NonNull<u8>,
    length: usize,
    granule: usize,
    _registration: crate::mmu::NativeDataRange,
}
// SAFETY: ownership of the reserved VA and registration may move between
// threads. Mutations still require &mut self; access to projected bytes follows
// the retained HardwareStorage protocol, not Rust references to this object.
unsafe impl Send for FastmemReservation {}
impl FastmemReservation {
    /// Inaccessible bytes on either side of every reserved arena.
    pub const GUARD_BYTES: usize = GUARD;

    /// Reserve inaccessible VA only. Standard Android starts at 16GiB; callers
    /// may request 8GiB or 32GiB. The shared budget includes both guard regions.
    pub fn new(bits: u8) -> trames_shared::io::Result<Self> {
        Self::reserve(bits, false)
    }

    /// For base-plus-offset addressing. The full extent and both guards
    /// remain reserved, but the base need only be aligned to 2 MiB.
    pub fn compact(bits: u8) -> trames_shared::io::Result<Self> {
        Self::reserve(bits, true)
    }

    /// Check for idle windows to reuse before growing the mobile cache.
    /// Called only when assigning an mm that has no resident window.
    pub fn compact_idle_surplus(bits: u8) -> Option<usize> {
        #[cfg(target_os = "android")]
        if (33..=35).contains(&bits) {
            let length = (1usize << bits) + 2 * GUARD;
            let used = USED.load(Ordering::Relaxed);
            if used.saturating_add(length) > BASE_BUDGET {
                return idle_surplus(used, reservation_budget(true), length);
            }
        }
        #[cfg(not(target_os = "android"))]
        let _ = bits;
        None
    }

    fn reserve(bits: u8, compact: bool) -> trames_shared::io::Result<Self> {
        if !(33..=35).contains(&bits) {
            return Err(trames_shared::io::Error::other(
                "unsupported fastmem geometry",
            ));
        }
        let size = 1usize << bits;
        let length = size + 2 * GUARD;
        let alignment = if compact { COMPACT_ALIGNMENT } else { size };
        let reserved = length + alignment;
        let budget = reservation_budget(compact);
        if reserved > budget {
            return Err(trames_shared::io::Error::other("fastmem VA limit"));
        }
        USED.try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            used.checked_add(reserved).filter(|&n| n <= budget)
        })
        .map_err(|_| {
            trames_shared::io::Error::new(
                trames_shared::io::ErrorKind::WouldBlock,
                "fastmem VA budget",
            )
        })?;
        let raw = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                reserved,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            USED.fetch_sub(reserved, Ordering::Relaxed);
            return Err(trames_shared::io::Error::last_os_error());
        }
        // Charge the alignment scratch until both ends have been trimmed.
        let base = (raw as usize + GUARD).next_multiple_of(alignment);
        let start = base - GUARD;
        let prefix = start - raw as usize;
        let suffix = reserved - prefix - length;
        unsafe {
            if prefix != 0 {
                libc::munmap(raw, prefix);
            }
            if suffix != 0 {
                libc::munmap((start + length) as *mut _, suffix);
            }
        }
        USED.fetch_sub(alignment, Ordering::Relaxed);
        let raw = start as *mut libc::c_void;
        let Some(registration) = crate::mmu::NativeDataRange::new(raw as usize, length) else {
            unsafe {
                libc::munmap(raw, length);
            }
            USED.fetch_sub(length, Ordering::Relaxed);
            return Err(trames_shared::io::Error::other(
                "fastmem signal registration",
            ));
        };
        MAPPED_END.fetch_max(start + length, Ordering::Relaxed);
        Ok(Self {
            pointer: NonNull::new(raw.cast()).expect("non-null mmap"),
            length,
            granule: crate::host_mapping_granule(),
            _registration: registration,
        })
    }
    pub fn base(&self) -> usize {
        self.pointer.as_ptr() as usize + GUARD
    }
    pub fn size(&self) -> usize {
        self.length - 2 * GUARD
    }
    /// # Safety
    /// Source is a protected CpuMemory export for the complete host granule,
    /// with uniform readable permissions and a write grant if writable=true.
    /// Retain every original page loan until revoke or reservation destruction.
    /// No execution/host byte borrow may race replacement of this alias.
    pub unsafe fn project(&mut self, guest: u64, source: usize, writable: bool) -> bool {
        if guest >= self.size() as u64
            || !(guest as usize).is_multiple_of(self.granule)
            || !source.is_multiple_of(self.granule)
        {
            return false;
        }
        let target = (self.base() + guest as usize) as *mut libc::c_void;
        if !unsafe { crate::mmu::host::clone_alias(source as *mut _, target, self.granule) } {
            return false;
        }
        if unsafe {
            libc::mprotect(
                target,
                self.granule,
                libc::PROT_READ | if writable { libc::PROT_WRITE } else { 0 },
            )
        } == 0
        {
            return true;
        }
        // The caller must revoke/drop on failure, before any native execution.
        false
    }
    /// Replace an alias with PROT_NONE and release its physical reference.
    /// Failure requires dropping the reservation before releasing its loans.
    pub fn revoke(&mut self, guest: u64) -> bool {
        if guest >= self.size() as u64 || !(guest as usize).is_multiple_of(self.granule) {
            return false;
        }
        let target = (self.base() + guest as usize) as *mut libc::c_void;
        unsafe {
            libc::mmap(
                target,
                self.granule,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED | libc::MAP_NORESERVE,
                -1,
                0,
            ) == target
        }
    }
}
impl Drop for FastmemReservation {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.pointer.as_ptr().cast(), self.length);
        }
        USED.fetch_sub(self.length, Ordering::Relaxed);
    }
}

/// Both offsets are relative to the immutable publication's RX start. One
/// publication may pack many blocks into each host page.
#[derive(Clone, Copy)]
pub struct FastmemFault {
    pub instruction: u32,
    pub recovery: u32,
}
struct Table {
    start: usize,
    length: usize,
    sites: Box<[FastmemFault]>,
}
// Sparse address radix: one 4 KiB leaf covers 2 MiB of code VA. Internal
// pointers name Nodes; leaf pointers name immutable Tables. Nodes live until
// process exit, so signal readers need neither a lock nor reclamation RMWs.
// Reusing code VA reuses these small metadata pages. Unlike the old global
// open-addressed table, unrelated VMs/generations share no fixed slot budget or
// historical maximum probe length.
struct Node {
    entries: [AtomicPtr<()>; 512],
}
static ROOT: [AtomicPtr<()>; 256] = [const { AtomicPtr::new(core::ptr::null_mut()) }; 256];
fn child<const ALLOCATE: bool>(slot: &AtomicPtr<()>) -> Option<&'static Node> {
    let mut pointer = slot.load(Ordering::Acquire);
    if pointer.is_null() && ALLOCATE {
        let fresh = Box::into_raw(Box::new(Node {
            entries: [const { AtomicPtr::new(core::ptr::null_mut()) }; 512],
        }))
        .cast();
        pointer = match slot.compare_exchange(
            core::ptr::null_mut(),
            fresh,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => fresh,
            Err(existing) => {
                // SAFETY: this allocation was never published or observed.
                unsafe { drop(Box::from_raw(fresh.cast::<Node>())) };
                existing
            }
        };
    }
    // SAFETY: internal slots only publish Nodes, and published Nodes are never
    // freed. Table leaf slots are never passed to this helper.
    unsafe { pointer.cast::<Node>().as_ref() }
}
fn page_slot<const ALLOCATE: bool>(page: usize) -> Option<&'static AtomicPtr<()>> {
    // Cover untagged AArch64 userspace, including 52-bit Linux VA. This code
    // registry does not accept guest tags or authenticated instruction pointers.
    if page >> 56 != 0 {
        return None;
    }
    let mut node = child::<ALLOCATE>(&ROOT[page >> 48])?;
    for shift in [39, 30, 21] {
        node = child::<ALLOCATE>(&node.entries[(page >> shift) & 511])?;
    }
    Some(&node.entries[(page >> 12) & 511])
}
// Written before publishing any table; the host granule is process-invariant.
// The signal handler must not call sysconf or initialize a lazy runtime value.
static CODE_GRANULE: AtomicUsize = AtomicUsize::new(4096);

pub struct FastmemCode {
    slots: Vec<usize>,
    _table: Box<Table>,
}
// SAFETY: publication is atomic, metadata immutable. The unsafe registration
// contract requires each native entry to pin the owning token until return.
unsafe impl Send for FastmemCode {}
unsafe impl Sync for FastmemCode {}
impl FastmemCode {
    /// # Safety
    /// Sites are exact faulting memory instructions and recovery stubs in this
    /// live immutable, whole-host-page code range. All blocks sharing a page
    /// have one publication owner and this one token; no overlapping table may
    /// be registered. Every executing thread retains that owner (Arc<Block>).
    /// Drop only after all executions return, before unmapping or reusing RX VA.
    pub unsafe fn register(
        start: usize,
        length: usize,
        sites: &[FastmemFault],
    ) -> trames_shared::io::Result<Self> {
        let granule = crate::host_mapping_granule();
        if start < granule
            || !start.is_multiple_of(granule)
            || length == 0
            || !length.is_multiple_of(granule)
            || length > u32::MAX as usize
            || start.checked_add(length).is_none()
            || sites.iter().any(|s| {
                s.instruction as usize >= length
                    || s.recovery as usize >= length
                    || s.instruction % 4 != 0
                    || s.recovery % 4 != 0
            })
            || sites
                .windows(2)
                .any(|s| s[0].instruction >= s[1].instruction)
        {
            return Err(trames_shared::io::Error::other(
                "invalid fastmem recovery table",
            ));
        }
        let mut result = Self {
            slots: Vec::new(),
            _table: Box::new(Table {
                start,
                length,
                sites: sites.into(),
            }),
        };
        let table = &mut *result._table as *mut Table;
        CODE_GRANULE.store(granule, Ordering::Relaxed);
        let mut previous = None;
        // Register only pages containing fault sites, once per real host page;
        // a 16KiB page no longer consumes four slots, nor one table per block.
        for site in sites {
            let page = (start + site.instruction as usize) & !(granule - 1);
            if previous == Some(page) {
                continue;
            }
            previous = Some(page);
            let slot = page_slot::<true>(page).ok_or_else(|| {
                trames_shared::io::Error::other("unsupported fastmem code address")
            })?;
            slot.compare_exchange(
                core::ptr::null_mut(),
                table.cast(),
                Ordering::Release,
                Ordering::Relaxed,
            )
            .map_err(|_| trames_shared::io::Error::other("overlapping fastmem recovery table"))?;
            result.slots.push(slot as *const AtomicPtr<()> as usize);
        }
        Ok(result)
    }
}
impl Drop for FastmemCode {
    fn drop(&mut self) {
        for &slot in &self.slots {
            // SAFETY: these leaf slots belong to process-lifetime radix Nodes.
            unsafe { &*(slot as *const AtomicPtr<()>) }
                .store(core::ptr::null_mut(), Ordering::Release);
        }
    }
}

pub(crate) fn recovery(pc: usize) -> Option<usize> {
    let granule = CODE_GRANULE.load(Ordering::Relaxed);
    let page = pc & !(granule - 1);
    let pointer = page_slot::<false>(page)?.load(Ordering::Acquire);
    // SAFETY: an interrupted generated-code entry retains its generation, so
    // this exact PC page/table cannot retire while the handler runs. Every
    // registered host page has one publication owner, even with many blocks.
    let table = unsafe { pointer.cast::<Table>().as_ref() }?;
    let offset = pc.wrapping_sub(table.start);
    if offset >= table.length {
        return None;
    }
    table
        .sites
        .binary_search_by_key(&(offset as u32), |site| site.instruction)
        .ok()
        .map(|index| table.start + table.sites[index].recovery as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fastmem_budget_keeps_headroom_on_narrow_and_limited_hosts() {
        let gib = 1usize << 30;
        let wide = expansion_capacity(8 * gib, Some(1 << 20));
        assert_eq!(expansion_capacity(8 * gib, None), 0);
        assert_eq!(expansion_capacity(0, Some(1 << 20)), 0);
        assert_eq!(expansion_capacity(8 * gib, Some(1 << 16)), 256 * gib);
        assert_eq!(budget(0, usize::MAX, wide), 128 * gib);
        assert_eq!(budget(1 << 39, usize::MAX, wide), 128 * gib);
        assert_eq!(budget(1 << 47, usize::MAX, wide), 512 * gib);
        assert_eq!(budget(1 << 47, usize::MAX, 0), 128 * gib);
        assert_eq!(budget(1 << 47, usize::MAX, usize::MAX), 1 << 45);
        assert_eq!(budget(1 << 47, 64 * gib, wide), 64 * gib);
        assert_eq!(budget(1 << 47, 256 * gib, wide), 128 * gib);
    }
    #[test]
    fn mobile_windows_leave_space_for_host_mappings_and_alignment() {
        let gib = 1usize << 30;
        let ram = 12 * gib;
        for compact in [false, true] {
            let size = |va, limit, ram| mobile_budget(va, limit, ram, compact);
            assert_eq!(size(0, usize::MAX, ram), BASE_BUDGET);
            assert_eq!(size(416 * gib, usize::MAX, 0), BASE_BUDGET);
            assert_eq!(size(416 * gib, 64 * gib, ram), 64 * gib);
            assert_eq!(size(416 * gib, 512 * gib, ram), BASE_BUDGET);
            assert_eq!(size(1 << 47, usize::MAX, ram), 384 * gib);
        }
        assert_eq!(mobile_budget(416 * gib, usize::MAX, ram, false), 208 * gib);
        let peak = mobile_budget(420 * gib, usize::MAX, ram, true);
        assert_eq!(peak, 336 * gib);
        let length = 16 * gib + 2 * GUARD;
        assert_eq!(idle_surplus(9 * length, peak, length), None);
        assert_eq!(idle_surplus(10 * length, peak, length), Some(0));
        assert_eq!(idle_surplus(16 * length, peak, length), Some(6));
        assert_eq!(idle_surplus(7 * length, BASE_BUDGET, length), None);
        assert!(20 * length + COMPACT_ALIGNMENT <= peak);
        assert!(21 * length > peak);
    }

    #[test]
    fn compact_windows_preserve_both_guards_and_the_entire_guest_extent() {
        let first = FastmemReservation::compact(34).unwrap();
        let mut second = FastmemReservation::compact(34).unwrap();
        let extent = |window: &FastmemReservation| {
            let base = window.base();
            assert!(base.is_multiple_of(COMPACT_ALIGNMENT));
            assert_eq!(window.size(), 1 << 34);
            assert_eq!(window.pointer.as_ptr() as usize, base - GUARD);
            assert_eq!(window.length, window.size() + 2 * GUARD);
            base - GUARD..base + window.size() + GUARD
        };
        let (a, b) = (extent(&first), extent(&second));
        assert!(a.end <= b.start || b.end <= a.start);
        assert!(second.revoke(0));
        assert!(second.revoke((second.size() - second.granule) as u64));
        assert!(!second.revoke(second.size() as u64));
        assert!(!second.revoke(u64::MAX));
    }

    #[test]
    fn sparse_recovery_supports_concurrent_pools_beyond_old_global_slot_limit() {
        const WORKERS: usize = 4;
        const PAGES_PER_WORKER: usize = 5120;
        let granule = crate::host_mapping_granule();
        let pages = WORKERS * PAGES_PER_WORKER;
        let raw = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                pages * granule,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(raw, libc::MAP_FAILED);
        let base = raw as usize;
        let mut tokens = std::thread::scope(|scope| {
            (0..WORKERS)
                .map(|worker| {
                    scope.spawn(move || {
                        let sites: Vec<_> = (0..64)
                            .map(|page| FastmemFault {
                                instruction: (page * granule + 12) as u32,
                                recovery: (page * granule + 16) as u32,
                            })
                            .collect();
                        (0..PAGES_PER_WORKER / 64)
                            .map(|batch| unsafe {
                                FastmemCode::register(
                                    base + (worker * PAGES_PER_WORKER + batch * 64) * granule,
                                    granule * 64,
                                    &sites,
                                )
                                .unwrap()
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        for page in 0..pages {
            let pc = base + page * granule;
            assert_eq!(recovery(pc + 12), Some(pc + 16));
            assert_eq!(recovery(pc + 8), None);
        }
        drop(tokens.remove(0));
        for page in 0..pages {
            let pc = base + page * granule;
            assert_eq!(
                recovery(pc + 12),
                (page >= PAGES_PER_WORKER).then_some(pc + 16)
            );
        }
        let sites: Vec<_> = (0..PAGES_PER_WORKER)
            .map(|page| FastmemFault {
                instruction: (page * granule + 12) as u32,
                recovery: (page * granule + 16) as u32,
            })
            .collect();
        let reused =
            unsafe { FastmemCode::register(base, PAGES_PER_WORKER * granule, &sites).unwrap() };
        assert_eq!(recovery(base + 12), Some(base + 16));
        drop(reused);
        drop(tokens);
        for page in 0..pages {
            assert_eq!(recovery(base + page * granule + 12), None);
        }
        unsafe { libc::munmap(raw, pages * granule) };
    }
    #[test]
    fn compact_recovery_requires_exact_instruction_and_retires() {
        let granule = crate::host_mapping_granule();
        let page = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                granule * 3,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(page, libc::MAP_FAILED);
        let start = page as usize;
        let token = unsafe {
            FastmemCode::register(
                start,
                granule * 3,
                &[
                    FastmemFault {
                        instruction: 12,
                        recovery: 64,
                    },
                    FastmemFault {
                        instruction: 128,
                        recovery: 192,
                    },
                    FastmemFault {
                        instruction: (granule * 2 + 12) as u32,
                        recovery: (granule * 2 + 64) as u32,
                    },
                ],
            )
        }
        .unwrap();
        // Same-page blocks share a slot, and the middle page has no fault site.
        assert_eq!(token.slots.len(), 2);
        assert_eq!(recovery(start + 12), Some(start + 64));
        assert_eq!(recovery(start + 128), Some(start + 192));
        assert_eq!(recovery(start + granule + 12), None);
        assert_eq!(
            recovery(start + granule * 2 + 12),
            Some(start + granule * 2 + 64)
        );
        let overlap = unsafe {
            FastmemCode::register(
                start + granule,
                granule * 2,
                &[
                    FastmemFault {
                        instruction: 12,
                        recovery: 64,
                    },
                    FastmemFault {
                        instruction: (granule + 12) as u32,
                        recovery: (granule + 64) as u32,
                    },
                ],
            )
        };
        assert!(overlap.is_err());
        // A failed partial registration retires only its own middle page.
        assert_eq!(recovery(start + granule + 12), None);
        assert_eq!(recovery(start + 12), Some(start + 64));
        assert_eq!(
            recovery(start + granule * 2 + 12),
            Some(start + granule * 2 + 64)
        );
        assert_eq!(recovery(start + 16), None);
        drop(token);
        assert_eq!(recovery(start + 12), None);
        assert_eq!(recovery(start + granule * 2 + 12), None);
        unsafe {
            libc::munmap(page, granule * 3);
        }
    }
}
