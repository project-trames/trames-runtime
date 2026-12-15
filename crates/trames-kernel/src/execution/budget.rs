// SPDX-License-Identifier: GPL-3.0-or-later
//! Optional exact retirement accounting. A scheduling quantum is still finite
//! without a session limit, but it need not touch a shared credit counter.
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub const UNLIMITED: u64 = u64::MAX;

pub struct Budget(Option<AtomicU64>);

impl Budget {
    /// Re-entering after a checkpoint must not turn an unlimited session into
    /// a precise one. Retired instructions are also used for independent metrics.
    pub fn after(limit: u64, retired: u64) -> u64 {
        if limit == UNLIMITED {
            UNLIMITED
        } else {
            limit.saturating_sub(retired)
        }
    }
    pub fn new(limit: u64) -> Self {
        Self((limit != UNLIMITED).then(|| AtomicU64::new(limit)))
    }
    pub fn precise(&self) -> bool {
        self.0.is_some()
    }
    pub fn available(&self) -> u64 {
        self.0.as_ref().map_or(UNLIMITED, |left| left.load(Relaxed))
    }
    /// Zero unallocated credit can still be held by running CPUs. The caller
    /// decides when all participants have returned their unused credit.
    pub fn claim(&self, quantum: u64) -> Option<u64> {
        if quantum == 0 {
            return None;
        }
        let Some(left) = &self.0 else {
            return Some(quantum);
        };
        left.try_update(Relaxed, Relaxed, |n| {
            (n != 0).then(|| n.saturating_sub(quantum))
        })
        .ok()
        .map(|n| n.min(quantum))
    }
    pub fn refund(&self, unused: u64) {
        if let Some(left) = &self.0 {
            left.fetch_add(unused, Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlimited_survives_reentry_claim_and_partial_refund() {
        let b = Budget::new(Budget::after(UNLIMITED, 15_000_000));
        assert!(!b.precise());
        assert_eq!(b.claim(0), None);
        assert_eq!(b.claim(65_536), Some(65_536));
        b.refund(9);
        assert_eq!(b.available(), UNLIMITED);
        assert_eq!(Budget::after(UNLIMITED, u64::MAX), UNLIMITED);
    }

    #[test]
    fn explicit_budget_covers_all_slots_and_can_be_refunded_at_zero() {
        let b = Budget::new(Budget::after(17, 5));
        assert!(b.precise());
        assert_eq!(b.claim(8), Some(8));
        assert_eq!(b.claim(8), Some(4));
        assert_eq!(b.claim(8), None);
        b.refund(2);
        assert_eq!(b.claim(8), Some(2));
        assert_eq!(b.available(), 0);
        assert_eq!(Budget::after(17, 18), 0);
    }
}
