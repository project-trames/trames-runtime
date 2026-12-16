// SPDX-License-Identifier: GPL-3.0-or-later
//! Process resource-policy fields shared with the original enforcement objects.
use alloc::sync::Arc;
use core::{sync::atomic::AtomicU32, sync::atomic::AtomicU64, sync::atomic::Ordering};
use trames_kernel_files::pid::TaskLimit as KernelTaskLimit;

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
struct MemoryPolicy {
    data: AtomicU64,
    space: AtomicU64,
    locked: AtomicU64,
    message_queue: AtomicU64,
    stack: AtomicU64,
}
impl trames_memory::regions::StackLimits for MemoryPolicy {
    fn bounds(&self) -> (u64, u64) {
        (
            self.stack.load(Ordering::Relaxed),
            self.space.load(Ordering::Relaxed),
        )
    }
}
impl Default for MemoryResourceLimits {
    fn default() -> Self {
        Self(Arc::new(MemoryPolicy {
            data: u64::MAX.into(),
            space: u64::MAX.into(),
            locked: AtomicU64::new(64 * 1024),
            message_queue: super::posix_mq::DEFAULT_BYTES.into(),
            stack: Self::STACK_SIZE.into(),
        }))
    }
}
impl MemoryResourceLimits {
    pub const STACK_SIZE: u64 = trames_kernel_files::limits::DEFAULT_STACK;
    pub fn stack_policy(&self) -> Arc<dyn trames_memory::regions::StackLimits> {
        self.0.clone()
    }
    pub fn stack(&self) -> u64 {
        self.0.stack.load(Ordering::Relaxed)
    }
    pub fn data(&self) -> u64 {
        self.0.data.load(Ordering::Relaxed)
    }
    pub fn locked(&self) -> u64 {
        self.0.locked.load(Ordering::Relaxed)
    }
    pub fn message_queue(&self) -> u64 {
        self.0.message_queue.load(Ordering::Relaxed)
    }
    pub fn address_space(&self) -> u64 {
        self.0.space.load(Ordering::Relaxed)
    }
    pub fn set(&self, resource: u64, value: u64) {
        let limit = match resource {
            2 => &self.0.data,
            9 => &self.0.space,
            8 => &self.0.locked,
            12 => &self.0.message_queue,
            3 => &self.0.stack,
            _ => unreachable!("memory resource"),
        };
        limit.store(value, Ordering::Relaxed);
    }
    pub(super) fn fork(&self) -> Self {
        Self(Arc::new(MemoryPolicy {
            data: self.data().into(),
            space: self.address_space().into(),
            locked: self.locked().into(),
            message_queue: self.message_queue().into(),
            stack: self.stack().into(),
        }))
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
