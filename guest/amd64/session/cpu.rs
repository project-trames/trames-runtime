// SPDX-License-Identifier: GPL-3.0-or-later
//! CPL3 execution with the original amd64 Session ABI and signal classifier.
#[path = "kernel_map.rs"]
pub(crate) mod kernel_map;
use super::{
    cpu::{Space, Tables, Timer, User},
    session::{self, Page, CPUS},
    time, DIRECT,
};
use core::{
    arch::asm,
    mem::offset_of,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};
use trames_engine::{CpuFault, SliceOutcome};
use trames_execution::{
    X86_64Abi, X86_64Exception, X86_64Features, X86_64RegisterFile, X86_64Registers,
    X86_64UserState,
};
use trames_kernel::signal::x86_64::{classify_trap, return_exception, Exception};
use trames_memory::{HardwareFault, HardwareStorage, MemoryError};
pub const FEATURES: X86_64Features = X86_64Features;
pub const NAMES: &str = "fpu tsc msr pae cx8 cmov mmx fxsr sse sse2 syscall nx lm";
// Set once by the monitor, before any vCPU is started. Older monitors
// grant only the baseline, even on a machine with AVX instructions.
fn avx() -> bool {
    session::word(110) & 1 != 0
}

pub(super) fn media_selectors(state: &X86_64UserState) -> (u64, u64) {
    (state.regs.r10, state.regs.r11)
}
pub(super) fn media_slot(
    pc: u64,
    fetch: impl FnMut(u64) -> Result<u32, MemoryError>,
) -> Result<bool, MemoryError> {
    trames_engine::x86_64_media_slot(pc, fetch)
}
pub(super) fn initial_state(pc: u64, sp: u64) -> X86_64UserState {
    let mut state = X86_64UserState::for_exec(pc, sp);
    if avx() {
        state.avx = Some(Default::default());
    }
    state
}

pub(super) fn names() -> &'static str {
    if avx() {
        "fpu tsc msr pae cx8 cmov mmx fxsr sse sse2 syscall nx lm xsave avx"
    } else {
        NAMES
    }
}

pub const POINTER_IMPORTS: bool = false;
// Preset A. A dormant kernel CPU must never write a paging-structure
// accessed bit into storage that is being retired. D is set on real stores.
const ACCESSED: u64 = 1 << 5;
pub const BRANCH: u64 = 7 | ACCESSED;
pub const USER_END: u64 = 1 << 47;
#[inline]
pub fn is_block(word: u64) -> bool {
    word & 0x81 == 0x81
}
pub fn block_leaf(pa: u64) -> u64 {
    Tables::leaf(pa, true, true, false) | (1 << 7)
}
pub fn descriptor_pa(word: u64, shift: u32) -> u64 {
    // Discard NX, permissions and hardware A/D bits.
    assert_eq!(word & 5, 5);
    assert!(shift <= 21 || word & (1 << 7) == 0);
    word & 0x000f_ffff_ffff_f000
}
pub const BROADCAST_REVOKE: bool = false;
pub(crate) fn user_read_write(leaf: u64) -> bool {
    leaf & 7 == 7
}
pub(crate) fn dirty_alias(entry: &AtomicU64) {
    // A store via the direct map does not set D on the user's PTE.
    entry.fetch_or(1 << 6, Relaxed);
}
pub const HARDWARE_DIRTY: bool = true;
pub(crate) use trames_execution::memory::dirty::{
    take_x86_dirty as take_dirty, x86_dirty as removed_dirty,
};
const BOOT: u64 = 0x2000;

pub(super) fn index() -> usize {
    let cpu;
    // SAFETY: CPL0 always owns the private GS bank outside the entry
    // trampoline. User selectors and bases are restored separately.
    unsafe { asm!("mov {}, gs:[0]", out(reg) cpu, options(readonly, nostack, preserves_flags)) };
    cpu
}
pub fn sync_code() {} // IRETQ serializes instruction fetch on every return.
pub fn init_root(page: &Page) {
    // SAFETY: only the upper, supervisor-only half is shared. This
    // includes the direct map and the separately linked kernel image.
    // The bootstrap root is permanent. User entries stay zero here.
    unsafe {
        ((DIRECT + BOOT) as *const u64)
            .add(256)
            .copy_to_nonoverlapping(page.pointer().cast::<u64>().add(256), 256);
    }
}
pub fn activate(pa: u64, _initial: bool) {
    // PCID disabled. No global user entries. A CR3 reload also invalidates
    // cached non-leaf entries and acknowledges the supervisor alias epoch.
    kernel_map::switch(pa)
}
pub fn retain() {
    kernel_map::synchronize();
}
pub fn detach() {
    kernel_map::switch(BOOT)
}
pub fn revoke() {
    // The common generation protocol makes every affected CPU reload CR3.
}
impl Tables {
    pub(crate) fn shmem_leaf(pa: u64, writable: bool, dirty: bool) -> u64 {
        Self::leaf(pa, true, writable, false) | ((dirty as u64) << 6)
    }
    pub(crate) fn leaf(pa: u64, _read: bool, writable: bool, execute: bool) -> u64 {
        pa | 5 | ACCESSED | ((writable as u64) << 1) | ((!execute as u64) << 63)
    }
    pub(crate) unsafe fn writable(slot: *mut u64) -> bool {
        // SAFETY: the mapping reader pins this aligned descriptor.
        unsafe { &*slot.cast::<AtomicU64>() }.load(Relaxed) & 2 != 0
    }
    pub(crate) unsafe fn install(slot: *mut u64, va: u64, leaf: u64, _execute: bool) {
        // SAFETY: software writers serialize per mm. The CPU can set A/D
        // concurrently, so never overwrite those bits on a live promotion.
        let entry = unsafe { &*slot.cast::<AtomicU64>() };
        if leaf == 0 {
            entry.store(0, Relaxed);
            refresh(va);
        } else if entry.load(Relaxed) == 0 {
            entry.store(leaf, core::sync::atomic::Ordering::Release);
        } else {
            entry.fetch_or(2, Relaxed);
            refresh(va);
        }
    }
}
pub(super) fn refresh(va: u64) {
    // SAFETY: this CPU has the active user CR3. A peer with stale read-only
    // permissions refreshes on its own write fault. Revocation requires join.
    unsafe { asm!("invlpg [{}]", in(reg) va, options(nostack)) }
}

impl X86_64RegisterFile for User {
    #[inline(always)]
    fn general_registers(&self) -> &X86_64Registers {
        &self.state.regs
    }
    #[inline(always)]
    fn general_registers_mut(&mut self) -> &mut X86_64Registers {
        &mut self.state.regs
    }
    #[inline(always)]
    fn original_syscall(&self) -> u64 {
        self.state.orig_rax
    }
    #[inline(always)]
    fn set_original_syscall(&mut self, number: u64) {
        self.state.orig_rax = number;
    }
}

const _: () = assert!(
    offset_of!(X86_64Registers, rax) == 0
        && offset_of!(X86_64Registers, rsp) == 56
        && offset_of!(X86_64Registers, r8) == 64
        && offset_of!(X86_64Registers, rip) == 128
        && offset_of!(X86_64Registers, rflags) == 136
);

unsafe extern "C" {
    fn enter_user(regs: *mut X86_64Registers, fp: *mut u8, trap: *mut [u64; 4], ymm: *mut u8);
}
fn base(msr: u32, value: u64) {
    session::exit_msr_write();
    // SAFETY: only canonical task FS and parked user GS bases.
    unsafe {
        asm!("wrmsr",in("ecx")msr,in("eax")value as u32,in("edx")(value>>32) as u32,options(nostack))
    }
}
fn read_base(msr: u32) -> u64 {
    session::exit_msr_read();
    let (lo, hi): (u32, u32);
    // SAFETY: only task FS and the user GS parked by SWAPGS.
    unsafe { asm!("rdmsr",in("ecx")msr,out("eax")lo,out("edx")hi,options(nostack)) }
    (u64::from(hi) << 32) | u64::from(lo)
}
fn selectors() -> (u16, u16) {
    let (fs, gs);
    // SAFETY: read visible selector values, without modifying the hidden bases.
    unsafe { asm!("mov {0:x}, fs","mov {1:x}, gs",out(reg)fs,out(reg)gs,options(nostack,nomem)) }
    (fs, gs)
}
static CACHED_FS_BASE: [AtomicU64; CPUS] = [const { AtomicU64::new(u64::MAX) }; CPUS];
static CACHED_GS_BASE: [AtomicU64; CPUS] = [const { AtomicU64::new(u64::MAX) }; CPUS];

fn load_tls(cpu: usize, state: &X86_64UserState) {
    let (fs, gs) = selectors();
    let mut fs_cached = CACHED_FS_BASE[cpu].load(Relaxed);
    let mut gs_cached = CACHED_GS_BASE[cpu].load(Relaxed);
    // SAFETY: only null or user-accessible data/readable-code segments
    // in this CPU's permanent GDT. Set hidden bases after the selectors.
    unsafe {
        if fs != state.fs_selector {
            asm!("mov fs, {0:x}",in(reg)state.fs_selector,options(nostack));
            fs_cached = u64::MAX;
        }
        if gs != state.gs_selector {
            // Loading the selector also changes the hidden base. Switch
            // to the user bank only for this validated, IRQ-masked load.
            asm!("swapgs", "mov gs, {0:x}", "swapgs", in(reg)state.gs_selector, options(nostack));
            gs_cached = u64::MAX;
        }
    }
    if fs_cached != state.fs_base {
        base(0xc0000100, state.fs_base);
        CACHED_FS_BASE[cpu].store(state.fs_base, Relaxed);
    }
    if gs_cached != state.gs_base {
        base(0xc0000102, state.gs_base);
        CACHED_GS_BASE[cpu].store(state.gs_base, Relaxed);
    }
}
fn user_selector(selector: u16) -> bool {
    matches!(selector & !3, 0 | 40 | 48)
}
fn canonical(address: u64) -> bool {
    ((address as i64) << 16 >> 16) as u64 == address
}

impl User {
    pub(crate) fn execute(
        &mut self,
        task: &HardwareFault<'_>,
        space: &Space,
        timer: &mut Timer,
        control: &impl trames_engine::SliceControl,
    ) -> Result<SliceOutcome<X86_64Abi>, MemoryError> {
        let state = &mut self.state;
        if state.avx.is_some() != avx() {
            return Ok(SliceOutcome::Fault(CpuFault::Host(
                "incompatible AVX state".into(),
            )));
        }
        let protection = !canonical(state.regs.rip)
            || !user_selector(state.fs_selector)
            || !user_selector(state.gs_selector)
            || !state.fp.valid()
            || state.fs_base >= 1 << 47
            || state.gs_base >= 1 << 47;
        if protection || !canonical(state.regs.rsp) {
            let vector = if protection { 13 } else { 12 };
            return Ok(SliceOutcome::Fault(CpuFault::Exception(return_exception(
                state, vector,
            ))));
        }
        let cpu = index();
        load_tls(cpu, state);
        // TF requested by ptrace belongs to this run, not to the user
        // checkpoint. Keep it through internal page repairs and interrupts.
        const TF: u64 = 1 << 8;
        let injected = self.single_step && state.regs.rflags & TF == 0;
        if injected {
            state.regs.rflags |= TF;
        }
        let outcome = self.resume(task, space, timer, control);
        if injected {
            self.state.regs.rflags &= !TF;
        }
        // A segment load by the task can reset the hidden base even
        // when the selector value appears unchanged. Capture once on
        // return to Session, never for internal hardware page repairs.
        let state = &mut self.state;
        (state.fs_selector, state.gs_selector) = selectors();
        state.fs_base = read_base(0xc0000100);
        state.gs_base = read_base(0xc0000102);
        CACHED_FS_BASE[cpu].store(state.fs_base, Relaxed);
        CACHED_GS_BASE[cpu].store(state.gs_base, Relaxed);
        outcome
    }
    fn resume(
        &mut self,
        task: &HardwareFault<'_>,
        space: &Space,
        timer: &mut Timer,
        control: &impl trames_engine::SliceControl,
    ) -> Result<SliceOutcome<X86_64Abi>, MemoryError> {
        let state = &mut self.state;
        loop {
            let mut trap = [0; 4];
            let ymm = state
                .avx
                .as_mut()
                .map_or(core::ptr::null_mut(), |bank| bank.0.as_mut_ptr());
            // SAFETY: the aligned FXSAVE64 prefix and optional unaligned
            // YMM bank are disjoint and exclusively owned until return.
            unsafe { enter_user(&mut state.regs, state.fp.0.as_mut_ptr(), &mut trap, ymm) }
            if trap[0] == 6 && self.media != 0 {
                if let Some(call) = Self::media_call(self.media, state, task)? {
                    return Ok(call);
                }
            }
            match trap[0] {
                256 => {
                    state.orig_rax = state.regs.rax;
                    return Ok(SliceOutcome::Syscall { instructions: 0 });
                }
                64 => {
                    if time::handle_user_timer() {
                        timer.expired();
                        return Ok(SliceOutcome::Yield { instructions: 0 });
                    }
                    continue;
                }
                66 => {
                    time::acknowledge();
                    session::user_device();
                    session::device_interrupt();
                    if timer.yield_after_irq(control, false) {
                        return Ok(SliceOutcome::Yield { instructions: 0 });
                    }
                    continue;
                }
                65 => {
                    // A wake racing the end of HLT can arrive in user mode.
                    // It is not a timer expiry. Preserve the current deadline.
                    session::exit_ipi_recv();
                    time::acknowledge();
                    session::user_ipi();
                    if timer.yield_after_irq(control, true) {
                        return Ok(SliceOutcome::Yield { instructions: 0 });
                    }
                    continue;
                }
                _ => (),
            }
            let reason = classify_trap(state, trap);
            // A repaired translation resumes without modifying the saved
            // signal/restart context. Only observable exits commit the trap.
            let publish = |state: &mut X86_64UserState| {
                [state.trap, state.error_code, state.fault_address, _] = trap;
                state.orig_rax = u64::MAX;
            };
            match reason {
                Some(Exception::PageFault { address, access }) => {
                    session::faulted();
                    let repair =
                        if address >= <X86_64Abi as trames_execution::GuestAbi>::ADDRESS_LIMIT {
                            Err(MemoryError::Unmapped(address))
                        } else {
                            space.fault(task, address, access)
                        };
                    if let Err(err) = repair {
                        publish(state);
                        return Err(err);
                    }
                }
                Some(Exception::Signal(fault)) => {
                    publish(state);
                    return Ok(SliceOutcome::Fault(CpuFault::Exception(X86_64Exception {
                        pc: state.regs.rip,
                        vector: state.trap as u32,
                        error_code: state.error_code,
                        address: Some(fault.address),
                        signal: fault.signal,
                        code: fault.code,
                    })));
                }
                None => {
                    publish(state);
                    return Ok(SliceOutcome::Fault(CpuFault::Host(alloc::format!(
                        "unexpected user trap {trap:x?}"
                    ))));
                }
            }
        }
    }
}

#[cfg(session_register_probe)]
impl User {
    pub(super) fn damage_vector(&mut self) {
        if let Some(avx) = self.state.avx.as_mut() {
            // Upper 64 bits of YMM14 in the 256-byte YMM_Hi128 bank.
            let offset = 14 * 16 + 8;
            avx.0[offset..offset + 8].fill(0);
        } else {
            // Low half of XMM14 in the FXSAVE64 legacy region.
            let offset = 160 + 14 * 16;
            self.state.fp.0[offset..offset + 8].fill(0);
        }
    }
}
