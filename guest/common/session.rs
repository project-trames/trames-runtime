// SPDX-License-Identifier: GPL-3.0-or-later
//! One original Session, one resident execution slot per boot CPU. No user-mode mappings or syscall services
//! are supplied by the monitor. The board provides a physical entropy page.
use super::{cpu, time, DIRECT};
use alloc::sync::Arc;
use core::{
    num::NonZeroUsize,
    sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering::Relaxed},
};
use trames_session::RuntimeOptions;
#[path = "../../crates/trames-distro/src/android.rs"]
mod android;
#[path = "audio.rs"]
mod audio;
#[path = "commands.rs"]
mod commands;
#[path = "console.rs"]
mod console;
#[path = "disk.rs"]
mod disk;
#[path = "display.rs"]
mod display;
#[cfg(target_arch = "x86_64")]
#[path = "dxg.rs"]
mod dxg;
#[cfg(session_exit_bench)]
#[path = "exit_bench.rs"]
mod exit_bench;
#[path = "gpu.rs"]
mod gpu;
#[cfg(session_write_probe)]
#[path = "idle_probe.rs"]
mod idle_probe;
#[path = "init.rs"]
mod init;
// The caller may statically link a launch policy into its Session image.
// No module or code is supplied by a bundle at runtime.
#[cfg(session_product)]
mod product {
    include!(env!("TRAMES_SESSION_PRODUCT"));
}
#[path = "launch.rs"]
mod launch;
#[path = "nic.rs"]
mod nic;
#[path = "../../crates/trames-distro/src/systemd.rs"]
mod systemd;
#[path = "video.rs"]
mod video;
pub(crate) fn devices_enabled() -> bool {
    disk::has_async_lanes() || nic::enabled() || console::enabled() || gpu::enabled()
}
pub(crate) fn device_interrupt() {
    disk::interrupt();
    console::interrupt();
    gpu::interrupt();
    nic::interrupt();
}
use trames_shared::io;
use trames_vfs::{ConsoleIo, ConsoleStream};

use trames_shared::{spin::Preemption, time::Instant, CpuEvents, IdleReason, Resident};
#[path = "arena.rs"]
#[allow(dead_code)]
mod arena;
#[cfg(all(session_write_probe, session_scatter_probe))]
pub(super) fn withdraw_test_alias() {
    arena::scatter_probe::withdraw_alias();
}
#[path = "counter.rs"]
mod counter;

pub(crate) use arena::ram;
use ram::LOW;

// Private image ABI for frame-sized allocations from the direct map.
// Multi-page scatter allocations and imported mappings resolve separately.
#[unsafe(export_name = "trames_guest_frame_address")]
fn physical(pointer: *mut u8) -> u64 {
    ram::physical(pointer as u64 - DIRECT)
}
fn boot_memory() -> core::ops::Range<usize> {
    (DIRECT + word(5)) as usize..(DIRECT + word(2)) as usize
}
const HEADER: usize = DIRECT as usize + 0x100000;
// The linker reserves the matching number of execution-local banks.
// Entry code binds the CPU before Rust can touch any local or allocator.
pub(super) const CPUS: usize = {
    let s = env!("TRAMES_BOOT_CPUS").as_bytes();
    let mut n = 0;
    let mut i = 0;
    while i < s.len() {
        assert!(s[i].is_ascii_digit());
        n = n * 10 + (s[i] - b'0') as usize;
        i += 1;
    }
    assert!(n > 0);
    n
};
// CPUS is the linked capacity (CPU banks, bootstrap stacks and tables).
// Only the monitor's active prefix owns devices, scheduler slots and IPIs.
#[inline]
pub(super) fn active_cpus() -> usize {
    if CPUS == 1 {
        1
    } else {
        word(16) as usize
    }
}
const PARALLEL_HEAP: bool = CPUS > 1;
const ZEROED_HEAP: bool = true;

pub(crate) const EXEC_KERNEL: u8 = 0;
pub(crate) const EXEC_USER_ARMED: u8 = 1;
pub(crate) const EXEC_USER_TICKLESS: u8 = 2;
pub(crate) const EXEC_USER_KICKED: u8 = 3;

/// Logical admissions and physical translation events are distinct.
/// The terminal header exports totals only when the exit audit is disabled.
#[cfg(session_write_probe)]
pub(super) struct TranslationProbe {
    pub(super) first: AtomicUsize,
    pub(super) switches: AtomicUsize,
    pub(super) revoked: AtomicUsize,
    pub(super) hits: AtomicUsize,
    pub(super) detach: AtomicUsize,
    pub(super) asid: AtomicUsize,
    pub(super) aliases: AtomicUsize,
    pub(super) retired: AtomicUsize,
    pub(super) freed: AtomicUsize,
    pub(super) words: AtomicUsize,
    pub(super) epochs: AtomicUsize,
    pub(super) explicit: AtomicUsize,
    pub(super) indexes: AtomicUsize,
    pub(super) resumes: AtomicUsize,
    pub(super) from_user: AtomicUsize,
    pub(super) to_user: AtomicUsize,
    pub(super) drains: AtomicUsize,
}

#[repr(align(128))]
pub(super) struct Local {
    #[cfg(session_write_probe)]
    idle: idle_probe::Idle,
    #[cfg(session_handoff_probe)]
    handoff: [AtomicUsize; trames_session::handoff::Event::COUNT],
    #[cfg(session_write_probe)]
    pub(super) translations: TranslationProbe,
    pin: Preemption,
    pub(super) timer: core::sync::atomic::AtomicU64,
    poll_ticks: AtomicU64,
    control_ticks: AtomicU64,
    poll_misses: AtomicU8,
    control_misses: AtomicU8,
    polling: core::sync::atomic::AtomicBool,
    poll_wake: core::sync::atomic::AtomicBool,
    pub(super) exec_state: core::sync::atomic::AtomicU8,
    last_seed: AtomicUsize,
    enters: AtomicUsize,
    faults: AtomicUsize,
    preemptions: AtomicUsize,
    renewals: AtomicUsize,
    residency_ends: AtomicUsize,
    user_ipis: AtomicUsize,
    user_devices: AtomicUsize,
    waits: AtomicUsize,
    #[cfg(session_write_probe)]
    pub(super) write_candidates: AtomicUsize,
    #[cfg(session_write_probe)]
    pub(super) write_marks: AtomicUsize,
    #[cfg(session_write_probe)]
    pub(super) mapping_edits: AtomicUsize,
    #[cfg(session_write_probe)]
    pub(super) mapping_kicks: AtomicUsize,
    #[cfg(session_write_probe)]
    pub(super) cow_splits: AtomicUsize,
    #[cfg(session_write_probe)]
    pub(super) returns: AtomicUsize,
    #[cfg(session_write_probe)]
    pub(super) installs: AtomicUsize,
    #[cfg(session_write_probe)]
    pub(super) shared_roots: AtomicUsize,
    #[cfg(session_write_probe)]
    pub(super) disk_calls: AtomicUsize,
    #[cfg(session_exit_probe)]
    pub(super) timer_writes: AtomicUsize,
    #[cfg(session_exit_probe)]
    pub(super) timer_cancels: AtomicUsize,
    #[cfg(session_exit_probe)]
    pub(super) timer_fires: AtomicUsize,
    #[cfg(session_exit_probe)]
    pub(super) timer_stale: AtomicUsize,
    #[cfg(session_exit_probe)]
    pub(super) ipi_wake: AtomicUsize,
    #[cfg(session_exit_probe)]
    pub(super) ipi_map: AtomicUsize,
    #[cfg(session_exit_probe)]
    pub(super) ipi_recv: AtomicUsize,
    #[cfg(session_exit_probe)]
    pub(super) idle_ticks: core::sync::atomic::AtomicU64,
    #[cfg(session_exit_probe)]
    pub(super) eoi_count: AtomicUsize,
    #[cfg(session_exit_probe)]
    pub(super) msr_reads: AtomicUsize,
    #[cfg(session_exit_probe)]
    pub(super) msr_writes: AtomicUsize,
}
static LOCAL: [Local; CPUS] = [const {
    Local {
        #[cfg(session_write_probe)]
        idle: idle_probe::Idle::new(),
        #[cfg(session_handoff_probe)]
        handoff: [const { AtomicUsize::new(0) }; trames_session::handoff::Event::COUNT],
        pin: Preemption::new(),
        timer: core::sync::atomic::AtomicU64::new(0),
        poll_ticks: AtomicU64::new(0),
        control_ticks: AtomicU64::new(0),
        poll_misses: AtomicU8::new(0),
        control_misses: AtomicU8::new(0),
        polling: core::sync::atomic::AtomicBool::new(false),
        poll_wake: core::sync::atomic::AtomicBool::new(false),
        exec_state: core::sync::atomic::AtomicU8::new(EXEC_KERNEL),
        last_seed: AtomicUsize::new(0),
        enters: AtomicUsize::new(0),
        faults: AtomicUsize::new(0),
        preemptions: AtomicUsize::new(0),
        renewals: AtomicUsize::new(0),
        residency_ends: AtomicUsize::new(0),
        user_ipis: AtomicUsize::new(0),
        user_devices: AtomicUsize::new(0),
        waits: AtomicUsize::new(0),
        #[cfg(session_write_probe)]
        write_candidates: AtomicUsize::new(0),
        #[cfg(session_write_probe)]
        write_marks: AtomicUsize::new(0),
        #[cfg(session_write_probe)]
        mapping_edits: AtomicUsize::new(0),
        #[cfg(session_write_probe)]
        mapping_kicks: AtomicUsize::new(0),
        #[cfg(session_write_probe)]
        cow_splits: AtomicUsize::new(0),
        #[cfg(session_write_probe)]
        returns: AtomicUsize::new(0),
        #[cfg(session_write_probe)]
        installs: AtomicUsize::new(0),
        #[cfg(session_write_probe)]
        shared_roots: AtomicUsize::new(0),
        #[cfg(session_write_probe)]
        translations: TranslationProbe {
            first: AtomicUsize::new(0),
            switches: AtomicUsize::new(0),
            revoked: AtomicUsize::new(0),
            hits: AtomicUsize::new(0),
            detach: AtomicUsize::new(0),
            asid: AtomicUsize::new(0),
            aliases: AtomicUsize::new(0),
            retired: AtomicUsize::new(0),
            freed: AtomicUsize::new(0),
            words: AtomicUsize::new(0),
            epochs: AtomicUsize::new(0),
            explicit: AtomicUsize::new(0),
            indexes: AtomicUsize::new(0),
            resumes: AtomicUsize::new(0),
            from_user: AtomicUsize::new(0),
            to_user: AtomicUsize::new(0),
            drains: AtomicUsize::new(0),
        },
        #[cfg(session_write_probe)]
        disk_calls: AtomicUsize::new(0),
        #[cfg(session_exit_probe)]
        timer_writes: AtomicUsize::new(0),
        #[cfg(session_exit_probe)]
        timer_cancels: AtomicUsize::new(0),
        #[cfg(session_exit_probe)]
        timer_fires: AtomicUsize::new(0),
        #[cfg(session_exit_probe)]
        timer_stale: AtomicUsize::new(0),
        #[cfg(session_exit_probe)]
        ipi_wake: AtomicUsize::new(0),
        #[cfg(session_exit_probe)]
        ipi_map: AtomicUsize::new(0),
        #[cfg(session_exit_probe)]
        ipi_recv: AtomicUsize::new(0),
        #[cfg(session_exit_probe)]
        idle_ticks: core::sync::atomic::AtomicU64::new(0),
        #[cfg(session_exit_probe)]
        eoi_count: AtomicUsize::new(0),
        #[cfg(session_exit_probe)]
        msr_reads: AtomicUsize::new(0),
        #[cfg(session_exit_probe)]
        msr_writes: AtomicUsize::new(0),
    }
}; CPUS];

#[unsafe(no_mangle)]
pub fn trames_guest_cpu() -> usize {
    if CPUS == 1 {
        return 0;
    }
    arch_id()
}
#[cfg(target_arch = "aarch64")]
fn arch_id() -> usize {
    let cpu;
    // SAFETY: the monitor passes an immutable index to the EL1 trampoline.
    unsafe {
        core::arch::asm!("mrs {}, tpidr_el1", out(reg) cpu, options(nostack, nomem, preserves_flags))
    };
    cpu
}
#[cfg(target_arch = "x86_64")]
fn arch_id() -> usize {
    super::arch::index()
}
fn boot_cpu() -> bool {
    trames_guest_cpu() == 0
}
pub(super) fn local() -> &'static Local {
    &LOCAL[trames_guest_cpu()]
}
#[unsafe(no_mangle)]
pub fn trames_guest_preemption() -> &'static Preemption {
    &local().pin
}
pub(super) fn entered() {
    if CPUS > 1 {
        local().enters.fetch_add(1, Relaxed);
    }
}
pub(super) fn preempted() {
    local().preemptions.fetch_add(1, Relaxed);
}
pub(super) fn renewed() {
    local().renewals.fetch_add(1, Relaxed);
}
pub(super) fn residency_ended() {
    local().residency_ends.fetch_add(1, Relaxed);
}
pub(super) fn user_ipi() {
    local().user_ipis.fetch_add(1, Relaxed);
}
pub(super) fn user_device() {
    local().user_devices.fetch_add(1, Relaxed);
}
#[inline(always)]
pub(crate) fn enter_exec_state(state: u8) {
    local()
        .exec_state
        .store(state, core::sync::atomic::Ordering::SeqCst);
}
#[inline(always)]
pub(crate) fn leave_exec_state() {
    local()
        .exec_state
        .store(EXEC_KERNEL, core::sync::atomic::Ordering::Release);
}
#[inline(always)]
pub(crate) fn was_exec_kicked() -> bool {
    local()
        .exec_state
        .load(core::sync::atomic::Ordering::Acquire)
        == EXEC_USER_KICKED
}
/// Send at most one coalesced IPI to a remote CPU currently executing in user mode.
/// If the target is in kernel mode (will check pending/ready before entry) or was
/// already kicked for this user entry, skip the IPI.
pub(crate) fn kick_user(cpu: usize, mapping: bool) {
    if CPUS == 1 || cpu == trames_guest_cpu() || cpu >= active_cpus() {
        return;
    }
    let slot = &LOCAL[cpu].exec_state;
    // Pair the mapping request with user publication followed by the CPU's
    // stale check. Seeing kernel mode here must exclude a missed reentry.
    let order = if mapping {
        core::sync::atomic::Ordering::SeqCst
    } else {
        core::sync::atomic::Ordering::Acquire
    };
    let mut cur = slot.load(order);
    loop {
        if cur != EXEC_USER_ARMED && cur != EXEC_USER_TICKLESS {
            return;
        }
        match slot.compare_exchange_weak(
            cur,
            EXEC_USER_KICKED,
            core::sync::atomic::Ordering::SeqCst,
            order,
        ) {
            Ok(_) => {
                if mapping {
                    #[cfg(session_write_probe)]
                    local().mapping_kicks.fetch_add(1, Relaxed);
                    exit_ipi_map();
                } else {
                    exit_ipi_wake();
                }
                interrupt(cpu);
                return;
            }
            Err(next) => cur = next,
        }
    }
}
/// A maintenance timer now guarantees a scheduling check. Never overwrite
/// an in-flight kick. Control and mapping interrupts still target ARMED.
#[inline]
pub(crate) fn cover_tickless_wake() {
    let _ = local().exec_state.compare_exchange(
        EXEC_USER_TICKLESS,
        EXEC_USER_ARMED,
        core::sync::atomic::Ordering::SeqCst,
        core::sync::atomic::Ordering::Relaxed,
    );
}
/// Send at most one coalesced IPI to a remote CPU currently in tickless-alone mode.
pub(crate) fn kick_tickless(cpu: usize) {
    if CPUS == 1 || cpu == trames_guest_cpu() || cpu >= active_cpus() {
        return;
    }
    if LOCAL[cpu]
        .exec_state
        .compare_exchange(
            EXEC_USER_TICKLESS,
            EXEC_USER_KICKED,
            core::sync::atomic::Ordering::SeqCst,
            // Even a missed kick must pair with the target's user
            // publication before its final pending-control check.
            core::sync::atomic::Ordering::SeqCst,
        )
        .is_ok()
    {
        exit_ipi_wake();
        interrupt(cpu);
    }
}
pub(super) fn faulted() {
    local().faults.fetch_add(1, Relaxed);
}
#[inline(always)]
pub(crate) fn exit_timer_write() {
    #[cfg(session_exit_probe)]
    local().timer_writes.fetch_add(1, Relaxed);
}
#[inline(always)]
pub(crate) fn exit_timer_cancel() {
    #[cfg(session_exit_probe)]
    local().timer_cancels.fetch_add(1, Relaxed);
}
#[inline(always)]
pub(crate) fn exit_timer_fire() {
    #[cfg(session_exit_probe)]
    local().timer_fires.fetch_add(1, Relaxed);
}
#[inline(always)]
#[allow(dead_code)]
pub(crate) fn exit_timer_stale() {
    #[cfg(session_exit_probe)]
    local().timer_stale.fetch_add(1, Relaxed);
}
#[inline(always)]
pub(crate) fn exit_ipi_wake() {
    #[cfg(session_exit_probe)]
    local().ipi_wake.fetch_add(1, Relaxed);
}
#[inline(always)]
pub(crate) fn exit_ipi_map() {
    #[cfg(session_exit_probe)]
    local().ipi_map.fetch_add(1, Relaxed);
}
#[inline(always)]
pub(crate) fn exit_ipi_recv() {
    #[cfg(session_exit_probe)]
    local().ipi_recv.fetch_add(1, Relaxed);
}
#[cfg(session_exit_probe)]
#[inline(always)]
pub(crate) fn exit_idle_ticks(ticks: u64) {
    local().idle_ticks.fetch_add(ticks, Relaxed);
}
#[inline(always)]
pub(crate) fn exit_eoi() {
    #[cfg(session_exit_probe)]
    local().eoi_count.fetch_add(1, Relaxed);
}
#[inline(always)]
#[allow(dead_code)]
pub(crate) fn exit_msr_read() {
    #[cfg(session_exit_probe)]
    local().msr_reads.fetch_add(1, Relaxed);
}
#[inline(always)]
#[allow(dead_code)]
pub(crate) fn exit_msr_write() {
    #[cfg(session_exit_probe)]
    local().msr_writes.fetch_add(1, Relaxed);
}
fn total(field: fn(&Local) -> &AtomicUsize) -> u64 {
    LOCAL
        .iter()
        .map(|cpu| field(cpu).load(Relaxed) as u64)
        .sum()
}
/// The monitor may request a smaller working grant, never a forced
/// removal. Only this collector can acknowledge surrendered bytes. Older
/// monitors retain the original discard/refault contract.
fn balance_ram() {
    use core::sync::atomic::{AtomicU64, Ordering};
    if word(41) != 0x5452414d52414d31 || trames_guest_preemption().disabled() {
        return;
    }
    let elastic = word(48) == 0x5452414d52414d32;
    arena::growth::balance();
    // SAFETY: aligned, independent host request and Guest reply words in
    // the reserved Session header. The first version has neither field.
    let header = HEADER as *const AtomicU64;
    arena::reclaim(
        || elastic.then(|| unsafe { (*header.add(46)).load(Ordering::Acquire) as usize }),
        |bytes| {
            if elastic {
                unsafe {
                    (*header.add(47)).store(bytes as u64, Ordering::Release);
                }
            }
        },
    );
}
/// Only physical offsets reach this endpoint. No allocation, lock or
/// page-table edit is needed on either side of the ownership exchange.
fn return_ram(address: usize, bytes: usize) -> bool {
    let offset = address as u64 - DIRECT;
    if offset < word(5) {
        return false;
    }
    transfer_ram(offset, bytes, 0)
}
fn transfer_ram(offset: u64, bytes: usize, operation: u64) -> bool {
    let page = if CPUS == 1 {
        HEADER + 4096
    } else {
        stack_top() + 4096
    };
    // SAFETY: only this CPU can access the scratch area after its 32-byte
    // key. A synchronous refill can overwrite it only outside this call.
    unsafe {
        let command = (page + 64) as *mut [u64; 3];
        command.write_volatile([offset, bytes as u64, operation]);
        time::release_ram();
        command.read_volatile()[2] == 1
    }
}
fn stack_top() -> usize {
    word(0) as usize + trames_guest_cpu() * word(17) as usize
}
#[unsafe(no_mangle)]
pub fn trames_guest_entropy(bytes: &mut [u8]) -> Result<(), trames_shared::entropy::Unavailable> {
    if bytes.is_empty() {
        return Ok(());
    }
    let last = &local().last_seed;
    let now = time::counter();
    let previous = last.load(Relaxed);
    let due = previous != 0
        && trames_kernel::entropy::reseed_due(previous as u64, now, time::frequency());
    if due {
        // The synchronous provider replaces this CPU's seed. No borrowed
        // memory, lock or random output crosses the device boundary.
        time::reseed();
    }
    if previous == 0 || due {
        last.store(now.max(1) as usize, Relaxed);
    }
    let page = if CPUS == 1 {
        HEADER + 4096
    } else {
        stack_top() + 4096
    };
    // SAFETY: the monitor seeds a different supervisor-only page for every
    // CPU before releasing it. Only the owning CPU can call this synchronous,
    // allocation-free routine. No scheduling, interrupt callback or monitor
    // access can overlap the loan. A task never owns or forks this key.
    trames_kernel::entropy::generate(unsafe { &mut *(page as *mut [u8; 32]) }, bytes)
}
unsafe extern "C" {
    fn leave_vm(a: u64, b: u64, c: u64, code: u64) -> !;
}
pub(super) fn finish(code: u64) -> ! {
    // SAFETY: terminal MMIO. The monitor destroys the CPU on this exit.
    unsafe {
        leave_vm(
            total(|cpu| &cpu.faults),
            total(|cpu| &cpu.preemptions),
            total(|cpu| &cpu.waits),
            code,
        )
    }
}
pub(super) fn diagnostic(message: core::fmt::Arguments<'_>) {
    use core::fmt::Write;
    static WRITING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if CPUS > 1 && WRITING.swap(true, core::sync::atomic::Ordering::Acquire) {
        return;
    }
    struct Text(usize);
    impl Write for Text {
        fn write_str(&mut self, text: &str) -> core::fmt::Result {
            let n = text.len().min(3071 - self.0);
            // SAFETY: exclusive diagnostic writer, tail of its report page.
            unsafe {
                let ptr = (HEADER + 1024 + self.0) as *mut u8;
                ptr.copy_from_nonoverlapping(text.as_ptr(), n);
                ptr.add(n).write(0);
            }
            self.0 += n;
            Ok(())
        }
    }
    let _ = Text(0).write_fmt(message);
    if CPUS > 1 {
        WRITING.store(false, core::sync::atomic::Ordering::Release);
    }
}
#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    diagnostic(format_args!("{info}"));
    if let Some(loc) = info.location() {
        // SAFETY: the static filename remains readable until teardown.
        unsafe {
            leave_vm(
                loc.file().as_ptr() as u64,
                loc.file().len() as u64,
                loc.line().into(),
                0xbad2,
            )
        }
    }
    finish(0xbad3)
}
pub(super) fn deadline_ticks(at: Instant) -> u64 {
    let epoch = counter::epoch();
    epoch
        .checked_after(epoch.origin(), at.since_boot())
        .unwrap_or(u64::MAX)
}
// Optional monitor diagnostics. This is the existing per-CPU report page,
// never a guest address supplied by a user task. Only the owner writes the
// sleep sample. Remote CPUs count actual wake requests in a separate word.
// The monitor never supplies a decision or wakes a processor to collect it.
const IDLE_TRACE: u64 = 0x5452414d49444c31;
fn idle_report(cpu: usize) -> Option<&'static [core::sync::atomic::AtomicU64; 12]> {
    if word(80) != IDLE_TRACE {
        return None;
    }
    let base = if CPUS == 1 {
        HEADER + 81 * 8
    } else {
        word(0) as usize + cpu * word(17) as usize + 8192 + 64
    };
    // SAFETY: online indices have disjoint, permanently mapped aligned
    // pages. The final totals and optional idle counters flank this range.
    Some(unsafe { &*(base as *const _) })
}

// Train control handoffs separately from runnable queues. Cold CPUs
// never poll, and a sleep longer than the respective cap resets history.
const IDLE_POLL_MIN_NS: u64 = 4_000;
const IDLE_CONTROL_MAX_NS: u64 = 16_000;
const IDLE_QUEUE_MAX_NS: u64 = 40_000;
fn ns_to_ticks(ns: u64) -> u64 {
    ((u128::from(time::frequency()) * u128::from(ns)) / 1_000_000_000).max(1) as u64
}
// Keep short lock handoffs independent from idle task queues. Neither
// should train the other to delay sleeping after a long wait.
fn idle_budget(reason: IdleReason) -> Option<(&'static AtomicU64, &'static AtomicU8, u64)> {
    if CPUS == 1 {
        return None;
    }
    match reason {
        IdleReason::Control => Some((
            &local().control_ticks,
            &local().control_misses,
            IDLE_CONTROL_MAX_NS,
        )),
        IdleReason::Executor | IdleReason::Queue { .. } => {
            Some((&local().poll_ticks, &local().poll_misses, IDLE_QUEUE_MAX_NS))
        }
        IdleReason::Resource => None,
    }
}

struct Events;
impl CpuEvents for Events {
    fn current(&self) -> usize {
        trames_guest_cpu()
    }
    fn interrupt(&self, cpu: usize) {
        if let Some(report) = idle_report(cpu) {
            report[11].fetch_add(1, Relaxed);
        }
        // Dekker handshake with poll_idle: if the target vCPU is actively
        // spinning, wake it in memory and skip the xAPIC IPI VM-exit.
        LOCAL[cpu]
            .poll_wake
            .store(true, core::sync::atomic::Ordering::SeqCst);
        if LOCAL[cpu]
            .polling
            .load(core::sync::atomic::Ordering::SeqCst)
        {
            #[cfg(session_write_probe)]
            local().idle.interrupt(true);
            return;
        }
        #[cfg(session_write_probe)]
        local().idle.interrupt(false);
        exit_ipi_wake();
        interrupt(cpu)
    }
    fn poll_idle(
        &self,
        deadline: Option<Instant>,
        reason: IdleReason,
        ready: &dyn Fn() -> bool,
    ) -> bool {
        let Some((history, misses, cap_ns)) = idle_budget(reason) else {
            return false;
        };
        let budget = history.load(Relaxed);
        if budget == 0 {
            return false;
        }
        let start = time::counter();
        let effective = match deadline {
            Some(at) => {
                let until = deadline_ticks(at);
                if until <= start {
                    return false;
                }
                budget.min(until - start)
            }
            None => budget,
        };
        let min_ticks = ns_to_ticks(IDLE_POLL_MIN_NS);
        let max_ticks = ns_to_ticks(cap_ns);
        let me = local();
        #[cfg(session_write_probe)]
        let _poll = me.idle.poll(start);
        me.poll_wake.store(false, Relaxed);
        me.polling.store(true, core::sync::atomic::Ordering::SeqCst);
        loop {
            for _ in 0..16 {
                let peer = me.poll_wake.load(core::sync::atomic::Ordering::Acquire);
                if peer || ready() {
                    me.polling.store(false, Relaxed);
                    me.poll_wake.store(false, Relaxed);
                    misses.store(0, Relaxed);
                    // The queue may become ready before the peer sets its
                    // wake bit. Keep that hit without training on local work.
                    if peer {
                        let target = time::counter()
                            .saturating_sub(start)
                            .saturating_mul(2)
                            .clamp(min_ticks, max_ticks);
                        history.store((3 * budget + target) / 4, Relaxed);
                    }
                    return true;
                }
                core::hint::spin_loop();
            }
            if time::counter().saturating_sub(start) >= effective {
                me.polling
                    .store(false, core::sync::atomic::Ordering::SeqCst);
                if ready()
                    || me
                        .poll_wake
                        .swap(false, core::sync::atomic::Ordering::SeqCst)
                {
                    // A wake racing disarm did not avoid a sleep by polling
                    // early. Keep this budget instead of doubling it.
                    misses.store(0, Relaxed);
                    return true;
                }
                let shrunk = if budget > min_ticks {
                    (3 * budget / 4).max(min_ticks)
                } else if misses.load(Relaxed) == 0 {
                    misses.store(1, Relaxed);
                    min_ticks
                } else {
                    0
                };
                history.store(shrunk, Relaxed);
                return false;
            }
        }
    }
    fn sleep(&self, deadline: Option<Instant>, reason: IdleReason) {
        if matches!(
            reason,
            IdleReason::Executor | IdleReason::Queue { ready: 0, .. }
        ) {
            balance_ram();
        }
        // An untimed idle is valid even on a single execution slot.
        // Hardware interrupts wake it. Only the monitor owns test deadlines.
        let sequence = local().waits.fetch_add(1, Relaxed) + 1;
        #[cfg(session_write_probe)]
        let before = time::counter();
        let until = deadline.map_or(0, deadline_ticks);
        let learning = idle_budget(reason).map(|history| (history, time::counter()));
        if let Some(r) = idle_report(trames_guest_cpu()) {
            let (kind, queue) = match reason {
                IdleReason::Executor => (1, [0; 5]),
                IdleReason::Control => (2, [0; 5]),
                IdleReason::Resource => (3, [0; 5]),
                IdleReason::Queue {
                    running,
                    sleeping,
                    ready,
                    contended,
                    completing,
                } => (
                    4,
                    [
                        running,
                        sleeping,
                        ready as u64,
                        contended,
                        completing as u64,
                    ],
                ),
            };
            r[1].store(sequence as u64, Relaxed);
            r[2].store(time::counter(), Relaxed);
            r[3].store(until, Relaxed);
            r[4].store(local().enters.load(Relaxed) as u64, Relaxed);
            r[5].store(r[11].load(Relaxed), Relaxed);
            for (dst, value) in r[6..11].iter().zip(queue) {
                dst.store(value, Relaxed);
            }
            r[0].store(kind, core::sync::atomic::Ordering::Release);
            time::sleep(until);
            r[0].store(0, core::sync::atomic::Ordering::Release);
        } else {
            time::sleep(until);
        }
        if let Some(((history, misses, cap_ns), sleep_start)) = learning {
            let slept = time::counter().saturating_sub(sleep_start);
            let max_ticks = ns_to_ticks(cap_ns);
            misses.store(0, Relaxed);
            // A short sleep can restart polling. Only a peer hit should
            // grow the budget beyond the minimum.
            let next = if slept <= max_ticks {
                history.load(Relaxed).max(ns_to_ticks(IDLE_POLL_MIN_NS))
            } else {
                0
            };
            history.store(next, Relaxed);
        }
        #[cfg(session_write_probe)]
        local().idle.slept(reason, before);
    }
}
use time::interrupt;

// Only startup and retirement use this rendezvous. The executor owns
// all subsequent idle transitions and wakes. A pending notification
// before wait closes the check-to-WFI race.
static BOARD: trames_shared::Published<Arc<Resident>> = trames_shared::Published::new();
static ONLINE: AtomicUsize = AtomicUsize::new(1);
static ARRIVAL: trames_shared::spin::Idle = trames_shared::spin::Idle::new();

#[cfg(session_handoff_probe)]
#[unsafe(no_mangle)]
pub fn trames_guest_handoff(event: trames_session::handoff::Event) {
    local().handoff[event as usize].fetch_add(1, Relaxed);
}

fn report_cpu() {
    let cpu = local();
    #[cfg(session_handoff_probe)]
    {
        let values = cpu
            .handoff
            .each_ref()
            .map(|count| count.load(Relaxed) as u64);
        // SAFETY: this CPU alone publishes the private report at retirement.
        // Words 20..35 belong to the independent idle probe.
        let base = (stack_top() + 8192 + 40 * 8) as *mut u64;
        unsafe {
            base.write_volatile(0x5452414d484f4631);
            base.add(1).cast::<[u64; 9]>().write_volatile(values);
        }
    }
    #[cfg(session_write_probe)]
    cpu.idle.report();
    // SAFETY: one private report page above this stack's upper guard
    // and private RNG key page. The monitor only reads it after join.
    unsafe {
        ((stack_top() + 8192) as *mut [u64; 5]).write_volatile([
            trames_guest_cpu() as u64,
            cpu.enters.load(Relaxed) as u64,
            cpu.faults.load(Relaxed) as u64,
            cpu.preemptions.load(Relaxed) as u64,
            cpu.waits.load(Relaxed) as u64,
        ])
    };
}
fn secondary() -> ! {
    #[cfg(any(arena_probe, session_pause_probe))]
    boot_probe(trames_guest_cpu());
    #[cfg(session_scatter_probe)]
    arena::scatter_probe::run(trames_guest_cpu());
    #[cfg(session_exit_bench)]
    exit_bench::secondary();
    use core::sync::atomic::Ordering::AcqRel;
    if ONLINE.fetch_add(1, AcqRel) + 1 == active_cpus() && ARRIVAL.notify() {
        interrupt(0);
    }
    let board = loop {
        if let Some(board) = BOARD.get() {
            break board;
        }
        time::sleep(0);
    };
    board.serve().unwrap();
    // SAFETY: serve has drained the lane. No further task will use this bank.
    unsafe { trames_shared::local::retire() }
    arena::drain_local();
    report_cpu();
    time::offline()
}
pub(super) fn word(index: usize) -> u64 {
    // SAFETY: validated launch header in permanently mapped supervisor RAM.
    unsafe { (HEADER as *const u64).add(index).read() }
}
// Use the same unbounded address-space policy and live physical memory
// source as Hosted. A RAM grant must not turn into RLIMIT_AS.
#[derive(Default)]
struct Console {
    capture: trames_linux::CapturedOutput,
    detached: bool,
    tty: Option<Arc<console::Device>>,
    commands: Option<(Arc<console::Device>, commands::Launch)>,
    service: Option<Arc<commands::Service>>,
}
impl trames_linux::GuestOutput for Console {
    #[cfg(session_product)]
    fn initialize(&mut self, _: &mut trames_vfs::Vfs) -> io::Result<()> {
        if let Some(commands) = console::Device::commands() {
            commands.started();
        }
        Ok(())
    }
    fn bind_memory_pressure(&mut self, pressure: Arc<trames_memory::MemoryPressure>) {
        arena::growth::bind(pressure);
    }
    fn waits_for_host(&self) -> bool {
        // The launcher may be the only remaining task, asleep on its pipe.
        // Account for the device before the workers can run the idle probe,
        // including the handoff from the launch record to the live protocol.
        self.commands.is_some() || self.service.is_some() || self.tty.is_some()
    }
    fn bind_resident(
        &mut self,
        control: alloc::sync::Weak<dyn trames_linux::ResidentControl>,
        root: &trames_vfs::Vfs,
        pid1: Arc<trames_kernel::signal::IoTask>,
        directory: Arc<trames_kernel::signal::IoDirectory>,
    ) -> io::Result<()> {
        if let Some((device, launch)) = self.commands.take() {
            self.service = Some(commands::Service::start(
                device, launch, root, control, pid1, directory,
            )?);
        }
        Ok(())
    }
    fn resident_terminal(
        &self,
    ) -> Option<(
        alloc::boxed::Box<dyn trames_linux::GuestOutput + Send>,
        Arc<trames_shared::Readiness>,
    )> {
        let Some(dev) = &self.tty else {
            // A resident manager keeps the console master open between
            // independent exec clients. A finite capture still delivers EOF.
            return Some((
                alloc::boxed::Box::new(Self {
                    detached: self.detached,
                    capture: trames_linux::CapturedOutput {
                        stdin: self.capture.stdin.clone(),
                        stdout: self.capture.stdout.clone(),
                        stderr: self.capture.stderr.clone(),
                    },
                    ..Default::default()
                }),
                Arc::default(),
            ));
        };
        Some((
            alloc::boxed::Box::new(Self {
                tty: Some(dev.clone()),
                ..Default::default()
            }),
            dev.ready.clone(),
        ))
    }
    fn source_console(&mut self) -> Arc<dyn trames_vfs::ConsoleIo> {
        if let Some(dev) = &self.tty {
            return dev.clone();
        }
        self.capture.source_console()
    }
    fn read_stdin(&mut self, bytes: &mut [u8]) -> trames_shared::io::Result<usize> {
        if let Some(dev) = &self.tty {
            return dev
                .receive(bytes)
                .map_err(|e| io::Error::from_raw_os_error(e.0 as i32));
        }
        let count = self.capture.read_stdin(bytes)?;
        if self.detached && count == 0 && !bytes.is_empty() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(count)
    }
    fn stdin_ready(&mut self) -> io::Result<bool> {
        Ok(self
            .tty
            .as_ref()
            .is_none_or(|dev| dev.poll(ConsoleStream::Input, 1).0 != 0))
    }
    fn terminal_event(&mut self) -> Option<trames_linux::TerminalEvent> {
        self.tty.as_ref()?.event()
    }
    fn host_interest(&mut self, wait: &mut trames_linux::HostWait) -> io::Result<()> {
        if let Some(dev) = &self.tty {
            // A non-PTY session writes straight to the device. Its tasks
            // and their poll registrations may all be gone before the
            // monitor acknowledges the last stdout or stderr bytes.
            // Subscribe to the shared IRQ before flush_output rechecks
            // both heads. No timer or further input is needed to retire.
            if !dev.drained() {
                wait.retain([dev.ready.subscribe(wait.signal())]);
            }
            if dev.has_event() {
                wait.wake().notify()
            }
        }
        Ok(())
    }
    fn flush_output(&mut self) -> io::Result<bool> {
        Ok(self.tty.as_ref().is_none_or(|d| d.drained()))
    }
    fn write(
        &mut self,
        fd: trames_linux::OutputFd,
        bytes: &[u8],
    ) -> trames_shared::io::Result<usize> {
        if let Some(dev) = &self.tty {
            return dev
                .write(
                    match fd {
                        trames_linux::OutputFd::Stdout => ConsoleStream::Output,
                        trames_linux::OutputFd::Stderr => ConsoleStream::Error,
                    },
                    bytes,
                )
                .map_err(|e| io::Error::from_raw_os_error(e.0 as i32));
        }
        self.capture.write(fd, bytes)
    }
    fn host_memory_source(&self) -> Option<trames_memory::PressureSource> {
        Some(Arc::new(|| {
            let (total, reserved) = arena::usage();
            let free = total - reserved;
            trames_memory::PressureMemory {
                total,
                free,
                available: free,
            }
        }))
    }
}
#[unsafe(no_mangle)]
extern "C" fn start_session() -> ! {
    time::init();
    if !boot_cpu() {
        secondary()
    }
    counter::init(time::frequency(), time::counter(), word(1));
    arena::growth::initialize();
    let range = boot_memory();
    if range.len() < 8192 || !range.start.is_multiple_of(4096) || !range.end.is_multiple_of(4096) {
        finish(0xbad0);
    }
    // SAFETY: the trusted monitor has copied the whole input into private
    // RAM. Only new images offer it as writable, supervisor-only NX pages.
    // Initialize the reservation before the first allocation or peer wake.
    let Some(image) = (unsafe {
        arena::boot_input((DIRECT + word(3)) as usize, word(4) as usize, word(18) == 1)
    }) else {
        finish(0xbad0)
    };
    #[cfg(any(arena_probe, session_pause_probe))]
    boot_probe(0);
    #[cfg(session_guard_probe)]
    // Keep the normal Session entry and its linker-resident CPU locals in the image.
    if core::hint::black_box(true) {
        probe_guard();
    }
    #[cfg(session_exit_bench)]
    exit_bench::primary();
    let mut key = [0; 16];
    trames_shared::entropy::fill(&mut key).unwrap();
    assert!(trames_kernel::hash::initialize(key));
    #[cfg(session_scatter_probe)]
    arena::scatter_probe::run(0);
    if !arena::reserve_stacks() {
        finish(0xbad9);
    }

    let count = active_cpus();
    assert!((1..=CPUS).contains(&count));
    let board = Resident::new(NonZeroUsize::new(count).unwrap(), Arc::new(Events));
    if CPUS > 1 {
        while ONLINE.load(core::sync::atomic::Ordering::Acquire) != count {
            let _ = ARRIVAL.wait(|| time::sleep(0));
        }
        assert!(BOARD.set(board.clone()).is_ok());
        for cpu in 1..count {
            interrupt(cpu);
        }
    }
    #[cfg(all(session_write_probe, not(session_scatter_probe)))]
    let mut disk_start = 0;
    #[cfg(all(session_write_probe, not(session_scatter_probe)))]
    let mut disk_end = 0;
    let status = board
        .boot(|| {
            let accelerator = gpu::attach();
            let (vulkan, video) = accelerator.as_ref().map(video::attach).unwrap_or_default();
            let audio = accelerator.as_ref().and_then(audio::attach);
            let caps = audio.as_ref().map_or(0, |a| a.capabilities());
            let options = RuntimeOptions {
                audio_output: caps & 1 != 0,
                audio_input: caps & 2 != 0,
                vulkan_accelerator: vulkan,
                video_accelerator: video.is_some(),
                ..Default::default()
            };
            let mut output = Console::default();
            let launch::Launch {
                mut session,
                #[cfg(session_product)]
                process,
                commands,
                init,
                install,
            } = launch::load(image, options, &output.capture).unwrap_or_else(|err| {
                diagnostic(format_args!("{err}"));
                finish(0xbad6)
            });
            #[cfg(target_arch = "x86_64")]
            if let Some(backend) = accelerator.as_ref().and_then(dxg::attach) {
                session
                    .linux
                    .vfs
                    .enable_dxg(backend)
                    .unwrap_or_else(|_| finish(0xbad6));
            }
            session.media.audio = audio;
            session.media.video = video;
            if let Some(device) = accelerator.filter(|_| vulkan) {
                session.vulkan_display = trames_vulkan::Display::with_device(device);
            }
            let device = console::Device::attach(output.capture.stdin.clone());
            let resident = commands.is_some();
            output.detached = resident && init.is_some();
            #[cfg_attr(not(session_product), allow(unused_mut))]
            let mut terminal = device.is_some() && commands.is_none() || init.is_some();
            if let Some(launch) = commands {
                #[cfg(session_product)]
                let device = if let Some((_, tty)) = &process {
                    terminal = *tty;
                    output.tty = device;
                    console::Device::commands()
                } else {
                    device
                };
                output.commands = Some((device.expect("command device"), launch));
            } else {
                output.tty = device;
            }
            if terminal {
                let mut terminal = trames_session::Terminal::default();
                if output.tty.is_some() {
                    terminal.resize((word(30) >> 16) as u16, word(30) as u16);
                }
                session.enable_terminal(terminal).unwrap();
            }
            // No user instruction has run. Include any changes made by
            // init preparation and terminal setup in the first durable root.
            if let Some(device) = install {
                session
                    .linux
                    .vfs
                    .sync()
                    .and_then(|_| device.publish_install())
                    .unwrap_or_else(|err| {
                        diagnostic(format_args!("disk install {err}"));
                        finish(0xbad8)
                    });
            }
            #[cfg(all(session_write_probe, not(session_scatter_probe)))]
            {
                disk_start = total(|cpu| &cpu.disk_calls);
            }
            disk::running(true);
            #[cfg(session_product)]
            let policy = process.map_or_else(Default::default, |(p, _)| p);
            #[cfg(not(session_product))]
            let policy = Default::default();
            let result = session.run_with_policy(&mut output, u64::MAX, policy);
            disk::quiesce().unwrap_or_else(|err| {
                diagnostic(format_args!("disk drain {err}"));
                finish(0xbad8)
            });
            let status = match result {
                Ok(exit) => exit.code,
                Err(trames_session::RuntimeError::Cancelled) if resident && init.is_none() => 0,
                Err(err) => {
                    diagnostic(format_args!("{err}"));
                    finish(0xbad7)
                }
            };
            #[cfg(all(session_write_probe, not(session_scatter_probe)))]
            {
                disk_end = total(|cpu| &cpu.disk_calls);
            }
            if let Some(service) = output.service.take() {
                service.retire();
            }
            if let Some(driver) = init {
                // SAFETY: the monitor reads the result page after CPU retirement.
                unsafe {
                    (HEADER as *mut u64)
                        .add(31)
                        .write(1 + u64::from(driver.finish()));
                }
            }
            if disk::present() {
                session.linux.vfs.sync().unwrap_or_else(|err| {
                    diagnostic(format_args!("disk sync {err}"));
                    finish(0xbad8)
                });
            }
            let stdout = output.capture.stdout.snapshot();
            // Test-only trailer, emitted after the workload. Never repurpose
            // the monitor's write, TLB, or exit-probe counters.
            #[cfg(session_file_probe)]
            let stdout = {
                let mut bytes = stdout;
                bytes.extend_from_slice(b"TRMMAP02");
                for count in [
                    session
                        .metrics
                        .vm_checkpoint_calls
                        .iter()
                        .copied()
                        .sum::<u64>(),
                    session.metrics.vm_checkpoint_groups,
                    session.metrics.vm_local_syscalls,
                ] {
                    bytes.extend_from_slice(&count.to_le_bytes());
                }
                bytes
            };
            (status, stdout, output.capture.stderr.snapshot())
        })
        .unwrap();
    let (code, stdout, stderr) = status;
    // SAFETY: immutable output allocations remain live through the terminal
    // exit. The monitor validates offsets in its contiguous RAM buffer.
    for (slot, bytes) in [(7, &stdout), (9, &stderr)] {
        let address = if bytes.is_empty() {
            0
        } else {
            arena::terminal(bytes).unwrap_or_else(|| finish(0xbad7)) as u64 - DIRECT
        };
        unsafe {
            (HEADER as *mut u64).add(slot).write(bytes.len() as u64);
            (HEADER as *mut u64).add(slot + 1).write(address);
        }
    }
    arena::drain_local();
    let (capacity, reserved) = arena::usage();
    // SAFETY: boot CPU owns the result page through the terminal exit.
    unsafe {
        (HEADER as *mut u64).add(13).write(capacity as u64);
        (HEADER as *mut u64).add(14).write(reserved as u64);
        (HEADER as *mut u64).add(15).write(arena::peak() as u64);
        (HEADER as *mut usize)
            .add(97)
            .cast::<[usize; 3]>()
            .write(arena::mapping_stats());
        #[cfg(session_write_probe)]
        (HEADER as *mut u64).add(100).cast::<[u64; 8]>().write([
            0x5452414d57525431,
            total(|cpu| &cpu.write_candidates),
            total(|cpu| &cpu.write_marks),
            total(|cpu| &cpu.mapping_edits),
            total(|cpu| &cpu.mapping_kicks),
            total(|cpu| &cpu.cow_splits),
            total(|cpu| &cpu.installs),
            total(|cpu| &cpu.returns),
        ]);
        // 108..110 are register test and CPU feature inputs.
        #[cfg(all(session_write_probe, not(session_scatter_probe)))]
        (HEADER as *mut u64).add(77).cast::<[u64; 3]>().write([
            total(|cpu| &cpu.translations.resumes),
            total(|cpu| &cpu.translations.from_user),
            total(|cpu| &cpu.translations.to_user),
        ]);
        #[cfg(session_write_probe)]
        (HEADER as *mut u64)
            .add(111)
            .write(total(|cpu| &cpu.shared_roots));
        #[cfg(all(session_write_probe, not(session_scatter_probe)))]
        if disk::present() {
            (HEADER as *mut u64).add(112).cast::<[u64; 4]>().write([
                0x5452414d44494f31,
                disk_start,
                disk_end - disk_start,
                total(|cpu| &cpu.disk_calls) - disk_end,
            ]);
        } else {
            (HEADER as *mut u64).add(112).cast::<[u64; 4]>().write([
                0x5452414d50554231,
                total(|cpu| &cpu.translations.explicit),
                total(|cpu| &cpu.translations.indexes),
                total(|cpu| &cpu.translations.drains),
            ]);
        }
        #[cfg(session_scatter_probe)]
        (HEADER as *mut u64)
            .add(77)
            .cast::<[u64; 3]>()
            .write(arena::scatter_probe::stack_pressure());
        #[cfg(session_scatter_probe)]
        (HEADER as *mut u64)
            .add(112)
            .cast::<[u64; 4]>()
            .write(arena::scatter_probe::stack_usage());
        #[cfg(all(session_write_probe, not(session_exit_probe)))]
        (HEADER as *mut u64).add(116).cast::<[u64; 12]>().write([
            0x5452414d544c4231,
            total(|cpu| &cpu.translations.first),
            total(|cpu| &cpu.translations.switches),
            total(|cpu| &cpu.translations.revoked),
            total(|cpu| &cpu.translations.hits),
            total(|cpu| &cpu.translations.detach),
            total(|cpu| &cpu.translations.asid),
            total(|cpu| &cpu.translations.aliases),
            total(|cpu| &cpu.translations.retired),
            total(|cpu| &cpu.translations.freed),
            total(|cpu| &cpu.translations.words),
            total(|cpu| &cpu.translations.epochs),
        ]);
        #[cfg(session_exit_probe)]
        {
            let idle_ticks: u64 = LOCAL.iter().map(|cpu| cpu.idle_ticks.load(Relaxed)).sum();
            let freq = time::frequency().max(1);
            let idle_ns = ((idle_ticks as u128 * 1_000_000_000) / freq as u128) as u64;
            (HEADER as *mut u64).add(116).cast::<[u64; 12]>().write([
                0x5452414d45585431,
                total(|cpu| &cpu.timer_writes),
                total(|cpu| &cpu.timer_cancels),
                total(|cpu| &cpu.timer_fires),
                total(|cpu| &cpu.timer_stale),
                total(|cpu| &cpu.ipi_wake),
                total(|cpu| &cpu.ipi_map),
                total(|cpu| &cpu.ipi_recv),
                idle_ns,
                total(|cpu| &cpu.eoi_count),
                total(|cpu| &cpu.msr_reads),
                total(|cpu| &cpu.msr_writes),
            ]);
        }
        // Versioned extension after the terminal register image. Unlike
        // per-CPU report pages this works on a one-CPU board too.
        (HEADER as *mut u64).add(72).cast::<[u64; 5]>().write([
            0x5452414d53434831,
            total(|cpu| &cpu.renewals),
            total(|cpu| &cpu.residency_ends),
            total(|cpu| &cpu.user_ipis),
            total(|cpu| &cpu.user_devices),
        ]);
    }
    if CPUS > 1 {
        report_cpu();
    }
    finish(code as u64)
}

use alloc::alloc::{alloc_zeroed, dealloc};
use core::{alloc::Layout, ptr::NonNull};
use trames_memory::{HardwareStorage, MemoryError, SharedMapping};
#[repr(C, align(4096))]
struct Frame([u8; 4096]);
const PAGE: Layout = Layout::new::<Frame>();
pub(super) struct Page(NonNull<u8>);
// Only original, private user exports may be rehomed for a device pin.
// Table pages, shared providers and imported device pages stay fixed.
struct UserPage(Page, core::sync::atomic::AtomicBool);
struct Block(NonNull<u8>);
const BLOCK_LAYOUT: Layout = match Layout::from_size_align(1 << 21, 1 << 21) {
    Ok(layout) => layout,
    Err(_) => panic!("invalid block geometry"),
};
impl Drop for Block {
    fn drop(&mut self) {
        // SAFETY: this is the allocation owned by the last block or subpage.
        unsafe { dealloc(self.pointer(), BLOCK_LAYOUT) }
    }
}
// SAFETY: same lifetime and user access protocol as Page. The allocation
// is never published before all bytes have been initialized.
unsafe impl Send for Block {}
unsafe impl Sync for Block {}
unsafe impl HardwareStorage for Block {
    fn pointer(&self) -> *mut u8 {
        self.0.as_ptr()
    }
    fn physical_address(&self) -> u64 {
        physical(self.pointer())
    }
    fn begin_host_access(&self) {}
    fn end_host_access(&self) {}
}
unsafe impl trames_memory::HardwareRange for Block {
    fn relocatable_subpages(&self) -> bool {
        true
    }
    fn len(&self) -> usize {
        BLOCK_LAYOUT.size()
    }
    fn resident_bytes(&self) -> usize {
        BLOCK_LAYOUT.size()
    }
}
impl Page {
    pub(super) fn block() -> Result<Arc<dyn trames_memory::HardwareRange>, MemoryError> {
        // SAFETY: exclusively owned run. The arena can fall back to a
        // scattered kernel mapping, which cannot back a hardware block.
        let block = Block(
            NonNull::new(unsafe { alloc::alloc::alloc(BLOCK_LAYOUT) }).ok_or(MemoryError::Limit)?,
        );
        let ptr = block.pointer() as usize;
        if arena::direct_page(ptr) != ptr {
            return Err(MemoryError::Limit);
        }
        // Aligned runs cannot straddle the board's aligned MMIO hole.
        unsafe {
            block.pointer().write_bytes(0, BLOCK_LAYOUT.size());
        }
        Ok(Arc::new(block))
    }
    fn new() -> Result<Self, MemoryError> {
        // SAFETY: owned supervisor allocation, released only after the last alias.
        NonNull::new(unsafe { alloc_zeroed(PAGE) })
            .map(Self)
            .ok_or(MemoryError::Limit)
    }
    pub(super) fn import(mapping: SharedMapping) -> Result<Arc<dyn HardwareStorage>, MemoryError> {
        let ptr = mapping.pointer() as usize;
        let len = PAGE.size();
        let offset = mapping.allocation_offset();
        if !ptr.is_multiple_of(len)
            || offset
                .checked_add(len)
                .is_none_or(|n| n > mapping.allocation_len())
            || (mapping.allocation_pointer() as usize).checked_add(offset) != Some(ptr)
        {
            return Err(MemoryError::InvalidRange);
        }
        // The SharedMapping pins the whole allocation. Resolve precisely
        // this page even if consecutive aliases have unrelated PFNs.
        let ptr = arena::direct_page(ptr);
        let offset = (ptr as u64)
            .checked_sub(DIRECT)
            .ok_or(MemoryError::BackingIo(95))?;
        let pa = ram::physical(offset);
        if ram::descriptor(pa)
            .is_none_or(|frame| frame.direct() != ptr || frame.table_shift().is_some())
        {
            return Err(MemoryError::BackingIo(95));
        }
        Ok(Arc::new(Imported(mapping, pa)))
    }
    pub(super) fn export(data: Option<&[u8]>) -> Result<Arc<dyn HardwareStorage>, MemoryError> {
        let Some(bytes) = data else {
            return Ok(Arc::new(UserPage(Self::new()?, false.into())));
        };
        if bytes.len() != PAGE.size() {
            return Err(MemoryError::InvalidRange);
        }
        // SAFETY: the live source cannot alias a fresh allocation. Initialize
        // the entire page before publishing it. No partial copy or zero tail.
        let page = unsafe {
            let ptr = NonNull::new(alloc::alloc::alloc(PAGE)).ok_or(MemoryError::Limit)?;
            ptr.as_ptr()
                .copy_from_nonoverlapping(bytes.as_ptr(), PAGE.size());
            Self(ptr)
        };
        Ok(Arc::new(UserPage(page, false.into())))
    }
}

// SAFETY: private exports obey Page's original-mm lifetime. Relocation
// requires stopped execution and exclusive byte access. Old PTEs retain
// this allocation until the joined mapping journal withdraws them before
// reentry. A subsequent fault imports the new canonical RAM instead.
unsafe impl HardwareStorage for UserPage {
    fn pointer(&self) -> *mut u8 {
        self.0.pointer()
    }
    fn physical_address(&self) -> u64 {
        self.0.physical_address()
    }
    fn is_live(&self) -> bool {
        !self.1.load(Relaxed)
    }
    fn relocatable(&self) -> bool {
        self.is_live()
    }
    unsafe fn retire_for_relocation(&self) -> bool {
        !self.1.swap(true, Relaxed)
    }
    fn begin_host_access(&self) {}
    fn end_host_access(&self) {}
}
impl Drop for Page {
    fn drop(&mut self) {
        // SAFETY: unique owner of this exact allocation.
        unsafe { dealloc(self.pointer(), PAGE) }
    }
}
// SAFETY: ownership and lifetime only, no Rust byte references here.
// The original mm governs byte loans and mapping lifetime. Each
// hardware translation holds a strong reference through local detach.
unsafe impl Send for Page {}
unsafe impl Sync for Page {}
unsafe impl HardwareStorage for Page {
    fn pointer(&self) -> *mut u8 {
        self.0.as_ptr()
    }
    fn physical_address(&self) -> u64 {
        physical(self.pointer())
    }
    fn begin_host_access(&self) {}
    fn end_host_access(&self) {}
}

/// A page table remains typed while cached by a dormant CPU. A reclaimed
/// table becomes ordinary allocator storage only after its last owner drops.
pub(crate) struct TablePage(Page);
impl TablePage {
    pub(crate) fn new(shift: u32) -> Result<Self, MemoryError> {
        let page = Page::new()?;
        let frame = ram::descriptor(page.physical_address()).ok_or(MemoryError::InvalidRange)?;
        // SAFETY: fresh whole-page allocation, no descriptor published yet.
        unsafe { frame.claim_table(shift) };
        Ok(Self(page))
    }
}
impl core::ops::Deref for TablePage {
    type Target = Page;
    fn deref(&self) -> &Page {
        &self.0
    }
}
impl Drop for TablePage {
    fn drop(&mut self) {
        let frame = ram::descriptor(self.0.physical_address()).expect("pinned page table");
        // SAFETY: Pin has completed any deferred TLB retirement. The inner
        // Page still holds the allocation until after this destructor.
        unsafe { frame.release_table() };
    }
}

/// Keep the original resident page (including its quota and any external
/// publication token) for as long as a hardware entry can refer to it.
struct Imported(SharedMapping, u64);
// SAFETY: same mm byte domain and pins as Page. Import accepts only complete
// aligned resident pages from our RAM pools. Permissions remain with the
// original SharedPage and the fault admission, including read-only storage.
unsafe impl HardwareStorage for Imported {
    fn pointer(&self) -> *mut u8 {
        self.0.pointer()
    }
    fn physical_address(&self) -> u64 {
        self.1
    }
    fn shared_mapping(&self) -> Option<SharedMapping> {
        Some(self.0.clone())
    }
    fn begin_host_access(&self) {}
    fn end_host_access(&self) {}
}

#[cfg(arena_probe)]
fn boot_probe(cpu: usize) {
    arena::probe::run(cpu);
}

// Deschedule the exclusive owner at a real short-lock boundary. The peer
// must fail bounded admission and progress on an independent object.
#[cfg(session_pause_probe)]
fn boot_probe(cpu: usize) {
    use core::sync::atomic::Ordering::{Acquire, Release};
    use trames_shared::spin::SpinLock;
    static GATE: SpinLock<u32> = SpinLock::new(0);
    static OTHER: SpinLock<u32> = SpinLock::new(0);
    static STEP: AtomicUsize = AtomicUsize::new(0);
    let wait = |n| {
        for _ in 0..100_000_000 {
            if STEP.load(Acquire) >= n {
                return;
            }
            core::hint::spin_loop();
        }
        finish(0xbad9)
    };
    let local = trames_guest_preemption();
    if cpu == 0 {
        let mut guard = GATE.try_lock(local, 0).unwrap();
        *guard = 1;
        STEP.store(1, Release);
        wait(2);
        drop(guard);
        STEP.store(3, Release);
        wait(4);
    } else {
        wait(1);
        assert!(GATE.try_lock(local, 12).is_none());
        *OTHER.try_lock(local, 0).unwrap() = 1;
        STEP.store(2, Release);
        wait(3);
        assert_eq!(*GATE.try_lock(local, 0).unwrap(), 1);
        STEP.store(4, Release);
    }
}

#[cfg(session_guard_probe)]
fn probe_guard() {
    // The first page below the stack must fault. Use asm to avoid creating
    // a Rust pointer to an unmapped object, even in this negative control.
    unsafe {
        let guard = stack_top() - (2 << 20) - 8;
        #[cfg(target_arch = "aarch64")]
        core::arch::asm!("str xzr, [{}]", in(reg) guard, options(nostack));
        #[cfg(target_arch = "x86_64")]
        core::arch::asm!("mov qword ptr [{}], 0", in(reg) guard, options(nostack));
        finish(0xbad9)
    }
}
