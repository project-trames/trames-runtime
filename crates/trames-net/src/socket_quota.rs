// SPDX-License-Identifier: GPL-3.0-or-later
//! Existing socket bounds, reserved before effects and released by actual leases.
use crate::MAX_SOCKETS;
pub use trames_kernel_net::GUEST_SOCKET_LIMIT;
#[cfg(test)]
use trames_shared::prelude::*;
pub(crate) type Quota<const LIMIT: usize = MAX_SOCKETS> = trames_kernel_net::Quota<LIMIT>;
pub(crate) type Reservation<const LIMIT: usize = MAX_SOCKETS> =
    trames_kernel_net::Reservation<LIMIT>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NetError;
    use alloc::sync::Arc;
    #[test]
    fn concurrent_reservations_obey_the_bound_and_release_on_the_worker() {
        let quota = Arc::new(Quota::<MAX_SOCKETS>::default());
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
            assert_eq!(quota.live(), MAX_SOCKETS);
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
