// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-CPU dynamic launch only. One provider refill per page, never
//! per request. The cursor belongs to the VM and is not copied by fork.
use crate::entropy::USED;
use core::{cell::Cell, sync::atomic::Ordering::Relaxed};
use trames_kernel::entropy::{uuid, Supplement, BLOCK};

struct Local {
    mix: Cell<Supplement>,
    boot: Cell<Option<[u8; 37]>>,
}
// SAFETY: dynamic launches run on one CPU. No borrow survives a page
// refill, scheduler handoff or user access. Fork shares this instance.
unsafe impl Sync for Local {}
static LOCAL: Local = Local {
    mix: Cell::new(Supplement::EMPTY),
    boot: Cell::new(None),
};

pub(crate) fn identifier(boot: bool) -> [u8; 37] {
    if boot {
        if let Some(line) = LOCAL.boot.get() {
            return line;
        }
    }
    let line = uuid(sample());
    if boot {
        LOCAL.boot.set(Some(line));
    }
    line
}

pub(crate) fn absorb(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let mut seed = LOCAL.mix.get();
    seed.absorb(bytes);
    LOCAL.mix.set(seed);
    // Never reuse even a partially disclosed provider block under a
    // different seed, including the transition from raw to mixed output.
    USED.store(USED.load(Relaxed).next_multiple_of(BLOCK), Relaxed);
}

pub(crate) fn reseed() {
    USED.store(4096, Relaxed);
}

pub fn get(args: [u64; 6]) -> Result<u64, u32> {
    use trames_kernel::user_access::Failure;
    trames_kernel::entropy::Request::new(args)?
        .progress::<core::convert::Infallible>(|address, max| {
            let (count, result) = take(max, |bytes| super::store(address, bytes));
            result.map(|()| count).map_err(Failure::Error)
        })
        .unwrap_or_else(|never| match never {})
}

pub fn sample() -> [u8; 16] {
    let mut data = [0; 16];
    trames_kernel::entropy::fill(&mut data).expect("boot entropy provider");
    data
}

#[unsafe(no_mangle)]
pub fn trames_guest_entropy(data: &mut [u8]) -> Result<(), trames_kernel::entropy::Unavailable> {
    crate::entropy::fill(LOCAL.mix.get(), data)
}

pub(crate) fn take<T>(max: usize, copy: impl FnOnce(&[u8]) -> T) -> (usize, T) {
    crate::entropy::take(LOCAL.mix.get(), max, copy)
}
