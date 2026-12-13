// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-thread restartable sequences on the original task's execution boundary.
//! The registration gate is never held across a user copy. An unregistered
//! task takes only a relaxed address check on return to user mode.
use crate::sync::{Lock, ShortLocks};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use trames_execution::GuestAbi;
const ADDRESS_LIMIT: u64 = crate::GuestAbi::ADDRESS_LIMIT;

pub const FEATURE_SIZE: u64 = 28;
pub const ALIGN: u64 = 32;
const PREEMPT: u32 = 1;
const SIGNAL: u32 = 2;
const MIGRATE: u32 = 4;
const UPDATE: u32 = 8;
mod call;
mod resume;
pub use call::Call;
pub use resume::Resume;
#[cfg(feature = "hosted")]
mod hosted;
#[cfg(feature = "hosted")]
pub use hosted::{ResumeError, ResumeProgress, Rseq};
#[cfg(all(test, feature = "hosted"))]
mod tests;

/// A failed fragment can suspend with an owned page dependency, or fail
/// permanently. The deployment applies its original ABI and access rules.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure<F> {
    Page(F),
    Error(u32),
}
pub trait UserMemory {
    type Fault;
    fn load(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Failure<Self::Fault>>;
    fn store(&mut self, address: u64, bytes: &[u8]) -> Result<(), Failure<Self::Fault>>;
}

/// Aligned TLS fields are independent scalar stores. The next index is
/// advanced only after success and survives suspension without a write log.
#[derive(Default)]
struct Ids(u8);
impl Ids {
    fn publish<M: UserMemory>(
        &mut self,
        memory: &mut M,
        address: u64,
        cpu: Option<u32>,
    ) -> Result<(), Failure<M::Fault>> {
        let id = cpu.unwrap_or(0);
        let fields = [(0, id), (4, cpu.unwrap_or(u32::MAX)), (20, 0), (24, id)];
        while let Some(&(offset, value)) = fields.get(self.0 as usize) {
            memory.store(address + offset, &value.to_le_bytes())?;
            self.0 += 1;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Registration {
    address: u64,
    length: u32,
    signature: u32,
}

pub struct RseqFor<P: ShortLocks> {
    address: AtomicU64,
    registration: P::Gate<Option<Registration>>,
    pending: AtomicU32,
    cpu: AtomicU32,
}
impl<P: ShortLocks> Default for RseqFor<P> {
    fn default() -> Self {
        Self {
            address: AtomicU64::new(0),
            registration: P::Gate::from(None),
            pending: AtomicU32::new(0),
            cpu: AtomicU32::new(u32::MAX),
        }
    }
}
impl<P: ShortLocks> RseqFor<P> {
    fn prepare_call(&self, args: [u64; 4]) -> Result<Option<Registration>, u32> {
        let (address, length, flags, signature) =
            (args[0], args[1] as u32, args[2] as u32, args[3] as u32);
        if flags & !1 != 0 {
            return Err(22);
        }
        let mut registration = self.registration.guard();
        if let Some(old) = *registration {
            if old.address != address || old.length != length {
                return Err(22);
            }
            if old.signature != signature {
                return Err(1);
            }
            if flags == 0 {
                return Err(16);
            }
            return Ok(Some(old));
        }
        if flags != 0 || length < 32 || address & (ALIGN - 1) != 0 {
            return Err(22);
        }
        // Like access_ok, registration validates the address range, not page
        // presence. A later notify-resume fault is a synchronous SIGSEGV.
        let untagged = address & crate::GuestAbi::FAULT_ADDRESS_MASK;
        if untagged
            .checked_add(u64::from(length))
            .is_none_or(|end| end > ADDRESS_LIMIT)
        {
            return Err(14);
        }
        if address == 0 {
            return Ok(None);
        }
        *registration = Some(Registration {
            address,
            length,
            signature,
        });
        self.cpu.store(u32::MAX, Relaxed);
        self.pending.store(UPDATE, Relaxed);
        self.address.store(address, Relaxed);
        Ok(None)
    }
    pub fn preempt(&self) {
        if self.address.load(Relaxed) != 0 {
            self.pending.fetch_or(PREEMPT, Relaxed);
        }
    }
    pub fn clear(&self) {
        let mut registration = self.registration.guard();
        *registration = None;
        self.address.store(0, Relaxed);
        self.pending.store(0, Relaxed);
        self.cpu.store(u32::MAX, Relaxed);
    }
    pub fn inherit(&self, parent: &Self) {
        let registration = *parent.registration.guard();
        *self.registration.guard() = registration;
        self.cpu.store(u32::MAX, Relaxed);
        self.pending.store(
            if registration.is_some() {
                PREEMPT | UPDATE
            } else {
                0
            },
            Relaxed,
        );
        self.address.store(
            registration.map_or(0, |registration| registration.address),
            Relaxed,
        );
    }
}

#[cfg(test)]
mod protocol_tests;
