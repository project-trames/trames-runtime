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
mod sparse;
pub(crate) const ADDRESS_BYTES: u64 = SIZE + sparse::SIZE;
pub(crate) use backing::{changed, Frame as FileFrame};
pub(super) use pages::admit;
pub(crate) use pages::fault_signal;
pub use pages::{brk, install, mapping};
pub(crate) use pages::{has_cold, has_shared_writer, missing};
pub(crate) use pages::{release_files, retire_files, Mapping, Source};

pub const BANKS: usize = 4;
// Each 1 GiB L1 block is a sparse EL1-only direct map. L3 entries
// expose individual private frames to EL0, never the staging block.
const FIRST: u64 = 1 << 30;
const EXEC: u64 = 2 << 30;
const BLOCK: u64 = 2 << 20;
const ENTRIES: usize = (SIZE / PAGE_SIZE) as usize;
// The linked kernel occupies a separate L2 slot just above the ELF window.
const KERNEL_TEXT: u64 = 260 << 20;
// The immutable archive follows the distributor and redistributors.
const ARCHIVE: usize = 704 << 20;
const ARCHIVE_MAX: usize = 192 << 20;
const TABLES: u64 = 400 << 20;
const METADATA: u64 = 402 << 20;
const STACKS: u64 = 412 << 20;
const HEAP: usize = 414 << 20;
const EXTENDED_END: u64 = 510 << 20;
pub(crate) fn usage() -> (usize, usize, usize) {
    let (files, held) = backing::usage();
    let (heap, used) = crate::arena::usage();
    let private = pages::private_bytes() + sparse::private_bytes();
    // Only reusable frame and heap grants. Exclude archive, tables,
    // reserved stacks and exec staging, none of which can satisfy faults.
    let total = BANKS * (SIZE as usize + sparse::CAPACITY) + files + heap;
    (total, total - private - held - used, private)
}
fn extended_heap() -> bool {
    // SAFETY: immutable supervisor launch record.
    unsafe { (0x11f0b0 as *const u64).read() == EXTENDED_END }
}
pub(crate) fn archive_window() -> core::ops::Range<usize> {
    // SAFETY: immutable supervisor launch record. Reject old layouts
    // before publishing any of the new supervisor or user translations.
    let bytes = unsafe { (0x11f0b8 as *const usize).read() };
    let grant = unsafe { (0x11f0c0 as *const u64).read() };
    if grant != sparse::GRANT
        || !extended_heap()
        || scratch_enabled() != backing::enabled()
        || !(10 << 20..=ARCHIVE_MAX).contains(&bytes)
        || !bytes.is_multiple_of(BLOCK as usize)
    {
        crate::finish(0xe011)
    }
    ARCHIVE..ARCHIVE + bytes
}
const STACK: u64 = 0x1d2000;
pub const STACK_SIZE: usize = 0x1f0000 - STACK as usize;
const _: () = assert!(
    BASE + SIZE <= KERNEL_TEXT
        && KERNEL_TEXT + BLOCK <= TABLES
        && TABLES + BANKS as u64 * ENTRIES as u64 * 8 <= METADATA
        && METADATA + BANKS as u64 * size_of::<pages::Map>() as u64 <= STACKS
        && STACKS as usize + BANKS * STACK_SIZE <= HEAP
        && EXTENDED_END <= crate::ENDPOINT
        && crate::irq::REDIST + BLOCK as usize <= ARCHIVE
        && (ARCHIVE + ARCHIVE_MAX) as u64 <= backing::BASE
        && backing::END <= FIRST
        && BANKS as u64 * SIZE == 1 << 30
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
        for addr in archive_window().step_by(BLOCK as usize) {
            directory(addr as u64).write_volatile(addr as u64 | PXN | UXN | 0x781);
        }
        for addr in [FIRST, EXEC, sparse::GRANT] {
            if addr != EXEC || scratch_enabled() {
                let l1 = (0x2000 + (addr >> 30) * 8) as *mut u64;
                l1.write_volatile(addr | PXN | UXN | 0x701);
            }
        }
        for addr in (TABLES..EXTENDED_END).step_by(BLOCK as usize).chain(
            (backing::BASE..if backing::enabled() {
                backing::END
            } else {
                backing::BASE
            })
                .step_by(BLOCK as usize),
        ) {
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
            HEAP,
            HEAP..HEAP + (56 << 20),
            HEAP + (56 << 20)..EXTENDED_END as usize,
        );
    }
}
pub fn bank() -> usize {
    ACTIVE.load(Relaxed)
}
pub(super) fn contains(va: u64) -> bool {
    low(va) || sparse::contains(va)
}
fn low(va: u64) -> bool {
    (BASE..BASE + SIZE).contains(&va)
}
fn directory(va: u64) -> *mut u64 {
    (0x3000 + 8 * (va >> 21)) as *mut u64
}
fn table(id: usize) -> *mut u64 {
    (TABLES + id as u64 * ENTRIES as u64 * 8) as *mut u64
}
pub(super) fn entry(va: u64) -> *mut u64 {
    if sparse::contains(va) {
        return sparse::entry(va);
    }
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
    sparse::fork(id);
    sync_code();
}

unsafe fn install_tables(id: usize) {
    sparse::switch(Some(id));
    for offset in (0..SIZE).step_by(BLOCK as usize) {
        // SAFETY: boot or detach left each of these entries invalid.
        unsafe {
            directory(BASE + offset)
                .write_volatile((table(id) as u64 + offset / PAGE_SIZE * 8) | 3);
        }
    }
}

fn detach() {
    sparse::switch(None);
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
    sparse::reset(id);
    attach(id);
    // SAFETY: the new image owns all stack pages.
    unsafe { (STACK as *mut u8).write_bytes(0, STACK_SIZE) }
}
