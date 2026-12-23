// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest affinity and ready-queue policy; no execution engine or host threads.
#[cfg(feature = "tasks")]
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use trames_shared::cpu_set::{Affinity, CpuSet};

pub use crate::placement::{assign_cpus, FAIR_QUANTUM_NS};
mod input;
pub use input::{FairAttr, Import, Input};

#[derive(Clone, Copy, Default)]
pub struct Authority {
    pub uid: u32,
    pub euid: u32,
    pub permitted: u64,
    pub privileged: bool,
}
impl Authority {
    pub fn check_owner(self, target: Self) -> Result<bool, u32> {
        if !self.privileged
            && ((self.euid != target.uid && self.euid != target.euid)
                || target.permitted & !self.permitted != 0)
        {
            return Err(1);
        }
        Ok(self.privileged)
    }
}

/// Preserve the requested online set so a temporary cpuset restriction can
/// be lifted later. The actual execution mask always uses the current group.
pub fn affinity(requested: CpuSet, cpus: usize, allowed: Option<CpuSet>) -> Result<CpuSet, u32> {
    let mask = requested.intersection(&CpuSet::possible(cpus));
    if mask.is_empty() || allowed.is_some_and(|set| !mask.intersects(&set)) {
        return Err(22);
    }
    Ok(mask)
}

/// The original task's scheduling attributes, shared by its CPU job and owner.
/// Single-field guest updates use relaxed atomics; there is no host priority change.
pub struct Policy {
    affinity: Affinity,
    // High word: policy. Low word: signed nice. sched_setattr changes both.
    cpu: AtomicU64,
    io: AtomicU32,
    timer_slack: AtomicU64,
    default_timer_slack: AtomicU64,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            affinity: Affinity::default(),
            cpu: AtomicU64::new(0),
            io: AtomicU32::new(NO_IO_CONTEXT),
            timer_slack: AtomicU64::new(50_000),
            default_timer_slack: AtomicU64::new(50_000),
        }
    }
}
impl Policy {
    pub fn affinity(&self) -> CpuSet {
        self.affinity.load().unwrap_or_else(|| CpuSet::one(0))
    }
    pub fn set_affinity(&self, mask: impl Into<CpuSet>) {
        self.affinity.replace(Some(mask.into()));
    }
    pub(crate) fn exchange_affinity(&self, mask: &mut Option<CpuSet>) -> bool {
        self.affinity.exchange(mask)
    }
    pub fn cpu(&self) -> (u32, i32) {
        let value = self.cpu.load(Ordering::Relaxed);
        ((value >> 32) as u32, value as i32)
    }
    pub(crate) fn update_cpu(&self, update: impl Fn(u32, i32) -> Option<(u32, i32)>) -> bool {
        self.cpu
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                let (policy, nice) = update((value >> 32) as u32, value as i32)?;
                Some((u64::from(policy) << 32) | u64::from(nice as u32))
            })
            .is_ok()
    }
    pub fn nice(&self) -> i32 {
        self.cpu().1
    }
    pub fn set_nice(&self, nice: i32) {
        self.update_cpu(|policy, _| Some((policy, nice)));
    }
    pub fn policy(&self) -> u32 {
        self.cpu().0 & !RESET_ON_FORK
    }
    pub fn io_priority(&self, effective: bool) -> u32 {
        let priority = self.io.load(Ordering::Relaxed);
        if priority == NO_IO_CONTEXT {
            return 0;
        }
        if effective && priority >> 13 == 0 {
            let (policy, nice) = self.cpu();
            let class = if policy & !RESET_ON_FORK == 5 { 3 } else { 2 };
            return class << 13 | ((nice + 20) / 5) as u32;
        }
        priority
    }
    pub fn set_io_priority(&self, priority: u32) {
        self.io.store(priority, Ordering::Relaxed);
    }
    pub fn timer_slack(&self) -> u64 {
        self.timer_slack.load(Ordering::Relaxed)
    }
    pub fn set_timer_slack(&self, value: u64) {
        // Linux ignores SET_TIMERSLACK for RT/deadline tasks. Slack permits a
        // later wakeup, never requires one; existing exact deadlines remain valid.
        if matches!(self.policy(), 1 | 2 | 6) {
            return;
        }
        self.timer_slack.store(
            if value == 0 {
                self.default_timer_slack.load(Ordering::Relaxed)
            } else {
                value
            },
            Ordering::Relaxed,
        );
    }
    pub fn inherit(&self, parent: &Self) {
        let slack = parent.timer_slack();
        self.default_timer_slack.store(slack, Ordering::Relaxed);
        self.timer_slack.store(slack, Ordering::Relaxed);
        self.set_affinity(parent.affinity());
        let (policy, mut nice) = parent.cpu();
        if policy & RESET_ON_FORK != 0 {
            nice = nice.max(0);
        }
        self.cpu.store(
            (u64::from(policy & !RESET_ON_FORK) << 32) | u64::from(nice as u32),
            Ordering::Relaxed,
        );
        let priority = parent.io_priority(false);
        if priority >> 13 != 0 {
            self.set_io_priority(priority);
        }
    }
}

/// Hosted credentials remain on the original task. Every policy field
/// and the fork inheritance rules above also work without a VFS.
#[cfg(feature = "tasks")]
#[derive(Default)]
pub struct Attributes {
    policy: Policy,
    credentials: Arc<trames_vfs::CredentialState>,
}
#[cfg(feature = "tasks")]
impl core::ops::Deref for Attributes {
    type Target = Policy;
    fn deref(&self) -> &Policy {
        &self.policy
    }
}
#[cfg(feature = "tasks")]
impl Attributes {
    pub fn credentials(&self) -> &Arc<trames_vfs::CredentialState> {
        &self.credentials
    }
    pub fn publish_credentials(&self, credentials: &trames_vfs::Credentials) {
        self.credentials.publish(credentials);
    }
    pub(crate) fn authority(&self) -> Authority {
        let credentials = self.credentials.read();
        Authority {
            uid: credentials.uid,
            euid: credentials.euid,
            permitted: credentials.caps.permitted,
            privileged: credentials.has_cap(trames_vfs::capabilities::SYS_NICE),
        }
    }
}

pub(crate) const RESET_ON_FORK: u32 = 0x4000_0000;
const NO_IO_CONTEXT: u32 = u32::MAX;

pub fn priority_bound(number: u32, policy: u32) -> Result<u64, u32> {
    match policy {
        1 | 2 => Ok(if number == 125 { 99 } else { 1 }),
        0 | 3 | 5 | 6 | 7 => Ok(0),
        _ => Err(22),
    }
}

impl FairAttr {
    pub fn parameter(number: u32, policy: u32, priority: i32) -> Self {
        let requested = (number == 119).then_some(policy);
        Self {
            policy: requested.map(|p| p & !RESET_ON_FORK),
            reset: requested.map(|p| p & RESET_ON_FORK != 0),
            nice: None,
            priority: priority as u32,
        }
    }
    pub fn apply_to(
        &self,
        caller: Authority,
        owner: Authority,
        target: &Policy,
        limit: u64,
    ) -> Result<u64, u32> {
        match self.policy {
            Some(1 | 2) if (1..=99).contains(&self.priority) => return Err(95),
            // SCHED_EXT without an installed extension runs as a fair task.
            Some(0 | 3 | 5 | 7) | None if self.priority == 0 => {}
            _ => return Err(22),
        }
        let privileged = caller.check_owner(owner)?;
        let ok = target.update_cpu(|old, old_nice| {
            let old_policy = old & !RESET_ON_FORK;
            let policy = self.policy.unwrap_or(old_policy);
            let nice = self.nice.unwrap_or(old_nice);
            let reset = self.reset.unwrap_or(old & RESET_ON_FORK != 0);
            if !privileged
                && ((!reset && old & RESET_ON_FORK != 0)
                    || (nice < old_nice && (20 - nice) as u64 > limit)
                    || (old_policy == 5 && policy != 5 && (20 - old_nice) as u64 > limit))
            {
                return None;
            }
            Some((policy | if reset { RESET_ON_FORK } else { 0 }, nice))
        });
        if ok {
            Ok(0)
        } else {
            Err(1)
        }
    }

    pub fn encode(target: &Policy) -> [u8; Self::SIZE as usize] {
        let (policy, nice) = target.cpu();
        let mut bytes = [0; Self::SIZE as usize];
        bytes[..4].copy_from_slice(&Self::SIZE.to_le_bytes());
        bytes[4..8].copy_from_slice(&(policy & !RESET_ON_FORK).to_le_bytes());
        bytes[8..16].copy_from_slice(&u64::from(policy & RESET_ON_FORK != 0).to_le_bytes());
        bytes[16..20].copy_from_slice(&nice.to_le_bytes());
        bytes
    }
}

pub fn call(number: u32) -> bool {
    matches!(number, 30 | 31 | 118..=123 | 125..=127 | 140 | 141 | 274 | 275)
}

#[cfg(test)]
mod timer_slack_tests {
    use super::*;
    #[test]
    fn fork_default_is_the_parents_current_slack_and_rt_set_is_ignored() {
        let parent = Policy::default();
        assert_eq!(parent.timer_slack(), 50_000);
        parent.set_timer_slack(123456);
        let child = Policy::default();
        child.inherit(&parent);
        child.set_timer_slack(17);
        child.set_timer_slack(0);
        assert_eq!(child.timer_slack(), 123456);
        parent.set_timer_slack(0);
        assert_eq!(parent.timer_slack(), 50_000);
        for policy in [1, 2, 6] {
            child.update_cpu(|_, nice| Some((policy, nice)));
            child.set_timer_slack(42);
            assert_eq!(child.timer_slack(), 123456);
        }
    }
}
