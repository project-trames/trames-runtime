// SPDX-License-Identifier: GPL-3.0-or-later
//! Live soft limits read during mapping and fault handling. Each thread
//! group has its own policy, even when borrowing another group's mm.
use core::sync::atomic::{AtomicU64, Ordering};

pub struct MemoryPolicy {
    data: AtomicU64,
    space: AtomicU64,
    locked: AtomicU64,
    message_queue: AtomicU64,
    stack: AtomicU64,
}
impl MemoryPolicy {
    pub const fn new(stack: u64, locked: u64, message_queue: u64) -> Self {
        Self {
            data: AtomicU64::new(u64::MAX),
            space: AtomicU64::new(u64::MAX),
            locked: AtomicU64::new(locked),
            message_queue: AtomicU64::new(message_queue),
            stack: AtomicU64::new(stack),
        }
    }
    pub fn bounds(&self) -> (u64, u64) {
        (self.stack(), self.address_space())
    }
    pub fn stack(&self) -> u64 {
        self.stack.load(Ordering::Relaxed)
    }
    pub fn data(&self) -> u64 {
        self.data.load(Ordering::Relaxed)
    }
    pub fn locked(&self) -> u64 {
        self.locked.load(Ordering::Relaxed)
    }
    pub fn message_queue(&self) -> u64 {
        self.message_queue.load(Ordering::Relaxed)
    }
    pub fn address_space(&self) -> u64 {
        self.space.load(Ordering::Relaxed)
    }
    pub fn set(&self, resource: u64, value: u64) {
        let limit = match resource {
            2 => &self.data,
            9 => &self.space,
            8 => &self.locked,
            12 => &self.message_queue,
            3 => &self.stack,
            _ => unreachable!("memory resource"),
        };
        limit.store(value, Ordering::Relaxed);
    }
    pub fn fork(&self) -> Self {
        Self {
            data: self.data().into(),
            space: self.address_space().into(),
            locked: self.locked().into(),
            message_queue: self.message_queue().into(),
            stack: self.stack().into(),
        }
    }
}
