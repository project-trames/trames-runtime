// SPDX-License-Identifier: GPL-3.0-or-later
//! Boot the supplied static ELF. The boot protocol supplies immutable file
//! bytes and a private, writable, NX window, never user PTEs for the image.
use crate::finish;
use core::{arch::asm, ptr, slice};
use trames_execution::{
    elf::{Header, PAGE_SIZE, PH_SIZE},
    X86_64Abi,
};

const BASE: u64 = 0x180000;
const END: u64 = 0x190000;
const PAGES: usize = ((END - BASE) / PAGE_SIZE) as usize;
const NX: u64 = 1 << 63;
pub const SP: u64 = 0x1eff00;

pub fn probe() -> bool {
    // SAFETY: the fixed boot record is immutable and supervisor-only.
    unsafe { (0x11f008 as *const u64).read() == 0 }
}

#[no_mangle]
extern "C" fn load_user() -> u64 {
    super::time::init();
    super::quantum::init();
    // SAFETY: fixed supervisor-only boot record and immutable file window.
    let size = unsafe { (0x11f000 as *const usize).read() };
    if size > 0x50000 {
        finish(0xe001)
    }
    let bytes = unsafe { slice::from_raw_parts(0x120000 as *const u8, size) };
    let header = Header::<X86_64Abi>::parse(bytes, 0).unwrap_or_else(|_| finish(0xe002));
    if header.dynamic || header.interpreter.is_some() {
        finish(0xe003)
    }

    // Reject overlapping pages and segments outside the reserved window.
    // Do not expose a partial image if a later header fails validation.
    let mut segments = [None; PAGES];
    let mut used = 0usize;
    let mut leaves = [0u64; PAGES];
    let layout = header
        .plan(|s| {
            if s.base < BASE || s.base + s.size > END || used == PAGES {
                finish(0xe004)
            }
            let (_, _, file_pages) = s.file_range(bytes.len());
            let (file, anon) = s.protections::<X86_64Abi>();
            for offset in (0..s.size).step_by(PAGE_SIZE as usize) {
                let va = s.base + offset;
                let leaf = &mut leaves[((va - BASE) / PAGE_SIZE) as usize];
                let p = if offset < file_pages { file } else { anon };
                if *leaf != 0 || !p.read || (p.write && p.execute) {
                    finish(0xe005)
                }
                *leaf = va | 5 | if p.write { 2 } else { 0 } | if p.execute { 0 } else { NX };
            }
            segments[used] = Some(s);
            used += 1;
        })
        .unwrap_or_else(|_| finish(0xe006));

    let mut phdr = None;
    for s in segments.into_iter().flatten() {
        let (start, end, _) = s.file_range(bytes.len());
        let data = &bytes[start..end];
        // SAFETY: the validated, disjoint destination spans the full mapped
        // pages. It cannot alias the file, initial stacks or kernel memory.
        unsafe {
            let dst = s.base as *mut u8;
            ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
            dst.add(data.len())
                .write_bytes(0, s.size as usize - data.len());
        }
        if phdr.is_none() && start <= layout.phoff && layout.phend <= end {
            phdr = Some(s.base + (layout.phoff - start) as u64);
        }
    }
    let phdr = phdr.unwrap_or_else(|| finish(0xe007));
    const NAME: u64 = SP + 0xf0;
    let stack = [
        1,
        NAME,
        0,
        0, // argc, argv, envp
        3,
        phdr,
        4,
        PH_SIZE as u64,
        5,
        u64::from(layout.phnum),
        6,
        PAGE_SIZE,
        9,
        layout.entry,
        31,
        NAME,
        0,
        0,
    ];
    // SAFETY: the top 256 bytes are reserved for the initial task. No
    // user thread can run before this single-CPU publication completes.
    unsafe {
        ptr::copy_nonoverlapping(stack.as_ptr(), SP as *mut u64, stack.len());
        ptr::copy_nonoverlapping(b"/init\0".as_ptr(), NAME as *mut u8, 6);
        for (i, leaf) in leaves.into_iter().enumerate() {
            let addr = BASE + i as u64 * PAGE_SIZE;
            let slot = (0x4000 + addr / PAGE_SIZE * 8) as *mut u64;
            slot.write_volatile(leaf);
            asm!("invlpg [{}]", in(reg) addr, options(nostack, preserves_flags));
        }
    }
    super::anonymous::init();
    super::smp::exercise_translations();
    layout.entry
}
