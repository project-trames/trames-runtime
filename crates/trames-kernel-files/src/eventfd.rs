// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux eventfd. Successful counter changes must be followed by a readiness
//! notification from the caller. Native producers use the same release path.
use crate::{open::O_CLOEXEC, status::O_NONBLOCK, Errno};
use core::sync::atomic::{AtomicU64, Ordering};

pub fn semaphore(flags: u32) -> Result<bool, Errno> {
    if flags & !(O_CLOEXEC | O_NONBLOCK | 1) != 0 {
        return Err(Errno(22));
    }
    Ok(flags & 1 != 0)
}

pub struct Counter {
    count: AtomicU64,
    semaphore: bool,
    epoch: [AtomicU64; 2],
}
impl Counter {
    pub const fn new(initial: u32, semaphore: bool) -> Self {
        Self {
            count: AtomicU64::new(initial as u64),
            semaphore,
            epoch: [AtomicU64::new(0), AtomicU64::new(0)],
        }
    }
    pub fn read(&self) -> Result<u64, Errno> {
        // Acquire the data published before a successful writer's release RMW.
        let old = self
            .count
            .try_update(Ordering::Acquire, Ordering::Relaxed, |n| {
                (n != 0).then(|| if self.semaphore { n - 1 } else { 0 })
            })
            .map_err(|_| Errno(11))?;
        self.epoch[1].fetch_add(1, Ordering::Relaxed);
        Ok(if self.semaphore { 1 } else { old })
    }
    pub fn write(&self, bytes: &[u8]) -> Result<usize, Errno> {
        let value = u64::from_le_bytes(bytes.try_into().map_err(|_| Errno(22))?);
        if value == u64::MAX {
            return Err(Errno(22));
        }
        self.count
            .try_update(Ordering::Release, Ordering::Relaxed, |n| {
                n.checked_add(value).filter(|n| *n < u64::MAX)
            })
            .map_err(|_| Errno(11))?;
        self.epoch[0].fetch_add(1, Ordering::Relaxed);
        Ok(8)
    }
    pub fn poll(&self, events: u16) -> u16 {
        let count = self.count.load(Ordering::Relaxed);
        (if count > 0 { events & 1 } else { 0 })
            | (if count < u64::MAX - 1 { events & 4 } else { 0 })
    }
    pub fn epoch(&self) -> [u64; 2] {
        self.epoch.each_ref().map(|n| n.load(Ordering::Relaxed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validity_backpressure_and_directional_edges() {
        assert_eq!(semaphore(O_CLOEXEC | O_NONBLOCK | 1), Ok(true));
        assert_eq!(semaphore(2), Err(Errno(22)));
        let counter = Counter::new(0, false);
        for n in [0, 1, 7, 9, 16] {
            assert_eq!(counter.write(&[0; 16][..n]), Err(Errno(22)));
        }
        assert_eq!(counter.read(), Err(Errno(11)));
        assert_eq!(counter.write(&u64::MAX.to_le_bytes()), Err(Errno(22)));
        assert_eq!(counter.epoch(), [0, 0]);
        assert_eq!(counter.write(&(u64::MAX - 1).to_le_bytes()), Ok(8));
        assert_eq!(counter.write(&1u64.to_le_bytes()), Err(Errno(11)));
        assert_eq!(counter.epoch(), [1, 0]);
        assert_eq!(counter.poll(5), 1);
        assert_eq!(counter.read(), Ok(u64::MAX - 1));
        assert_eq!(counter.poll(5), 4);
        assert_eq!(counter.epoch(), [1, 1]);
    }
    #[test]
    fn semaphore_consumes_one_per_successful_read() {
        let counter = Counter::new(2, true);
        assert_eq!(counter.read(), Ok(1));
        assert_eq!(counter.poll(5), 5);
        assert_eq!(counter.read(), Ok(1));
        assert_eq!(counter.read(), Err(Errno(11)));
        assert_eq!(counter.epoch(), [0, 2]);
    }
}
