// SPDX-License-Identifier: GPL-3.0-or-later
//! One immutable lock domain, selected only at complete quiescent admission.
use super::word::{self, Word};
#[cfg(any(test, all(unix, feature = "native-code")))]
use core::sync::atomic::AtomicU64;
#[cfg(test)]
use core::sync::atomic::Ordering;
// Apple has 128-byte data cache lines. 64-byte padding still makes neighboring
// stripes share a physical line there (including our Linux VM on that host).
#[repr(C, align(128))]
struct Stripe(Word);
pub(super) struct Stripes([Stripe; 8]);
impl Stripes {
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn new() -> Self {
        Self(core::array::from_fn(|_| Stripe(Word::default())))
    }
    #[cfg(all(unix, feature = "native-code"))]
    pub(super) fn pointer(&self) -> *const AtomicU64 {
        &*self.0[0].0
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
        if let Some(busy) = self.conflict(mask) {
            word::synchronous(busy, || self.conflict(mask));
        }
    }
    #[inline]
    pub(super) fn try_lock(&self, mask: u64) -> bool {
        self.conflict(mask).is_none()
    }
    #[inline]
    pub(super) fn conflict(&self, mask: u64) -> Option<(&Word, u64)> {
        if mask.is_power_of_two() {
            let word = &self.0[Self::index(mask)].0;
            return (!word.acquire(mask)).then_some((word, mask));
        }
        for stripe in 0..8 {
            let part = Self::part(mask, stripe);
            let word = &self.0[stripe].0;
            if part != 0 && !word.acquire(part) {
                // Only return pieces acquired by this attempt. A waiter
                // could have observed any of those temporary claims.
                for (previous, held) in self.0[..stripe].iter().enumerate() {
                    let piece = Self::part(mask, previous);
                    if piece != 0 {
                        held.0.release(piece);
                    }
                }
                return Some((word, part));
            }
        }
        None
    }
    #[inline]
    pub(super) fn unlock(&self, mask: u64) {
        if mask.is_power_of_two() {
            self.0[Self::index(mask)].0.release(mask);
        } else {
            for (stripe, word) in self.0.iter().enumerate() {
                let part = Self::part(mask, stripe);
                if part != 0 {
                    word.0.release(part);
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
    fn overlapping_waiters_recheck_the_whole_union_after_partial_rollback() {
        use super::super::MutablePage;
        for striped in [false, true] {
            let page = MutablePage::new([0; 4096]);
            if striped {
                // SAFETY: no byte actors until the first acquisition below.
                assert!(unsafe { page.prepare_stripes() });
            }
            let first = page.request_regions(1).ok().unwrap();
            let high = 1 << 63;
            let pending = page.request_regions(1 | high).err().unwrap();
            let peer = page.request_regions(1).err().unwrap();
            assert!(Arc::ptr_eq(&pending, &peer));
            // The failed union cannot retain its provisional high region.
            let held = page.request_regions(high).ok().unwrap();
            drop(page.request_regions(2).ok().unwrap());
            assert!(!pending.ready());
            drop(first);
            assert!(pending.ready());
            let second = page.request_regions(1 | high).err().unwrap();
            assert!(!second.ready());
            drop(held);
            assert!(second.ready());
            drop(page.request_regions(1 | high).ok().unwrap());
        }
    }

    #[test]
    fn registration_racing_unlock_never_leaves_an_orphan() {
        let word = Word::default();
        let gate = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..1024 {
                    gate.wait();
                    word.release(1);
                    gate.wait();
                }
            });
            for _ in 0..1024 {
                assert!(word.acquire(1));
                gate.wait();
                let pending = word.wait(1);
                gate.wait();
                assert!(pending.is_none_or(|wait| wait.ready()));
            }
        });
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
