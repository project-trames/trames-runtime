// SPDX-License-Identifier: GPL-3.0-or-later
//! GPU allocations share a session budget even across guest address spaces.
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};
#[derive(Clone)]
pub struct Budget {
    used: Arc<AtomicU64>,
    #[cfg(not(target_os = "none"))]
    compiling: Arc<AtomicU64>,
    limit: u64,
}
impl Default for Budget {
    fn default() -> Self {
        Self {
            used: Arc::new(AtomicU64::new(0)),
            #[cfg(not(target_os = "none"))]
            compiling: Arc::new(AtomicU64::new(0)),
            limit: u64::MAX,
        }
    }
}
impl Budget {
    /// Track live native bytes without a product byte quota. The original
    /// driver decides whether actual allocations fit the shared host heap.
    /// Counter overflow is still rejected, and construction reserves no RAM.
    pub fn host_managed() -> Self {
        Self::default()
    }
    #[cfg(not(target_os = "none"))]
    pub(crate) fn max_allocation(&self) -> u64 {
        self.limit
    }
    /// Native allocations and coherent mapping baselines share the configured
    /// environment ceiling, not a separate one-eighth graphics allowance.
    /// ANGLE may allocate large backing blocks even for small images. Neither
    /// the session nor a single block gets a hidden smoke-test byte ceiling.
    /// Construction reserves no memory; the native driver still owns failures.
    pub fn for_guest_memory(guest_bytes: usize) -> Self {
        Self {
            limit: guest_bytes as u64,
            ..Self::default()
        }
    }
    pub fn limit(&self) -> u64 {
        self.limit
    }
    #[cfg(not(target_os = "none"))]
    pub(crate) fn compile(&self) -> Option<CompilePermit> {
        self.compiling
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < 8).then_some(n + 1)
            })
            .ok()?;
        Some(CompilePermit(self.compiling.clone()))
    }
    /// Hold a byte charge for the lifetime of the original device allocation.
    #[cfg(target_os = "none")]
    pub fn charge(&self, size: u64) -> Option<Charge> {
        self.reserve(size).then(|| Charge(self.clone(), size))
    }
    pub(crate) fn reserve(&self, size: u64) -> bool {
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(size).filter(|&n| n <= self.limit)
            })
            .is_ok()
    }
    pub(crate) fn release(&self, size: u64) {
        self.used.fetch_sub(size, Ordering::Relaxed);
    }
    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }
}
#[cfg(not(target_os = "none"))]
pub(crate) struct CompilePermit(Arc<AtomicU64>);
#[cfg(not(target_os = "none"))]
impl Drop for CompilePermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}
#[cfg(target_os = "none")]
pub struct Charge(Budget, u64);
#[cfg(target_os = "none")]
impl Drop for Charge {
    fn drop(&mut self) {
        self.0.release(self.1);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    #[test]
    fn host_managed_native_accounting_has_no_smoke_test_byte_ceilings() {
        let budget = Budget::host_managed();
        assert_eq!(budget.used(), 0);
        assert_eq!(budget.limit(), u64::MAX);
        assert_eq!(budget.max_allocation(), u64::MAX);
        let peer = budget.clone();
        assert!(budget.reserve(2 << 30));
        assert!(peer.reserve(192 << 20));
        assert_eq!(budget.used(), (2 << 30) + (192 << 20));
        assert!(!peer.reserve(u64::MAX));
        peer.release(192 << 20);
        budget.release(2 << 30);
        assert_eq!(peer.used(), 0);
        assert_eq!(Budget::default().max_allocation(), u64::MAX);
    }
    #[test]
    fn compiler_capacity_is_shared_and_released_without_a_global_work_lock() {
        let budget = Budget::default();
        let other = budget.clone();
        let permits: Vec<_> = (0..8).map(|_| budget.compile().unwrap()).collect();
        assert!(other.compile().is_none());
        drop(permits);
        assert!(other.compile().is_some());
    }
    #[test]
    fn independent_contexts_share_budget_without_overcommit_or_lifetime_leak() {
        let budget = Budget::for_guest_memory(128 << 20);
        let peer = budget.clone();
        assert!(budget.reserve(64 << 20));
        assert!(peer.reserve(64 << 20));
        assert!(!budget.reserve(1));
        assert_eq!(peer.used(), 128 << 20);
        budget.release(64 << 20);
        assert!(peer.reserve(1));
        peer.release((64 << 20) + 1);
        assert_eq!(budget.used(), 0);
    }
    #[test]
    fn session_quota_scales_without_allocating_and_remains_shared() {
        let budget = Budget::for_guest_memory(4usize << 30);
        assert_eq!(budget.limit(), 4 << 30);
        assert_eq!(budget.max_allocation(), 4 << 30);
        assert_eq!(budget.used(), 0);
        assert!(budget.reserve(3 << 30));
        let peer = budget.clone();
        assert!(peer.reserve(1 << 30));
        assert!(!budget.reserve(1));
        peer.release(1 << 30);
        budget.release(3 << 30);
        assert_eq!(budget.used(), 0);
        assert_eq!(Budget::for_guest_memory(1 << 30).limit(), 1 << 30);
        assert_eq!(Budget::for_guest_memory(16usize << 30).limit(), 16 << 30);
    }
}
