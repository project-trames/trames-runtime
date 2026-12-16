// SPDX-License-Identifier: GPL-3.0-or-later
//! Trusted single-CPU Session boot. No user-mode mappings or syscall services
//! are supplied by the monitor. The board provides a physical entropy page.
use super::{cpu, time, DIRECT};
use alloc::sync::Arc;
use core::{
    num::NonZeroUsize,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};
use trames_session::{MemoryLimits, RuntimeOptions};
#[path = "launch.rs"]
mod launch;
use trames_shared::{spin::Preemption, time::Instant, CpuEvents, Resident};
#[path = "arena.rs"]
#[allow(dead_code)]
mod arena;
#[path = "counter.rs"]
mod counter;

#[cfg(target_arch = "aarch64")]
const BOOT_ARENA: usize = DIRECT as usize + 0x190000;
const HEADER: usize = DIRECT as usize + 0x100000;
pub(super) static PREEMPT: Preemption = Preemption::new();
static WAITS: AtomicUsize = AtomicUsize::new(0);
static PREEMPTIONS: AtomicUsize = AtomicUsize::new(0);
pub(super) fn preempted() {
    PREEMPTIONS.fetch_add(1, Relaxed);
}
static FAULTS: AtomicUsize = AtomicUsize::new(0);
pub(super) fn faulted() {
    FAULTS.fetch_add(1, Relaxed);
}
fn boot_cpu() -> bool {
    true
}
#[unsafe(no_mangle)]
pub fn trames_guest_cpu() -> usize {
    0
}
#[unsafe(no_mangle)]
pub fn trames_guest_preemption() -> &'static Preemption {
    &PREEMPT
}
unsafe extern "C" {
    fn leave_vm(a: u64, b: u64, c: u64, code: u64) -> !;
}
pub(super) fn finish(code: u64) -> ! {
    // SAFETY: terminal MMIO. The monitor destroys the CPU on this exit.
    unsafe {
        leave_vm(
            FAULTS.load(Relaxed) as u64,
            PREEMPTIONS.load(Relaxed) as u64,
            WAITS.load(Relaxed) as u64,
            code,
        )
    }
}
pub(super) fn diagnostic(message: core::fmt::Arguments<'_>) {
    use core::fmt::Write;
    struct Text(usize);
    impl Write for Text {
        fn write_str(&mut self, text: &str) -> core::fmt::Result {
            let n = text.len().min(3071 - self.0);
            // SAFETY: single boot CPU, exclusive tail of its report page.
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
struct Events;
impl CpuEvents for Events {
    fn current(&self) -> usize {
        0
    }
    fn interrupt(&self, _: usize) {
        finish(0xbad4)
    }
    fn sleep(&self, deadline: Option<Instant>) {
        let Some(at) = deadline else {
            // No external event source in the single-CPU RAM launch.
            finish(0xbad5)
        };
        WAITS.fetch_add(1, Relaxed);
        time::sleep(deadline_ticks(at));
    }
}
pub(super) fn word(index: usize) -> u64 {
    // SAFETY: validated launch header in permanently mapped supervisor RAM.
    unsafe { (HEADER as *const u64).add(index).read() }
}
#[unsafe(no_mangle)]
extern "C" fn start_session() -> ! {
    time::init();
    counter::init(time::frequency(), time::counter(), word(1));
    let memory = word(2);
    let base = (DIRECT + word(5)) as usize;
    let end = (DIRECT + memory) as usize;
    let large = end - (40 << 20);
    // SAFETY: immutable packer grants after code, stack and input; all
    // three intervals are exclusive, aligned and initially zero filled.
    unsafe { arena::extend(base, base + (2 << 20), base + (2 << 20)..large, large..end) }
    let mut key = [0; 16];
    trames_shared::entropy::fill(&mut key).unwrap();
    assert!(trames_kernel::hash::initialize(key));
    // SAFETY: trusted launcher places one immutable input before the heap.
    let image =
        unsafe { core::slice::from_raw_parts((DIRECT + word(3)) as *const u8, word(4) as usize) };
    let board = Resident::new(NonZeroUsize::MIN, Arc::new(Events));
    let status = board
        .boot(|| {
            let options = RuntimeOptions {
                memory_limits: MemoryLimits::configured(None, Some(memory as _)).unwrap(),
                ..Default::default()
            };
            let mut output = trames_linux::CapturedOutput::default();
            let mut session = launch::load(image, options, &output).unwrap_or_else(|err| {
                diagnostic(format_args!("{err}"));
                finish(0xbad6)
            });
            let exit = session.run(&mut output, u64::MAX).unwrap_or_else(|err| {
                diagnostic(format_args!("{err}"));
                finish(0xbad7)
            });
            (
                exit.code,
                output.stdout.snapshot(),
                output.stderr.snapshot(),
            )
        })
        .unwrap();
    let (code, stdout, stderr) = status;
    // SAFETY: immutable output allocations remain live through the terminal
    // MMIO. Their physical ranges are validated before the monitor reads them.
    for (slot, bytes) in [(7, &stdout), (9, &stderr)] {
        let address = if bytes.is_empty() {
            0
        } else {
            bytes.as_ptr() as u64 - DIRECT
        };
        unsafe {
            (HEADER as *mut u64).add(slot).write(bytes.len() as u64);
            (HEADER as *mut u64).add(slot + 1).write(address);
        }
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
impl Page {
    pub(super) fn new() -> Result<Self, MemoryError> {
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
        let in_pool = |start: usize, end: usize| {
            ptr >= start && ptr.checked_add(len).is_some_and(|last| last <= end)
        };
        let boot = arena::boot_range();
        if !in_pool(boot.start, boot.end)
            && !in_pool((DIRECT + word(5)) as usize, (DIRECT + word(2)) as usize)
        {
            return Err(MemoryError::BackingIo(95));
        }
        Ok(Arc::new(Imported(mapping)))
    }
    pub(super) fn export(data: Option<&[u8]>) -> Result<Arc<dyn HardwareStorage>, MemoryError> {
        let page = Self::new()?;
        if let Some(bytes) = data {
            if bytes.len() != 4096 {
                return Err(MemoryError::InvalidRange);
            }
            // SAFETY: the allocation is fresh and unpublished.
            unsafe {
                page.pointer()
                    .copy_from_nonoverlapping(bytes.as_ptr(), 4096)
            }
        }
        Ok(Arc::new(page))
    }
}
impl Drop for Page {
    fn drop(&mut self) {
        // SAFETY: unique owner of this exact allocation.
        unsafe { dealloc(self.pointer(), PAGE) }
    }
}
// SAFETY: no references to the bytes. Single-CPU image, user-mode is stopped
// throughout every kernel byte loan. No device accesses these frames.
unsafe impl Send for Page {}
unsafe impl Sync for Page {}
unsafe impl HardwareStorage for Page {
    fn pointer(&self) -> *mut u8 {
        self.0.as_ptr()
    }
    fn physical_address(&self) -> u64 {
        self.pointer() as u64 - DIRECT
    }
    fn begin_host_access(&self) {}
    fn end_host_access(&self) {}
}

/// Keep the original resident page (including its quota and any external
/// publication token) for as long as a hardware entry can refer to it.
struct Imported(SharedMapping);
// SAFETY: same stopped-user-mode exclusion as Page. Import accepts only complete
// aligned resident pages from our RAM pools. Permissions remain with the
// original SharedPage and the fault admission, including read-only storage.
unsafe impl HardwareStorage for Imported {
    fn pointer(&self) -> *mut u8 {
        self.0.pointer()
    }
    fn physical_address(&self) -> u64 {
        self.pointer() as u64 - DIRECT
    }
    fn shared_mapping(&self) -> Option<SharedMapping> {
        Some(self.0.clone())
    }
    fn begin_host_access(&self) {}
    fn end_host_access(&self) {}
}
