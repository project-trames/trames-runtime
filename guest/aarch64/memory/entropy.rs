// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-CPU dynamic launch only. One provider refill per page, never
//! per request. The cursor belongs to the VM and is not copied by fork.
use core::{
    arch::asm,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

static USED: AtomicUsize = AtomicUsize::new(0);

pub fn get([base, len, flags, ..]: [u64; 6]) -> Result<u64, u32> {
    let flags = flags as u32;
    if flags & !7 != 0 || flags & 6 == 6 {
        return Err(22);
    }
    let len = len.min(0x7fff_f000);
    let mut done = 0;
    while done < len {
        let address = base.wrapping_add(done);
        let max = ((len - done) as usize).min(4096 - (address as usize & 4095));
        let (count, result) = take(max, |bytes| super::store(address, bytes));
        if let Err(e) = result {
            return if done == 0 { Err(e) } else { Ok(done) };
        }
        done += count as u64;
    }
    Ok(done)
}

pub fn sample() -> [u8; 16] {
    let mut data = [0; 16];
    let mut n = 0;
    while n < data.len() {
        let (count, ()) = take(data.len() - n, |bytes| {
            data[n..n + bytes.len()].copy_from_slice(bytes)
        });
        n += count;
    }
    data
}

fn take<T>(max: usize, copy: impl FnOnce(&[u8]) -> T) -> (usize, T) {
    let mut offset = USED.load(Relaxed);
    if offset == 4096 {
        // SAFETY: no live page borrow or guard. Synchronous device
        // store completes after the provider has replaced the page.
        unsafe {
            asm!("dsb ish","str {value:w}, [{port}]","dmb ish",
                value=in(reg) 1u32,port=in(reg) crate::ENDPOINT as usize + 0x30,options(nostack))
        };
        offset = 0;
    }
    let count = max.min(4096 - offset);
    USED.store(offset + count, Relaxed);
    // SAFETY: private callbacks never re-enter the provider. No borrow
    // of a previous page can escape this copy.
    let bytes = unsafe { core::slice::from_raw_parts((0x132000 + offset) as *const u8, count) };
    (count, copy(bytes))
}
