// SPDX-License-Identifier: GPL-3.0-or-later
//! ARM64 register transfers, exception syndrome and TTBR0 descriptors.
#[path = "kernel_map.rs"]
pub(crate) mod kernel_map;
use super::{
    cpu::{Space, Tables, Timer, User},
    session::{faulted, CPUS},
    time,
};
use core::{
    arch::asm,
    mem::offset_of,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};
use trames_engine::{CpuFault, SliceOutcome};
use trames_execution::{Aarch64State as State, Features, Registers};
use trames_memory::{Access, HardwareFault, MemoryError};
pub const FEATURES: Features = Features {
    hwcap: 3,
    hwcap2: 0,
};
pub const NAMES: &str = "fp asimd";
pub(super) fn media_selectors(state: &State) -> (u64, u64) {
    (state.x(16), state.x(17))
}
pub(super) fn media_slot(
    pc: u64,
    fetch: impl FnOnce(u64) -> Result<u32, MemoryError>,
) -> Result<bool, MemoryError> {
    Ok(fetch(pc)? == trames_accel::native::INSTRUCTION)
}
pub(super) fn initial_state(pc: u64, sp: u64) -> State {
    use trames_execution::ExecutionArchitecture;
    trames_kernel::GuestAbi::initial_state(pc, sp)
}
// Every active vCPU contributes once before the existing ONLINE barrier.
// Primary only creates the first ELF stack after all arrivals. The masks
// stay immutable from then on, including across exec and task migration.
static HWCAP: AtomicU64 = AtomicU64::new(u64::MAX);
static HWCAP2: AtomicU64 = AtomicU64::new(u64::MAX);

pub(super) fn register_features() {
    use trames_execution::aarch64_features::{decode, Registers};
    let (pfr0, isar0, isar1, isar2, mmfr1, mmfr2);
    // SAFETY: EL1 reads the virtual CPU's read-only architectural ID registers.
    // SME has a separate first-use context and a verified streaming length.
    unsafe {
        asm!(
            "mrs {pfr0}, id_aa64pfr0_el1",
            "mrs {isar0}, id_aa64isar0_el1",
            "mrs {isar1}, id_aa64isar1_el1",
            "mrs {isar2}, S3_0_C0_C6_2",
            "mrs {mmfr1}, id_aa64mmfr1_el1",
            "mrs {mmfr2}, id_aa64mmfr2_el1",
            pfr0 = out(reg) pfr0, isar0 = out(reg) isar0, isar1 = out(reg) isar1,
            isar2 = out(reg) isar2, mmfr1 = out(reg) mmfr1, mmfr2 = out(reg) mmfr2,
            options(nomem, nostack, preserves_flags),
        );
    }
    let f = decode(Registers {
        pfr0,
        isar0,
        isar1,
        isar2,
        mmfr1,
        mmfr2,
    });
    HWCAP.fetch_and(f.hwcap, Relaxed);
    // SAFETY: probe only architectural SME registers on CPUs advertising
    // SME. The same EL1 firmware owns SMCR and CPACR throughout this boot.
    let extra = unsafe { init_sme() };
    HWCAP2.fetch_and(
        f.hwcap2 | trames_execution::aarch64_features::streaming(extra),
        Relaxed,
    );
}

pub(super) fn sme_available() -> bool {
    HWCAP2.load(Relaxed) & (1 << 23) != 0
}

pub(super) fn features() -> Features {
    Features {
        hwcap: HWCAP.load(Relaxed),
        hwcap2: HWCAP2.load(Relaxed),
    }
}

pub(super) fn names() -> &'static str {
    static NAMES: trames_shared::Published<alloc::string::String> = trames_shared::Published::new();
    NAMES.get_or_publish(|| {
        trames_execution::aarch64_features::names(features())
            .collect::<alloc::vec::Vec<_>>()
            .join(" ")
    })
}
pub const POINTER_IMPORTS: bool = true;
pub const BRANCH: u64 = 3;
pub const USER_END: u64 = 1 << 48;
#[inline]
pub fn is_block(word: u64) -> bool {
    word & 3 == 1
}
pub fn block_leaf(pa: u64) -> u64 {
    Tables::leaf(pa, true, true, false) & !2
}
pub fn descriptor_pa(word: u64, shift: u32) -> u64 {
    assert!(word & 3 == 3 || (shift == 21 && is_block(word)));
    word & 0x0000_ffff_ffff_f000
}
pub(crate) fn user_read_write(leaf: u64) -> bool {
    // Valid EL0 read/write page, AP[2:1] = 01.
    leaf & (3 | (3 << 6)) == 3 | (1 << 6)
}
// Write promotion itself already registered this page for harvest.
pub(crate) fn dirty_alias(_: &AtomicU64) {}
pub const HARDWARE_DIRTY: bool = false;
const READ_ONLY: u64 = 1 << 7;
// Software bit 55 is valid only on a write-eligible shared file leaf.
// It lives and retires with that PTE, including through dirty harvest.
const SHMEM_WRITE: u64 = 1 << 55;
pub(crate) fn promote_shmem(
    pte: &AtomicU64,
    va: u64,
    pending: &core::sync::atomic::AtomicBool,
) -> bool {
    let leaf = pte.load(Relaxed);
    if leaf & SHMEM_WRITE == 0 {
        return false;
    }
    if leaf & READ_ONLY != 0 {
        pending.store(true, Relaxed);
        // AF is set and hardware dirty updates are disabled. The table
        // reader excludes all edits except identical permission upgrades.
        pte.store(leaf & !READ_ONLY, core::sync::atomic::Ordering::Release);
    }
    // A peer can retry a cached RO permission fault locally. Revocation
    // still uses the full break-before-make and broadcast protocol.
    unsafe {
        asm!("dsb ishst","tlbi vae1, {}","dsb ish","isb",
            in(reg) USER_ASID | (va>>12),options(nostack))
    };
    true
}

// No dependency on hardware dirty management. Only the first write fault
// grants a tracked writable descriptor. After quiescence restore AP[2] so
// the next store re-enters normal admission, including all COW checks.
pub(crate) fn removed_dirty(leaf: u64) -> Option<bool> {
    (leaf & 3 == 3).then_some(leaf & READ_ONLY == 0)
}
pub(crate) fn take_dirty(pte: &AtomicU64) -> Option<bool> {
    let leaf = pte.load(Relaxed);
    if !removed_dirty(leaf)? {
        return Some(false);
    }
    pte.store(leaf | READ_ONLY, Relaxed);
    Some(true)
}
pub fn init_root(_: &super::session::Page) {}
pub const BROADCAST_REVOKE: bool = true;
pub fn detach() {
    // SAFETY: no further EL0 access before activation. Stop walks before
    // releasing the old root or allowing local reuse of the user ASID.
    unsafe { asm!("msr ttbr0_el1, xzr", "isb", options(nostack)) }
    invalidate_user();
}

impl Registers for User {
    fn pc(&self) -> u64 {
        self.state.pc
    }
    fn x(&self, i: usize) -> u64 {
        self.state.x(i)
    }
    fn set_x(&mut self, i: usize, x: u64) {
        self.state.set_x(i, x)
    }
}
const _: () = assert!(
    offset_of!(State, registers) == 0
        && offset_of!(State, sp) == 248
        && offset_of!(State, pc) == 256
        && offset_of!(State, nzcv) == 264
        && offset_of!(State, tpidr_el0) == 272
);

#[cfg(session_register_probe)]
impl User {
    pub(super) fn damage_vector(&mut self) {
        self.state.vectors[31] &= u64::MAX as u128;
    }
}

// Keep the offsets in sme.S coupled to the portable signal context.
const _: () = {
    use trames_execution::SmeState;
    assert!(offset_of!(SmeState, svcr) == 8);
    assert!(offset_of!(SmeState, z) == 16);
    assert!(offset_of!(SmeState, p) == 2064);
    assert!(offset_of!(SmeState, za) == 2192);
    assert!(offset_of!(SmeState, zt) == 6288);
};

unsafe extern "C" {
    fn init_sme() -> u64;
    fn enter_el0(
        state: *mut State,
        trap: *mut [u64; 2],
        sme: *mut trames_execution::SmeState,
        flags: u64,
    );
}

fn tpidr2_trap(esr: u64) -> bool {
    let mask = (3 << 20) | (7 << 17) | (7 << 14) | (15 << 10) | (15 << 1);
    let reg = (3 << 20) | (5 << 17) | (3 << 14) | (13 << 10);
    esr >> 26 == 0x18 && esr & mask == reg
}

pub fn sync_code() {
    // SAFETY: user code can migrate to any CPU in the inner-shareable domain.
    unsafe {
        if CPUS == 1 {
            asm!("dsb ish", "ic iallu", "dsb ish", "isb", options(nostack))
        } else {
            asm!("dsb ish", "ic ialluis", "dsb ish", "isb", options(nostack))
        }
    }
}

// Each CPU reserves ASID 0 for the empty root and 1 for the
// current user mm. Flush that ASID before reuse, never the kernel TLB.
const USER_ASID: u64 = 1 << 48;
fn invalidate_user() {
    #[cfg(session_write_probe)]
    super::session::local()
        .translations
        .asid
        .fetch_add(1, Relaxed);
    // SAFETY: user accesses are excluded. All EL0 entries are non-global.
    unsafe {
        asm!("dsb ishst", "tlbi aside1, {}", "dsb ish", "isb", in(reg)USER_ASID, options(nostack))
    }
}

pub fn activate(ipa: u64, initial: bool) {
    if !initial {
        detach();
    }
    // SAFETY: TTBR0 is empty, interrupts masked. ASID 1 is clean on first
    // admission and after a real switch. All EL0 leaves are non-global.
    unsafe {
        asm!("dsb ishst","msr ttbr0_el1, {}","isb",in(reg) (ipa | USER_ASID),options(nostack))
    }
}
pub fn retain() {
    // Kernel aliases are independent of TTBR0 and use their own TLBIs.
}
pub fn revoke() {
    if CPUS == 1 {
        invalidate_user();
        return;
    }
    #[cfg(session_write_probe)]
    super::session::local()
        .translations
        .asid
        .fetch_add(1, Relaxed);
    // SAFETY: the mm writer excludes PTE installers. Complete
    // break-before-make on every PE before repurposing any subordinate
    // table or changing the output address. ASID 0 remains untouched.
    unsafe {
        asm!("dsb ishst", "tlbi aside1is, {}", "dsb ish", "isb", in(reg) USER_ASID, options(nostack))
    }
}

impl Tables {
    pub(crate) fn shmem_leaf(pa: u64, writable: bool, dirty: bool) -> u64 {
        Self::leaf(pa, true, dirty, false) | if writable { SHMEM_WRITE } else { 0 }
    }
    pub(crate) fn leaf(pa: u64, read: bool, writable: bool, execute: bool) -> u64 {
        // Valid 4 KiB page, normal memory, inner shareable, AF, nG, PXN.
        let mut leaf = pa | 0xf03 | (1 << 53);
        if read {
            leaf |= 1 << 6;
        }
        if !writable {
            leaf |= READ_ONLY;
        }
        if !execute {
            leaf |= 1 << 54;
        }

        leaf
    }
    pub(crate) unsafe fn writable(slot: *mut u64) -> bool {
        // SAFETY: the mapping reader pins this aligned descriptor.
        unsafe { &*slot.cast::<AtomicU64>() }.load(Relaxed) & READ_ONLY == 0
    }
    pub(crate) unsafe fn install(slot: *mut u64, va: u64, leaf: u64, execute: bool) {
        // SAFETY: AF is pre-set and hardware dirty updates are disabled.
        // Live upgrades change only AP[2]. A change of physical address
        // always breaks the mapping under exclusive mm custody first.
        let entry = unsafe { &*slot.cast::<AtomicU64>() };
        let previous = entry.load(Relaxed);
        entry.store(leaf, core::sync::atomic::Ordering::Release);
        if previous != 0 {
            refresh(va);
        } else {
            unsafe { asm!("dsb ishst", "isb", options(nostack)) };
        }
        if execute {
            sync_code();
        }
    }
}
pub(super) fn refresh(va: u64) {
    // SAFETY: ASID 1 is used for the active user mm. On SMP, broadcasting a
    // live permission upgrade clears stale read-only entries on peer CPUs at
    // once, avoiding sibling write faults. A COW break also uses this
    // barrier to retire a dormant CPU's translations before replacement.
    unsafe {
        if CPUS == 1 {
            asm!("dsb ishst", "tlbi vae1, {}", "dsb ish", "isb",
                 in(reg) USER_ASID | (va >> 12), options(nostack));
        } else {
            asm!("dsb ishst", "tlbi vae1is, {}", "dsb ish", "isb",
                 in(reg) USER_ASID | (va >> 12), options(nostack));
        }
    }
}
impl User {
    pub(crate) fn execute(
        &mut self,
        task: &HardwareFault<'_>,
        space: &Space,
        timer: &mut Timer,
        control: &impl trames_engine::SliceControl,
    ) -> Result<SliceOutcome, MemoryError> {
        loop {
            let mut trap = [0; 2];
            // SAFETY: assembly uses only the two exclusive images during
            // this call. All registers are restored before resuming Rust.
            let bank = self
                .sme
                .as_deref_mut()
                .map_or(core::ptr::null_mut(), core::ptr::from_mut);
            let flags = HWCAP2.load(Relaxed);
            unsafe { enter_el0(&mut self.state, &mut trap, bank, flags) }
            let [esr, far] = trap;
            if esr == u64::MAX {
                match time::user_irq() {
                    time::UserIrq::Timer => {
                        timer.expired();
                        return Ok(SliceOutcome::Yield { instructions: 0 });
                    }
                    irq @ (time::UserIrq::Device | time::UserIrq::Ipi) => {
                        if timer.yield_after_irq(control, irq == time::UserIrq::Ipi) {
                            return Ok(SliceOutcome::Yield { instructions: 0 });
                        }
                        continue;
                    }
                    time::UserIrq::Spurious => continue,
                }
            }
            if self.sme.is_none() && sme_available() && (esr >> 26 == 0x1d || tpidr2_trap(esr)) {
                // Retry the exact trapped instruction. Ordinary threads pay
                // neither the register bank allocation nor any SME copies.
                self.sme = Some(alloc::boxed::Box::new(trames_execution::SmeState::default()));
                continue;
            }
            if esr >> 26 == 0x15 {
                if let Some(saved) = self.sme.as_mut() {
                    saved.syscall();
                }
            }
            if esr >> 26 == 0 && self.media != 0 {
                if let Some(call) = Self::media_call(self.media, &self.state, task)? {
                    return Ok(call);
                }
            }
            let access = match esr >> 26 {
                0x20 => Access::Execute,
                // IC IVAU may report WnR on the RX alias of a JIT mapping.
                // Like Hosted HVF/KVM, resolve cache maintenance as a read.
                0x24 if esr & (1 << 6) != 0 && esr & (1 << 8) == 0 => Access::Write,
                0x24 => Access::Read,
                _ => {
                    return Ok(match esr >> 26 {
                        0x15 => SliceOutcome::Syscall { instructions: 0 },
                        0x3c => SliceOutcome::Fault(CpuFault::Trap {
                            pc: self.state.pc,
                            instruction: 0,
                            signal: 5,
                            code: 1,
                        }),
                        _ => SliceOutcome::Fault(CpuFault::Instruction {
                            pc: self.state.pc,
                            instruction: 0,
                        }),
                    });
                }
            };
            let va = far & 0x00ff_ffff_ffff_ffff;
            faulted();
            // Pending faults return to the scheduler. Keep the shared fatal
            // report untouched even if a peer has already panicked.
            match esr & 63 {
                12..=15 if va < USER_END && access == Access::Write => {
                    space.write_protection(task, va)
                }
                4..=7 | 12..=15 if va < 1 << 48 => space.fault(task, va, access),
                33 => Err(MemoryError::Alignment(va)),
                _ => Err(MemoryError::Unmapped(va)),
            }?;
        }
    }
}
