// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::conntrack::message;
use core::net::SocketAddr;
use trames_shared::{IoSignal, IoWake};

fn offer(layout: Layout, count: u16, enabled: u16) -> Grant {
    let alloc = Allocation::from_size_align(layout.bytes() * usize::from(count), 4096).unwrap();
    // SAFETY: the fixture exclusively owns each region until the NIC drops.
    let grant = Grant(unsafe { alloc_zeroed(alloc) } as usize, alloc);
    assert_ne!(grant.0, 0);
    for index in 0..enabled {
        let tx = grant.0 + layout.bytes() * usize::from(index) + layout.span;
        let at = tx + layout.avail + 8 + 2 * usize::from(layout.count);
        // SAFETY: this test has a 4 KiB aligned avail tail on every TX ring.
        unsafe { (at as *mut u16).write(0x5453) };
    }
    grant
}

fn grant(test: impl FnOnce(&mut Nic)) {
    with_nic(4, |mut nic| test(&mut nic));
}

fn with_nic(width: u16, test: impl FnOnce(Nic)) {
    let layout = Layout::new(4, gso::GSO_STRIDE).unwrap();
    let memory = offer(layout, width, width);
    // SAFETY: the fixture owns all the fresh, contiguous queue pairs.
    let nic = unsafe { Nic::new_pairs(memory.0, 0x200000, layout, width, Arc::default(), |_| {}) }
        .unwrap();
    test(nic);
}

#[test]
fn an_eight_flow_burst_keeps_its_rotation_across_a_port_block_boundary() {
    use crate::{Fabric, NetError, Network, NetworkMode};

    // The Guest benchmark crossed 33791 -> 33792. Consecutive source
    // ports for this peer then placed eight data streams on five queues.
    with_nic(8, |nic| {
        let fabric = Fabric::new().unwrap();
        let net = Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        fabric.attach_nic(nic).unwrap();
        net.set_local_port_range(33787, 33787).unwrap();
        let destination = "192.0.2.2:61663".parse().unwrap();
        let mut clients = Vec::new();
        let mut owners = Vec::new();
        for i in 0..8 {
            let client = net.socket(2, 1, 0).unwrap();
            assert_eq!(client.connect(destination), Err(NetError(115)));
            let source = client.local_addr().unwrap();
            if i == 0 {
                assert_eq!(source.port(), 33787);
                net.set_local_port_range(33787, 33820).unwrap();
            }
            owners.push(tcp_pair(
                8,
                Tuple {
                    source,
                    destination,
                },
            ));
            clients.push(client);
        }
        assert!(owners.windows(2).all(|w| w[1] == (w[0] + 1) % 8));
    });
}

#[test]
fn a_busy_preferred_tcp_port_cannot_block_the_rest_of_the_range() {
    use crate::{Fabric, NetError, Network, NetworkMode};

    with_nic(4, |nic| {
        let fabric = Fabric::new().unwrap();
        let net = Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        net.set_local_port_range(65532, 65535).unwrap();
        fabric.attach_nic(nic).unwrap();
        let peer = "192.0.2.2:4200".parse().unwrap();
        let first = net.socket(2, 1, 0).unwrap();
        assert_eq!(first.connect(peer), Err(NetError(115)));
        let source = first.local_addr().unwrap();
        let next = |port: u16| if port == 65535 { 65532 } else { port + 1 };
        let busy = next(source.port());
        let reserved = net.socket(2, 1, 0).unwrap();
        reserved.bind(SocketAddr::new(source.ip(), busy)).unwrap();
        let second = net.socket(2, 1, 0).unwrap();
        assert_eq!(second.connect(peer), Err(NetError(115)));
        assert_eq!(second.local_addr().unwrap().port(), next(busy));
        assert_eq!(reserved.local_addr().unwrap().port(), busy);
    });
}

#[test]
fn active_opens_rotate_across_peers_without_reserving_ports_for_a_pair() {
    use crate::{Fabric, NetError, Network, NetworkMode};
    for (family, peer) in [(2, "192.0.2.2"), (10, "2001:db8::2")] {
        with_nic(4, |nic| {
            let fabric = Fabric::new().unwrap();
            let net = Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
            net.set_local_port_range(33280, 33295).unwrap();
            fabric.attach_nic(nic).unwrap();
            let mut clients = Vec::new();
            let mut pairs = Vec::new();
            let peer = peer.parse().unwrap();
            // With plain consecutive source ports, the descending destination
            // ports would cancel their offsets and put all four on one pair.
            for port in (4097..=4100).rev() {
                let destination = SocketAddr::new(peer, port);
                let client = net.socket(family, 1, 0).unwrap();
                // Some clients call bind(0) before connect. Their assigned
                // port must stay fixed and guide the next automatic open.
                let bound = (port == 4100).then(|| {
                    let any = if family == 2 { "0.0.0.0:0" } else { "[::]:0" };
                    client.bind(any.parse().unwrap()).unwrap();
                    client.local_addr().unwrap().port()
                });
                assert_eq!(client.connect(destination), Err(NetError(115)));
                let source = client.local_addr().unwrap();
                assert!(bound.is_none_or(|port| port == source.port()));
                assert!((33280..=33295).contains(&source.port()));
                pairs.push(tcp_pair(
                    4,
                    Tuple {
                        source,
                        destination,
                    },
                ));
                clients.push(client);
            }
            assert!(pairs.windows(2).all(|p| p[1] == (p[0] + 1) % 4));
            let destination = SocketAddr::new(peer, 4200);
            net.set_local_port_range(65535, 65535).unwrap();
            let only = net.socket(family, 1, 0).unwrap();
            assert_eq!(only.connect(destination), Err(NetError(115)));
            assert_eq!(only.local_addr().unwrap().port(), 65535);
            let duplicate = net.socket(family, 1, 0).unwrap();
            assert_eq!(duplicate.connect(destination), Err(NetError(99)));
        });
    }
}

#[test]
fn incomplete_offer_never_posts_or_acknowledges_a_prefix() {
    let layout = Layout::new(4, gso::GSO_STRIDE).unwrap();
    let memory = offer(layout, 4, 3);
    for count in [0, MAX_PAIRS + 1, 4] {
        // SAFETY: invalid widths are rejected before touching memory.
        let nic = unsafe {
            Nic::new_pairs(
                memory.0,
                0x200000,
                layout,
                count,
                Arc::default(),
                |_| panic!(),
            )
        };
        assert!(nic.is_none());
    }
    for i in 0..4 {
        let base = memory.0 + i * layout.bytes();
        // SAFETY: the driver rejected the grant. No concurrent device.
        unsafe {
            assert_eq!(((base + layout.avail + 2) as *const u16).read(), 0);
            let ack = base + layout.span + layout.avail + 10 + 2 * usize::from(layout.count);
            assert_eq!((ack as *const u16).read(), 0);
        }
    }
}

fn flow(index: u16, v6: bool) -> Tuple {
    let (mut source, destination): (SocketAddr, SocketAddr) = if v6 {
        (
            "[fd00::2]:0".parse().unwrap(),
            "[2001:db8::2]:80".parse().unwrap(),
        )
    } else {
        (
            "10.0.0.2:0".parse().unwrap(),
            "192.0.2.2:80".parse().unwrap(),
        )
    };
    for port in 30000..31000 {
        source.set_port(port);
        let flow = Tuple {
            source,
            destination,
        };
        if tcp_pair(4, flow) == index {
            return flow;
        }
    }
    panic!("unreachable pair {index}");
}

fn tcp(tuple: Tuple, flags: u8, payload: &[u8]) -> EthernetFrame {
    let protocol = if tuple.source.is_ipv4() {
        0x0800
    } else {
        0x86dd
    };
    let packet = message(tuple.source, tuple.destination, 6, flags, payload);
    EthernetFrame::build([2; 6], [4; 6], protocol, &packet)
}

#[test]
fn net2_wire_mapping_survives_independent_monitor_and_kernel_builds() {
    // The tag, seed and port policy form one device ABI. Freeze both
    // address families and non-power-of-two grants as well as reversal.
    for (local, peer, expected) in [
        ("10.0.0.2:41000", "192.0.2.2:443", [0, 0, 2, 1, 2, 10]),
        ("[fd00::2]:41000", "[2001:db8::2]:443", [1, 1, 1, 0, 5, 45]),
    ] {
        let source = local.parse().unwrap();
        let destination = peer.parse().unwrap();
        for (width, index) in [2, 3, 4, 7, 8, 64].into_iter().zip(expected) {
            assert_eq!(
                tcp_pair(
                    width,
                    Tuple {
                        source,
                        destination
                    }
                ),
                index
            );
            assert_eq!(
                tcp_pair(
                    width,
                    Tuple {
                        source: destination,
                        destination: source
                    }
                ),
                index
            );
        }
    }
}

#[test]
fn syn_data_aggregate_reverse_ack_and_fin_keep_their_owner() {
    for v6 in [false, true] {
        grant(|nic| {
            for i in 0..4 {
                let t = flow(i, v6);
                let reverse = Tuple {
                    source: t.destination,
                    destination: t.source,
                };
                assert_eq!(nic.send(None, tcp(t, 2, &[])), 0);
                let batch = tcp(t, 0x18, &[7; 8192]);
                assert_eq!(nic.send_tcp_batch(batch), 0);
                assert_eq!(nic.send(None, tcp(reverse, 0x10, &[])), 0);
                assert_eq!(nic.send(None, tcp(t, 0x11, &[])), 0);
                nic.flush();
                assert_eq!(nic.pairs[i as usize].as_ref().unwrap().tx.published, 4);
            }
        });
    }
}

struct Wake;
impl IoWake for Wake {
    fn wake_io(&self, _: &Arc<IoSignal>) {}
}

#[test]
fn a_full_pair_does_not_block_another_or_wake_its_sleepers() {
    grant(|nic| {
        let f = tcp(flow(1, false), 0x10, &[]);
        for _ in 0..8 {
            assert_eq!(nic.send(None, f.clone()), 0);
        }
        assert_eq!(nic.send(None, f), 1);
        assert_eq!(nic.send(None, tcp(flow(3, false), 0x10, &[])), 0);
        nic.flush();
        let wake: Arc<dyn IoWake> = Arc::new(Wake);
        let waiters: Vec<_> = (0..4)
            .map(|i| {
                let signal = IoSignal::new(i as u32, Arc::downgrade(&wake));
                let sub = nic.pair_signal(i).unwrap().ready.subscribe(&signal);
                (signal, sub)
            })
            .collect();
        let pair = nic.take_pair(3).unwrap();
        assert_eq!(pair.tx.published, 1);
        let events = nic.completions().upgrade().unwrap();
        complete(&pair.tx, 0, 0);
        complete(&nic.pairs[2].as_ref().unwrap().rx, 0, 0);
        // SAFETY: all four pairs remain mapped, including the one on loan.
        assert!(unsafe { events.interrupt() });
        for (i, (s, _)) in waiters.iter().enumerate() {
            assert_eq!(s.ready(), i >= 2);
        }
        nic.receive(1, &mut Vec::new());
        nic.put_pair(pair, Vec::new());
        nic.flush();
        assert!(!unsafe { events.interrupt() });
        assert_eq!(nic.pairs[1].as_ref().unwrap().backlog.len(), 4);
        assert_eq!(nic.pairs[3].as_ref().unwrap().tx.free.len(), 4);
    });
}

#[test]
fn round_robin_preserves_each_receive_prefix_across_small_turns() {
    grant(|nic| {
        for (i, pair) in nic.pairs.iter().enumerate() {
            let pair = pair.as_ref().unwrap();
            for id in 0..4 {
                let f = frame((4 * i + id) as u8);
                let slot = pair.rx.base + pair.rx.slot(id as u16);
                // SAFETY: posted slot, no simultaneous driver access.
                unsafe {
                    (slot as *mut u8)
                        .add(HEADER)
                        .copy_from_nonoverlapping(f.0.as_ptr(), f.0.len())
                };
                complete(&pair.rx, id as u32, (HEADER + f.0.len()) as u32);
            }
        }
        for n in 0..16 {
            let mut out = Vec::new();
            nic.receive(1, &mut out);
            assert_eq!(out[0].1.payload(), &[4 * (n % 4) + n / 4]);
        }
        assert!(!nic.has_pending());
    });
}
// Drive the real guest fabric against two native TCP sockets through
// disjoint descriptor windows. Keep the payload small so the ordinary
// test device can check every header without simulating GSO.
#[test]
fn different_private_queues_admit_application_io_concurrently() {
    use crate::{EthernetGateway, Fabric, NetError, Network, NetworkMode};
    use core::{net::Ipv4Addr, time::Duration};
    use std::net::TcpListener;
    use trames_shared::{
        io::{Read, Write},
        time::Instant,
    };

    let layout = Layout::new(16, gso::GSO_STRIDE).unwrap();
    let memory = offer(layout, 4, 4);
    let mut devices = Vec::new();
    for i in 0..4 {
        let offset = i * layout.bytes();
        // SAFETY: disjoint grant for one device, live through teardown.
        devices.push(
            unsafe {
                Device::new(
                    (memory.0 + offset) as *mut u8,
                    0x200000 + offset as u64,
                    layout,
                )
            }
            .unwrap(),
        );
    }
    // SAFETY: four complete pairs. Only the emulated devices access the
    // slots that the driver has released to them.
    let nic =
        unsafe { Nic::new_pairs(memory.0, 0x200000, layout, 4, Arc::default(), |_| {}) }.unwrap();
    let fabric = Fabric::new().unwrap();
    let net = Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
    let interrupts = nic.completions().upgrade().unwrap();
    fabric.attach_nic(nic).unwrap();
    let mut gateway = EthernetGateway::new(2, NetworkMode::Full).unwrap();
    gateway.host_services().unwrap();
    let (_waiter, mut owners) = gateway.split_private(4).unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut exchange = |drive_guest: bool| {
        assert!(
            Instant::now() < deadline,
            "queue handshake or receive stalled"
        );
        if drive_guest {
            fabric.tick();
        }
        for (index, (device, owner)) in devices.iter_mut().zip(&mut owners).enumerate() {
            while let Some(frame) = device.pop_tx().unwrap() {
                if frame.outer_protocol() == 0x0800 {
                    assert_eq!(packet_pair(4, frame.payload()) as usize, index);
                }
                if let Some(reply) = owner.ingress(&frame) {
                    assert!(device.push_rx(&reply).unwrap());
                }
            }
            for frame in owner.poll() {
                assert_eq!(packet_pair(4, frame.payload()) as usize, index);
                assert!(device.push_rx(&frame).unwrap());
            }
        }
        // SAFETY: the memory grant outlives the interrupt and all workers.
        unsafe { interrupts.interrupt() };
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let dst = SocketAddr::new(
        "192.0.2.2".parse().unwrap(),
        listener.local_addr().unwrap().port(),
    );
    let mut streams = Vec::new();
    for index in [1, 3] {
        let src = (30000..31000)
            .map(|port| SocketAddr::new("10.0.0.2".parse().unwrap(), port))
            .find(|&source| {
                tcp_pair(
                    4,
                    Tuple {
                        source,
                        destination: dst,
                    },
                ) == index
            })
            .unwrap();
        let client = net.socket(2, 1, 0).unwrap();
        if index == 3 {
            client.set_option(6, 2, 560).unwrap();
        }
        client.bind(src).unwrap();
        assert_eq!(client.connect(dst), Err(NetError(115)));
        while !client.connect_complete().unwrap() {
            exchange(true);
        }
        let (host, _) = listener.accept().unwrap();
        host.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        streams.push((client, host));
    }
    for _ in 0..3 {
        exchange(true);
    }
    let wake: Arc<dyn IoWake> = Arc::new(Wake);
    let signal = |id| IoSignal::new(id, Arc::downgrade(&wake));
    let (a, b, ctrl) = (signal(1), signal(2), signal(3));
    let held = streams[0]
        .0
        .with_data(&a, |first| {
            assert_eq!(first.send(b"one", 0, None), Ok(3));
            std::thread::scope(|scope| {
                let second = &streams[1].0;
                scope
                    .spawn(|| {
                        let paused = fabric
                            .with_admission(&ctrl, || panic!("control must wait for a loan"))
                            .err()
                            .unwrap();
                        assert!(!ctrl.ready());
                        assert_eq!(
                            second.with_data(&b, |s| s.send(b"two", 0, None)).ok(),
                            Some(Ok(3))
                        );
                        paused
                    })
                    .join()
                    .unwrap()
            })
        })
        .ok()
        .unwrap();
    assert!(ctrl.ready());
    drop(held);
    assert!(fabric.wire_queue_stats().peak_queues >= 2);
    for _ in 0..4 {
        exchange(true);
    }
    // A negotiated small MSS cannot be encoded in the private device's
    // fixed-MTU GSO shape. Return this queue for ordinary segmentation
    // without duplicating the successful application write.
    let large: Vec<u8> = (0..4096).map(|i| (i % 241) as u8).collect();
    assert_eq!(
        streams[1].0.with_data(&b, |s| s.send(&large, 0, None)).ok(),
        Some(Ok(large.len()))
    );
    for _ in 0..8 {
        exchange(true);
    }
    for ((_, host), payload) in streams.iter_mut().zip([b"one", b"two"]) {
        let mut bytes = [0; 3];
        host.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, payload);
        if payload == b"two" {
            let mut received = vec![0; large.len()];
            host.read_exact(&mut received).unwrap();
            assert_eq!(received, large);
        }
        host.write_all(payload).unwrap();
        host.shutdown(std::net::Shutdown::Write).unwrap();
    }
    for ((client, _), payload) in streams.iter().zip([b"one", b"two"]) {
        let mut received = Vec::new();
        loop {
            exchange(true);
            match client.recv(3, 0) {
                Ok(r) if r.data.is_empty() => break,
                Ok(r) => received.extend_from_slice(&r.data),
                Err(NetError(11)) => (),
                Err(e) => panic!("{e:?}"),
            }
        }
        assert_eq!(&received, payload);
    }

    // The last successful writer can exit with unacknowledged data.
    // Only the finishing Guest drives its own transport now. Keep the
    // monitor independent so it can publish completions during that wait.
    let mut hosts = Vec::new();
    for (client, host) in streams {
        assert_eq!(client.send(b"last", 0, None), Ok(4));
        drop(client);
        hosts.push(host);
    }
    std::thread::scope(|scope| {
        let done = scope.spawn(|| net.finish());
        while !done.is_finished() {
            exchange(false);
            std::thread::yield_now();
        }
        done.join().unwrap();
    });
    exchange(false);
    for mut host in hosts {
        let mut tail = [0; 4];
        host.read_exact(&mut tail).unwrap();
        assert_eq!(&tail, b"last");
        assert_eq!(host.read(&mut tail).unwrap(), 0);
    }
}
mod datagrams;
