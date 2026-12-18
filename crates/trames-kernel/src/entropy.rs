// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux random output and optional supplemental input for a seeded VM.
//! Caller input never substitutes for provider bytes or earns entropy credit.
#[cfg(feature = "guest-entropy")]
use sha2::{Digest, Sha256};

pub use trames_shared::entropy::{fill, uuid, Unavailable};

use crate::user_access::Failure;
use trames_execution::GuestAbi as _;
use trames_memory::{CpuMemory, ADDRESS_LIMIT, PAGE_SIZE};

/// Refresh from the physical source on the first request after a minute or
/// a counter regression. No timer, polling or byte quota is involved.
#[cfg(feature = "guest-crng")]
pub fn reseed_due(previous: u64, ticks: u64, frequency: u64) -> bool {
    ticks < previous || ticks - previous >= frequency.saturating_mul(60)
}

/// The first half-block replaces the CPU key before any output is exposed.
/// The caller owns both buffers exclusively. Fail closed on an unseeded
/// board. Nothing here depends on the user task, time or CPU number.
#[cfg(feature = "guest-crng")]
pub fn generate(key: &mut [u8; 32], output: &mut [u8]) -> Result<(), Unavailable> {
    use rand_chacha::{
        rand_core::{RngCore, SeedableRng},
        ChaCha20Rng,
    };
    if output.is_empty() {
        return Ok(());
    }
    if *key == [0; 32] {
        return Err(Unavailable);
    }
    let mut generator = ChaCha20Rng::from_seed(*key);
    generator.fill_bytes(key);
    generator.fill_bytes(output);
    // SAFETY: replace the full scratch generator (including buffered bytes)
    // with an unused empty instance. It has no resources needing destruction.
    const { assert!(!core::mem::needs_drop::<ChaCha20Rng>()) };
    unsafe { core::ptr::write_volatile(&mut generator, ChaCha20Rng::from_seed([0; 32])) };
    Ok(())
}

/// getrandom(2) checks flags and the address extent before touching user
/// memory. A later fault returns the completed prefix. Deployment transfers
/// may also stop at a provider boundary or suspend on a backing page.
pub struct Request {
    address: u64,
    length: usize,
    copied: usize,
}
impl Request {
    pub fn new(args: [u64; 6]) -> Result<Self, u32> {
        Self::with_range(args, |address, len| {
            let base = address & crate::GuestAbi::FAULT_ADDRESS_MASK;
            let limit = crate::GuestAbi::ADDRESS_LIMIT;
            (base < limit && len as u64 <= limit - base).then_some(base)
        })
    }

    // A hosted caller can select a different ABI per memory view. Check the
    // original pointer before stripping any bits, including on zero length.
    pub fn from_user(args: [u64; 6], memory: &impl CpuMemory) -> Result<Self, u32> {
        Self::with_range(args, |address, len| {
            memory.check_user_range(address, len).ok()?;
            Some(memory.user_pointer(address))
        })
    }

    fn with_range(
        [base, count, flags, ..]: [u64; 6],
        range: impl FnOnce(u64, usize) -> Option<u64>,
    ) -> Result<Self, u32> {
        let flags = flags as u32;
        if flags & !7 != 0 || flags & 6 == 6 {
            return Err(22);
        }
        let length = count.min(crate::files::iovec::MAX_RW_COUNT as u64) as usize;
        let base = range(base, length).ok_or(14u32)?;
        if base >= ADDRESS_LIMIT || length as u64 > ADDRESS_LIMIT - base {
            return Err(14);
        }
        Ok(Self {
            address: base,
            length,
            copied: 0,
        })
    }

    pub fn copied(&self) -> usize {
        self.copied
    }

    pub fn progress<F>(
        &mut self,
        mut transfer: impl FnMut(u64, usize) -> Result<usize, Failure<F>>,
    ) -> Result<Result<u64, u32>, F> {
        while self.copied < self.length {
            let address = self.address + self.copied as u64;
            let max = (self.length - self.copied).min((PAGE_SIZE - address % PAGE_SIZE) as usize);
            match transfer(address, max) {
                Ok(n) => {
                    assert!(n > 0 && n <= max);
                    self.copied += n;
                }
                Err(Failure::Page(fault)) => return Err(fault),
                Err(Failure::Error(e)) if self.copied == 0 => return Ok(Err(e)),
                Err(Failure::Error(_)) => break,
            }
        }
        Ok(Ok(self.copied as u64))
    }
}

pub const BITS: u32 = 256;
pub const BLOCK: usize = 32;

#[cfg(feature = "guest-entropy")]
#[derive(Clone, Copy, Default)]
pub struct Supplement(Option<[u8; BLOCK]>);

#[cfg(feature = "guest-entropy")]
impl Supplement {
    pub const EMPTY: Self = Self(None);
    pub fn absorb(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.0 = Some(
                Sha256::new()
                    .chain_update(self.0.unwrap_or_default())
                    .chain_update(bytes)
                    .finalize()
                    .into(),
            );
        }
    }
    pub fn active(self) -> bool {
        self.0.is_some()
    }
    /// Each block consumes a full, previously unused provider block.
    pub fn combine(self, fresh: &[u8; BLOCK]) -> [u8; BLOCK] {
        match self.0 {
            None => *fresh,
            Some(seed) => Sha256::new()
                .chain_update(fresh)
                .chain_update(seed)
                .finalize()
                .into(),
        }
    }
}

#[cfg(all(test, feature = "guest-entropy"))]
mod tests {
    use super::*;
    #[test]
    fn user_seed_is_supplemental_and_cumulative() {
        let mut mix = Supplement::EMPTY;
        mix.absorb(&[]);
        assert!(!mix.active());
        assert_eq!(mix.combine(&[3; 32]), [3; 32]);
        mix.absorb(b"first");
        assert!(mix.active());
        let first = mix.combine(&[3; 32]);
        assert_ne!(first, mix.combine(&[4; 32]));
        mix.absorb(b"second");
        assert_ne!(first, mix.combine(&[3; 32]));
        let mut second = Supplement::EMPTY;
        second.absorb(b"second");
        assert_ne!(second.combine(&[3; 32]), mix.combine(&[3; 32]));
    }
}
