// SPDX-License-Identifier: GPL-3.0-or-later
//! One process owns the pair transaction. Atomic mirrors are published
//! before unlock so an older setter cannot overwrite newer enforcement.
use crate::credentials::{capabilities, Identity, Namespace};
use crate::sync::{Lock, ShortLocks};
use core::sync::atomic::{AtomicU64, Ordering};
pub use trames_kernel_files::limits::{FixedLimits, MutableLimits};
pub type Pair = (u64, u64);
mod transfer;
pub use transfer::Transfer;
#[cfg(feature = "tasks")]
mod hosted;
#[cfg(feature = "tasks")]
pub use hosted::{Authority, Call, Directory, Fixed, Limits};
#[cfg(test)]
mod tests;

/// Called for a different live process after namespace lookup.
pub fn authorize<N: Namespace>(caller: &Identity<N>, target: &Identity<N>) -> Result<(), u32> {
    if caller.has_cap(capabilities::SYS_RESOURCE)
        || ([target.uid, target.euid, target.suid] == [caller.uid; 3]
            && [target.gid, target.egid, target.sgid] == [caller.gid; 3])
    {
        Ok(())
    } else {
        Err(1)
    }
}

pub struct Policy<P: ShortLocks> {
    values: P::Gate<MutableLimits>,
    next_cpu_second: AtomicU64,
    nproc: AtomicU64,
}
impl<P: ShortLocks> Policy<P> {
    /// Initial Linux limits, with launch-specific resource backing.
    /// The implicit NPROC pair follows threads-max until explicitly set.
    pub fn initial(
        file_size: u64,
        descriptors: Pair,
        vm: &trames_memory::regions::MemoryPolicy,
        queue_ceiling: u64,
    ) -> Self {
        let unlimited = (u64::MAX, u64::MAX);
        Self::new(MutableLimits([
            (file_size, u64::MAX),
            (0, u64::MAX), // CORE
            descriptors,
            (0, 0), // NICE
            (vm.data(), u64::MAX),
            (vm.address_space(), u64::MAX),
            (vm.locked(), vm.locked()),
            (vm.message_queue(), queue_ceiling),
            unlimited, // CPU
            (vm.stack(), u64::MAX),
            unlimited, // NPROC
        ]))
    }
    pub fn new(values: MutableLimits) -> Self {
        Self {
            next_cpu_second: AtomicU64::new(values.get(0).unwrap().0),
            nproc: AtomicU64::new(values.get(6).map_or(u64::MAX, |pair| pair.0)),
            values: P::Gate::from(values),
        }
    }
    pub fn snapshot(&self) -> MutableLimits {
        *self.values.guard()
    }
    pub fn get(&self, resource: u64) -> Pair {
        self.values.guard().0[MutableLimits::index(resource).expect("mutable resource")]
    }
    pub fn task_limit(&self) -> u64 {
        self.nproc.load(Ordering::Relaxed)
    }
    /// Caller owns the birth transaction. Count live tasks lazily only
    /// when a finite, non-exempt real-UID limit can constrain this birth.
    pub fn check_birth<N: Namespace>(
        &self,
        credentials: &Identity<N>,
        at_least: impl FnOnce(u32, u64) -> bool,
    ) -> Result<(), u32> {
        let soft = self.task_limit();
        if soft == u64::MAX
            || credentials.uid == 0
            || credentials.has_cap(capabilities::SYS_RESOURCE)
            || credentials.has_cap(capabilities::SYS_ADMIN)
        {
            return Ok(());
        }
        if soft == 0 || at_least(credentials.uid, soft) {
            Err(11)
        } else {
            Ok(())
        }
    }
    /// Trusted initialization or restore. The publisher may only update
    /// pre-bound atomic mirrors. Never allocate, sleep or call out to a host.
    pub fn set(&self, resource: u64, value: Pair, publish: impl FnOnce(u64)) {
        let index = MutableLimits::index(resource).expect("mutable resource");
        self.publish(&mut self.values.guard(), index, resource, value, publish);
    }
    fn publish(
        &self,
        values: &mut MutableLimits,
        index: usize,
        resource: u64,
        value: Pair,
        publish: impl FnOnce(u64),
    ) {
        values.0[index] = value;
        match resource {
            0 => self.next_cpu_second.store(value.0, Ordering::Relaxed),
            6 => self.nproc.store(value.0, Ordering::Relaxed),
            _ => publish(value.0),
        }
    }
    pub fn cpu_limited(&self) -> bool {
        self.next_cpu_second.load(Ordering::Relaxed) != u64::MAX
    }
    pub fn cpu_signal(&self, elapsed: impl FnOnce() -> core::time::Duration) -> Option<u32> {
        let threshold = self.next_cpu_second.load(Ordering::Relaxed);
        if threshold == u64::MAX {
            return None;
        }
        let now = elapsed().as_secs();
        if now < threshold {
            return None;
        }
        let mut values = self.values.guard();
        let (soft, hard) = &mut values.0[MutableLimits::index(0).unwrap()];
        if now >= *hard {
            return Some(9);
        }
        if now < *soft {
            return None;
        }
        *soft = soft.saturating_add(1);
        self.next_cpu_second.store(*soft, Ordering::Relaxed);
        Some(24)
    }
    /// The caller resolves the live target first. As in set(), publish
    /// must only update the original object's atomic mirrors.
    pub fn exchange(
        &self,
        resource: u64,
        next: Option<Pair>,
        fixed: FixedLimits,
        nr_open: u64,
        publish: impl FnOnce(u64),
        privileged: bool,
    ) -> Result<Pair, u32> {
        let ceiling = if resource == 7 {
            nr_open
        } else {
            fixed.value(resource)?
        };
        if next.is_some_and(|value| value.0 > value.1) {
            return Err(22);
        }
        let mut values = self.values.guard();
        let previous = values.get(resource).unwrap_or((ceiling, ceiling));
        if let Some(value) = next {
            // RLIMIT_NPROC describes the real UID. Its configured hard
            // limit can exceed threads-max, whose task admission remains
            // independent even for a privileged caller.
            if value.1 > previous.1 && !privileged
                || !matches!(resource, 1..=4 | 6 | 9 | 12) && value.1 > ceiling
            {
                return Err(1);
            }
            let Some(index) = MutableLimits::index(resource) else {
                return if value == previous {
                    Ok(previous)
                } else {
                    Err(95)
                };
            };
            self.publish(&mut values, index, resource, value, publish);
        }
        Ok(previous)
    }
}
