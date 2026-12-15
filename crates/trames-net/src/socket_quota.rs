// SPDX-License-Identifier: GPL-3.0-or-later
//! Socket lifetime accounting uses the same implementation on both targets.
pub(crate) use trames_kernel_net::{Quota, Reservation};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NetError;
    use trames_shared::prelude::*;
    const LIMIT: usize = 64;
    use alloc::sync::Arc;
    #[test]
    fn concurrent_reservations_obey_the_bound_and_release_on_the_worker() {
        let quota = Arc::new(Quota::<LIMIT>::default());
        let ready = std::sync::Barrier::new(9);
        let release = std::sync::Barrier::new(9);
        std::thread::scope(|s| {
            for _ in 0..8 {
                let quota = &quota;
                let ready = &ready;
                let release = &release;
                s.spawn(move || {
                    let leases: Vec<_> = (0..16)
                        .filter_map(|_| match quota.reserve() {
                            Ok(lease) => Some(lease),
                            Err(e) => {
                                assert_eq!(e, NetError(24));
                                None
                            }
                        })
                        .collect();
                    ready.wait();
                    release.wait();
                    drop(leases);
                });
            }
            ready.wait();
            assert_eq!(quota.live(), LIMIT);
            assert!(matches!(quota.reserve(), Err(NetError(24))));
            release.wait();
        });
        assert_eq!(quota.live(), 0);
        let slot = quota.reserve().unwrap();
        assert_eq!(quota.live(), 1);
        drop(slot);
        assert_eq!(quota.live(), 0);
    }
}
