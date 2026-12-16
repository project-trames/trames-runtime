// SPDX-License-Identifier: GPL-3.0-or-later
//! One provider page per single-CPU VM. Only an exhausted page rings
//! the physical entropy device. No task-local cursor survives fork.
use core::{
    arch::asm,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};
use trames_kernel::entropy::{Supplement, BLOCK};

pub(crate) static USED: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn fill(
    seed: Supplement,
    data: &mut [u8],
) -> Result<(), trames_kernel::entropy::Unavailable> {
    let mut n = 0;
    while n < data.len() {
        let (count, ()) = take(seed, data.len() - n, |bytes| {
            data[n..n + bytes.len()].copy_from_slice(bytes)
        });
        n += count;
    }
    Ok(())
}

pub(crate) fn take<T>(seed: Supplement, max: usize, copy: impl FnOnce(&[u8]) -> T) -> (usize, T) {
    let mut offset = USED.load(Relaxed);
    if offset == 4096 {
        // SAFETY: no live page borrow or guard. Synchronous device
        // store completes after the provider has replaced the page.
        unsafe {
            #[cfg(target_arch = "x86_64")]
            asm!("out 0xf7, eax",in("eax") 1u32, options(nostack));
            #[cfg(target_arch = "aarch64")]
            asm!("dsb ish","str {value:w}, [{port}]","dmb ish",
                value=in(reg) 1u32,port=in(reg) crate::ENDPOINT as usize + 0x30,options(nostack))
        };
        offset = 0;
    }
    if seed.active() {
        let start = offset % BLOCK;
        let count = max.min(BLOCK - start);
        // SAFETY: aligned block wholly within the current read-only
        // provider page. No page reference escapes the hash operation.
        let fresh = unsafe { &*((crate::ENTROPY + offset - start) as *const [u8; BLOCK]) };
        let block = seed.combine(fresh);
        USED.store(offset + count, Relaxed);
        return (count, copy(&block[start..start + count]));
    }
    let count = max.min(4096 - offset);
    USED.store(offset + count, Relaxed);
    // SAFETY: private callbacks never re-enter the provider. No borrow
    // of a previous page can escape this copy.
    let bytes =
        unsafe { core::slice::from_raw_parts((crate::ENTROPY + offset) as *const u8, count) };
    (count, copy(bytes))
}
