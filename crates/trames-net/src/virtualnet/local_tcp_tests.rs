// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::{Network, Socket as ApiSocket, SocketBackend};

fn connect(a: &Network, b: &Network, addr: &str) -> (Arc<ApiSocket>, Arc<ApiSocket>) {
    let addr: SocketAddr = addr.parse().unwrap();
    let family = if addr.is_ipv4() { 2 } else { 10 };
    let listener = b.socket(family, 1, 0).unwrap();
    listener.bind(addr).unwrap();
    listener.listen(2).unwrap();
    let sender = a.socket(family, 1, 0).unwrap();
    assert_eq!(sender.connect(addr), Err(NetError(115)));
    let (receiver, _) = listener.accept().unwrap();
    sender.set_option(6, 1, 1).unwrap();
    receiver.set_option(6, 1, 1).unwrap();
    (sender, receiver)
}

fn endpoint(socket: &ApiSocket) -> &Endpoint {
    let SocketBackend::Virtual(s) = &socket.backend else {
        panic!("expected virtual socket")
    };
    s.local_tcp.get().expect("matching active open")
}

#[test]
fn local_and_ethernet_batch_then_return_original_queues_on_control() {
    for addr in [
        "127.0.0.1:44000",
        "[::1]:44000",
        "10.0.0.2:44000",
        "10.0.0.3:44001",
        "[fd00::3]:44002",
    ] {
        let f = Fabric::new().unwrap();
        let a = Network::virtual_network(&f, 2, NetworkMode::Outbound).unwrap();
        let b = Network::virtual_network(&f, 3, NetworkMode::Outbound).unwrap();
        let (tx, rx) = connect(
            &a,
            if addr.contains(".3:") || addr.contains("::3") {
                &b
            } else {
                &a
            },
            addr,
        );
        assert!(Arc::ptr_eq(&endpoint(&tx).pair, &endpoint(&rx).pair));
        let data: Vec<u8> = (0..49152).map(|n| (n % 251) as u8).collect();
        assert_eq!(tx.send(&data, 0, None), Ok(data.len()));
        let stats = f.offload_stats();
        assert!(stats.tcp_aggregates > 0, "{addr} {stats:?}");
        assert!(stats.tcp_segments > stats.tcp_batches, "{addr} {stats:?}");
        assert_eq!(stats.tcp_payload_bytes, data.len() as u64);
        assert_eq!(rx.recv(83, MSG_PEEK).unwrap().data, data[..83]);
        assert_eq!(rx.recv(1024, 0).unwrap().data, data[..1024]);
        tx.shutdown(1).unwrap();
        assert_eq!(rx.recv(65536, 0).unwrap().data, data[1024..]);
        assert_eq!(rx.recv(1, 0).unwrap().length, 0);
        assert_eq!(rx.send(b"tail", 0, None), Ok(4));
        assert_eq!(tx.recv(4, 0).unwrap().data, b"tail");
    }
}

#[test]
fn independent_connections_exchange_while_another_pair_and_registry_are_held() {
    let f = Fabric::new().unwrap();
    let a = Network::virtual_network(&f, 2, NetworkMode::Outbound).unwrap();
    let b = Network::virtual_network(&f, 3, NetworkMode::Outbound).unwrap();
    let (x, y) = connect(&a, &b, "10.0.0.3:44001");
    let (tx, rx) = connect(&a, &b, "10.0.0.3:44002");
    for (sender, receiver) in [(&x, &y), (&tx, &rx)] {
        sender.send(&[1; 8192], 0, None).unwrap();
        assert_eq!(receiver.recv(8192, 0).unwrap().length, 8192);
    }
    let (done, ready) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let global = f.0.borrow_registry();
        assert_eq!(global.active_tcp.len(), 2);
        let held = endpoint(&x).pair.active.borrow_mut_control();
        scope.spawn(move || {
            assert_eq!(tx.send(&[7; 8192], 0, None), Ok(8192));
            let data = rx.recv(8192, 0).unwrap().data;
            done.send(data).unwrap();
        });
        let result = ready.recv_timeout(Duration::from_secs(2));
        drop(held);
        drop(global);
        assert_eq!(result.unwrap(), vec![7; 8192]);
    });
}

#[test]
fn capture_added_to_live_connection_gets_valid_mtu_sized_frames_then_offload_resumes() {
    use trames_tcpip_core::wire::{ip::IpPacket, transport::Tcp};
    for (family, addr) in [(2, "10.0.0.3:44111"), (10, "[fd00::3]:44112")] {
        let f = Fabric::new().unwrap();
        let a = Network::virtual_network(&f, 2, NetworkMode::Outbound).unwrap();
        let b = Network::virtual_network(&f, 3, NetworkMode::Outbound).unwrap();
        let (tx, rx) = connect(&a, &b, addr);
        let data = vec![0x2b; 16384];
        tx.send(&data, 0, None).unwrap();
        assert_eq!(rx.recv(data.len(), 0).unwrap().data, data);
        let trace = a.socket(17, 3, 3u16.to_be().into()).unwrap();
        trace
            .bind_bytes(&crate::packet_socket::address(2, 3, 0, [0; 6]))
            .unwrap();
        tx.send(&data, 0, None).unwrap();
        assert_eq!(rx.recv(data.len(), 0).unwrap().data, data);
        let mut received = 0;
        while let Ok(read) = trace.recv(65536, MSG_DONTWAIT) {
            let frame = crate::ethernet::Frame::new(&read.data).unwrap();
            if !matches!(frame.protocol(), 0x0800 | 0x86dd) {
                continue;
            }
            let p = frame.payload();
            assert!(p.len() <= 1500);
            let packet = IpPacket::parse(p).unwrap();
            assert!(packet.valid_checksum());
            if packet.header.protocol == 6 {
                assert!(packet::valid_transport(p));
                received += Tcp::parse(packet.payload).unwrap().payload.len();
            }
        }
        assert_eq!(received, data.len(), "family {family}");
        assert_eq!(f.offload_stats().tcp_payload_bytes, data.len() as u64);
        drop(trace);
        tx.send(&data, 0, None).unwrap();
        assert_eq!(rx.recv(data.len(), 0).unwrap().data, data);
        assert_eq!(f.offload_stats().tcp_payload_bytes, 2 * data.len() as u64);
        // A filter which keeps all bytes still requires packet-level processing.
        rx.attach_filter(&[6, 0, 0, 0, 255, 255, 255, 255]).unwrap();
        tx.send(&data, 0, None).unwrap();
        assert_eq!(rx.recv(data.len(), 0).unwrap().data, data);
        assert_eq!(f.offload_stats().tcp_payload_bytes, 2 * data.len() as u64);
    }
}

struct Wake;
impl trames_shared::IoWake for Wake {
    fn wake_io(&self, _: &Arc<IoSignal>) {}
}

#[test]
fn resumable_io_waits_for_the_pair_while_other_streams_keep_running() {
    let f = Fabric::new().unwrap();
    let a = Network::virtual_network(&f, 2, NetworkMode::Outbound).unwrap();
    let b = Network::virtual_network(&f, 3, NetworkMode::Outbound).unwrap();
    let (x, y) = connect(&a, &b, "10.0.0.3:44201");
    let (tx, rx) = connect(&a, &b, "10.0.0.3:44202");
    let wake: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
    let signal = |id| IoSignal::new(id, Arc::downgrade(&wake));
    let (owner, busy, other, driver) = (signal(1), signal(2), signal(3), signal(4));
    let (b1, b2) = x
        .with_data(&owner, |x| {
            assert_eq!(x.send(&[0; 4096], 0, None), Ok(4096));
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let a = y
                            .with_data(&busy, |_| panic!("same connection entered"))
                            .err()
                            .unwrap();
                        let b = f
                            .with_admission(&driver, || panic!("control ran before reclaim"))
                            .err()
                            .unwrap();
                        assert!(!busy.ready() && !driver.ready());
                        assert_eq!(
                            tx.with_data(&other, |s| s.send(&[8; 4096], 0, None)).ok(),
                            Some(Ok(4096))
                        );
                        let data = rx
                            .with_data(&other, |s| s.recv(4096, 0))
                            .ok()
                            .unwrap()
                            .unwrap();
                        assert_eq!(data.data, vec![8; 4096]);
                        (a, b)
                    })
                    .join()
                    .unwrap()
            })
        })
        .ok()
        .unwrap();
    assert!(busy.ready() && driver.ready());
    drop((b1, b2));
    assert_eq!(
        y.with_data(&signal(5), |s| s.recv(4096, 0))
            .ok()
            .unwrap()
            .unwrap()
            .data,
        vec![0; 4096]
    );
    assert_eq!(f.offload_stats().tcp_payload_bytes, 8192);
}

#[test]
fn raw_reader_and_link_faults_force_live_stream_back_to_packets() {
    let f = Fabric::new().unwrap();
    let a = Network::virtual_network(&f, 2, NetworkMode::Outbound).unwrap();
    let b = Network::virtual_network(&f, 3, NetworkMode::Outbound).unwrap();
    let (tx, rx) = connect(&a, &b, "10.0.0.3:44211");
    let transfer = || {
        assert_eq!(tx.send(&[9; 8192], 0, None), Ok(8192));
        assert_eq!(rx.recv(8192, 0).unwrap().data, vec![9; 8192]);
    };
    transfer();
    let raw = b.socket(2, 3, 6).unwrap();
    transfer();
    assert!(raw.recv(65536, MSG_DONTWAIT).unwrap().data.len() <= 1500);
    drop(raw);
    f.set_link_faults(100000, 0);
    transfer();
    assert_eq!(f.offload_stats().tcp_payload_bytes, 8192);
    f.set_link_faults(0, 0);
    transfer();
    assert_eq!(f.offload_stats().tcp_payload_bytes, 16384);
}

#[test]
fn statistics_reclaim_concurrent_streams_without_losing_wakes_or_bytes() {
    let f = Fabric::new().unwrap();
    let a = Network::virtual_network(&f, 2, NetworkMode::Outbound).unwrap();
    let b = Network::virtual_network(&f, 3, NetworkMode::Outbound).unwrap();
    let wake: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
    let mut streams = Vec::new();
    for id in 0..4 {
        let (tx, rx) = connect(&a, &b, &format!("10.0.0.3:{}", 44300 + id));
        let edge = IoSignal::new(id, Arc::downgrade(&wake));
        let subscription = rx.subscribe_io_ready(&edge, true).unwrap();
        assert!(!edge.ready());
        streams.push((tx, rx, edge, subscription));
    }
    let start = std::sync::Barrier::new(streams.len() + 1);
    std::thread::scope(|scope| {
        for (index, (tx, rx, edge, subscription)) in streams.into_iter().enumerate() {
            let start = &start;
            scope.spawn(move || {
                start.wait();
                let end = Instant::now() + Duration::from_secs(10);
                for round in 0..64 {
                    let data: Vec<_> = (0..8193)
                        .map(|i| ((i + round + 64 * index) % 251) as u8)
                        .collect();
                    assert_eq!(tx.send(&data, 0, None), Ok(data.len()));
                    let mut offset = 0;
                    while offset < data.len() {
                        assert!(Instant::now() < end, "stream {index}, round {round}");
                        match rx.recv(4096, MSG_DONTWAIT) {
                            Ok(p) => {
                                assert!(!p.data.is_empty());
                                assert_eq!(p.data, data[offset..offset + p.data.len()]);
                                offset += p.data.len();
                            }
                            Err(NetError(11)) => std::thread::yield_now(),
                            Err(e) => panic!("stream {index} recv {e:?}"),
                        }
                    }
                }
                assert!(edge.ready());
                drop(subscription);
                tx.shutdown(1).unwrap();
                assert_eq!(rx.recv(1, 0).unwrap().length, 0);
            });
        }
        start.wait();
        for _ in 0..512 {
            f.stats();
            std::thread::yield_now();
        }
    });
    let stats = f.offload_stats();
    assert!(stats.tcp_aggregates > 0);
    assert!(stats.tcp_payload_bytes <= 4 * 64 * 8193);
}

#[test]
fn paired_reads_reopen_a_full_window_without_unrelated_fabric_ticks() {
    let f = Fabric::new().unwrap();
    let a = Network::virtual_network(&f, 2, NetworkMode::Outbound).unwrap();
    let b = Network::virtual_network(&f, 3, NetworkMode::Outbound).unwrap();
    for addr in ["10.0.0.3:44201", "[fd00::3]:44201"] {
        let (tx, rx) = connect(&a, &b, addr);
        rx.set_option(1, 8, 4096).unwrap();
        tx.set_option(1, 7, 65536).unwrap();
        let data = (0..524309).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        let mut sent = 0;
        let mut read = 0;
        let mut blocked = false;
        while read < data.len() {
            while sent < data.len() {
                match tx.send(&data[sent..], 0, None) {
                    Ok(0) => panic!("no progress"),
                    Ok(n) => sent += n,
                    Err(NetError(11)) => {
                        blocked = true;
                        break;
                    }
                    Err(e) => panic!("send failed {e:?}"),
                }
            }
            let peek = rx.recv(37, MSG_PEEK).unwrap();
            assert_eq!(peek.data, data[read..read + peek.length]);
            let next = rx.recv(733, 0).unwrap();
            assert!(!next.data.is_empty());
            assert_eq!(next.data, data[read..read + next.length]);
            read += next.length;
        }
        assert!(blocked);
        assert_eq!(read, sent);
        assert!(matches!(rx.recv(1, 0), Err(NetError(11))));
        tx.shutdown(1).unwrap();
        assert_eq!(rx.recv(1, 0).unwrap().length, 0);
    }
}

#[test]
fn per_write_corking_survives_control_and_preserves_tcp_cork() {
    const MORE: u32 = 0x8000;
    for addr in [
        "127.0.0.1:44107",
        "[::1]:44107",
        "10.0.0.3:44107",
        "[fd00::3]:44107",
    ] {
        let fabric = Fabric::new().unwrap();
        let a = Network::virtual_network(&fabric, 2, NetworkMode::Outbound).unwrap();
        let b = Network::virtual_network(&fabric, 3, NetworkMode::Outbound).unwrap();
        let remote = addr.contains(".3:") || addr.contains("::3");
        let (tx, rx) = connect(&a, if remote { &b } else { &a }, addr);
        tx.send(b"one", MORE, None).unwrap();
        tx.send(b"two", MORE | MSG_DONTWAIT, None).unwrap();
        assert!(matches!(rx.recv(6, MSG_DONTWAIT), Err(NetError(11))));
        assert_eq!(tx.get_option(6, 3), Ok(0));
        assert_eq!(tx.send(&[], 0, None), Ok(0));
        assert!(matches!(rx.recv(6, MSG_DONTWAIT), Err(NetError(11))));
        tx.send(b"three", 0, None).unwrap();
        assert_eq!(rx.recv(32, 0).unwrap().data, b"onetwothree");

        tx.set_option(6, 3, 1).unwrap();
        tx.send(b"a", MORE, None).unwrap();
        tx.send(b"b", 0, None).unwrap();
        assert_eq!(tx.get_option(6, 3), Ok(1));
        assert!(matches!(rx.recv(2, MSG_DONTWAIT), Err(NetError(11))));
        tx.set_option(6, 1, 1).unwrap();
        assert_eq!(rx.recv(2, 0).unwrap().data, b"ab");
        assert_eq!(tx.get_option(6, 3), Ok(1));
        tx.set_option(6, 3, 0).unwrap();
        tx.send(b"c", MORE, None).unwrap();
        tx.set_option(6, 1, 1).unwrap();
        assert_eq!(rx.recv(1, 0).unwrap().data, b"c");

        tx.send(b"last", MORE, None).unwrap();
        tx.shutdown(1).unwrap();
        assert_eq!(rx.recv(8, 0).unwrap().data, b"last");
        assert!(rx.recv(1, 0).unwrap().data.is_empty());
    }
}
#[cfg(not(target_os = "none"))]
mod relay {
    use super::*;
    use std::net::{Shutdown, TcpListener, TcpStream};
    use trames_shared::io::{Read, Write};

    fn open(net: &Network, peer: IpAddr) -> (Arc<ApiSocket>, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let target = SocketAddr::new(peer, listener.local_addr().unwrap().port());
        let app = net
            .socket(if peer.is_ipv4() { 2 } else { 10 }, 1, 0)
            .unwrap();
        assert_eq!(app.connect(target), Err(NetError(115)));
        let start = Instant::now();
        while !app.connect_complete().unwrap() {
            assert!(start.elapsed() < Duration::from_secs(5));
            crate::wait(&[(app.clone(), 4)], Duration::from_millis(5)).unwrap();
        }
        let host = listener.accept().unwrap().0;
        host.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        host.set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        (app, host)
    }

    fn read(app: &Arc<ApiSocket>, count: usize) -> Vec<u8> {
        let start = Instant::now();
        let mut bytes = Vec::new();
        while bytes.len() < count {
            assert!(start.elapsed() < Duration::from_secs(5));
            match app.recv(count - bytes.len(), 0) {
                Ok(r) if r.data.is_empty() => break,
                Ok(r) => bytes.extend_from_slice(&r.data),
                Err(NetError(11)) => {
                    crate::wait(&[(app.clone(), 1)], Duration::from_millis(5)).unwrap();
                }
                Err(e) => panic!("{e}"),
            }
        }
        bytes
    }

    fn setup(address: &str) -> (Fabric, Network, IpAddr) {
        let f = Fabric::new().unwrap();
        let peer = address.parse().unwrap();
        f.map_host_ip(peer, "127.0.0.1".parse().unwrap()).unwrap();
        let net = Network::virtual_network(&f, 2, NetworkMode::Outbound).unwrap();
        (f, net, peer)
    }

    #[test]
    fn gateway_download_can_advance_beside_a_busy_sibling_and_registry() {
        let (f, net, ip) = setup("198.18.0.1");
        let (a, _one) = open(&net, ip);
        let (b, mut two) = open(&net, ip);
        for app in [&a, &b] {
            assert_eq!(app.recv(1, 0).err(), Some(NetError(11)));
            assert!(endpoint(app).pair.active.borrow_mut_control().is_some());
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let registry = f.0.borrow_registry();
            assert_eq!(registry.active_tcp.len(), 2);
            let held = endpoint(&a).pair.active.borrow_mut_control();
            two.write_all(&[0x5a; 8192]).unwrap();
            let app = &b;
            scope.spawn(move || tx.send(read(app, 8192)).unwrap());
            let result = rx.recv_timeout(Duration::from_secs(3));
            drop(held);
            drop(registry);
            assert_eq!(result.unwrap(), [0x5a; 8192]);
        });
        assert_eq!(f.stats().native_flows, 2);
        assert_eq!(f.offload_stats().tcp_payload_bytes, 8192);
        assert_eq!(b.send(b"reply", 0, None), Ok(5));
        let mut data = [0; 5];
        two.read_exact(&mut data).unwrap();
        assert_eq!(&data, b"reply");
    }

    #[test]
    fn gateway_wait_checks_input_again_and_yields_to_low_water_and_driver() {
        let (f, net, peer) = setup("198.18.0.1");
        let (app, mut host) = open(&net, peer);
        let SocketBackend::Virtual(s) = &app.backend else {
            unreachable!()
        };
        let timeout = Duration::from_secs(1);
        assert_eq!(app.recv(1, 0).err(), Some(NetError(11)));
        assert!(s.wait_relay_read(Duration::ZERO).is_none());
        host.write_all(b"wake").unwrap();
        assert_eq!(s.wait_relay_read(timeout), Some(Ok(())));
        assert_eq!(read(&app, 4), b"wake");
        app.set_option(1, 18, 4).unwrap();
        assert_eq!(app.recv(4, 0).err(), Some(NetError(11)));
        assert!(s.wait_relay_read(timeout).is_none());
        app.set_option(1, 18, 1).unwrap();
        let changed = Arc::<Readiness>::default();
        let wake: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
        let signal = IoSignal::new(1, Arc::downgrade(&wake));
        f.bind_driver(&changed);
        let _subscription = changed.subscribe(&signal);
        assert_eq!(app.recv(1, 0).err(), Some(NetError(11)));
        assert!(s.wait_relay_read(timeout).is_none());
        let native = {
            let exchange = endpoint(&app).pair.active.borrow_mut_control();
            exchange.as_ref().unwrap().relay.as_ref().unwrap().native()
        };
        signal.reset();
        host.shutdown(Shutdown::Write).unwrap();
        native::wait_with_fds(&[(native, 1)], &[], timeout).unwrap();
        assert!(s
            .local_io::<()>(true, |_, _| panic!("EOF requires handoff"))
            .is_none());
        assert!(signal.ready(), "the reader consumed the native EOF edge");
        f.protocol_turn(&signal).ok().unwrap();
        assert!(app.recv(1, 0).unwrap().data.is_empty());
    }

    #[test]
    fn gateway_hands_back_unread_bytes_capture_and_half_close() {
        for address in ["198.18.0.1", "2001:db8::1"] {
            let (f, net, peer) = setup(address);
            let (app, mut host) = open(&net, peer);
            host.write_all(&[1; 16384]).unwrap();
            assert_eq!(read(&app, 17), [1; 17]);
            assert!(f.offload_stats().tcp_payload_bytes >= 17);
            assert_eq!(read(&app, 16384 - 17), vec![1; 16384 - 17]);
            let trace = net.socket(17, 3, 3u16.to_be().into()).unwrap();
            trace
                .bind_bytes(&crate::packet_socket::address(2, 3, 0, [0; 6]))
                .unwrap();
            let before = f.offload_stats().tcp_payload_bytes;
            host.write_all(&[2; 8192]).unwrap();
            assert_eq!(read(&app, 8192), [2; 8192]);
            assert_eq!(f.offload_stats().tcp_payload_bytes, before);
            let mut observed = 0;
            while let Ok(read) = trace.recv(65536, MSG_DONTWAIT) {
                let frame = crate::ethernet::Frame::new(&read.data).unwrap();
                if !matches!(frame.protocol(), 0x0800 | 0x86dd) {
                    continue;
                }
                let ip = trames_tcpip_core::wire::ip::IpPacket::parse(frame.payload()).unwrap();
                if ip.header.protocol == 6 && ip.header.source == peer {
                    assert!(
                        frame.payload().len() <= 1500 && packet::valid_transport(frame.payload())
                    );
                    observed += trames_tcpip_core::wire::transport::Tcp::parse(ip.payload)
                        .unwrap()
                        .payload
                        .len();
                }
            }
            assert_eq!(observed, 8192);
            drop(trace);
            host.write_all(&[3; 4096]).unwrap();
            assert_eq!(read(&app, 4096), [3; 4096]);
            assert_eq!(f.offload_stats().tcp_payload_bytes, before + 4096);
            host.shutdown(Shutdown::Write).unwrap();
            assert!(read(&app, 1).is_empty());
            assert_eq!(app.send(b"end", 0, None), Ok(3));
            app.shutdown(1).unwrap();
            let mut reply = [0; 3];
            host.read_exact(&mut reply).unwrap();
            assert_eq!(&reply, b"end");
        }
    }
}
