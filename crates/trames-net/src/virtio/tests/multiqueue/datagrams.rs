// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_tcpip_core::wire::{
    ip::{IpHeader, UDP},
    transport::Udp,
};

fn grant_udp(offers: u16, test: impl FnOnce(Option<Nic>)) {
    let layout = Layout::new(4, gso::GSO_STRIDE).unwrap();
    let memory = offer(layout, 4, 4);
    for i in 0..offers {
        let base = memory.0 + layout.bytes() * usize::from(i) + layout.span;
        let at = base + layout.avail + 12 + 2 * usize::from(layout.count);
        // SAFETY: the fixture owns the aligned tail before starting the NIC.
        unsafe { (at as *mut u16).write(0x5544) };
    }
    // SAFETY: all four grants remain private until the closure returns.
    test(unsafe { Nic::new_pairs(memory.0, 0x200000, layout, 4, Arc::default(), |_| {}) });
}

fn datagram(t: Tuple, id: u16, bytes: &[u8]) -> EthernetFrame {
    let mut h = IpHeader::new(t.source.ip(), t.destination.ip(), UDP);
    h.id = id;
    let mut ip = vec![0; h.size() + 8 + bytes.len()];
    h.emit(&mut ip, 8 + bytes.len()).unwrap();
    Udp {
        src_port: t.source.port(),
        dst_port: t.destination.port(),
        payload: bytes,
    }
    .emit(h.source, h.destination, &mut ip[h.size()..])
    .unwrap();
    EthernetFrame::build(
        [2, 0x54, 0x72, 0x61, 0, 2],
        [2, 0x54, 0x72, 0x61, 0, 1],
        if t.source.is_ipv4() { 0x0800 } else { 0x86dd },
        &ip,
    )
}

fn owner(t: Tuple) -> (u16, bool) {
    route(
        4,
        &crate::virtualnet::packet::header(datagram(t, 1, b"x").payload()).unwrap(),
        true,
    )
}

#[test]
fn udp_steering_requires_a_complete_offer_and_uses_both_directions() {
    grant_udp(3, |nic| assert!(nic.is_none()));
    for ipv6 in [false, true] {
        let mut t = flow(1, ipv6);
        let mut seen = [false; 4];
        for port in 32000..32004 {
            t.source.set_port(port);
            let (index, enabled) = owner(t);
            assert!(enabled);
            assert_eq!(
                owner(Tuple {
                    source: t.destination,
                    destination: t.source
                }),
                (index, true)
            );
            seen[index as usize] = true;
        }
        assert_eq!(seen, [true; 4]);
        t.destination.set_port(53);
        assert_eq!(owner(t), (0, false));
        t.destination = if ipv6 {
            "[fd00::1]:5444"
        } else {
            "10.0.0.1:5444"
        }
        .parse()
        .unwrap();
        assert_eq!(owner(t), (0, false));
    }
    grant(|nic| {
        let mut t = flow(1, false);
        while owner(t).0 == 0 {
            t.source.set_port(t.source.port() + 1);
        }
        for id in 1..=2 {
            assert_eq!(nic.send(None, datagram(t, id, b"plain")), 0);
        }
        assert_eq!(nic.flush(), 0);
        assert_eq!(nic.first().tx.published, 2);
    });
}

fn device_rx(pair: &Pair, id: u16, bytes: &[u8]) {
    let slot = pair.rx.base + pair.rx.slot(id);
    assert!(bytes.len() <= pair.rx.layout.stride);
    // SAFETY: the fake device owns the posted slot until completion.
    unsafe { (slot as *mut u8).copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
    complete(&pair.rx, u32::from(id), bytes.len() as u32);
}

#[test]
fn short_udp_run_and_following_empty_fit_a_small_receive_budget() {
    for ipv6 in [false, true] {
        grant_udp(4, |nic| {
            let mut nic = nic.unwrap();
            let t = flow(1, ipv6);
            let index = owner(t).0;
            let expected = [b"one!".as_slice(), b"two!", b"end", b""]
                .into_iter()
                .enumerate()
                .map(|(id, data)| datagram(t, id as u16, data))
                .collect::<Vec<_>>();
            for frame in &expected {
                assert_eq!(nic.send(None, frame.clone()), 0);
            }
            assert_eq!(nic.flush(), 0);
            let mut pair = nic.take_pair(index).unwrap();
            assert_eq!(pair.tx.published, 2);
            for id in 0..2u16 {
                // SAFETY: the fixture owns the descriptor after publication.
                let bytes = unsafe {
                    let desc = (pair.tx.base + 16 * usize::from(id)) as *const u64;
                    let length = desc.add(1).read() as u32 as usize;
                    assert!(length <= pair.tx.layout.stride);
                    core::slice::from_raw_parts(
                        (pair.tx.base + pair.tx.slot(id)) as *const u8,
                        length,
                    )
                };
                assert_eq!(bytes[1], if id == 0 { udp::USO } else { 0 });
                device_rx(&pair, id, bytes);
                complete(&pair.tx, id.into(), 0);
            }
            // A borrowed TCP turn returns only the first datagram. The
            // original suffix must precede the following descriptor.
            let mut prefix = Vec::new();
            assert_eq!(
                pair.receive(4, &mut prefix, Some(&mut |_, _, _| panic!())),
                1
            );
            assert_eq!(prefix.len(), 1);
            nic.put_pair(pair, prefix);
            assert!(nic.take_pair(index).is_none());
            for frame in expected {
                let mut out = Vec::new();
                nic.receive(1, &mut out);
                assert_eq!(out.len(), 1);
                assert_eq!(out[0].1 .0, frame.0);
            }
            assert_eq!(nic.flush(), 0);
            assert!(!nic.has_pending());
        });
    }
}

#[test]
fn full_udp_run_respects_logical_budget_before_following_descriptor() {
    grant_udp(4, |nic| {
        let mut nic = nic.unwrap();
        let t = flow(1, false);
        let data: Vec<_> = (0..128).collect();
        let first = datagram(t, u16::MAX, &data);
        let last = datagram(t, 127, b"");
        let mut run = udp::header(0x0800, 1).to_vec();
        run.extend_from_slice(&first.0);
        let mut tail = vec![0; HEADER];
        tail.extend_from_slice(&last.0);
        device_rx(nic.first(), 0, &run);
        device_rx(nic.first(), 1, &tail);
        let mut next = 0;
        for n in [64, 63, 2] {
            let mut out = VecDeque::new();
            nic.receive_private(n, &mut out);
            assert_eq!(out.len(), n);
            for (_, frame, size) in out {
                assert_eq!(size, 0);
                let expected = if next < 128 {
                    datagram(t, u16::MAX.wrapping_add(next as u16), &data[next..next + 1])
                } else {
                    last.clone()
                };
                assert_eq!(frame.0, expected.0);
                next += 1;
            }
        }
        assert_eq!(next, 129);
        assert!(!nic.has_pending());
    });
}

#[test]
fn invalid_or_unnegotiated_udp_metadata_is_not_an_ordinary_packet() {
    for offers in [0, 4] {
        grant_udp(offers, |nic| {
            let mut nic = nic.unwrap();
            let frame = datagram(flow(1, false), 7, b"abcdabcd");
            for id in 0..4 {
                let mut bytes = udp::header(0x0800, 4).to_vec();
                bytes.extend_from_slice(&frame.0);
                match id {
                    0 => bytes[2] ^= 1,
                    1 => bytes[6] = 1,
                    2 => *bytes.last_mut().unwrap() ^= 1,
                    _ => {}
                }
                device_rx(nic.first(), id, &bytes);
            }
            let mut out = Vec::new();
            nic.receive(8, &mut out);
            assert_eq!(out.len(), if offers > 0 { 2 } else { 0 });
            assert!(!nic.has_pending());
        });
    }
}
#[test]
fn udp_grant_is_rechecked_when_a_packet_observer_joins_in_flight() {
    use crate::virtualnet::packet;
    use crate::{EthernetGateway, Fabric, Network, NetworkMode, MSG_DONTWAIT};
    use trames_tcpip_core::device::UdpSegments;
    grant_udp(4, |nic| {
        let nic = nic.unwrap();
        let mut devices: Vec<_> = nic
            .pairs
            .iter()
            .map(|pair| {
                let rx = &pair.as_ref().unwrap().rx;
                // SAFETY: test owns both ends of each grant synchronously.
                unsafe { Device::new(rx.base as *mut u8, rx.dma, rx.layout) }.unwrap()
            })
            .collect();
        let ready = nic.completions().upgrade().unwrap();
        let fabric = Fabric::new().unwrap();
        let net = Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
        fabric.attach_nic(nic).unwrap();
        let mut router = EthernetGateway::new(2, NetworkMode::Full).unwrap();
        let t = flow(2, false);
        let index = usize::from(owner(t).0);
        let socket = net.socket(2, 2, 0).unwrap();
        socket.bind(t.source).unwrap();
        socket.connect(t.destination).unwrap();
        assert_eq!(socket.send(b"open", 0, None), Ok(4));
        // Resolve the real neighbor through queue zero. The first UDP
        // packet establishes connection tracking through ordinary hooks.
        let mut opened = false;
        for _ in 0..8 {
            fabric.tick();
            for (i, device) in devices.iter_mut().enumerate() {
                while let Some(frame) = device.pop_tx().unwrap() {
                    if frame.outer_protocol() == 0x0800 {
                        assert_eq!(index, i);
                        assert_eq!(&frame.payload()[28..], b"open");
                        opened = true;
                    } else if let Some(reply) = router.ingress(&frame) {
                        assert!(device.push_rx(&reply).unwrap());
                        // SAFETY: every grant remains live.
                        unsafe { ready.interrupt() };
                    }
                }
            }
            if opened {
                break;
            }
        }
        assert!(opened);
        let device = &mut devices[index];
        let reply = |data: &[u8]| {
            let wire = datagram(
                Tuple {
                    source: t.destination,
                    destination: t.source,
                },
                1,
                data,
            );
            let mac = |id| [2, 0x54, 0x72, 0x61, 0, id];
            EthernetFrame::build(mac(1), mac(2), 0x0800, wire.payload())
        };
        assert!(device.push_rx(&reply(b"warm")).unwrap());
        // SAFETY: every grant remains live.
        unsafe { ready.interrupt() };
        fabric.tick();
        assert_eq!(socket.recv(10, 0).unwrap().data, b"warm");
        let stats = fabric.offload_stats();
        assert_eq!((stats.udp_tx_single, stats.udp_rx_single), (0, 0));
        assert_eq!(socket.send(b"fast", 0, None), Ok(4));
        fabric.tick();
        assert_eq!(&device.pop_tx().unwrap().unwrap().payload()[28..], b"fast");
        assert!(device.push_rx(&reply(b"direct")).unwrap());
        // SAFETY: all queues remain live.
        unsafe { ready.interrupt() };
        fabric.tick();
        assert_eq!(socket.recv(10, 0).unwrap().data, b"direct");
        let stats = fabric.offload_stats();
        assert_eq!((stats.udp_tx_single, stats.udp_rx_single), (1, 1));
        let body: Vec<_> = (0..2501).map(|i| (i % 241) as u8).collect();
        socket.set_option(17, 103, 1200).unwrap();
        socket.set_option(17, 104, 1).unwrap();
        for observe in [false, true] {
            assert_eq!(socket.send(&body, 0, None), Ok(body.len()));
            fabric.tick();
            let (tag, frame) = device.pop_record(true).unwrap().unwrap();
            assert_eq!(tag, udp::header(0x0800, 1200));
            let group = UdpSegments::parse(frame.payload(), 1200).unwrap();
            assert_eq!(
                group.payloads().collect::<Vec<_>>(),
                body.chunks(1200).collect::<Vec<_>>()
            );
            let tap = observe.then(|| {
                let s = net.socket(17, 3, 3u16.to_be().into()).unwrap();
                s.bind_bytes(&crate::packet_socket::address(2, 3, 0, [0; 6]))
                    .unwrap();
                s
            });
            assert!(device.push_record(&reply(&body), tag).unwrap());
            // SAFETY: every grant remains live.
            unsafe { ready.interrupt() };
            fabric.tick();
            let mut received = Vec::new();
            while received.len() < body.len() {
                let r = socket.recv(4096, 0).unwrap();
                if !observe {
                    assert_eq!(r.ip.udp_gro, Some(1200));
                }
                received.extend_from_slice(&r.data);
            }
            assert_eq!(received, body);
            if let Some(tap) = tap {
                let mut seen = Vec::new();
                while let Ok(p) = tap.recv(65536, MSG_DONTWAIT) {
                    let f = EthernetFrame::new(&p.data).unwrap();
                    if f.outer_protocol() != 0x0800 {
                        continue;
                    }
                    assert!(packet::valid_transport(f.payload()));
                    assert!(f.0.len() <= 1514);
                    seen.push(f.payload()[28..].to_vec());
                }
                assert_eq!(seen, body.chunks(1200).collect::<Vec<_>>());
                assert_eq!(socket.send(b"out", 0, None), Ok(3));
                fabric.tick();
                assert_eq!(&device.pop_tx().unwrap().unwrap().payload()[28..], b"out");
                assert!(device.push_rx(&reply(b"in")).unwrap());
                // SAFETY: all queues remain live.
                unsafe { ready.interrupt() };
                fabric.tick();
                assert_eq!(socket.recv(10, 0).unwrap().data, b"in");
                for expected in [b"out".as_slice(), b"in"] {
                    let p = tap.recv(4096, MSG_DONTWAIT).unwrap();
                    assert_eq!(&p.data[42..], expected);
                }
            }
        }
        let stats = fabric.offload_stats();
        assert_eq!((stats.udp_tx_single, stats.udp_rx_single), (1, 1));
        assert_eq!((stats.udp_tx_aggregates, stats.udp_tx_datagrams), (2, 6));
        assert_eq!((stats.udp_rx_aggregates, stats.udp_rx_datagrams), (1, 3));
    });
}
#[test]
fn fair_queues_keep_explicit_tcp_and_udp_tags_when_loaned_and_full() {
    use crate::NetError;
    grant_udp(4, |nic| {
        let mut nic = nic.unwrap();
        let cfg = FqCodelConfig {
            flows: 16,
            packet_limit: 1,
            ..Default::default()
        };
        assert_eq!(
            nic.set_fq_codel(Some(FqCodelConfig { flows: 0, ..cfg })),
            Err(NetError(22))
        );
        assert!((0..4).all(|i| nic.fq_codel_stats(i).is_none()));
        nic.set_fq_codel(Some(cfg)).unwrap();
        let index = 2;
        let t = flow(index, false);
        let frame = tcp(t, 0x18, &[9; 4096]);
        let tcp_tag = frame.tcp_gso_header().unwrap();
        let rx = &nic.pairs[usize::from(index)].as_ref().unwrap().rx;
        // SAFETY: the fixture owns both ends until the backend is dropped.
        let mut host = unsafe { Device::new(rx.base as *mut u8, rx.dma, rx.layout) }.unwrap();
        let mut pair = nic.take_pair(index).unwrap();
        assert_eq!(nic.set_fq_codel(None), Err(NetError(16)));
        assert_eq!(nic.fq_codel_stats(0).unwrap().queued, 0);
        for i in 0..4 {
            assert_eq!(pair.submit(super::super::frame(i), [0; HEADER]), 0);
        }
        assert_eq!(pair.submit(frame.clone(), tcp_tag), 0);
        nic.put_pair(pair, vec![]);
        let stats = nic.fq_codel_stats(index).unwrap();
        assert_eq!((stats.queued, stats.bytes), (1, 4096 + 3 * 54));
        let u = datagram(t, 12, b"aaaabbbbcc");
        assert_eq!(
            nic.pairs[usize::from(index)]
                .as_mut()
                .unwrap()
                .submit(u.clone(), udp::header(0x0800, 4)),
            0
        );
        assert_eq!(nic.flush(), 3);
        assert_eq!(nic.flush(), 0);
        let stats = nic.fq_codel_stats(index).unwrap();
        assert_eq!(
            (stats.queued, stats.bytes, stats.dropped_limit),
            (1, 10 + 3 * 42, 3)
        );
        for i in 0..4 {
            assert_eq!(host.pop_tx().unwrap().unwrap().0, super::super::frame(i).0);
        }
        assert_eq!(nic.flush(), 0);
        let (tag, f) = host.pop_record(true).unwrap().unwrap();
        assert_eq!(tag, udp::header(0x0800, 4));
        assert_eq!(f.0, u.0);
        assert_eq!(nic.fq_codel_stats(index).unwrap().transmitted, 3);
        assert_eq!(nic.flush(), 0);
        nic.set_fq_codel(None).unwrap();
        assert!((0..4).all(|i| nic.fq_codel_stats(i).is_none()));
    });
}
