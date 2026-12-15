// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic packet hashes and independently keyed lookup tables.
#[cfg(test)]
extern crate std;
#[cfg(test)]
pub(crate) use std::hash::DefaultHasher as HostHash;
#[cfg(feature = "hosted")]
pub use std::hash::{DefaultHasher, RandomState};

#[cfg(not(feature = "hosted"))]
pub use bare::{initialize, DefaultHasher, RandomState};

#[cfg(not(feature = "hosted"))]
mod bare {
    pub use core::hash::SipHasher13 as DefaultHasher;
    use core::{
        hash::BuildHasher,
        sync::atomic::{
            AtomicU64, AtomicU8,
            Ordering::{Acquire, Relaxed, Release},
        },
    };

    // Per kernel image, shared by all vCPUs. The boot CPU publishes both
    // words before scheduling. No lazy MMIO, lock or waiting during lookup.
    struct Seeds {
        state: AtomicU8,
        next: AtomicU64,
        second: AtomicU64,
    }

    impl Seeds {
        const fn empty() -> Self {
            Self {
                state: AtomicU8::new(0),
                next: AtomicU64::new(0),
                second: AtomicU64::new(0),
            }
        }

        fn initialize(&self, sample: [u8; 16]) -> bool {
            if self.state.compare_exchange(0, 1, Relaxed, Relaxed).is_err() {
                return false;
            }
            self.next
                .store(u64::from_le_bytes(sample[..8].try_into().unwrap()), Relaxed);
            self.second
                .store(u64::from_le_bytes(sample[8..].try_into().unwrap()), Relaxed);
            self.state.store(2, Release);
            true
        }

        fn take(&self) -> Option<RandomState> {
            if self.state.load(Acquire) != 2 {
                return None;
            }
            // Like std, vary the first key per builder. Only creation of a
            // new table needs a ticket. Clones retain both keys.
            Some(RandomState(
                self.next.fetch_add(1, Relaxed),
                self.second.load(Relaxed),
            ))
        }
    }

    static SEEDS: Seeds = Seeds::empty();

    /// Supply a fresh private sample once before constructing any tables.
    /// A second initialization is rejected even if boot is still in progress.
    #[must_use]
    pub fn initialize(sample: [u8; 16]) -> bool {
        SEEDS.initialize(sample)
    }

    #[derive(Clone)]
    pub struct RandomState(u64, u64);

    impl RandomState {
        pub fn new() -> Self {
            SEEDS.take().expect("kernel hash seed missing at boot")
        }
    }

    impl Default for RandomState {
        fn default() -> Self {
            Self::new()
        }
    }

    impl BuildHasher for RandomState {
        type Hasher = DefaultHasher;

        fn build_hasher(&self) -> DefaultHasher {
            DefaultHasher::new_with_keys(self.0, self.1)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        extern crate std;
        use core::hash::{Hash, Hasher};

        #[test]
        fn deterministic_hash_matches_the_host_toolchain() {
            for len in 0..=256 {
                let mut a = DefaultHasher::new();
                let mut b = std::hash::DefaultHasher::new();
                let data = (&[19u8; 256][..len], "flow", len, 0xf0ff_u16, -7_i64);
                data.hash(&mut a);
                data.hash(&mut b);
                assert_eq!(a.finish(), b.finish());
            }
        }

        #[test]
        fn boot_publishes_once_and_builders_get_distinct_tickets() {
            let seeds = Seeds::empty();
            assert!(seeds.take().is_none());
            let mut sample = [0xff; 16];
            sample[8..].copy_from_slice(&19u64.to_le_bytes());
            assert!(seeds.initialize(sample));
            assert!(!seeds.initialize([0; 16]));
            let a = seeds.take().unwrap();
            assert_eq!((a.0, a.1), (u64::MAX, 19));
            assert_eq!(a.clone().hash_one(42), a.hash_one(42));
            let b = seeds.take().unwrap();
            assert_eq!((b.0, b.1), (0, 19));
            assert_ne!(a.hash_one(42), b.hash_one(42));
        }

        #[test]
        fn concurrent_table_creation_uses_each_ticket_once() {
            let seeds = Seeds::empty();
            assert!(seeds.initialize([0; 16]));
            let mut tickets = std::thread::scope(|s| {
                let workers = core::array::from_fn::<_, 8, _>(|_| {
                    s.spawn(|| core::array::from_fn::<_, 256, _>(|_| seeds.take().unwrap().0))
                });
                workers
                    .into_iter()
                    .flat_map(|w| w.join().unwrap())
                    .collect::<alloc::vec::Vec<_>>()
            });
            tickets.sort_unstable();
            assert!(tickets.into_iter().eq(0..2048));
        }
    }
}
