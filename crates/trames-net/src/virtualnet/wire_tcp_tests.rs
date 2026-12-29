// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::{Network, Socket as ApiSocket, SocketBackend};
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::path::PathBuf;

struct Wake;
impl trames_shared::IoWake for Wake {
    fn wake_io(&self, _: &Arc<IoSignal>) {}
}
struct Lab {
    a: Fabric,
    b: Fabric,
    na: Network,
    nb: Network,
    _directory: Directory,
}
struct Directory(PathBuf);
impl Drop for Directory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn endpoint(s: &ApiSocket) -> Option<&Endpoint> {
    let SocketBackend::Virtual(socket) = &s.backend else {
        panic!("virtual endpoint")
    };
    socket.wire_tcp.get().map(Box::as_ref)
}

impl Lab {
    fn new(left: u16, right: u16) -> Self {
        static ID: AtomicUsize = AtomicUsize::new(0);
        let directory = Directory(std::env::temp_dir().join(format!(
            "tnq-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Relaxed)
        )));
        std::fs::create_dir(&directory.0).unwrap();
        let a = Fabric::new().unwrap();
        let b = Fabric::new().unwrap();
        a.attach_with_queues(&directory.0, 2, false, Some("first"), left)
            .unwrap();
        b.attach_with_queues(&directory.0, 3, false, Some("second"), right)
            .unwrap();
        let na = Network::virtual_network(&a, 2, NetworkMode::Outbound).unwrap();
        let nb = Network::virtual_network(&b, 3, NetworkMode::Outbound).unwrap();
        Self {
            a,
            b,
            na,
            nb,
            _directory: directory,
        }
    }
    fn until<T>(&self, mut step: impl FnMut() -> Result<T>) -> T {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            match step() {
                Ok(value) => return value,
                Err(NetError(11 | 115)) => {}
                Err(e) => panic!("{e}"),
            }
            assert!(Instant::now() < end, "wire progress");
            self.a.tick();
            self.b.tick();
        }
    }
    fn open(&self, v6: bool, n: usize) -> Vec<(Arc<ApiSocket>, Arc<ApiSocket>)> {
        let family = if v6 { 10 } else { 2 };
        let addr: SocketAddr = if v6 {
            "[fd00::3]:32100"
        } else {
            "10.0.0.3:32100"
        }
        .parse()
        .unwrap();
        let listener = self.nb.socket(family, 1, 0).unwrap();
        listener.bind(addr).unwrap();
        listener.listen(8).unwrap();
        let mut streams = Vec::new();
        for i in 0..n {
            let client = self.na.socket(family, 1, 0).unwrap();
            let source = if v6 { "fd00::2" } else { "10.0.0.2" }.parse().unwrap();
            let local = SocketAddr::new(source, 33000 + i as u16);
            client.bind(local).unwrap();
            assert_eq!(client.connect(addr), Err(NetError(115)));
            let (accepted, peer) = self.until(|| listener.accept());
            assert_eq!(peer, local);
            self.until(|| client.connect_complete()?.then_some(()).ok_or(NetError(11)));
            client.set_option(6, 1, 1).unwrap();
            accepted.set_option(6, 1, 1).unwrap();
            streams.push((client, accepted));
        }
        streams
    }
    fn read(&self, s: &ApiSocket, n: usize) -> Vec<u8> {
        let mut got = Vec::new();
        while got.len() < n {
            let r = self.until(|| s.recv(n - got.len(), 0));
            assert!(!r.data.is_empty());
            got.extend_from_slice(&r.data);
        }
        got
    }
}

#[test]
fn same_listener_same_queue_keeps_both_directions_and_original_handles() {
    for ipv6 in [false, true] {
        let lab = Lab::new(1, 4);
        let streams = lab.open(ipv6, 4);
        let owner = &endpoint(&streams[0].0).unwrap().owner;
        for (i, (client, server)) in streams.iter().enumerate() {
            let tx = endpoint(client).expect("client queue");
            let rx = endpoint(server).expect("accepted queue");
            assert_eq!(tx.owner.key.index, rx.owner.key.index);
            assert_eq!(tx.owner.key.index, 0);
            assert!(Arc::ptr_eq(owner, &tx.owner));
            assert_eq!(client.send(&vec![i as u8; 4096 + i], 0, None), Ok(4096 + i));
        }
        assert_eq!(owner.data.borrow().as_ref().unwrap().flows.len(), 4);
        for (i, (client, server)) in streams.iter().enumerate().rev() {
            assert_eq!(lab.read(server, 4096 + i), vec![i as u8; 4096 + i]);
            let reply = vec![0x80 + i as u8; 2080 + i];
            assert_eq!(server.send(&reply, 0, None), Ok(reply.len()));
            assert_eq!(lab.read(client, reply.len()), reply);
        }
        let before = lab.a.wire_queue_stats();
        assert_eq!(before.peak_queues, 1);
        assert!(before.tx_packets > 0 && before.rx_packets > 0);
        assert_eq!(lab.na.transport_counters().unwrap().1, 4);
        let (tx, rx) = &streams[2];
        assert_eq!(tx.send(b"tail", 0, None), Ok(4));
        tx.shutdown(1).unwrap();
        assert_eq!(lab.read(rx, 4), b"tail");
        assert!(lab.until(|| rx.recv(10, 0)).data.is_empty());
        assert_eq!(rx.send(b"response", 0, None), Ok(8));
        assert_eq!(lab.read(tx, 8), b"response");
        let (tx, rx) = &streams[0];
        assert_eq!(tx.send(b"other", 0, None), Ok(5));
        assert_eq!(lab.read(rx, 5), b"other");
    }
}

#[test]
fn ephemeral_active_open_and_wildcard_listener_use_the_connected_tuple() {
    for (family, wildcard, target) in [
        (2, "0.0.0.0:33220", "10.0.0.3:33220"),
        (10, "[::]:33220", "[fd00::3]:33220"),
    ] {
        let lab = Lab::new(8, 3);
        let listener = lab.nb.socket(family, 1, 0).unwrap();
        listener.bind(wildcard.parse().unwrap()).unwrap();
        listener.listen(4).unwrap();
        let tx = lab.na.socket(family, 1, 0).unwrap();
        let dst = target.parse().unwrap();
        assert_eq!(tx.connect(dst), Err(NetError(115)));
        let (rx, src) = lab.until(|| listener.accept());
        lab.until(|| tx.connect_complete()?.then_some(()).ok_or(NetError(11)));
        assert_eq!(tx.local_addr(), Ok(src));
        assert_eq!(rx.local_addr(), Ok(dst));
        let a = endpoint(&tx).unwrap().owner.key.index;
        let b = endpoint(&rx).unwrap().owner.key.index;
        assert!(a < 3 && a == b);
        assert_eq!(tx.send(b"hello", 0, None), Ok(5));
        assert_eq!(lab.read(&rx, 5), b"hello");
        // Binding remains global while the original slot is on a queue.
        let conflicting = lab.na.socket(family, 1, 0).unwrap();
        assert_eq!(conflicting.bind(src), Err(NetError(98)));
        assert_eq!(rx.send(b"there", 0, None), Ok(5));
        assert_eq!(lab.read(&tx, 5), b"there");
        assert!(lab.a.wire_queue_stats().tx_packets > 0);
        assert!(lab.b.wire_queue_stats().tx_packets > 0);
    }
}

#[test]
fn shared_listener_survives_parallel_duplex_io_and_control_handoffs() {
    const FLOWS: usize = 16;
    let lab = Lab::new(4, 4);
    let streams = lab.open(false, FLOWS);
    let start = std::sync::Barrier::new(FLOWS);
    let transfer = |i: usize, a: &ApiSocket, b: &ApiSocket| {
        start.wait();
        for turn in 0..8 {
            let n = 4096 + 11 * i + turn;
            let data: Vec<_> = (0..n)
                .map(|k| (k % 251) as u8 ^ (8 * i + turn) as u8)
                .collect();
            let mut reply = data.clone();
            reply.reverse();
            for (socket, payload) in [(a, &data), (b, &reply)] {
                let mut rest = payload.as_slice();
                while !rest.is_empty() {
                    let count = lab.until(|| socket.send(rest, 0, None));
                    assert_ne!(count, 0);
                    rest = &rest[count..];
                }
            }
            if i % 8 == turn {
                assert_eq!(a.tcp_info().unwrap()[0], 1);
                assert_eq!(b.tcp_info().unwrap()[0], 1);
            }
            assert!(lab.read(a, n) == reply);
            assert!(lab.read(b, n) == data);
        }
    };
    std::thread::scope(|scope| {
        for (i, (a, b)) in streams.iter().enumerate() {
            let transfer = &transfer;
            scope.spawn(move || transfer(i, a, b));
        }
    });
    for fabric in [&lab.a, &lab.b] {
        let stats = fabric.wire_queue_stats();
        assert!(stats.activations > 0);
        assert!(stats.peak_queues <= 4);
        assert_eq!(stats.dropped, 0);
    }
    drop(streams);
    for fabric in [&lab.a, &lab.b] {
        let inner = fabric.0.borrow();
        assert!(inner.wire_tcp.active.is_empty());
        assert!(inner.wire_tcp.owners.is_empty());
    }
}

#[test]
fn legacy_peer_either_side_uses_existing_stream_and_dns() {
    for (a, b) in [(0, 4), (3, 0), (0, 0)] {
        let lab = Lab::new(a, b);
        let (tx, rx) = lab.open(false, 1).pop().unwrap();
        assert!(endpoint(&tx).is_none() && endpoint(&rx).is_none());
        assert_eq!(
            discovery::resolve(&lab._directory.0, "second.trames"),
            Some(3)
        );
        assert_eq!(tx.send(b"compat", 0, None), Ok(6));
        assert_eq!(lab.read(&rx, 6), b"compat");
        assert_eq!(rx.send(b"ack", 0, None), Ok(3));
        assert_eq!(lab.read(&tx, 3), b"ack");
        assert_eq!(lab.a.wire_queue_stats().peak_queues, 0);
        assert_eq!(lab.b.wire_queue_stats().peak_queues, 0);
    }
}

#[test]
fn occupied_queue_parks_control_but_independent_workers_pass_data() {
    let lab = Lab::new(4, 8);
    let streams = lab.open(false, 8);
    let (first, remote) = &streams[0];
    let index = endpoint(first).unwrap().owner.key.index;
    let (second, peer) = streams
        .iter()
        .find(|(s, _)| endpoint(s).unwrap().owner.key.index != index)
        .unwrap();
    let wake: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
    let signal = |id| IoSignal::new(id, Arc::downgrade(&wake));
    let (owner, other, ctrl, driver) = (signal(1), signal(2), signal(3), signal(4));
    let (c, d) = first
        .with_data(&owner, |first| {
            assert_eq!(first.send(b"one", 0, None), Ok(3));
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let c = lab
                            .a
                            .with_admission(&ctrl, || panic!("conflicting control operation"))
                            .err()
                            .unwrap();
                        let d = lab.a.protocol_turn(&driver).err().unwrap();
                        assert!(!ctrl.ready() && !driver.ready());
                        assert_eq!(
                            second.with_data(&other, |s| s.send(b"two", 0, None)).ok(),
                            Some(Ok(3))
                        );
                        assert_eq!(peer.recv(3, 0).unwrap().data, b"two");
                        (c, d)
                    })
                    .join()
                    .unwrap()
            })
        })
        .ok()
        .unwrap();
    assert!(ctrl.ready() && driver.ready());
    drop((c, d));
    assert_eq!(lab.read(remote, 3), b"one");
    assert!(lab.a.wire_queue_stats().peak_queues >= 2);
}

#[test]
fn busy_first_owner_does_not_hide_another_queues_read_edge() {
    let lab = Lab::new(4, 4);
    let streams = lab.open(false, 8);
    let (first, _) = &streams[0];
    let index = endpoint(first).unwrap().owner.key.index;
    let (second, peer) = streams
        .iter()
        .find(|(s, _)| endpoint(s).unwrap().owner.key.index != index)
        .unwrap();
    let wake: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
    let signal = |id| IoSignal::new(id, Arc::downgrade(&wake));
    let (owner, driver, reader) = (signal(1), signal(2), signal(3));
    let _rx = second.subscribe_io_ready(&reader, true).unwrap();
    lab.a.protocol_turn(&driver).ok().unwrap();
    assert_eq!(first.recv(1, 0).err(), Some(NetError(11)));
    assert_eq!(second.recv(1, 0).err(), Some(NetError(11)));
    let wait = first
        .with_data(&owner, |_| {
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        assert_eq!(peer.send(b"edge", 0, None), Ok(4));
                        let end = Instant::now() + Duration::from_secs(2);
                        loop {
                            let wait = lab.a.protocol_turn(&driver).err().unwrap();
                            if reader.ready() {
                                assert!(!driver.ready());
                                return wait;
                            }
                            assert!(Instant::now() < end, "unrelated reader was starved");
                        }
                    })
                    .join()
                    .unwrap()
            })
        })
        .ok()
        .unwrap();
    assert!(driver.ready());
    drop(wait);
    assert_eq!(lab.read(second, 4), b"edge");
}

#[test]
fn wire_tap_raw_filter_and_link_faults_return_the_same_connection_to_routing() {
    use trames_tcpip_core::wire::{ip::IpPacket, transport::Tcp};
    for v6 in [false, true] {
        let lab = Lab::new(4, 4);
        let (tx, rx) = lab.open(v6, 1).pop().unwrap();
        let data: Vec<_> = (0..8192).map(|i| (i % 251) as u8).collect();
        let transfer = || {
            assert_eq!(tx.send(&data, 0, None), Ok(data.len()));
            assert_eq!(lab.read(&rx, data.len()), data);
        };
        transfer();
        let before = lab.a.wire_queue_stats().tx_packets;
        assert!(before > 0);
        let capture = lab.na.socket(17, 3, 3u16.to_be().into()).unwrap();
        capture
            .bind_bytes(&crate::packet_socket::address(2, 3, 0, [0; 6]))
            .unwrap();
        let retrans = lab.na.transport_counters().unwrap().0.retrans_segs;
        transfer();
        let mut first_seq = None;
        let mut covered = 0;
        let mut overlap = false;
        while let Ok(read) = capture.recv(65536, MSG_DONTWAIT) {
            let frame = crate::ethernet::Frame::new(&read.data).unwrap();
            if !matches!(frame.protocol(), 0x0800 | 0x86dd) {
                continue;
            }
            let bytes = frame.payload();
            assert!(bytes.len() <= packet::MTU);
            let packet = IpPacket::parse(bytes).unwrap();
            assert!(packet.valid_checksum());
            if packet.header.protocol == 6
                && packet.header.source == endpoint(&tx).unwrap().tuple.source.ip()
            {
                assert!(packet::valid_transport(bytes));
                let tcp = Tcp::parse(packet.payload).unwrap();
                if tcp.payload.is_empty() {
                    continue;
                }
                // A descheduled receiver can trigger a tail probe. Verify
                // every copy by sequence, including any overlapping bytes.
                let first = *first_seq.get_or_insert(tcp.seq);
                let start = tcp.seq.wrapping_sub(first) as usize;
                assert!(start <= covered, "gap in outgoing TCP capture");
                let end = start + tcp.payload.len();
                assert_eq!(tcp.payload, &data[start..end]);
                overlap |= start < covered;
                covered = covered.max(end);
            }
        }
        assert_eq!(covered, data.len());
        if overlap {
            assert!(lab.na.transport_counters().unwrap().0.retrans_segs > retrans);
        }
        assert_eq!(rx.recv(1, MSG_DONTWAIT).err(), Some(NetError(11)));
        assert_eq!(lab.a.wire_queue_stats().tx_packets, before);
        drop(capture);
        let raw = lab.nb.socket(if v6 { 10 } else { 2 }, 3, 6).unwrap();
        transfer();
        assert!(raw.recv(65536, MSG_DONTWAIT).unwrap().data.len() <= packet::MTU);
        drop(raw);
        let resumed = lab.a.wire_queue_stats().tx_packets;
        assert!(resumed > before);
        lab.a.set_link_faults(100000, 0);
        transfer();
        assert_eq!(lab.a.wire_queue_stats().tx_packets, resumed);
        lab.a.set_link_faults(0, 0);
        rx.attach_filter(&[6, 0, 0, 0, 255, 255, 255, 255]).unwrap();
        let before = lab.b.wire_queue_stats().rx_packets;
        transfer();
        assert_eq!(lab.b.wire_queue_stats().rx_packets, before);
    }
}

#[test]
fn live_policy_edit_rechecks_the_route_before_the_next_send() {
    for v6 in [false, true] {
        let lab = Lab::new(4, 4);
        let (tx, rx) = lab.open(v6, 1).pop().unwrap();
        let send = |byte| {
            let bytes = [byte; 384];
            assert_eq!(tx.send(&bytes, 0, None), Ok(bytes.len()));
            assert_eq!(lab.read(&rx, bytes.len()), bytes);
        };
        send(1);
        let active = || endpoint(&tx).unwrap().owner.data.borrow().is_some();
        assert!(active());
        // This rule targets marked packets. This socket stays unmarked,
        // but policy lookup is now required for every send.
        let rule = crate::netdev::Rule {
            family: if v6 { 10 } else { 2 },
            destination: None,
            priority: 100,
            table: 0,
            action: 8,
            mark: 123,
            mask: u32::MAX,
            input: None,
            output: None,
            uid: None,
            invert: false,
        };
        let edit = |add| {
            lab.na
                .1
                .graph
                .write()
                .unwrap()
                .policy_rule(lab.na.namespace_id(), rule.clone(), add, true, true)
                .unwrap()
        };
        edit(true);
        send(2);
        assert!(!active());
        let before = lab.a.wire_queue_stats().tx_packets;
        send(3);
        assert_eq!(lab.a.wire_queue_stats().tx_packets, before);
        edit(false);
        send(4);
        assert!(lab.a.wire_queue_stats().tx_packets > before);
    }
}

#[test]
fn driver_samples_each_queue_clock_under_custody() {
    let lab = Lab::new(3, 3);
    let (tx, _rx) = lab.open(false, 1).pop().unwrap();
    let target: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
    let driver = IoSignal::new(1, Arc::downgrade(&target));
    let early = Instant::now();
    assert_eq!(tx.send(b"cork", MSG_MORE, None), Ok(4));
    let owner = &endpoint(&tx).unwrap().owner;
    assert!(owner.data.borrow().is_some());
    // The driver took its registry snapshot before the application
    // write, then acquired the queue after the cork timer expired.
    let late = Instant::now() + Duration::from_millis(205);
    let mut samples = Vec::new();
    {
        let mut registry = lab.a.0.borrow_registry_on(&driver).ok().unwrap();
        let turn = registry.wire_turn(&driver, || {
            let held = owner.data.try_borrow_mut().is_none();
            samples.push(held);
            if held {
                late
            } else {
                early
            }
        });
        assert!(matches!(turn, Ok(Some(_))));
    }
    assert_eq!(samples, [false, true]);
    assert_eq!(lab.a.wire_queue_stats().tx_packets, 1);
}

#[test]
fn driver_arms_cork_deadline_and_delivers_data_edge_without_an_application_turn() {
    let lab = Lab::new(3, 3);
    let (tx, rx) = lab.open(false, 1).pop().unwrap();
    let target: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
    let signal = |id| IoSignal::new(id, Arc::downgrade(&target));
    let (driver, client, server, reader) = (signal(1), signal(2), signal(3), signal(4));
    let _a = lab.na.protocol().changed().subscribe(&client);
    let _b = lab.nb.protocol().changed().subscribe(&server);
    let _rx = rx.subscribe_io_ready(&reader, true).unwrap();
    let turn = |f: &Fabric| f.protocol_turn(&driver).ok().expect("uncontended driver");
    turn(&lab.a);
    turn(&lab.b);
    assert_eq!(rx.recv(10, 0).err(), Some(NetError(11)));
    assert!(!reader.ready());
    client.reset();
    assert_eq!(tx.send(b"cork", MSG_MORE, None), Ok(4));
    assert!(client.ready(), "a parked driver needs the new deadline");
    let timer = turn(&lab.a).deadline.expect("cork deadline");
    assert!(!reader.ready());
    assert!(timer <= Instant::now() + Duration::from_millis(205));
    let active = |socket: &ApiSocket| endpoint(socket).unwrap().owner.data.borrow().is_some();
    assert!(active(&tx) && active(&rx));
    assert_eq!(tx.wait_delay(), None);
    assert_eq!(rx.wait_interests().1, None);
    assert!(active(&tx) && active(&rx), "observer recalled a transport");
    std::thread::sleep(timer.saturating_duration_since(Instant::now()) + Duration::from_millis(2));
    turn(&lab.a);
    let until = Instant::now() + Duration::from_secs(3);
    while !reader.ready() {
        turn(&lab.b);
        assert!(Instant::now() < until, "readiness edge missing");
    }
    assert!(active(&tx) && active(&rx));
    assert_eq!(rx.recv(10, 0).unwrap().data, b"cork");
    assert_eq!(lab.b.wire_queue_stats().rx_packets, 1);
}

#[test]
fn device_and_transport_accounting_survive_queue_round_trips() {
    fn measure(width: u16, v6: bool) -> Vec<u64> {
        let lab = Lab::new(width, width);
        let (tx, rx) = lab.open(v6, 1).pop().unwrap();
        let a = lab.a.stats();
        let b = lab.b.stats();
        let ax = lab.na.links().unwrap()[1];
        let bx = lab.nb.links().unwrap()[1];
        let ca = lab.na.transport_counters().unwrap().0;
        let cb = lab.nb.transport_counters().unwrap().0;
        let data = [7; 127];
        assert_eq!(tx.send(&data, 0, None), Ok(127));
        assert_eq!(lab.read(&rx, 127), data);
        if width != 0 {
            assert_eq!(lab.a.wire_queue_stats().tx_packets, 1);
            assert_eq!(lab.b.wire_queue_stats().rx_packets, 1);
        }
        let ay = lab.na.links().unwrap()[1];
        let by = lab.nb.links().unwrap()[1];
        let ta = lab.na.transport_counters().unwrap().0;
        let tb = lab.nb.transport_counters().unwrap().0;
        vec![
            lab.a.stats().packets - a.packets,
            lab.b.stats().packets - b.packets,
            ay.tx_packets - ax.tx_packets,
            ay.tx_bytes - ax.tx_bytes,
            by.tx_packets - bx.tx_packets,
            by.tx_bytes - bx.tx_bytes,
            by.rx_packets - bx.rx_packets,
            by.rx_bytes - bx.rx_bytes,
            ta.out_segs - ca.out_segs,
            ta.orig_data_sent - ca.orig_data_sent,
            tb.in_segs - cb.in_segs,
        ]
    }
    for v6 in [false, true] {
        assert_eq!(measure(0, v6), measure(2, v6));
    }
}
