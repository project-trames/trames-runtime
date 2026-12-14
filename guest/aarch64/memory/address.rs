// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-vCPU dynamic images. Each bank owns one leaf table per 2 MiB,
//! sparse private frames and a stack. Only EL1 sees the direct aliases.
//! Stage 2 supplies storage, never a user translation or file-fault handler.
use super::{clean_code, irq, leaf, sync_code, user_page, Permissions, PAGE_SIZE, PXN, UXN};
use crate::exec::{BASE, SIZE};
use core::{
    arch::asm,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

mod backing;
mod pages;
pub(crate) use backing::{changed, Frame as FileFrame};
pub(super) use pages::admit;
pub(crate) use pages::fault_signal;
pub use pages::{brk, install, mapping};
pub(crate) use pages::{has_cold, has_shared_writer, missing};
pub(crate) use pages::{release_files, retire_files, Mapping, Source};

pub const BANKS: usize = 4;
const EXEC: u64 = 640 << 20;
const FIRST: u64 = 256 << 20;
const BLOCK: u64 = 2 << 20;
const ENTRIES: usize = (SIZE / PAGE_SIZE) as usize;
const TABLES: u64 = 20 << 20;
const METADATA: u64 = 22 << 20;
const POOLS: u64 = 24 << 20;
const STACKS: u64 = 26 << 20;
const EXTENDED_END: u64 = 124 << 20;
pub(crate) fn usage() -> (usize, usize, usize) {
    let (files, held) = backing::usage();
    let (heap, used) = crate::arena::usage();
    let private = pages::private_bytes();
    // Only reusable frame and heap grants. Exclude archive, tables,
    // reserved stacks and exec staging, none of which can satisfy faults.
    let total = BANKS * SIZE as usize + files + heap;
    (total, total - private - held - used, private)
}
pub fn extended_heap() -> bool {
    // Immutable EL1 launch record. Older providers only back through 28 MiB.
    unsafe { (0x11f0b0 as *const u64).read() == EXTENDED_END }
}
// The original 10 MiB archive has its own boot-time directory entries.
// Larger images use a disjoint read-only window between GIC and user RAM.
const ARCHIVE: usize = 192 << 20;
pub(crate) fn archive_window() -> core::ops::Range<usize> {
    // SAFETY: immutable launch record, zero on the legacy provider.
    let bytes = unsafe { (0x11f0b8 as *const usize).read() };
    if bytes == 0 || bytes == 10 << 20 {
        return 8 << 20..18 << 20;
    }
    if !(12 << 20..=64 << 20).contains(&bytes) || !bytes.is_multiple_of(BLOCK as usize) {
        crate::finish(0xe011)
    }
    ARCHIVE..ARCHIVE + bytes
}
const _: () = assert!(ARCHIVE + (64 << 20) <= FIRST as usize);
const STACK: u64 = 0x1d2000;
pub const STACK_SIZE: usize = 0x1f0000 - STACK as usize;
const _: () = assert!(
    TABLES + BANKS as u64 * ENTRIES as u64 * 8 <= METADATA
        && METADATA + BANKS as u64 * size_of::<pages::Map>() as u64 <= POOLS
        && FIRST + BANKS as u64 * SIZE <= BASE
        && BASE + SIZE <= EXEC
        && EXEC + BANKS as u64 * SIZE <= 1 << 30
);
// Process identity and translation owner differ during vfork. The
// original process remains parked until exec commits or its child exits.
static OWNER: AtomicUsize = AtomicUsize::new(0);
pub fn owner_id() -> usize {
    OWNER.load(Relaxed)
}
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

fn scratch_enabled() -> bool {
    // SAFETY: immutable EL1 launch record, zero on older runners.
    unsafe { (0x11f0a0 as *const u64).read() == EXEC }
}

/// # Safety
/// The caller holds the single-vCPU Files borrow exclusively and drops
/// this slice before scheduling. No other scratch borrow may be live.
pub(crate) unsafe fn scratch<'a>() -> &'a mut [u8] {
    if !scratch_enabled() {
        return &mut [];
    }
    // SAFETY: init maps one disjoint EL1 window per process. Use the
    // process bank even when vfork borrows its parent's translations.
    unsafe {
        core::slice::from_raw_parts_mut((EXEC + bank() as u64 * SIZE) as *mut u8, SIZE as usize)
    }
}

pub(super) fn init() {
    // SAFETY: first CPU before EL0 or secondary tasks. Provider-created
    // anonymous ranges are fresh and zero-filled, including all L3s.
    unsafe {
        let windows = SIZE * BANKS as u64;
        let scratch_end = if scratch_enabled() {
            EXEC + windows
        } else {
            EXEC
        };
        let end = if extended_heap() {
            EXTENDED_END
        } else {
            28 << 20
        };
        let archive = archive_window();
        if archive.start == ARCHIVE {
            for addr in archive.step_by(BLOCK as usize) {
                let entry = directory(addr as u64);
                assert_eq!(entry.read_volatile(), 0);
                entry.write_volatile(addr as u64 | PXN | UXN | 0x781);
            }
        }
        for addr in (TABLES..end)
            .step_by(BLOCK as usize)
            .chain((FIRST..FIRST + windows).step_by(BLOCK as usize))
            .chain((EXEC..scratch_end).step_by(BLOCK as usize))
            .chain(
                (backing::BASE..if backing::enabled() {
                    backing::END
                } else {
                    backing::BASE
                })
                    .step_by(BLOCK as usize),
            )
        {
            directory(addr).write_volatile(addr | PXN | UXN | 0x701);
        }
        for addr in (STACK..0x1e0000).step_by(PAGE_SIZE as usize) {
            assert_eq!(leaf(addr).read_volatile(), 0);
            leaf(addr).write_volatile(user_page(addr, Permissions::RW));
        }
        install_tables(0);
        asm!("dsb ishst", "isb", options(nostack));
        crate::arena::extend(
            (STACKS as usize + BANKS * STACK_SIZE).next_multiple_of(65536),
            28 << 20,
            if extended_heap() {
                28 << 20..84 << 20
            } else {
                POOLS as usize..STACKS as usize
            },
            84 << 20..end.max(84 << 20) as usize,
        );
    }
}
pub fn bank() -> usize {
    ACTIVE.load(Relaxed)
}
pub(super) fn contains(va: u64) -> bool {
    (BASE..BASE + SIZE).contains(&va)
}
fn directory(va: u64) -> *mut u64 {
    (0x3000 + 8 * (va >> 21)) as *mut u64
}
fn table(id: usize) -> *mut u64 {
    (TABLES + id as u64 * ENTRIES as u64 * 8) as *mut u64
}
pub(super) fn entry(va: u64) -> *mut u64 {
    table(owner_id()).wrapping_add(((va - BASE) / PAGE_SIZE) as usize)
}
fn stack(id: usize) -> u64 {
    if id == 0 {
        STACK
    } else {
        STACKS + id as u64 * STACK_SIZE as u64
    }
}
fn private(id: usize, i: usize) -> u64 {
    FIRST + id as u64 * SIZE + i as u64 * PAGE_SIZE
}
pub(super) fn init_heap(heap: u64) {
    pages::init_heap(heap);
}

#[inline(never)]
pub fn fork(id: usize) {
    assert!(id != 0 && id < BANKS && id != owner_id() && crate::exec::enabled() && !irq::pair());
    // SAFETY: child bank is inactive. Its previous translations have
    // already been retired by detach, and ownership has not been published.
    unsafe {
        core::ptr::copy_nonoverlapping(STACK as *const u8, stack(id) as *mut u8, STACK_SIZE);
    }
    pages::fork(id);
    sync_code();
}

unsafe fn install_tables(id: usize) {
    for offset in (0..SIZE).step_by(BLOCK as usize) {
        // SAFETY: boot or detach left each of these entries invalid.
        unsafe {
            directory(BASE + offset)
                .write_volatile((table(id) as u64 + offset / PAGE_SIZE * 8) | 3);
        }
    }
}

fn detach() {
    // SAFETY: EL1 owns all tables. Retire stale user and stack aliases
    // before changing bank or recycling any backing storage.
    unsafe {
        for offset in (0..SIZE).step_by(BLOCK as usize) {
            directory(BASE + offset).write_volatile(0);
        }
        for offset in (0..STACK_SIZE).step_by(PAGE_SIZE as usize) {
            leaf(STACK + offset as u64).write_volatile(0);
        }
        asm!(
            "dsb ishst",
            "tlbi vmalle1",
            "dsb ish",
            "isb",
            options(nostack)
        );
    }
}
fn attach(id: usize) {
    // SAFETY: the old translations have been retired by detach.
    unsafe {
        install_tables(id);
        for offset in (0..STACK_SIZE).step_by(PAGE_SIZE as usize) {
            leaf(STACK + offset as u64)
                .write_volatile(user_page(stack(id) + offset as u64, Permissions::RW));
        }
        asm!("dsb ishst", "isb", options(nostack));
    }
}
pub fn activate(id: usize, owner: usize) {
    assert!(id < BANKS && owner < BANKS);
    ACTIVE.store(id, Relaxed);
    if owner_id() == owner {
        return;
    }
    detach();
    OWNER.store(owner, Relaxed);
    attach(owner);
}
pub fn replace(heap: u64) {
    let id = bank();
    detach();
    OWNER.store(id, Relaxed);
    pages::reset(heap);
    attach(id);
    // SAFETY: the new image owns all stack pages.
    unsafe { (STACK as *mut u8).write_bytes(0, STACK_SIZE) }
}
