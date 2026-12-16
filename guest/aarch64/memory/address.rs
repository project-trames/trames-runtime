// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-vCPU dynamic images. Each bank owns one leaf table per 2 MiB,
//! sparse private frames and a grow-down stack. Only EL1 sees the direct aliases.
//! Stage 2 supplies storage, never a user translation or file-fault handler.
use super::{clean_code, irq, sync_code, Permissions, PAGE_SIZE, PXN, UXN};
use crate::exec::{BASE, SIZE};
use core::{
    arch::asm,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

mod backing;
mod context;
mod frames;
mod pin;
pub(crate) use pin::{DescriptorPages, PinBuilder, PinnedPages};
mod ring;
pub(crate) use ring::RingPages;
mod shmem;
mod spaces;
pub(crate) use frames::StagedPage;
pub(crate) use spaces::reserve_space;
pub(crate) fn stack_room(sp: u64) -> bool {
    let pages = (sparse::STACK_TOP - sp).div_ceil(PAGE_SIZE) as usize;
    frames::room(
        pages + pages.div_ceil(512) + pages.div_ceil(512 * 512) + pages.div_ceil(512 * 512 * 512),
    )
}
pub(crate) fn audit_frames() {
    assert_eq!(frames::bytes(), (0, 0));
    assert_eq!(frames::reserved(), 0);
    assert_eq!(frames::shmem_bytes(), (0, 0));
}
pub(super) use context::{invalidate, low_entry};
mod pages;
pub(crate) use pages::space_identity;
pub(crate) use pages::{
    bind_image, footprint, get_auxv, membarrier, name_area, save_auxv, shared_word, thp, Maps,
    AUX_BYTES,
};
mod sparse;
pub(crate) use sparse::{page_table_kb, peak, prepare_stack, set_stack_limit, STACK_TOP, STREAMS};
// Initial threads-max policy budgets one eighth of the frame grants
// at a nominal 16 KiB per task. Actual allocation stays demand-driven.
pub(crate) const DEFAULT_THREADS: u32 =
    (SEGMENTS * (SIZE as usize + sparse::CAPACITY) / (8 * 16384)) as u32;
pub(crate) const ADDRESS_BYTES: u64 = SIZE + sparse::SIZE;
pub(crate) use backing::{changed, Frame as FileFrame};
pub(crate) use pages::fault_signal;
pub(super) use pages::{admit, resolve};
pub use pages::{brk, install, mapping, mdwe};
pub(crate) use pages::{has_cold, has_shared_writer, missing};
pub(crate) use pages::{release_files, retire_files, Mapping, Source};

const SEGMENTS: usize = 16;
// Tag every dynamic user leaf, including read-only aliases, zero pages
// and execute-only pages. Static SMP translations remain global.
fn user_page(frame: u64, rights: Permissions) -> u64 {
    const NG: u64 = 1 << 11;
    match super::user_page(frame, rights) {
        0 => 0,
        pte => pte | NG,
    }
}
// Each 1 GiB L1 block is a sparse EL1-only direct map. L3 entries
// expose individual private frames to EL0.
const FIRST: u64 = 12 << 30;
const POOL: u64 = SEGMENTS as u64 * SIZE;
const BLOCK: u64 = 2 << 20;
const ENTRIES: usize = (SIZE / PAGE_SIZE) as usize;
// The linked kernel occupies a separate L2 slot just above the ELF window.
const KERNEL_TEXT: u64 = 260 << 20;
// The final grant extends to the IPS=36 limit set by entry.S.
const INDEX: usize = 1 << 30;
fn index_bytes(bytes: usize) -> usize {
    (bytes / 512 * size_of::<u32>()).next_multiple_of(BLOCK as usize)
}
const ARCHIVE: usize = (sparse::GRANT + sparse::BYTES) as usize;
const ARCHIVE_MAX: usize = (1usize << 36) - ARCHIVE;
const TABLES: u64 = 400 << 20;
const SMALL_HEAP: usize = 412 << 20;
const HEAP: usize = 414 << 20;
const EXTENDED_END: u64 = 510 << 20;
pub(crate) fn usage() -> (usize, usize, usize, usize, usize, usize) {
    let (shared, indices) = frames::shmem_bytes();
    let (files, held) = backing::usage();
    let (heap, used) = crate::arena::usage();
    let (resident, cached) = frames::bytes();
    let dynamic = spaces::live().map(sparse::table_pages).sum::<usize>() * PAGE_SIZE as usize;
    // Only reusable frame and heap grants. Exclude archive, permanent tables,
    // reserved stacks and exec staging, none of which can satisfy faults.
    let total = SEGMENTS * (SIZE as usize + sparse::CAPACITY) + files + heap;
    (
        total,
        total - resident - held - used - frames::reserved() * PAGE_SIZE as usize,
        resident - cached - dynamic - shared - indices,
        cached,
        dynamic + spaces::live().count() * sparse::PERMANENT * PAGE_SIZE as usize,
        shared,
    )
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
    let archive = unsafe { (0x11f0d8 as *const usize).read() };
    let index = unsafe { (0x11f0e0 as *const usize).read() };
    let length = unsafe { (0x11f0e8 as *const usize).read() };
    if archive != ARCHIVE
        || index != INDEX
        || grant != sparse::GRANT
        || !extended_heap()
        || !(10 << 20..=ARCHIVE_MAX).contains(&bytes)
        || !backing::valid((ARCHIVE + bytes) as u64, writable())
        || length != index_bytes(bytes)
        || !bytes.is_multiple_of(BLOCK as usize)
    {
        crate::finish(0xe011)
    }
    ARCHIVE..ARCHIVE + bytes
}
pub const STACK_SIZE: usize = trames_kernel::image::DEFAULT_STACK as usize;
const _: () = assert!(
    BASE + SIZE <= KERNEL_TEXT
        && KERNEL_TEXT + BLOCK <= TABLES
        && TABLES + ENTRIES as u64 * 8 <= SMALL_HEAP as u64
        && EXTENDED_END <= crate::ENDPOINT
        && crate::irq::REDIST as u64 + BLOCK <= INDEX as u64
        && ARCHIVE.is_multiple_of(1 << 30)
        && INDEX + ARCHIVE_MAX / 512 * 4 <= 2 << 30
        && POOL.is_multiple_of(1 << 30)
        && FIRST + POOL <= sparse::GRANT
);
// Process identity and translation owner differ during vfork. The
// original process remains parked until exec commits or its child exits.
static OWNER: AtomicUsize = AtomicUsize::new(0);
pub fn owner_id() -> usize {
    OWNER.load(Relaxed)
}
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

fn writable() -> bool {
    // SAFETY: immutable EL1 launch record, zero on older runners.
    unsafe { (0x11f0a0 as *const u64).read() == 1 }
}

pub(super) fn init() {
    // SAFETY: first CPU before EL0 or secondary tasks. Provider-created
    // anonymous ranges are fresh and zero-filled, including all L3s.
    unsafe {
        let archive = archive_window();
        for (addr, size) in [(FIRST, POOL), (sparse::GRANT, sparse::BYTES)] {
            for block in (addr..addr + size).step_by(1 << 30) {
                let l1 = (0x2000 + (block >> 30) * 8) as *mut u64;
                l1.write_volatile(block | PXN | UXN | 0x701);
            }
        }
        for addr in (TABLES..EXTENDED_END).step_by(BLOCK as usize) {
            directory(addr).write_volatile(addr | PXN | UXN | 0x701);
        }
        sparse::initialize(0);
        context::init(archive);
        crate::arena::extend(
            SMALL_HEAP,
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
    (if id == 0 {
        TABLES
    } else {
        spaces::base(id) + spaces::TABLE
    }) as *mut u64
}
pub(super) fn entry(va: u64) -> *mut u64 {
    if sparse::contains(va) {
        return sparse::entry(va);
    }
    table(owner_id()).wrapping_add(((va - BASE) / PAGE_SIZE) as usize)
}
pub(super) fn init_heap(heap: u64) {
    pages::init_heap(heap);
}

#[inline(never)]
pub fn fork(id: usize) {
    assert!(id != 0 && id != owner_id() && crate::exec::enabled() && !irq::pair());
    context::recycle(id);
    pages::fork(id);
    sparse::fork(id);
    // Only AP was tightened in the parent. Publish all RO changes and
    // invalidate its cached permissions once, before either process runs.
    context::recycle(owner_id());
}

pub fn activate(id: usize, owner: usize) {
    debug_assert!(spaces::exists(id) && spaces::exists(owner));
    ACTIVE.store(id, Relaxed);
    if owner_id() == owner {
        return;
    }
    context::select(owner);
    OWNER.store(owner, Relaxed);
}
pub fn replace(heap: u64) {
    crate::interval::exec_peak();
    let id = bank();
    let inherited = pages::inherit();
    // Do not invalidate a vfork parent's borrowed address space.
    context::detach();
    context::recycle(id);
    OWNER.store(id, Relaxed);
    pages::reset(heap, inherited);
    sparse::reset(id);
    context::select(id);
}
