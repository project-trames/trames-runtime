// SPDX-License-Identifier: GPL-3.0-or-later
//! Entry-scoped hardware operands and signal-safe native-code fixups.
use trames_shared::prelude::*;
/// Entry-scoped protected VA for variable-length native instructions. Allocation
/// uses the MMU's existing bounded VA budget, with no executable permissions.
/// This owner is thread-local and cannot retain guest aliases across CPU entries.
pub struct NativeOperand {
    mapping: crate::mmu::host::NativeRange,
    _thread: PhantomData<Rc<()>>,
}
impl NativeOperand {
    pub fn new(length: usize) -> trames_shared::io::Result<Self> {
        Ok(Self {
            mapping: crate::mmu::host::NativeRange::new(length)
                .ok_or_else(|| trames_shared::io::Error::other("native operand VA capacity"))?,
            _thread: PhantomData,
        })
    }
    pub fn address(&self) -> usize {
        self.mapping.address()
    }
    pub fn length(&self) -> usize {
        self.mapping.length()
    }
    /// # Safety
    /// Source is a current protected CpuMemory export, never an ordinary Rust
    /// byte reference, DirectPage, or unchecked host pointer. Retain the original loan until
    /// this alias is replaced/dropped, before any non-admitted CpuMemory call.
    /// The source and target intervals are host-granule aligned and non-executable.
    pub unsafe fn alias(&mut self, offset: usize, source: usize, len: usize) -> bool {
        unsafe { self.mapping.alias(offset, source, len) }
    }
    /// Populate fresh private staging bytes; no alias may be executing or have a
    /// live byte reference during this mutation. The owned VA bounds are checked.
    pub fn stage(&mut self, offset: usize, len: usize) -> bool {
        self.mapping.replace(offset, len, true)
    }
    /// Restrict populated host granules to reads when source and destination
    /// share one overlapping operand but only the source owns the next chunk.
    pub fn read_only(&mut self, offset: usize, len: usize) -> bool {
        self.mapping.read_only(offset, len)
    }
    /// Discard physical aliases/staging and restore inaccessible owned VA.
    pub fn reset(&mut self, offset: usize, len: usize) -> bool {
        self.mapping.replace(offset, len, false)
    }
}

use alloc::rc::Rc;
use core::{marker::PhantomData, sync::atomic::AtomicUsize, sync::atomic::Ordering};

/// Protected aliases of the canonical bytes, never kernel/native RW pointers.
/// A zero pointer declines that access. See CpuMemory::cpu_native_page.
pub struct NativePage {
    pub base: u64,
    pub read: usize,
    pub write: usize,
    pub writer: crate::PageWriter,
}

/// Software-bounded private CPU page loan. These pointers may name kernel/heap
/// storage and MUST NOT be supplied to NativeOperand::alias or fault-based
/// variable-length instructions. Callers check page bounds before every access;
/// the cpu_native_page retirement/permission contract otherwise applies.
#[derive(Clone, Copy)]
pub struct DirectPage {
    pub base: u64,
    pub read: usize,
    pub write: usize,
    pub writer: crate::PageWriter,
}
impl From<NativePage> for DirectPage {
    fn from(page: NativePage) -> Self {
        Self {
            base: page.base,
            read: page.read,
            write: page.write,
            writer: page.writer,
        }
    }
}
impl From<crate::InterpreterPage> for DirectPage {
    fn from(page: crate::InterpreterPage) -> Self {
        Self {
            base: page.base,
            read: page.read as usize,
            write: page.write as usize,
            writer: page.writer,
        }
    }
}

/// Frozen-View RAM metadata. Unlike NativePage, bytes require the original
/// 64-byte region ownership for every access; no Rust byte reference is lent.
/// Select the immutable admitted backend: null stripes uses held; otherwise
/// CLZ(single_region_mask) & 7 selects a 128-byte-stride AtomicU64. Multi-region
/// native batches use the provider guards rather than this scalar export.
/// A writer must recheck `unmonitored` after acquiring its region. Initialization
/// of the first software monitor permanently revokes this write fast path.
pub struct SharedNativePage {
    pub base: u64,
    pub read: usize,
    pub write: usize,
    pub writer: crate::PageWriter,
    pub held: *const core::sync::atomic::AtomicU64,
    /// Optional eight 128-byte-stride lock words. CLZ(region_mask) & 7 selects
    /// the word, retaining the original mask; null selects the original held.
    pub stripes: *const core::sync::atomic::AtomicU64,
    pub unmonitored: *const core::sync::atomic::AtomicBool,
    /// Non-executable publication version; advance once more before revoking a
    /// cached write export, after its native stores have finished.
    pub version: *const core::sync::atomic::AtomicU64,
}

/// A bounded interval used by one synchronous, region-owned native batch.
#[derive(Clone, Copy)]
pub struct NativeBatchRange {
    pub address: u64,
    pub length: usize,
    pub read: bool,
    pub write: bool,
}

// Bounded metadata for several worker-private native working sets. Hash lookup
// touches the actual site, not every lower-numbered slot during publication.
const SLOTS: usize = 1 << 20;
struct Site {
    pc: AtomicUsize,
    recovery: AtomicUsize,
    fault_registers: AtomicUsize,
}
static SITES: [Site; SLOTS] = [const {
    Site {
        pc: AtomicUsize::new(0),
        recovery: AtomicUsize::new(0),
        fault_registers: AtomicUsize::new(0),
    }
}; SLOTS];

static MAX_PROBE: AtomicUsize = AtomicUsize::new(0);

// Native PCs are normally page-aligned allocations plus small instruction
// offsets. Mix the full address so separate RX pages do not share one bucket.
fn bucket(pc: usize, count: usize) -> usize {
    let mixed = (pc as u64).wrapping_mul(0x9e3779b97f4a7c15);
    ((mixed ^ (mixed >> 32)) as usize) % count
}
fn claim(sites: &[Site], bound: &AtomicUsize, pc: usize) -> Option<usize> {
    let start = bucket(pc, sites.len());
    for offset in 0..sites.len() {
        let slot = (start + offset) % sites.len();
        if sites[slot]
            .pc
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            // Publish the historical bound BEFORE the real PC. Owner-thread
            // registration completes before native execution can be interrupted.
            bound.fetch_max(offset + 1, Ordering::Release);
            return Some(slot);
        }
    }
    None
}
fn find_site<'a>(sites: &'a [Site], bound: &AtomicUsize, pc: usize) -> Option<&'a Site> {
    let start = bucket(pc, sites.len());
    (0..bound.load(Ordering::Acquire).min(sites.len())).find_map(|offset| {
        let site = &sites[(start + offset) % sites.len()];
        // Retired holes remain searchable, but no live PC was published farther
        // from its bucket than this monotonic bound. No tombstones are needed.
        (site.pc.load(Ordering::Acquire) == pc && pc > 1).then_some(site)
    })
}

/// Publication/retirement happens on the code owner's thread, outside signal
/// handling. The handler reads only lock-free atomics, never heap metadata.
/// Thread affinity prevents retiring a PC while its interrupted owner uses it.
pub struct NativeCodeFixups {
    slots: Vec<usize>,
    _thread: PhantomData<Rc<()>>,
}
impl NativeCodeFixups {
    /// # Safety
    /// Each pair identifies an exact potentially faulting native RAM instruction
    /// and a local recovery site in the same live executable allocation. Recovery
    /// must preserve Rust stack/destructor boundaries and precise guest state.
    /// No thread may execute those instructions after this token is dropped;
    /// retain this token until all native entries return, then drop before munmap.
    pub unsafe fn register(pairs: &[(usize, usize)]) -> trames_shared::io::Result<Self> {
        unsafe { Self::register_impl(pairs, 0) }
    }
    /// Preserve the data-abort address in a declared AArch64 caller-saved
    /// register when resuming a local native recovery site. No TLS/task state.
    ///
    /// # Safety
    /// The same live-code/stack contract as register() applies. Recovery reserves
    /// this host register and consumes it before any call or guest writeback.
    pub unsafe fn register_with_address(
        pairs: &[(usize, usize)],
        register: u8,
    ) -> trames_shared::io::Result<Self> {
        if !cfg!(target_arch = "aarch64") || register > 17 {
            return Err(trames_shared::io::Error::other(
                "invalid native fault-address register",
            ));
        }
        unsafe { Self::register_impl(pairs, usize::from(register) + 1) }
    }
    /// Supply the actual data-abort address and access kind (0=read, 1=write,
    /// 2=unavailable) in two reserved caller-saved registers on recovery.
    ///
    /// # Safety
    /// The live-code/stack contract of register_with_address applies to both
    /// distinct registers. Neither may contain live guest values at recovery.
    pub unsafe fn register_with_memory(
        pairs: &[(usize, usize)],
        address: u8,
        access: u8,
    ) -> trames_shared::io::Result<Self> {
        if !cfg!(target_arch = "aarch64") || address > 17 || access > 17 || address == access {
            return Err(trames_shared::io::Error::other(
                "invalid native memory-fault registers",
            ));
        }
        unsafe {
            Self::register_impl(
                pairs,
                (usize::from(address) + 1) | ((usize::from(access) + 1) << 8),
            )
        }
    }
    unsafe fn register_impl(
        pairs: &[(usize, usize)],
        registers: usize,
    ) -> trames_shared::io::Result<Self> {
        let mut token = Self {
            slots: Vec::with_capacity(pairs.len()),
            _thread: PhantomData,
        };
        for &(pc, recovery) in pairs {
            if pc <= 1 || recovery == 0 {
                return Err(trames_shared::io::Error::other("invalid native fault site"));
            }
            let Some(slot) = claim(&SITES, &MAX_PROBE, pc) else {
                return Err(trames_shared::io::Error::other("native fault table full"));
            };
            SITES[slot].recovery.store(recovery, Ordering::Relaxed);
            SITES[slot]
                .fault_registers
                .store(registers, Ordering::Relaxed);
            SITES[slot].pc.store(pc, Ordering::Release);
            token.slots.push(slot);
        }
        Ok(token)
    }
}
impl Drop for NativeCodeFixups {
    fn drop(&mut self) {
        for &slot in &self.slots {
            SITES[slot].pc.store(0, Ordering::Release);
        }
    }
}
pub(crate) struct Recovery {
    pub pc: usize,
    pub address: Option<usize>,
    pub access: Option<usize>,
}
pub(crate) fn recovery(pc: usize) -> Option<Recovery> {
    find_site(&SITES, &MAX_PROBE, pc).map(|site| Recovery {
        pc: site.recovery.load(Ordering::Relaxed),
        address: (site.fault_registers.load(Ordering::Relaxed) & 255).checked_sub(1),
        access: ((site.fault_registers.load(Ordering::Relaxed) >> 8) & 255).checked_sub(1),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site() -> Site {
        Site {
            pc: AtomicUsize::new(0),
            recovery: AtomicUsize::new(0),
            fault_registers: AtomicUsize::new(0),
        }
    }

    #[test]
    fn lookup_survives_collisions_and_retired_holes() {
        let sites = core::array::from_fn::<_, 4, _>(|_| site());
        let bound = AtomicUsize::new(0);
        let first = 0x700000001234usize;
        let second = (first + 4..)
            .step_by(4)
            .find(|&pc| bucket(pc, sites.len()) == bucket(first, sites.len()))
            .unwrap();
        let a = claim(&sites, &bound, first).unwrap();
        sites[a].pc.store(first, Ordering::Release);
        let b = claim(&sites, &bound, second).unwrap();
        sites[b].recovery.store(99, Ordering::Relaxed);
        sites[b].pc.store(second, Ordering::Release);
        assert_ne!(a, b);
        assert_eq!(bound.load(Ordering::Relaxed), 2);
        assert_eq!(
            find_site(&sites, &bound, second)
                .unwrap()
                .recovery
                .load(Ordering::Relaxed),
            99
        );
        sites[a].pc.store(0, Ordering::Release);
        assert!(find_site(&sites, &bound, first).is_none());
        assert!(find_site(&sites, &bound, second).is_some());
        assert_eq!(claim(&sites, &bound, first), Some(a));
        for _ in 0..2 {
            assert!(claim(&sites, &bound, first).is_some());
        }
        assert_eq!(claim(&sites, &bound, first), None);
    }

    #[test]
    fn concurrent_publishers_reserve_distinct_sites() {
        let sites = core::array::from_fn::<_, 512, _>(|_| site());
        let bound = &AtomicUsize::new(0);
        let all = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..4)
                .map(|worker| {
                    let sites = &sites;
                    scope.spawn(move || {
                        (worker * 128..(worker + 1) * 128)
                            .map(|index| {
                                let pc = 0x700000000004 + index * 4096;
                                let slot = claim(sites, bound, pc).unwrap();
                                sites[slot].pc.store(pc, Ordering::Release);
                                slot
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|worker| worker.join().unwrap())
                .collect::<alloc::collections::BTreeSet<_>>()
        });
        assert_eq!(all.len(), sites.len());
        assert_eq!(claim(&sites, bound, 0x1000), None);
        for index in 0..512 {
            assert!(find_site(&sites, bound, 0x700000000004 + index * 4096).is_some());
        }
    }
}
