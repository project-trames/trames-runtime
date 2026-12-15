// SPDX-License-Identifier: GPL-3.0-or-later
//! One immutable lock domain, selected only at complete quiescent admission.
use core::sync::atomic::{AtomicU64, Ordering};
// Apple has 128-byte data cache lines. 64-byte padding still makes neighboring
// stripes share a physical line there (including our Linux VM on that host).
#[repr(C, align(128))]
struct Stripe(AtomicU64);
pub(super) struct Stripes([Stripe; 8]);
impl Stripes {
    pub(super) fn new() -> Self {
        Self(core::array::from_fn(|_| Stripe(AtomicU64::new(0))))
    }
    #[cfg(all(unix, feature = "native-code"))]
    pub(super) fn pointer(&self) -> *const AtomicU64 {
        &self.0[0].0
    }
    // Reverse the low region-index bits: CLZ(mask) & 7 in generated scalar
    // code selects the same word without changing the original 64-bit mask.
    #[inline]
    fn index(mask: u64) -> usize {
        mask.leading_zeros() as usize & 7
    }
    #[inline]
    fn part(mask: u64, stripe: usize) -> u64 {
        mask & (0x0101_0101_0101_0101u64 << (7 - stripe))
    }
    #[inline(always)]
    pub(super) fn lock(&self, mask: u64) {
        if mask.is_power_of_two()
            && self.0[Self::index(mask)]
                .0
                .fetch_or(mask, Ordering::Acquire)
                & mask
                == 0
        {
            return;
        }
        self.lock_slow(mask);
    }
    #[cold]
    #[inline(never)]
    fn lock_slow(&self, mask: u64) {
        let mut attempts = 0;
        while !self.try_lock(mask) {
            if attempts < 16 {
                core::hint::spin_loop();
                attempts += 1;
            } else {
                std::thread::yield_now();
            }
        }
    }
    #[inline]
    pub(super) fn try_lock(&self, mask: u64) -> bool {
        if mask.is_power_of_two() {
            return self.0[Self::index(mask)]
                .0
                .fetch_or(mask, Ordering::Acquire)
                & mask
                == 0;
        }
        for stripe in 0..8 {
            let part = Self::part(mask, stripe);
            if part == 0 {
                continue;
            }
            if self.0[stripe]
                .0
                .try_update(Ordering::Acquire, Ordering::Relaxed, |held| {
                    (held & part == 0).then_some(held | part)
                })
                .is_err()
            {
                // Never wait holding a partial multi-stripe mask: a callback
                // owning a disjoint region may acquire another stripe itself.
                // Release only our acquired pieces, never an incumbent's bits.
                for (previous, word) in self.0.iter().enumerate().take(stripe) {
                    let part = Self::part(mask, previous);
                    if part != 0 {
                        word.0.fetch_and(!part, Ordering::Release);
                    }
                }
                return false;
            }
        }
        true
    }
    #[inline]
    pub(super) fn unlock(&self, mask: u64) {
        if mask.is_power_of_two() {
            self.0[Self::index(mask)]
                .0
                .fetch_and(!mask, Ordering::Release);
        } else {
            for (stripe, word) in self.0.iter().enumerate() {
                let part = Self::part(mask, stripe);
                if part != 0 {
                    word.0.fetch_and(!part, Ordering::Release);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::sync::Arc;
    use std::sync::Barrier;
    #[test]
    fn disjoint_cachelines_hold_different_words_without_a_failed_lock() {
        let stripes = Arc::new(Stripes::new());
        let gate = Arc::new(Barrier::new(4));
        std::thread::scope(|scope| {
            for region in 0..4 {
                let stripes = stripes.clone();
                let gate = gate.clone();
                scope.spawn(move || {
                    let mask = 1 << region;
                    assert!(stripes.try_lock(mask));
                    gate.wait();
                    assert_eq!(
                        stripes.0[Stripes::index(mask)].0.load(Ordering::Relaxed),
                        mask
                    );
                    stripes.unlock(mask);
                });
            }
        });
        assert_eq!(core::mem::size_of::<Stripes>(), 1024);
        for i in 1..8 {
            assert_eq!(
                (&stripes.0[i].0 as *const _ as usize) - (&stripes.0[i - 1].0 as *const _ as usize),
                128
            );
        }
    }
    #[test]
    fn failed_union_releases_its_earlier_stripes_but_never_the_incumbent() {
        let stripes = Stripes::new();
        // Region zero is stripe seven, so the union acquires stripes 0..6
        // before finding the incumbent. A nested region-63 operation must work.
        assert!(stripes.try_lock(1));
        assert!(!stripes.try_lock(u64::MAX));
        assert!(stripes.try_lock(1 << 63));
        assert_eq!(stripes.0[7].0.load(Ordering::Relaxed), 1);
        stripes.unlock(1 << 63);
        stripes.unlock(1);
        assert!(stripes.try_lock(u64::MAX));
        stripes.unlock(u64::MAX);
        assert!(stripes.0.iter().all(|s| s.0.load(Ordering::Relaxed) == 0));
    }
    #[test]
    fn crossing_region_and_whole_page_callbacks_keep_the_same_domain() {
        let page = super::super::MutablePage::new([0; 4096]);
        // SAFETY: sole owner, unpublished bytes and no old lock operation.
        unsafe { page.prepare_stripes() };
        let page = Arc::new(page);
        std::thread::scope(|scope| {
            for i in 0..4 {
                let page = page.clone();
                scope.spawn(move || {
                    for _ in 0..2000 {
                        page.with_write(63 + i * 128, 2, |b| {
                            b[0] = i as u8;
                            b[1] = 91;
                        });
                        page.with_read(63 + i * 128, 2, |b| assert_eq!(b, [i as u8, 91]));
                    }
                });
            }
        });
        page.with_read(0, 4096, |b| {
            for i in 0..4 {
                assert_eq!(&b[63 + i * 128..65 + i * 128], [i as u8, 91]);
            }
        });
        assert_eq!(page.held.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn striped_hardware_callback_unwind_releases_the_same_gate_and_regions() {
        use core::cell::UnsafeCell;
        struct Storage {
            bytes: UnsafeCell<[u8; 4096]>,
            borrowed: AtomicU64,
        }
        // SAFETY: isolated fake hardware; every slice enters the page gate.
        unsafe impl Sync for Storage {}
        unsafe impl crate::HardwareStorage for Storage {
            fn pointer(&self) -> *mut u8 {
                self.bytes.get().cast()
            }
            fn physical_address(&self) -> u64 {
                0x200000
            }
            fn begin_host_access(&self) {
                assert_eq!(self.borrowed.fetch_add(1, Ordering::Relaxed), 0);
            }
            fn end_host_access(&self) {
                assert_eq!(self.borrowed.fetch_sub(1, Ordering::Relaxed), 1);
            }
        }
        let page = super::super::MutablePage::new([41; 4096]);
        // SAFETY: unpublished sole owner, no CPU/native aliases exist.
        unsafe { page.prepare_stripes() };
        let storage = Arc::new(Storage {
            bytes: UnsafeCell::new([0; 4096]),
            borrowed: AtomicU64::new(0),
        });
        // SAFETY: same cold storage ownership, this fake hardware never runs.
        unsafe {
            page.export_hardware(|bytes| {
                crate::raw::copy(bytes.unwrap().as_ptr(), storage.bytes.get().cast(), 4096);
                Ok(storage.clone())
            })
            .unwrap()
        };
        let unwind = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
            page.with_write(63, 2, |bytes| {
                assert_eq!(storage.borrowed.load(Ordering::Relaxed), 1);
                bytes.copy_from_slice(&[73, 91]);
                panic!("exercise hardware + stripe unwind");
            });
        }));
        assert!(unwind.is_err());
        assert_eq!(storage.borrowed.load(Ordering::Relaxed), 0);
        page.with_read(63, 2, |bytes| assert_eq!(bytes, [73, 91]));
        assert_eq!(storage.borrowed.load(Ordering::Relaxed), 0);
        assert!(page.retained_hardware().is_some());
    }
}
