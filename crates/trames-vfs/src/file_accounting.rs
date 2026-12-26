// SPDX-License-Identifier: GPL-3.0-or-later
//! Original filesystem capacity, shared by inode writers rather than admitted
//! independently from stale whole-filesystem size scans. Only growth reserves;
//! ordinary bytes and metadata do not acquire a filesystem-wide algorithm lock.
use super::*;
use trames_shared::Published;

pub(super) struct FileQuota {
    pub used: Arc<AtomicU64>,
    ceiling: AtomicU64,
    pub tmpfs: bool,
}
impl FileQuota {
    pub fn new(
        used: Arc<AtomicU64>,
        limit: u64,
        volume: Option<(VolumeSpace, u64)>,
        tmpfs: bool,
    ) -> Arc<Self> {
        let quota = Arc::new(Self {
            used,
            tmpfs,
            ceiling: AtomicU64::new(0),
        });
        quota.configure(limit, volume);
        quota
    }
    pub fn configure(&self, limit: u64, volume: Option<(VolumeSpace, u64)>) {
        // Preserve the existing host-volume snapshot: allocation since the
        // snapshot consumes its available bytes, and release restores them.
        let ceiling = volume.map_or(limit, |(v, at)| {
            limit
                .min(v.total_bytes)
                .min(at.saturating_add(v.available_bytes))
        });
        self.ceiling.store(ceiling, Ordering::Relaxed);
    }
}

pub(super) struct FileCharge {
    used: Arc<AtomicU64>,
    size: AtomicU64,
    preallocated: AtomicU64,
    quota: Published<Arc<FileQuota>>,
}
impl FileCharge {
    pub fn register(used: Arc<AtomicU64>, length: u64) -> Arc<Self> {
        used.fetch_add(length, Ordering::Relaxed);
        Arc::new(Self {
            used,
            size: AtomicU64::new(length),
            preallocated: AtomicU64::new(0),
            quota: Published::new(),
        })
    }
    pub fn bind(&self, quota: &Arc<FileQuota>) {
        // An overlay can retain a provider already charged to its actual upper
        // filesystem. Mount aliases never change that original byte account.
        if Arc::ptr_eq(&self.used, &quota.used) {
            let _ = self.quota.set(quota.clone());
        }
    }
    pub fn size(&self) -> u64 {
        self.size.load(Ordering::Relaxed)
    }
    pub fn publish(&self, length: u64) {
        let length = length.max(self.preallocated.load(Ordering::Relaxed));
        if self.size() == length {
            return;
        }
        let old = self.size.swap(length, Ordering::Relaxed);
        if length > old {
            self.used.fetch_add(length - old, Ordering::Relaxed);
        } else if old > length {
            self.used.fetch_sub(old - length, Ordering::Relaxed);
        }
    }
    pub fn preallocated(&self) -> u64 {
        self.preallocated.load(Ordering::Relaxed)
    }
    pub fn set_preallocated(&self, length: u64) {
        self.preallocated.store(length, Ordering::Relaxed);
    }
    /// The file's original byte/resize lock protects its charge. Charging the
    /// proposed EOF before host allocation excludes concurrent oversubscription.
    /// A failed/short transfer reconciles to actual EOF before releasing it.
    pub fn reserve(&self, length: u64) -> Result<()> {
        self.reserve_to(length, length).map(drop)
    }
    fn reserve_to(&self, length: u64, minimum: u64) -> Result<u64> {
        let old = self.size();
        if length <= old {
            return Ok(length);
        }
        let mut growth = length - old;
        if let Some(quota) = self.quota.get() {
            let limit = quota.ceiling.load(Ordering::Relaxed);
            self.used
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    growth = (length - old).min(limit.saturating_sub(used));
                    (old + growth >= minimum).then_some(used + growth)
                })
                .map_err(|_| Errno(28))?;
        } else {
            self.used.fetch_add(growth, Ordering::Relaxed);
        }
        self.size.store(old + growth, Ordering::Relaxed);
        Ok(old + growth)
    }
}
impl Drop for FileCharge {
    fn drop(&mut self) {
        self.used.fetch_sub(*self.size.get_mut(), Ordering::Relaxed);
    }
}

pub(super) struct Growth {
    charge: Arc<FileCharge>,
    before: Option<u64>,
}
impl Growth {
    pub fn commit(mut self, length: u64) {
        self.charge.publish(length);
        self.before = None;
    }
}
impl Drop for Growth {
    fn drop(&mut self) {
        if let Some(before) = self.before {
            self.charge.publish(before);
        }
    }
}
impl FileCharge {
    pub fn admit(quota: &Arc<FileQuota>, length: u64) -> Result<Arc<Self>> {
        let charge = Self::register(quota.used.clone(), 0);
        charge.bind(quota);
        charge.reserve(length)?;
        Ok(charge)
    }
    pub fn grow(self: &Arc<Self>, length: u64) -> Result<Option<Growth>> {
        self.grow_to(length, length).map(|(_, growth)| growth)
    }
    // A larger transport window must not turn a writable prefix into ENOSPC.
    // Reserve at least the gap and one byte, or fail before submission.
    pub fn grow_to(self: &Arc<Self>, length: u64, minimum: u64) -> Result<(u64, Option<Growth>)> {
        let before = self.size();
        if length <= before {
            return Ok((length, None));
        }
        let end = self.reserve_to(length, minimum)?;
        Ok((
            end,
            Some(Growth {
                charge: self.clone(),
                before: Some(before),
            }),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_byte_writes_may_claim_a_partial_growth_and_short_io_refunds_the_rest() {
        let quota = FileQuota::new(Arc::new(AtomicU64::new(0)), 6001, None, false);
        let file = FileCharge::admit(&quota, 4).unwrap();
        assert!(matches!(file.grow(16384), Err(Errno(28))));
        assert!(matches!(file.grow_to(16384, 6002), Err(Errno(28))));
        let (end, held) = file.grow_to(16384, 5).unwrap();
        assert_eq!(end, 6001);
        assert_eq!(quota.used.load(Ordering::Relaxed), end);
        assert!(matches!(FileCharge::admit(&quota, 1), Err(Errno(28))));
        held.unwrap().commit(5099);
        assert_eq!(quota.used.load(Ordering::Relaxed), 5099);
        drop(file.grow_to(8192, 5100).unwrap());
        assert_eq!(file.size(), 5099);
        assert_eq!(quota.used.load(Ordering::Relaxed), 5099);
        let _other = FileCharge::admit(&quota, 902).unwrap();
        let (end, _) = file.grow_to(16384, 4001).unwrap();
        assert_eq!(end, 5099);
    }
}
