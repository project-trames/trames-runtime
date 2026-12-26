// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

fn open(host: &Arc<Host>, quota: &Arc<Quota>, family: u32, kind: u32) -> Arc<Projected> {
    Projected::attach(
        host.clone(),
        family,
        Internet::new(family, kind, 0).unwrap(),
        quota.reserve().unwrap(),
    )
    .unwrap()
}

#[track_caller]
fn wait(socket: &Projected, events: u16) {
    let until = Instant::now() + Duration::from_secs(3);
    while socket.sample(events, true).unwrap() & events == 0 {
        assert!(
            Instant::now() < until,
            "nonblocking endpoint did not become ready"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn tcp_accept_half_close_and_final_lease() {
    let host = Arc::new(Host::default());
    let quota = Arc::new(Quota::default());
    for (family, any) in [(2, "127.0.0.1:0"), (10, "[::1]:0")] {
        let listener = open(&host, &quota, family, 1);
        listener.bind(any.parse().unwrap()).unwrap();
        listener.listen(8).unwrap();
        let address = listener.address_for(family, false).unwrap();
        assert!(matches!(
            listener.accept(quota.reserve().unwrap()),
            Err(NetError(11))
        ));
        assert_eq!(quota.live(), 1);
        let client = open(&host, &quota, family, 1);
        assert!(matches!(
            client.connect(address),
            Ok(()) | Err(NetError(115))
        ));
        wait(&client, 4);
        {
            let _completion = client.completion.lock().unwrap();
            assert_eq!(client.take_error(), Ok(None));
        }
        assert_eq!(client.peer_addr(), Ok(address));
        wait(&listener, 1);
        let (child, peer) = listener.accept(quota.reserve().unwrap()).unwrap();
        assert_eq!(child.state.connection(), Connection::Connected);
        assert_eq!(client.address_for(family, false), Ok(peer));
        assert_eq!(child.get_option(family, 1, 6, 1), Ok(0));
        child.set_option(family, 1, 6, 1, 1).unwrap();
        assert_eq!(child.get_option(family, 1, 6, 1), Ok(1));
        assert!(child.tcp_info().is_ok());
        assert!(child.send_buffer_size().unwrap() > 0 && child.recv_buffer_size().unwrap() > 0);
        child.set_linger(None).unwrap();
        assert_eq!(child.linger(), Ok(None));
        assert_eq!(child.at_mark(), Ok(false));
        let mut buf = [0; 8];
        assert_eq!(child.read_tcp(&mut buf, 0), Err(NetError(11)));
        assert_eq!(client.send_connected(b"abc"), Ok(3));
        wait(&child, 1);
        assert_eq!(child.tcp_readable_bytes(), Ok(3));
        assert_eq!(child.read_tcp(&mut buf, MSG_PEEK), Ok(3));
        assert_eq!(child.read_tcp(&mut buf, 0), Ok(3));
        assert_eq!(&buf[..3], b"abc");
        client.shutdown(1).unwrap();
        wait(&child, 1);
        assert_eq!(child.sample(0x2001, true), Ok(0x2001));
        assert_eq!(child.sample(0x2005, true), Ok(0x2005));
        assert_eq!(
            host.ready_many(&[(child.opened.id, 1), (child.opened.id, 4)]),
            [1, 4]
        );
        assert_eq!(child.read_tcp(&mut buf, 0), Ok(0));
        assert_eq!(child.sample(1, true), Ok(1));
        assert_eq!(child.send(b"x", false, None), Ok(1));
        wait(&client, 1);
        assert_eq!(client.read_tcp(&mut buf, 0), Ok(1));
        let id = child.opened.id;
        let lease = child.clone();
        drop((listener, child, client));
        assert_eq!(quota.live(), 1);
        assert!(host.peer_addr(id).is_ok());
        drop(lease);
        assert_eq!(host.peer_addr(id), Err(NetError(9)));
        assert_eq!(quota.live(), 0);
    }
}

#[test]
fn udp_observer_packet_info_and_ordered_batch() {
    struct Wake(Arc<AtomicUsize>);
    impl trames_shared::IoWake for Wake {
        fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {
            self.0.fetch_add(1, Relaxed);
        }
    }
    let host = Arc::new(Host::default());
    let quota = Arc::new(Quota::default());
    let dst = open(&host, &quota, 2, 2);
    let src = open(&host, &quota, 2, 2);
    for s in [&src, &dst] {
        s.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    }
    let from = src.address_for(2, true).unwrap();
    let to = dst.address_for(2, true).unwrap();
    let id = dst.opened.id;
    {
        let _update = dst.receive_control_update.lock().unwrap();
        dst.enable_packet_info(false, true).unwrap();
        assert_eq!(dst.error_queue(), cfg!(target_os = "linux"));
        if dst.error_queue() {
            dst.enable_errors(true).unwrap();
            assert!(matches!(dst.receive_error(8, 0x2000, 0), Err(NetError(11))));
        } else {
            assert_eq!(dst.enable_errors(true), Err(NetError(92)));
        }
    }
    let observer = host.observer(id).unwrap();
    let _ = dst.poll_epoch();
    let count = Arc::new(AtomicUsize::new(0));
    let target: Arc<dyn trames_shared::IoWake> = Arc::new(Wake(count.clone()));
    let signal = trames_shared::IoSignal::new(1, Arc::downgrade(&target));
    let _binding = dst.opened.ready.subscribe(&signal);
    assert_eq!(host.ready_many(&[(id, 1), (0, 1)]), [0, 32]);
    assert_eq!(src.send_packet(b"payload", to, from.ip()), Ok(7));
    assert_eq!(crate::test_wait::readable(&observer, 2000), 1);
    assert!(dst.poll_epoch().is_some());
    host.notify(id).unwrap();
    assert!(count.load(Relaxed) > 0);
    assert_eq!(
        host.ready_many(&[(id, 1), (0, 1), (src.opened.id, 4), (id, 1), (id, 4)]),
        [1, 32, 4, 1, 4]
    );
    assert_eq!(dst.datagram_readable_bytes(), Ok(7));
    let mut buf = [0; 16];
    for peek in [true, false] {
        assert_eq!(
            dst.receive_datagram(&mut buf, peek, true),
            Ok((7, from, Some(to.ip())))
        );
        assert_eq!(&buf[..7], b"payload");
    }
    assert_eq!(src.send(&[], false, Some(to)), Ok(0));
    wait(&dst, 1);
    assert_eq!(
        dst.receive_datagram(&mut buf, false, false),
        Ok((0, from, None))
    );
    assert_eq!(
        dst.receive_datagram(&mut buf, false, false),
        Err(NetError(11))
    );
    drop(dst);
    assert_eq!(host.notify(id), Err(NetError(9)));
    assert_eq!(host.ready_many(&[(id, 1)]), [32]);
}

#[test]
fn reject_cross_session_reuse_and_release_failed_opens() {
    let host = Arc::new(Host::default());
    let other = Host::default();
    let quota = Arc::new(Quota::default());
    let request = Internet::new(2, 1, 0).unwrap();
    assert!(matches!(
        Projected::attach(host.clone(), 99, request, quota.reserve().unwrap()),
        Err(NetError(97))
    ));
    assert_eq!(quota.live(), 0);
    let first = open(&host, &quota, 2, 2);
    let id = first.opened.id;
    assert!(!first.dedicated_echo());
    assert_eq!(other.sample(id, 1, false), Err(NetError(9)));
    other.close(id);
    assert!(first.sample(1, false).is_ok());
    drop(first);
    let second = open(&host, &quota, 2, 2);
    assert_ne!(second.opened.id, id);
    assert_eq!(host.notify(id), Err(NetError(9)));
    assert!(host.poll_epoch(id).is_none());
    assert!(host.observer(id).is_err());
    host.close(id);
    assert_eq!(quota.live(), 1);
    drop(second);
    assert_eq!(quota.live(), 0);
}

#[test]
fn echo_backend_observes_empty_nonblocking_receive() {
    let host = Arc::new(Host::default());
    let quota = Arc::new(Quota::default());
    let request = Internet::new(2, 3, 1).unwrap();
    let endpoint = match Projected::attach(host, 2, request, quota.reserve().unwrap()) {
        Err(NetError(1 | 13 | 93)) => return,
        other => other.unwrap(),
    };
    assert!(matches!(endpoint.receive_echo(2, true), Err(NetError(11))));
    endpoint.discard_echo();
}
