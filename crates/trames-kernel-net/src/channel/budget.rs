// SPDX-License-Identifier: GPL-3.0-or-later
//! Addressed AF_UNIX senders share one budget across all destination queues.
//! A packet retains the original sender name but never an endpoint or OFD.
use super::Packet;
use crate::{NetError, Result};
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Pair with the waiter's subscribe-then-retry protocol. The sender and
/// receiver can use unrelated locks, so a lock-local notification is insufficient.
pub trait SenderWake {
    fn publish(&self);
}
pub struct DatagramBudget<W> {
    used: AtomicUsize,
    limit: AtomicUsize,
    epoch: AtomicU64,
    wake: W,
}
pub struct DatagramSource<W> {
    budget: Arc<DatagramBudget<W>>,
    name: Vec<u8>,
}
pub struct DatagramCharge<W: SenderWake> {
    source: Arc<DatagramSource<W>>,
    bytes: usize,
}

impl<W> DatagramBudget<W> {
    pub fn new(limit: usize, wake: W) -> Self {
        Self {
            used: AtomicUsize::new(0),
            limit: AtomicUsize::new(limit),
            epoch: AtomicU64::new(0),
            wake,
        }
    }
    pub fn source(self: &Arc<Self>, name: Vec<u8>) -> Arc<DatagramSource<W>> {
        Arc::new(DatagramSource {
            budget: self.clone(),
            name,
        })
    }
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }
    pub fn set_limit_unnotified(&self, bytes: usize) {
        self.limit.store(bytes, Ordering::Relaxed);
        self.epoch.fetch_add(1, Ordering::Relaxed);
    }
    pub fn snapshot(&self) -> (usize, usize, u64) {
        (
            self.used(),
            self.limit.load(Ordering::Relaxed),
            self.epoch.load(Ordering::Relaxed),
        )
    }
}
impl<W: SenderWake> DatagramSource<W> {
    /// The last accepted packet may cross the limit. Charge metadata even
    /// when no bytes are sent. A failed probe must not wake any waiters.
    pub fn charge<R>(self: Arc<Self>, length: usize) -> Result<DatagramCharge<W>> {
        let bytes = length + core::mem::size_of::<Packet<R, DatagramCharge<W>>>();
        self.budget
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                (used < self.budget.limit.load(Ordering::Relaxed)).then_some(used + bytes)
            })
            .map_err(|_| NetError(11))?;
        Ok(DatagramCharge {
            source: self,
            bytes,
        })
    }
}
impl<W: SenderWake> AsRef<[u8]> for DatagramCharge<W> {
    fn as_ref(&self) -> &[u8] {
        &self.source.name
    }
}
impl<W: SenderWake> Drop for DatagramCharge<W> {
    fn drop(&mut self) {
        let b = &self.source.budget;
        b.used.fetch_sub(self.bytes, Ordering::Relaxed);
        b.epoch.fetch_add(1, Ordering::Relaxed);
        b.wake.publish();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    struct Wake(AtomicUsize);
    impl SenderWake for Wake {
        fn publish(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    #[test]
    fn zero_byte_packets_keep_their_name_and_original_budget_until_retired() {
        let b = Arc::new(DatagramBudget::new(1, Wake(AtomicUsize::new(0))));
        let first = b.source(b"old".to_vec()).charge::<u32>(0).unwrap();
        let size = core::mem::size_of::<Packet<u32, DatagramCharge<Wake>>>();
        assert_eq!(b.snapshot(), (size, 1, 0));
        let new = b.source(b"new".to_vec());
        assert!(matches!(new.clone().charge::<u32>(0), Err(NetError(11))));
        assert_eq!(b.wake.0.load(Ordering::Relaxed), 0);
        b.set_limit_unnotified(size + 1);
        let second = new.charge::<u32>(17).unwrap();
        assert_eq!(first.as_ref(), b"old");
        assert_eq!(second.as_ref(), b"new");
        assert_eq!(b.used(), size * 2 + 17);
        drop(second);
        assert_eq!(b.snapshot(), (size, size + 1, 2));
        drop(first);
        assert_eq!(b.snapshot(), (0, size + 1, 3));
        assert_eq!(b.wake.0.load(Ordering::Relaxed), 2);
    }
}
