// SPDX-License-Identifier: GPL-3.0-or-later
//! Process resource-policy fields shared with the original enforcement objects.
use alloc::sync::Arc;
use core::{sync::atomic::AtomicU32, sync::atomic::AtomicU64, sync::atomic::Ordering};
use trames_kernel_files::pid::TaskLimit as KernelTaskLimit;
use trames_memory::regions::MemoryPolicy;

/// The two fs.aio sysctls belong to the running Linux system, not to an
/// mm, a process or an individual proc mount. Only setup/kill change usage.
#[derive(Clone, Default)]
pub struct AioLimits(Arc<AioCounters>);
struct AioCounters {
    maximum: AtomicU64,
    used: AtomicU64,
}
impl Default for AioCounters {
    fn default() -> Self {
        Self {
            maximum: AtomicU64::new(0x10000),
            used: AtomicU64::new(0),
        }
    }
}
pub struct AioReservation {
    limits: AioLimits,
    count: u64,
}
impl AioLimits {
    pub fn maximum(&self) -> u64 {
        self.0.maximum.load(Ordering::Relaxed)
    }
    pub fn used(&self) -> u64 {
        self.0.used.load(Ordering::Relaxed)
    }
    pub(super) fn set(&self, maximum: u64) {
        self.0.maximum.store(maximum, Ordering::Relaxed);
    }
    pub fn reserve(&self, count: u32) -> Result<AioReservation, super::Errno> {
        let count = u64::from(count);
        self.0
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(count)
                    .filter(|&next| next <= self.maximum())
            })
            .map_err(|_| super::Errno(11))?;
        Ok(AioReservation {
            limits: self.clone(),
            count,
        })
    }
}
impl Drop for AioReservation {
    fn drop(&mut self) {
        self.limits.0.used.fetch_sub(self.count, Ordering::Relaxed);
    }
}

/// Keep the VFS errno adapter on the same ceiling used by task admission.
#[derive(Clone, Default)]
pub struct TaskLimit(KernelTaskLimit);
impl TaskLimit {
    pub const MAX: u32 = KernelTaskLimit::MAX;
    pub fn new(value: usize) -> Self {
        Self(KernelTaskLimit::new(value))
    }
    pub fn get(&self) -> usize {
        self.0.get()
    }
    pub fn set(&self, value: u32) -> Result<(), super::Errno> {
        self.0.set(value).map_err(super::Errno)
    }
    pub fn bind_initial(&self, value: usize) {
        self.0.bind_initial(value);
    }
    pub(super) fn snapshot(&self, value: usize) {
        self.0.snapshot(value);
    }
}
impl From<TaskLimit> for KernelTaskLimit {
    fn from(value: TaskLimit) -> Self {
        value.0
    }
}
#[derive(Clone)]
pub struct FileSizeLimit(Arc<AtomicU64>);
impl Default for FileSizeLimit {
    fn default() -> Self {
        Self(Arc::new(AtomicU64::new(u64::MAX)))
    }
}
impl FileSizeLimit {
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
    pub fn set(&self, value: u64) {
        self.0.store(value, Ordering::Relaxed);
    }
    pub(super) fn fork(&self) -> Self {
        Self(Arc::new(AtomicU64::new(self.get())))
    }
    pub(super) fn identity(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }
}
/// Per-process Linux VM policy. Limits do not reserve or commit guest pages.
#[derive(Clone)]
pub struct MemoryResourceLimits(Arc<MemoryPolicy>);
impl Default for MemoryResourceLimits {
    fn default() -> Self {
        Self(Arc::new(MemoryPolicy::new(
            Self::STACK_SIZE,
            64 * 1024,
            super::posix_mq::DEFAULT_BYTES,
        )))
    }
}
impl core::ops::Deref for MemoryResourceLimits {
    type Target = MemoryPolicy;
    fn deref(&self) -> &MemoryPolicy {
        &self.0
    }
}
impl MemoryResourceLimits {
    pub const STACK_SIZE: u64 = trames_kernel_files::limits::DEFAULT_STACK;
    pub fn stack_policy(&self) -> Arc<MemoryPolicy> {
        self.0.clone()
    }
    pub(super) fn fork(&self) -> Self {
        Self(Arc::new(self.0.fork()))
    }
}
#[derive(Clone)]
pub struct DescriptorCeiling(Arc<AtomicU32>);
impl Default for DescriptorCeiling {
    fn default() -> Self {
        Self(Arc::new(AtomicU32::new(super::DEFAULT_MAX_FDS)))
    }
}
impl DescriptorCeiling {
    pub fn get(&self) -> u32 {
        self.0.load(Ordering::Relaxed)
    }
    pub(super) fn set(&self, value: u32) {
        self.0.store(value, Ordering::Relaxed);
    }
}
#[derive(Clone)]
pub struct DescriptorLimit(pub(super) Arc<AtomicU32>);
impl DescriptorLimit {
    pub fn get(&self) -> u32 {
        self.0.load(Ordering::Relaxed)
    }
    pub fn set(&self, value: u32) {
        self.0.store(value.min(super::MAX_FDS), Ordering::Relaxed);
    }
}

pub use trames_kernel_files::limits::MutableLimits;
#[derive(Clone, Copy)]
pub struct FixedLimits {
    pub address_space: u64,
    pub stack: u64,
    pub tasks: u64,
}
impl FixedLimits {
    pub fn value(self, resource: u64) -> Result<u64, crate::Errno> {
        trames_kernel_files::limits::FixedLimits::from(self)
            .value(resource)
            .map_err(crate::Errno)
    }
}
impl From<FixedLimits> for trames_kernel_files::limits::FixedLimits {
    fn from(limits: FixedLimits) -> Self {
        Self {
            address_space: limits.address_space,
            stack: limits.stack,
            tasks: limits.tasks,
        }
    }
}
