// SPDX-License-Identifier: GPL-3.0-or-later
//! TCP controls over the original shared socket, without membership/path authority.
use super::*;
use alloc::sync::Weak;
/// Hybrid branch replay and direct control share the same update order.
/// This object spans allocation and endpoint calls, so it needs a sleepable
/// writer. Never take a branch creation lock from inside an update.
pub(crate) type SavedOptions = Arc<OptionHistory>;
#[derive(Default)]
pub(crate) struct OptionHistory(SharedState<Vec<(u32, u32, Vec<u8>)>>);
impl OptionHistory {
    pub(crate) fn replay(
        &self,
        mut apply: impl FnMut(u32, u32, &[u8]) -> Result<()>,
    ) -> Result<()> {
        for (level, name, value) in self.0.borrow().iter() {
            apply(*level, *name, value)?;
        }
        Ok(())
    }
    pub(crate) fn update(
        &self,
        level: u32,
        name: u32,
        value: &[u8],
        apply: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let mut saved = Vec::new();
        saved
            .try_reserve_exact(value.len())
            .map_err(|_| NetError(105))?;
        saved.extend_from_slice(value);
        let mut options = self.0.borrow_mut();
        let index = options
            .iter()
            .position(|(l, n, _)| (*l, *n) == (level, name));
        if index.is_none() {
            options.try_reserve(1).map_err(|_| NetError(105))?;
        }
        apply()?;
        // Replay in last-successful-set order, including options that affect
        // one another. A replacement reuses its slot even at full capacity.
        if let Some(index) = index {
            options.remove(index);
        }
        options.push((level, name, saved));
        Ok(())
    }
}
#[derive(Clone)]
pub struct DirectControl {
    socket: Weak<Socket>,
    family: u32,
    links: Arc<Links>,
    pub(crate) timeouts: [Option<Duration>; 2],
    pub(crate) options: Option<SavedOptions>,
}
impl Socket {
    pub fn direct_control(self: &Arc<Self>) -> Option<DirectControl> {
        (self.kind == 1 && !self.dns_peer.get() && self.dns.borrow().is_empty()).then(|| {
            DirectControl {
                socket: Arc::downgrade(self),
                family: self.family,
                links: self.network.0.links.clone(),
                timeouts: [None; 2],
                options: None,
            }
        })
    }
}
impl DirectControl {
    pub fn retain(&self) -> Result<TcpLease> {
        self.socket.upgrade().map(TcpLease).ok_or(NetError(9))
    }
    pub fn address_size(&self) -> usize {
        if self.family == 2 {
            16
        } else {
            28
        }
    }
    pub fn address(&self, peer: bool) -> Result<SocketAddr> {
        let socket = self.socket.upgrade().ok_or(NetError(9))?;
        if peer {
            socket.peer_addr()
        } else {
            socket.local_addr()
        }
    }
    pub fn linger(&self) -> Result<[u8; 8]> {
        self.socket.upgrade().ok_or(NetError(9))?.linger()
    }
    pub fn tcp_info(&self) -> Result<[u8; 104]> {
        self.socket.upgrade().ok_or(NetError(9))?.tcp_info()
    }
    pub fn get_option(&self, level: u32, name: u32) -> Result<i32> {
        let owner = self.socket.upgrade().ok_or(NetError(9))?;
        // This view never captures a policy decision or a separate SO_ERROR.
        owner.get_option(level, name)
    }
    pub fn supports_operation(&self, number: u32, level: u32, name: u32) -> bool {
        #[cfg(windows)]
        if matches!(number, 208 | 209) && (level, name) == (1, 15) {
            return false;
        }
        match number {
            204 | 205 | 210 => true,
            208 => matches!(
                (level, name),
                (1, 2 | 6..=9 | 13 | 15) | (6, 1 | 4..=6) | (0, 1 | 2) | (41, 16 | 26 | 67)
            ),
            209 => {
                matches!((level, name), (1, 2..=4 | 7..=9 | 13 | 15 | 30 | 38 | 39) | (6, 1 | 4..=6 | 11) | (0, 1) | (41, 26 | 67))
            }
            _ => false,
        }
    }
    pub fn io_timeout(&self, receive: bool) -> Option<Duration> {
        self.timeouts[usize::from(receive)]
    }
    /// Publish original connected native byte authority with live policy.
    /// A pending/failed connection never becomes a worker TCP capability.
    pub fn direct_tcp(&self) -> Option<DirectTcp> {
        let socket = self.socket.upgrade()?;
        if socket.native.state.connection() != Connection::Connected
            || socket.native.state.pending_error().is_some()
        {
            return None;
        }
        Some(DirectTcp {
            socket: self.socket.clone(),
            links: self.links.clone(),
            peer: self.address(true).ok()?,
        })
    }
    pub fn shutdown(&self, how: u32) -> Result<()> {
        if how > 2 {
            return Err(NetError(22));
        }
        self.socket
            .upgrade()
            .ok_or(NetError(9))?
            .native
            .shutdown(how)
    }
    pub fn set_option_bytes(&self, level: u32, name: u32, value: &[u8]) -> Result<()> {
        if value.len() < 4 {
            return Err(NetError(22));
        }
        let socket = self.socket.upgrade().ok_or(NetError(9))?;
        let apply = || socket.set_option_bytes(level, name, value);
        match &self.options {
            Some(options) => options.update(level, name, value, apply),
            None => apply(),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn history_grows_and_replays_only_the_last_success_in_set_order() {
        let history = OptionHistory::default();
        for key in 0..257u32 {
            history
                .update(1, key, &key.to_le_bytes(), || Ok(()))
                .unwrap();
        }
        history.update(1, 0, &[7], || Ok(())).unwrap();
        assert_eq!(
            history.update(1, 0, &[8], || Err(NetError(92))),
            Err(NetError(92))
        );
        assert_eq!(
            history.update(2, 3, &[9], || Err(NetError(22))),
            Err(NetError(22))
        );
        let mut seen = Vec::new();
        history
            .replay(|level, name, value| {
                seen.push((level, name, value.to_vec()));
                Ok(())
            })
            .unwrap();
        assert_eq!(seen.len(), 257);
        assert_eq!(seen[0], (1, 1, 1u32.to_le_bytes().to_vec()));
        assert_eq!(seen[256], (1, 0, vec![7]));
    }

    #[test]
    #[cfg(unix)]
    fn reuseport_changes_original_transport_and_allows_shared_tcp_udp_bindings() {
        for (family, address) in [(2, "127.0.0.1:0"), (10, "[::1]:0")] {
            for kind in [1, 2] {
                let network = Network::new(NetworkMode::Loopback);
                let first = network.socket(family, kind, 0).unwrap();
                let second = network.socket(family, kind, 0).unwrap();
                assert_eq!(first.get_option(1, 15), Ok(0));
                for value in [-1i32, 0, 1] {
                    if let Some(control) = first.direct_control() {
                        assert!(control.supports_operation(208, 1, 15));
                        assert!(control.supports_operation(209, 1, 15));
                        control
                            .set_option_bytes(1, 15, &value.to_le_bytes())
                            .unwrap();
                        assert_eq!(control.get_option(1, 15), Ok(i32::from(value != 0)));
                    } else {
                        first.set_option(1, 15, value).unwrap();
                    }
                    assert_eq!(
                        first.native.control().unwrap().reuse_port().unwrap(),
                        value != 0
                    );
                    assert_eq!(first.get_option(1, 15), Ok(i32::from(value != 0)));
                }
                first.bind(address.parse().unwrap()).unwrap();
                if kind == 1 {
                    first.listen(4).unwrap();
                }
                let address = first.local_addr().unwrap();
                assert_eq!(second.bind(address), Err(NetError(98)));
                second.set_option(1, 15, 1).unwrap();
                second.bind(address).unwrap();
                if kind == 1 {
                    second.listen(4).unwrap();
                }
                let outsider = network.socket(family, kind, 0).unwrap();
                assert_eq!(outsider.bind(address), Err(NetError(98)));
            }
        }
    }
    #[test]
    fn tcp_qos_controls_update_the_original_host_socket_and_inherit_on_accept() {
        for (family, address, level, name) in [(2, "127.0.0.1:0", 0, 1), (10, "[::1]:0", 41, 67)] {
            let network = Network::new(NetworkMode::Loopback);
            let server = network.socket(family, 1, 0).unwrap();
            server.set_option(level, name, 187).unwrap();
            assert_eq!(server.get_option(level, name), Ok(184));
            if family == 2 {
                assert_eq!(server.native.control().unwrap().tos_v4().unwrap(), 184);
            } else {
                assert_eq!(server.native.traffic_class_v6(), Ok(184));
                assert_eq!(server.set_option(level, name, -2), Err(NetError(22)));
                assert_eq!(server.set_option(level, name, 256), Err(NetError(22)));
            }
            server.bind(address.parse().unwrap()).unwrap();
            server.listen(2).unwrap();
            let client = network.socket(family, 1, 0).unwrap();
            assert!(matches!(
                client.connect(server.local_addr().unwrap()),
                Ok(()) | Err(NetError(115))
            ));
            let until = Instant::now() + Duration::from_secs(3);
            let peer = loop {
                match server.accept() {
                    Ok((peer, _)) => break peer,
                    Err(NetError(11)) if Instant::now() < until => {
                        std::thread::yield_now();
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            assert_eq!(peer.get_option(level, name), Ok(184));
            let control = peer.direct_control().unwrap();
            assert!(control.supports_operation(208, level, name));
            assert!(control.supports_operation(209, level, name));
            control
                .set_option_bytes(level, name, &0x4bi32.to_le_bytes())
                .unwrap();
            assert_eq!(control.get_option(level, name), Ok(0x48));
            assert_eq!(peer.get_option(level, name), Ok(0x48));
            peer.set_option(level, name, -1).unwrap();
            assert_eq!(
                peer.get_option(level, name),
                Ok(if family == 2 { 252 } else { 0 })
            );
            let udp = network.socket(family, 2, 0).unwrap();
            udp.set_option(level, name, 187).unwrap();
            assert_eq!(udp.get_option(level, name), Ok(187));
        }
    }
    #[test]
    fn captured_so_error_uses_policy_published_after_control_admission() {
        use crate::nftables::tests::{batch, chain, table};
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let network = Network::new(NetworkMode::Loopback);
        let mut socket = network.socket(2, 1, 0).unwrap();
        let namespace = Arc::new(crate::netlink::Namespace::default());
        socket.attach_policy(namespace.clone());
        let control = socket.direct_control().unwrap();
        assert!(matches!(
            socket.connect(listener.local_addr().unwrap()),
            Ok(()) | Err(NetError(115))
        ));
        let (_peer, _) = listener.accept().unwrap();
        // Force the pending-completion state deterministically on the same real
        // connected transport; no synthetic completion result is substituted.
        socket.native.state.set_connection(Connection::Connecting);
        batch(
            &namespace,
            &[
                table("completion"),
                chain("completion", "in", Some(1), 0, 0),
            ],
        );
        assert!(control.supports_operation(209, 1, 4));
        assert_eq!(control.get_option(1, 4), Ok(13));
        assert_eq!(control.get_option(1, 4), Ok(0));
        assert_eq!(socket.connect_complete(), Err(NetError(13)));
        assert!(control.direct_tcp().is_none());
    }
    #[test]
    fn original_connection_error_is_consumed_once_across_workers_and_owner() {
        let network = Network::new(NetworkMode::Loopback);
        let socket = network.socket(2, 1, 0).unwrap();
        socket.native.state.set_connection(Connection::Failed(111));
        let control = socket.direct_control().unwrap();
        let barrier = std::sync::Barrier::new(8);
        let results = std::thread::scope(|scope| {
            let tasks: Vec<_> = (0..8)
                .map(|_| {
                    let control = &control;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        control.get_option(1, 4).unwrap()
                    })
                })
                .collect();
            tasks
                .into_iter()
                .map(|task| task.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(results.iter().filter(|&&error| error == 111).count(), 1);
        assert_eq!(results.iter().filter(|&&error| error == 0).count(), 7);
        assert_eq!(socket.get_option(1, 4), Ok(0));
        assert_eq!(socket.connect_complete(), Err(NetError(111)));
        assert!(control.direct_tcp().is_none());
    }
    #[test]
    fn native_completion_options_and_shutdown_share_original_state() {
        use core::net::Ipv4Addr;
        use std::net::TcpListener;
        use trames_shared::io::Read;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let network = Network::new(NetworkMode::Loopback);
        let socket = network.socket(2, 1, 0).unwrap();
        let control = socket.direct_control().unwrap();
        let result = socket.connect(listener.local_addr().unwrap());
        assert!(matches!(result, Ok(()) | Err(NetError(115))));
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        std::thread::spawn(move || {
            assert_eq!(control.get_option(1, 4), Ok(0));
            assert!(control.direct_tcp().is_some());
            let linger = crate::linger_bytes(Some(Duration::from_secs(2)));
            assert_eq!(
                control.set_option_bytes(1, 13, &linger[..4]),
                Err(NetError(22))
            );
            control.set_option_bytes(1, 13, &linger).unwrap();
            assert_eq!(control.linger(), Ok(linger));
            control.set_option_bytes(1, 13, &[0; 8]).unwrap();
            assert_eq!(control.linger(), Ok([0; 8]));
            control.set_option_bytes(1, 9, &1i32.to_le_bytes()).unwrap();
            assert_eq!(control.get_option(1, 9), Ok(1));
            control
                .set_option_bytes(6, 4, &30i32.to_le_bytes())
                .unwrap();
            assert_eq!(control.get_option(6, 4), Ok(30));
            control
                .set_option_bytes(1, 8, &65536i32.to_le_bytes())
                .unwrap();
            assert!(control.get_option(1, 8).unwrap() >= 65536);
            assert_eq!(control.shutdown(3), Err(NetError(22)));
            control.shutdown(1).unwrap();
        })
        .join()
        .unwrap();
        assert_eq!(socket.connect_complete(), Ok(true));
        assert_eq!(socket.get_option(1, 9), Ok(1));
        let mut byte = [0];
        assert_eq!(peer.read(&mut byte).unwrap(), 0);
    }
    #[test]
    fn control_is_shared_weak_and_uses_the_original_endpoint() {
        fn shared<T: Send + Sync>() {}
        shared::<DirectControl>();
        let network = Network::new(NetworkMode::Loopback);
        let socket = network.socket(2, 1, 0).unwrap();
        let control = socket.direct_control().unwrap();
        let worker = control.clone();
        std::thread::spawn(move || worker.set_option_bytes(6, 1, &1i32.to_le_bytes()).unwrap())
            .join()
            .unwrap();
        assert_eq!(socket.get_option(6, 1), Ok(1));
        assert_eq!(control.get_option(1, 39), Ok(2));
        assert!(control.supports_operation(209, 1, 4));
        assert_eq!(control.get_option(1, 4), Ok(0));
        let accepted = control.retain().unwrap();
        drop(socket);
        assert_eq!(network.live_sockets(), 1);
        assert_eq!(control.get_option(6, 1), Ok(1));
        drop(accepted);
        assert_eq!(network.live_sockets(), 0);
        assert_eq!(control.get_option(1, 3), Err(NetError(9)));
        assert!(network.socket(2, 2, 0).unwrap().direct_control().is_none());
        let dns = network.socket(2, 1, 0).unwrap();
        dns.dns_peer.set(true);
        assert!(dns.direct_control().is_none());
    }
}
