// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared socket OFDs, live TCP capabilities and original shared namespace policy.
use super::*;
#[derive(Clone)]
pub struct DirectTcpFd {
    pub tcp: trames_net::DirectTcp,
    pub(super) lease: Option<trames_net::TcpLease>,
    pub flags: u32,
    pub(super) status: StatusFlags,
    pub timeouts: [Option<core::time::Duration>; 2],
}
impl DirectTcpFd {
    pub fn nonblocking(&self) -> bool {
        self.status.get() & O_NONBLOCK != 0
    }
}
/// A stopped cohort needs only transport identity. Live lookup always
/// consults the original membership, even for descriptors created later.
#[derive(Clone, Default)]
pub struct DirectNetwork(Arc<[trames_net::TcpPoll]>, Option<SharedFiles>);
impl DirectNetwork {
    pub fn with_control<T>(
        &self,
        fd: u32,
        operation: impl FnOnce(&trames_net::DirectControl) -> T,
    ) -> Option<T> {
        let open = self.1.as_ref()?.control_open(fd)?;
        open.socket.as_ref()?.with_direct_control(operation)
    }

    pub fn is_socket(&self, fd: u32) -> bool {
        self.1.as_ref().is_some_and(|files| files.is_socket(fd))
    }
    pub fn get(&self, fd: u32) -> Option<DirectTcpFd> {
        self.1.as_ref()?.tcp_lookup(fd)
    }
    pub fn shares_resources(&self, other: &Self) -> bool {
        use core::cmp::Ordering;
        let (mut left, mut right) = (&*self.0, &*other.0);
        while let ([a, rest_a @ ..], [b, rest_b @ ..]) = (left, right) {
            match a.compare_socket(b) {
                Ordering::Less => left = rest_a,
                Ordering::Greater => right = rest_b,
                Ordering::Equal => return true,
            }
        }
        false
    }
}
/// Reuse TCP capabilities while preparing one stopped execution cohort.
/// Discard before running guests: connect and timeout changes need not
/// change FD membership. Key by actual Files membership: forks can share a
/// content version while owning independently mutable numeric tables. Captures
/// retain that membership allocation, preventing address reuse during the epoch.
#[derive(Default)]
pub struct NetworkEpoch {
    captures: BTreeMap<usize, (Arc<fd_table::DescriptorVersion>, DirectNetwork)>,
}
impl NetworkEpoch {
    pub fn capture(&mut self, vfs: &Vfs) -> DirectNetwork {
        let identity = vfs.fds.identity();
        self.captures
            .entry(vfs.fds.membership().capture_identity().0)
            .or_insert_with(|| (identity, vfs.direct_network()))
            .1
            .clone()
    }
}
impl Vfs {
    /// Inspect only the requested FD when deciding whether byte I/O can run
    /// on a worker. Unrelated sockets do not affect this capability.
    pub fn direct_tcp_fd(&self, fd: u32) -> Option<DirectTcpFd> {
        let descriptor = self.fds.get(&fd)?;
        let result = Self::direct_tcp_open(&descriptor.open.borrow());
        result
    }
    fn direct_tcp_open(open: &OpenDescription) -> Option<DirectTcpFd> {
        Self::direct_tcp_shared(&open.shared)
    }
    pub(super) fn direct_tcp_shared(open: &SharedOpenDescription) -> Option<DirectTcpFd> {
        let socket = open.socket.as_ref()?;
        Some(DirectTcpFd {
            tcp: socket.direct_tcp()?,
            lease: None,
            flags: open.flags.get(),
            status: open.flags.clone(),
            timeouts: socket.io_timeouts(),
        })
    }
    /// Track changes on the original socket across close or numeric reuse.
    /// A callback may itself need Files. Retain no table guard across it.
    pub fn with_socket_control<T>(&mut self, fd: u32, operation: impl FnOnce(&mut Self) -> T) -> T {
        match self.socket_operation(fd) {
            Ok(socket) => socket.with_socket_changes(|| operation(self)),
            Err(_) => operation(self),
        }
    }
    pub fn direct_network(&self) -> DirectNetwork {
        // Never allocate an fd-indexed array up to the highest descriptor.
        let mut entries: Vec<_> = self
            .fds
            .entries()
            .values()
            .filter_map(|descriptor| {
                let open = descriptor.open.borrow();
                Some(open.socket.as_ref()?.direct_tcp()?.poll_only())
            })
            .collect();
        // Membership has been released. Count one transport per alias set.
        entries.sort_unstable_by(trames_net::TcpPoll::compare_socket);
        entries.dedup_by(|a, b| a.shares_socket(b));
        DirectNetwork(entries.into(), Some(self.fds.worker_membership()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn closing_a_lingering_stream_parks_only_the_last_descriptor() {
        let mut v = Vfs::default();
        let fabric = trames_net::Fabric::new().unwrap();
        v.configure_virtual_network(&fabric, 2, NetworkMode::Full)
            .unwrap();
        let address = "127.0.0.1:34283".parse().unwrap();
        let server = v.socket(2, 1, 0).unwrap();
        let listener = v.socket_fd(server).unwrap();
        listener
            .bind_bytes(&trames_net::encode_address(address))
            .unwrap();
        listener.listen(1).unwrap();
        let client = v.socket(2, 1, 0).unwrap();
        assert_eq!(
            v.socket_fd(client).unwrap().connect(address),
            Err(trames_net::NetError(115))
        );
        let (peer, _) = v.accept(server, 0).unwrap();
        let files = v.shared_files();
        let paths = v.path_queries();
        let duplicate = files.duplicate(client, 0, false).unwrap().unwrap();
        v.socket_fd(client)
            .unwrap()
            .set_option_bytes(1, 13, &[1, 0, 0, 0, 1, 0, 0, 0])
            .unwrap();
        assert!(paths
            .close_file(&files, client, 1)
            .unwrap()
            .unwrap()
            .is_none());
        fabric.set_link_faults(1, 0);
        assert_eq!(
            v.socket_fd(duplicate).unwrap().send(b"pending", 0, None),
            Ok(7)
        );
        let work = paths
            .close_file(&files, duplicate, 1)
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(files.lookup(duplicate), Some(Err(Errno(9)))));
        assert!(!work.ready());
        assert!(!work.host_work());
        let replacement = v.socket(2, 2, 0).unwrap();
        std::thread::sleep(Duration::from_millis(1010));
        assert!(work.ready());
        assert!(matches!(
            work.run(),
            FileOutcome::Complete(FileReply {
                result: Ok(FileValue::Count(0)),
                ..
            })
        ));
        assert!(v.socket_fd(replacement).is_ok());
        assert!(v.socket_fd(peer).is_ok());
    }

    #[test]
    fn a_first_dns_send_rearms_an_already_subscribed_udp_reader() {
        let mut v = Vfs::default();
        v.configure_network(NetworkMode::Outbound).unwrap();
        let fd = v.socket(2, 2 | O_NONBLOCK, 0).unwrap();
        let direct = v.direct_descriptors();
        let reader = direct.get(fd).unwrap();
        let socket = v.socket_operation(fd).unwrap();
        let mut wait = trames_shared::HostWait::new().unwrap();
        wait.begin();
        wait.retain(reader.subscribe(wait.signal()));
        assert!(!wait.signal().ready());
        let revision = socket.wait_revision();
        socket.with_socket_changes(|| {
            socket
                .send(b"xx", 0, Some("169.254.0.53:53".parse().unwrap()))
                .unwrap();
        });
        assert_ne!(socket.wait_revision(), revision);
        assert!(
            wait.signal().ready(),
            "the old native-only wait must be rearmed"
        );
        assert_eq!(socket.recv(512, 0).unwrap().data[3] & 15, 1);
    }
    use core::{net::Ipv4Addr, time::Duration};
    use std::net::TcpListener;
    use trames_shared::io::Read;
    #[test]
    fn socket_control_excludes_timeout_mutation_but_never_blocks_files_or_accepted_io() {
        let mut v = Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        let fd = v.socket(2, 1, 0).unwrap();
        let original = v.socket_operation(fd).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        assert!(matches!(
            original.connect(listener.local_addr().unwrap()),
            Ok(()) | Err(trames_net::NetError(115))
        ));
        let _peer = listener.accept().unwrap().0;
        assert_eq!(original.connect_complete(), Ok(true));
        let network = v.direct_network();
        let accepted = network.get(fd).unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (changed_tx, changed_rx) = std::sync::mpsc::channel();
        let control = original.clone();
        let mut wait = trames_shared::HostWait::new().unwrap();
        wait.begin();
        let worker = original
            .with_control(wait.signal(), |_| {
                let worker = std::thread::spawn(move || {
                    started_tx.send(()).unwrap();
                    control.set_io_timeout(true, Some(Duration::from_millis(7)));
                    changed_tx.send(()).unwrap();
                });
                started_rx.recv().unwrap();
                assert_eq!(
                    changed_rx.recv_timeout(Duration::from_millis(20)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                );
                assert_eq!(original.io_timeout(true), None);
                let other = v.eventfd(0, 0).unwrap();
                let (tx, rx) = std::sync::mpsc::channel();
                let reader = network.clone();
                let lookup =
                    std::thread::spawn(move || tx.send(reader.get(fd).unwrap().timeouts).unwrap());
                assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), [None; 2]);
                lookup.join().unwrap();
                v.close(other).unwrap();
                worker
            })
            .ok()
            .unwrap();
        changed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.join().unwrap();
        assert_eq!(
            network.get(fd).unwrap().timeouts[1],
            Some(Duration::from_millis(7))
        );
        assert_eq!(accepted.timeouts, [None; 2]);
        v.close(fd).unwrap();
    }
    #[test]
    fn promoted_tcp_interest_preserves_oneshot_aliases_and_worker_control() {
        use trames_shared::io::Write;
        let mut v = Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        let fd = v.socket(2, 1, 0).unwrap();
        let alias = v.dup(fd, 0, false).unwrap();
        let ep = v.epoll_create(0).unwrap();
        v.epoll_ctl(ep, 1, fd, 0xc0000004, 7).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let socket = v.socket_fd(fd).unwrap();
        assert!(matches!(
            socket.connect(listener.local_addr().unwrap()),
            Ok(()) | Err(trames_net::NetError(115))
        ));
        let (mut peer, _) = listener.accept().unwrap();
        assert_eq!(socket.connect_complete(), Ok(true));
        drop(socket);
        // Consume ONESHOT through the original owner interest after connect,
        // then prove the subsequent capture cannot silently rearm its state.
        assert_eq!(v.epoll_wait(ep, 1, |_, _| Ok(None)).unwrap(), vec![(4, 7)]);
        v.direct_network();
        let direct = v.direct_descriptors();
        assert!(direct.get(ep).unwrap().epoll_wait(1).unwrap().is_empty());
        assert_eq!(
            direct.epoll_control(ep, 3, fd, 0xc0000001, 99),
            Some(Ok(()))
        );
        peer.write_all(b"x").unwrap();
        let deadline = trames_shared::time::Instant::now() + Duration::from_secs(2);
        while direct.get(fd).unwrap().poll_ready(1) == Some(0) {
            assert!(trames_shared::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let count = core::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let (direct, count) = (&direct, &count);
                scope.spawn(move || {
                    let events = direct.get(ep).unwrap().epoll_wait(1).unwrap();
                    if !events.is_empty() {
                        assert_eq!(events, vec![(1, 99)]);
                    }
                    count.fetch_add(events.len(), Ordering::Relaxed);
                });
            }
        });
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert_eq!(direct.epoll_control(ep, 3, fd, 1, 123), Some(Ok(())));
        assert_eq!(v.close_quiescent_tcp(fd), Some(Ok(())));
        assert_eq!(v.eventfd(1, 0).unwrap(), fd);
        assert_eq!(
            direct.get(ep).unwrap().epoll_wait(1).unwrap(),
            vec![(1, 123)]
        );
        assert_eq!(v.read(alias, 1).unwrap(), b"x");
        assert_eq!(v.close_quiescent_tcp(alias), Some(Ok(())));
        assert!(direct.get(ep).unwrap().epoll_wait(1).unwrap().is_empty());
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
    #[test]
    fn worker_completion_publishes_original_tcp_to_live_aliases_with_timeouts() {
        use trames_shared::io::Read;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut v = Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        let network = v.direct_network(); // capture before creation
        let fd = v.socket(2, 1 | O_NONBLOCK, 0).unwrap();
        let alias = v.dup(fd, 0, false).unwrap();
        let socket = v.socket_fd(fd).unwrap();
        socket.set_io_timeout(true, Some(Duration::from_millis(123)));
        let result = v.with_socket_control(fd, |v| {
            v.socket_fd(fd)
                .unwrap()
                .connect(listener.local_addr().unwrap())
        });
        assert!(matches!(result, Ok(()) | Err(trames_net::NetError(115))));
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let worker = network.clone();
        std::thread::spawn(move || {
            assert_eq!(
                worker.with_control(alias, |control| control.get_option(1, 4)),
                Some(Ok(0))
            );
            let tcp = worker
                .get(alias)
                .expect("completion publishes without owner refresh");
            assert_eq!(tcp.timeouts[1], Some(Duration::from_millis(123)));
            assert!(tcp.nonblocking());
            tcp.tcp.send(b"x", 0).unwrap();
        })
        .join()
        .unwrap();
        assert_eq!(socket.connect_complete(), Ok(true));
        let mut byte = [0];
        peer.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"x");
        assert!(network.get(fd).is_some());
    }
    #[test]
    fn connected_close_is_atomic_with_accepted_leases_and_preserves_aliases() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut v = Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        let fd = v.socket(2, 1, 0).unwrap();
        let socket = v.socket_fd(fd).unwrap();
        assert!(matches!(
            socket.connect(listener.local_addr().unwrap()),
            Ok(()) | Err(trames_net::NetError(115))
        ));
        let (mut peer, _) = listener.accept().unwrap();
        assert_eq!(socket.connect_complete(), Ok(true));
        drop(socket);
        let network = v.direct_network();
        let alias = v.dup(fd, 0, false).unwrap();
        let accepted = network.get(fd).unwrap();
        assert_eq!(v.close_quiescent_tcp(fd), None);
        assert!(v.socket_fd(fd).is_ok());
        drop(accepted);
        assert_eq!(v.close_quiescent_tcp(fd), Some(Ok(())));
        assert!(network.get(fd).is_none());
        assert_eq!(
            network.with_control(alias, |c| c.get_option(6, 1)),
            Some(Ok(0))
        );
        assert_eq!(v.close_quiescent_tcp(alias), Some(Ok(())));
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        assert_eq!(v.socket(2, 1, 0).unwrap(), fd);
    }

    #[test]
    fn control_publication_preserves_aliases_after_close_and_fd_reuse() {
        let mut v = Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        let network = v.direct_network();
        let fd = v.socket(2, 1, 0).unwrap();
        let alias = v.dup(fd, 0, false).unwrap();
        assert_eq!(
            network.with_control(fd, |c| c.set_option_bytes(6, 1, &1i32.to_le_bytes())),
            Some(Ok(()))
        );
        assert_eq!(v.with_socket_control(fd, |v| v.close(fd)), Ok(()));
        let event = v.eventfd(0, 0).unwrap();
        assert_eq!(event, fd);
        assert!(network
            .with_control(event, |c| c.get_option(6, 1))
            .is_none());
        assert_eq!(
            network.with_control(alias, |c| c.get_option(6, 1)),
            Some(Ok(1))
        );
        let weak = network.with_control(alias, Clone::clone).unwrap();
        assert_eq!(v.with_socket_control(alias, |v| v.close(alias)), Ok(()));
        assert_eq!(v.live_sockets(), 0);
        assert_eq!(weak.get_option(6, 1), Err(trames_net::NetError(9)));
    }
    #[test]
    fn object_transition_waits_for_controls_without_holding_files_or_other_sockets() {
        let mut v = Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        let fd = v.socket(2, 1, 0).unwrap();
        let other = v.socket(2, 1, 0).unwrap();
        let network = v.direct_network();
        let (entered, ready) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let active = network.clone();
        let worker = std::thread::spawn(move || {
            active.with_control(fd, |c| {
                entered.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(3)).unwrap();
                c.get_option(6, 1)
            })
        });
        ready.recv_timeout(Duration::from_secs(3)).unwrap();
        let factory = v.descriptor_factory();
        let concurrent = network.clone();
        let helper = std::thread::spawn(move || {
            let event = factory.eventfd(0, 0).unwrap();
            assert_eq!(
                concurrent.with_control(other, |c| c.set_option_bytes(6, 1, &1i32.to_le_bytes())),
                Some(Ok(()))
            );
            release.send(()).unwrap();
            event
        });
        // Owner mutation takes this socket's writer side only. The helper can
        // allocate through Files and control another socket while it waits.
        assert_eq!(
            v.with_socket_control(fd, |v| v.socket_fd(fd).unwrap().set_option(6, 1, 1)),
            Ok(())
        );
        assert_eq!(worker.join().unwrap(), Some(Ok(0)));
        let event = helper.join().unwrap();
        v.close(event).unwrap();
        assert_eq!(
            network.with_control(fd, |c| c.get_option(6, 1)),
            Some(Ok(1))
        );
        let mut virtual_vfs = Vfs::default();
        virtual_vfs
            .configure_local_fabric(NetworkMode::Full)
            .unwrap();
        let fd = virtual_vfs.socket(2, 1, 0).unwrap();
        assert!(virtual_vfs
            .direct_network()
            .with_control(fd, |c| c.get_option(6, 1))
            .is_none());
    }

    #[test]
    fn equal_fork_versions_bind_each_capture_to_its_actual_files_membership() {
        let mut parent = Vfs::default();
        parent.configure_network(NetworkMode::Loopback).unwrap();
        let mut child = parent.clone();
        assert!(Arc::ptr_eq(&parent.fds.identity(), &child.fds.identity()));
        let mut epoch = NetworkEpoch::default();
        let a = epoch.capture(&parent);
        let b = epoch.capture(&child);
        let tcp = parent.socket(2, 1, 0).unwrap();
        assert!(a.is_socket(tcp));
        assert!(!b.is_socket(tcp));
        let event = child.eventfd(0, 0).unwrap();
        assert_eq!(event, tcp);
        assert!(!b.is_socket(event));
        assert!(a.is_socket(tcp));
        let child_tcp = child.socket(2, 1, 0).unwrap();
        assert!(b.is_socket(child_tcp));
        assert!(!a.is_socket(child_tcp));
        parent.close(tcp).unwrap();
        assert!(!a.is_socket(tcp));
        assert!(b.is_socket(child_tcp));
    }
    #[test]
    fn existing_empty_capture_observes_new_connections_and_actual_close_reuse() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut v = Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        let capture = v.direct_network();
        let fd = v.socket(2, 1, 0).unwrap();
        let socket = v.socket_fd(fd).unwrap();
        assert!(matches!(
            socket.connect(listener.local_addr().unwrap()),
            Ok(()) | Err(trames_net::NetError(115))
        ));
        let (mut peer, _) = listener.accept().unwrap();
        assert_eq!(socket.connect_complete(), Ok(true));
        // No refresh or new epoch after connection, dup or timeout changes.
        v.set_descriptor_limit(1 << 19);
        let high = v.dup(fd, 1 << 18, false).unwrap();
        assert_eq!(high, 1 << 18);
        let late = v.direct_network();
        assert_eq!(late.0.len(), 1);
        assert!(late.shares_resources(&late));
        let send_timeout = Some(Duration::from_millis(72));
        socket.set_io_timeout(false, send_timeout);
        assert_eq!(capture.get(high).unwrap().timeouts, [send_timeout, None]);
        assert_eq!(
            v.retain_uring_fd(high)
                .unwrap()
                .direct_tcp()
                .unwrap()
                .timeouts,
            [send_timeout, None]
        );
        v.close(high).unwrap();
        let accepted = capture.get(fd).unwrap();
        assert_eq!(
            std::thread::spawn(move || {
                let result = accepted.tcp.send(b"live", 0);
                drop(accepted);
                result
            })
            .join()
            .unwrap(),
            Ok(4)
        );
        let mut bytes = [0; 4];
        peer.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"live");
        let retained = capture.get(fd).unwrap();
        drop(socket);
        v.close(fd).unwrap();
        assert_eq!(v.socket(2, 2, 0).unwrap(), fd);
        assert!(capture.get(fd).is_none());
        assert_eq!(retained.tcp.send(b"held", 0), Ok(4));
        peer.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"held");
        drop(retained);
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!(peer.read(&mut bytes).unwrap(), 0);
    }
    #[test]
    fn accept_copyout_reserves_slot_without_locking_or_partial_publication() {
        let mut v = Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        let fd = v.socket(2, 1, 0).unwrap();
        let socket = v.socket_fd(fd).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        socket.listen(2).unwrap();
        let capture = v.direct_network();
        let factory = v.descriptor_factory();
        let mut client = std::net::TcpStream::connect(socket.local_addr().unwrap()).unwrap();
        let deadline = trames_shared::time::Instant::now() + Duration::from_secs(2);
        let failed = loop {
            let factory = factory.clone();
            let result = v.accept_output(fd, 0, |_| {
                let other = std::thread::spawn(move || factory.eventfd(0, 0).unwrap())
                    .join()
                    .unwrap();
                assert_eq!(other, fd + 2);
                Err(Errno(14))
            });
            if result != Err(Errno(11)) {
                break result;
            }
            assert!(trames_shared::time::Instant::now() < deadline);
            std::thread::yield_now();
        };
        assert_eq!(failed, Err(Errno(14)));
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
        let _client = std::net::TcpStream::connect(socket.local_addr().unwrap()).unwrap();
        let (new, _) = loop {
            match v.accept(fd, O_CLOEXEC | O_NONBLOCK) {
                Ok(result) => break result,
                Err(Errno(11)) => {
                    assert!(trames_shared::time::Instant::now() < deadline);
                    std::thread::yield_now();
                }
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(new, fd + 1);
        assert!(capture.get(new).unwrap().nonblocking());
        assert!(v.descriptor(new).unwrap().cloexec.get());
    }

    #[test]
    fn tcp_capabilities_refresh_without_fd_mutation_and_do_not_delay_last_close() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut v = Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        let fd = v.socket(2, 1, 0).unwrap();
        let socket = v.socket_fd(fd).unwrap();
        let flags = v.fd_flags_snapshot().get(fd).unwrap();
        assert!(v.direct_network().get(fd).is_none());
        let mut before_connect = NetworkEpoch::default();
        assert!(before_connect.capture(&v).get(fd).is_none());
        drop(before_connect);
        assert!(matches!(
            socket.connect(listener.local_addr().unwrap()),
            Ok(()) | Err(trames_net::NetError(115))
        ));
        let (mut peer, _) = listener.accept().unwrap();
        assert_eq!(socket.connect_complete(), Ok(true));
        assert_eq!(v.fd_flags_snapshot().get(fd).unwrap(), flags);
        // Connection completion has not changed FD membership. A new cohort
        // must still discover it, then share that one capture across threads.
        let shared = v.clone_with_resources(true, true);
        let mut epoch = NetworkEpoch::default();
        let capability = epoch.capture(&v);
        let sibling = epoch.capture(&shared);
        assert!(Arc::ptr_eq(&capability.0, &sibling.0));
        assert!(capability.get(fd).is_some());
        assert!(v.direct_tcp_fd(fd).is_some());
        assert!(v.direct_tcp_fd(u32::MAX).is_none());
        drop(epoch);
        drop(shared);
        let weak_tcp = capability.get(fd).unwrap().tcp.clone();
        drop(socket);
        v.close(fd).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
        assert_eq!(weak_tcp.send(b"closed", 0), Err(trames_net::NetError(9)));
        assert!(capability.get(fd).is_none());
        assert!(v.direct_network().get(fd).is_none());
        assert!(NetworkEpoch::default().capture(&v).get(fd).is_none());
    }
    #[test]
    fn network_captures_compare_transport_sets_across_fork_close_and_number_reuse() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let connect = |v: &mut Vfs| {
            let fd = v.socket(2, 1, 0).unwrap();
            let socket = v.socket_fd(fd).unwrap();
            assert!(matches!(
                socket.connect(listener.local_addr().unwrap()),
                Ok(()) | Err(trames_net::NetError(115))
            ));
            let (peer, _) = listener.accept().unwrap();
            assert_eq!(socket.connect_complete(), Ok(true));
            (fd, peer)
        };
        let mut v = Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        let (common, _first) = connect(&mut v);
        let mut child = v.clone();
        let (parent_only, _second) = connect(&mut v);
        let (child_only, _third) = connect(&mut child);
        assert_eq!(parent_only, child_only);
        let parent = v.direct_network();
        let shared = child.direct_network();
        assert!(parent.shares_resources(&shared));
        assert!(shared.shares_resources(&parent));
        child.close(common).unwrap();
        let (reused, _fourth) = connect(&mut child);
        assert_eq!(reused, common);
        let separate = child.direct_network();
        assert!(!parent.shares_resources(&separate));
        assert!(!separate.shares_resources(&parent));
        assert!(shared.shares_resources(&separate));
    }
    #[test]
    fn accepted_tcp_lease_survives_alias_close_and_fd_reuse_until_worker_release() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut v = Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        let fd = v.socket(2, 1, 0).unwrap();
        let socket = v.socket_fd(fd).unwrap();
        assert!(matches!(
            socket.connect(listener.local_addr().unwrap()),
            Ok(()) | Err(trames_net::NetError(115))
        ));
        let (mut peer, _) = listener.accept().unwrap();
        assert_eq!(socket.connect_complete(), Ok(true));
        drop(socket);
        let cap = v.direct_network().get(fd).unwrap().tcp.clone();
        let lease = v.retain_uring_fd(fd).unwrap().tcp_lease().unwrap();
        let alias = v.dup(fd, 0, false).unwrap();
        let mut child = v.clone();
        v.close(fd).unwrap();
        v.close(alias).unwrap();
        child.close_all();
        let replacement = v.socket(2, 2, 0).unwrap();
        assert_eq!(replacement, fd);
        assert!(v
            .retain_uring_fd(replacement)
            .unwrap()
            .tcp_lease()
            .is_none());
        assert_eq!(cap.send(b"original", 0), Ok(8));
        let mut bytes = [0; 8];
        peer.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"original");
        drop((v, child));
        peer.set_nonblocking(true).unwrap();
        assert_eq!(
            peer.read(&mut [0; 1]).unwrap_err().kind(),
            trames_shared::io::ErrorKind::WouldBlock
        );
        std::thread::spawn(move || drop(lease)).join().unwrap();
        peer.set_nonblocking(false).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
        assert_eq!(cap.recv(1, 0), Err(trames_net::NetError(9)));
    }
}
