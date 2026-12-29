use super::*;
use std::{collections::VecDeque, net::SocketAddr};
use trames_tcpip_core::{
    device::{Device, Packet, PacketMeta},
    iface::{Config, Interface, IpCidr, SocketSet},
    socket::{ReceiveFilter, Shared, udp},
    storage::PacketQueue,
    wire::transport::Udp,
};

struct Port {
    rx: VecDeque<Packet>,
    tx: Vec<Packet>,
    blocked: bool,
}
impl Port {
    fn new() -> Self {
        Self {
            rx: VecDeque::new(),
            tx: vec![],
            blocked: false,
        }
    }
    fn receive_on(&mut self, p: Vec<u8>, index: u32) {
        self.rx.push_back((
            p,
            PacketMeta {
                ingress_index: index,
                ..Default::default()
            },
        ));
    }
}
impl Device for Port {
    fn mtu(&self) -> usize {
        1280
    }
    fn receive(&mut self) -> Option<Packet> {
        self.rx.pop_front()
    }
    fn transmit(&mut self, p: Vec<u8>, meta: PacketMeta) -> Result<(), Vec<u8>> {
        if self.blocked {
            Err(p)
        } else {
            self.tx.push((p, meta));
            Ok(())
        }
    }
}

fn network() -> Interface {
    let mut i = Interface::new(
        Config {
            receive_clock: || 33,
            ..Default::default()
        },
        NOW,
    );
    i.enable_multicast(5);
    i.update_ip_addrs(|a| {
        a.extend([
            IpCidr::new(ip("192.0.2.2"), 24),
            IpCidr::new(ip("fe80::2"), 64),
        ])
    });
    i
}
fn socket(addr: &str, port: u16, records: usize) -> udp::Socket {
    let mut s = udp::Socket::new(
        PacketQueue::new(records, 1 << 17),
        PacketQueue::new(12, 1 << 17),
    );
    s.bind(SocketAddr::new(ip(addr), port)).unwrap();
    s
}
fn udp(src: IpAddr, dst: IpAddr, data: &[u8]) -> Vec<u8> {
    let mut h = IpHeader::new(src, dst, ip::UDP);
    h.hop_limit = 7;
    h.traffic_class = 0x12;
    let mut out = vec![0; h.size() + 8 + data.len()];
    h.emit(&mut out, 8 + data.len()).unwrap();
    Udp {
        src_port: 1234,
        dst_port: 5353,
        payload: data,
    }
    .emit(src, dst, &mut out[h.size()..])
    .unwrap();
    out
}
#[derive(Debug)]
struct Short;
impl ReceiveFilter for Short {
    fn keep(&self, data: &[u8]) -> usize {
        assert_eq!(Udp::parse(data).unwrap().dst_port, 5353);
        10
    }
}

#[test]
fn shared_fanout_independent_limits_filters_and_readiness() {
    for (any, g, a, b) in [
        ("0.0.0.0", "224.0.0.251", "192.0.2.1", "192.0.2.3"),
        ("::", "ff02::fb", "fe80::1", "fe80::3"),
    ] {
        let mut iface = network();
        let mut net = Port::new();
        let mut set = SocketSet::new(vec![]);
        let mut first = socket(g, 5353, 1);
        let [group, a, b] = [g, a, b].map(ip);
        first.join_multicast(group).unwrap();
        first.set_reuse_port_group(Some(1));
        first.observe_readable(22);
        let first = set.add(first);
        let mut second = socket(any, 5353, 3);
        second.observe_readable(23);
        second.set_reuse_port_group(Some(1));
        second.set_ingress_device(5);
        second
            .set_multicast_filter(group, Filter::include([a]))
            .unwrap();
        let second = set.add(second);
        let mut third = socket(any, 5353, 3);
        third.set_receive_filter(Some(Shared::new(Short)));
        let third = set.add(third);
        let mut none = socket(any, 5353, 3);
        none.set_multicast_all(false);
        let none = set.add(none);
        let mut connected = socket(any, 5353, 3);
        connected.set_receive_peer(Some(SocketAddr::new(b, 1234)));
        let connected = set.add(connected);
        let mut wrong = socket(any, 5353, 3);
        wrong.set_ingress_device(9);
        let wrong = set.add(wrong);
        net.receive_on(udp(a, group, b"ignored"), 9);
        net.receive_on(udp(a, group, b"alpha"), 0);
        net.receive_on(udp(b, group, b"beta"), 5);
        net.receive_on(udp(a, group, b"gamma"), 5);
        let p = iface.poll(NOW, &mut net, &mut set);
        assert!(p.udp_pressure);
        let mut ready = iface.drain_udp_readable().collect::<Vec<_>>();
        ready.sort();
        assert_eq!(ready, [22, 23]);
        assert_eq!(
            iface.transport_counters().udp_rcvbuf_errors,
            if a.is_ipv4() { 2 } else { 0 }
        );
        let (x, m) = set.get_mut::<udp::Socket>(first).recv_shared().unwrap();
        assert_eq!(&*x, b"alpha");
        assert_eq!(m.endpoint, SocketAddr::new(a, 1234));
        assert_eq!(m.local_address, Some(group));
        assert_eq!(m.meta.ingress_index, 5);
        assert_eq!(m.meta.hop_limit, Some(7));
        assert_eq!(m.meta.traffic_class, 0x12);
        assert_eq!(m.received_ns, 33);
        let (y, _) = set.get_mut::<udp::Socket>(second).recv_shared().unwrap();
        assert!(Shared::ptr_eq(&x, &y));
        assert_eq!(
            set.get_mut::<udp::Socket>(second).recv().unwrap().0,
            b"gamma"
        );
        for prefix in [b"al", b"be", b"ga"] {
            assert_eq!(&set.get_mut::<udp::Socket>(third).recv().unwrap().0, prefix);
        }
        assert_eq!(
            set.get_mut::<udp::Socket>(connected).recv().unwrap().0,
            b"beta"
        );
        for k in [first, second, third, connected, none, wrong] {
            assert!(!set.get::<udp::Socket>(k).can_recv());
        }
        set.remove(first);
        net.receive_on(udp(b, group, b"filtered for everybody"), 5);
        iface.poll(ms(1), &mut net, &mut set);
        assert!(!set.get::<udp::Socket>(third).can_recv());
        assert!(!set.get::<udp::Socket>(connected).can_recv());
    }
}

#[test]
fn fanout_survives_single_owner_promotion_removal_and_slot_reuse() {
    for (any, group, source) in [
        ("0.0.0.0", "239.1.2.3", "192.0.2.1"),
        ("::", "ff02::fb", "fe80::1"),
    ] {
        let (group, source) = (ip(group), ip(source));
        let mut iface = network();
        let mut set = SocketSet::new(vec![]);
        let mut net = Port::new();
        let member = || {
            let mut s = socket(any, 5353, 1);
            s.join_multicast(group).unwrap();
            s
        };
        let first = set.add(member());
        let mut send = |set: &mut SocketSet<'_>, owners: &[_], byte| {
            net.receive_on(udp(source, group, &[byte]), 5);
            iface.poll(ms(u64::from(byte)), &mut net, set);
            for &h in owners {
                let s = set.get_mut::<udp::Socket>(h);
                assert_eq!(s.recv().unwrap().0, [byte]);
                assert!(!s.can_recv());
            }
        };
        send(&mut set, &[first], 1);
        let second = set.add(member());
        send(&mut set, &[first, second], 2);
        set.remove(first);
        send(&mut set, &[second], 3);
        let next = set.add(member());
        assert_eq!(first.slot(), next.slot());
        assert!(!set.contains(first));
        send(&mut set, &[next, second], 4);
        set.remove(second);
        set.shrink_to_fit();
        send(&mut set, &[next], 5);
    }
}

#[test]
fn aggregate_updates_follow_removal_rebind_and_socket_table_replacement() {
    let mut iface = Interface::new(Config::default(), NOW);
    let mut set = SocketSet::new(vec![]);
    let mut net = Port::new();
    let group = ip("239.1.2.3");
    let a = ip("192.0.2.2");
    let mut s = socket("0.0.0.0", 5353, 8);
    s.set_multicast_filter(group, Filter::exclude([a])).unwrap();
    assert!(s.join_multicast(group).is_err());
    let x = set.add(s);
    let mut other = socket("0.0.0.0", 5353, 8);
    other
        .set_multicast_filter(group, Filter::include([a]))
        .unwrap();
    let y = set.add(other);
    assert_eq!(iface.poll_at(NOW, &mut set), Some(NOW));
    net.blocked = true;
    assert!(iface.poll(NOW, &mut net, &mut set).blocked);
    set.remove(y);
    net.blocked = false;
    iface.poll(ms(1), &mut net, &mut set);
    assert_eq!(net.tx.len(), 1);
    assert_eq!(
        record(&net.tx[0].0),
        (Kind::ToExclude as u8, group, vec![a])
    );
    assert!(!iface.multicast_host().unwrap().accepts(group, a));
    set.get_mut::<udp::Socket>(x).set_ingress_device(5);
    iface.poll(ms(2), &mut net, &mut set);
    assert!(!iface.multicast_host().unwrap().listening(group));
    assert_eq!(record(&net.tx[1].0).0, Kind::ToInclude as u8);
    iface.enable_multicast(5);
    iface.poll(ms(3), &mut net, &mut set);
    assert!(iface.multicast_host().unwrap().listening(group));
    let mut other = SocketSet::new(vec![]);
    iface.poll(ms(4), &mut net, &mut other);
    assert!(!iface.multicast_host().unwrap().listening(group));
    iface.poll(ms(5), &mut net, &mut set);
    assert!(iface.multicast_host().unwrap().listening(group));
    set.get_mut::<udp::Socket>(x).release_binding();
    iface.poll(ms(6), &mut net, &mut set);
    assert!(!iface.multicast_host().unwrap().listening(group));
}

#[test]
fn loopback_is_per_send_and_not_repeated_by_output_retries() {
    for (any, g, src) in [
        ("0.0.0.0", "224.0.0.251", "192.0.2.2"),
        ("::", "ff02::fb", "fe80::2"),
    ] {
        let mut iface = network();
        let mut set = SocketSet::new(vec![]);
        let mut net = Port::new();
        let group = ip(g);
        let mut rx = socket(any, 5353, 8);
        rx.join_multicast(group).unwrap();
        let rx = set.add(rx);
        let tx = set.add(socket(g, 1234, 8));
        iface.poll(NOW, &mut net, &mut set);
        net.tx.clear();
        net.blocked = true;
        let dst = (group, 5353);
        set.get_mut::<udp::Socket>(tx)
            .send_slice(b"once", dst)
            .unwrap();
        assert!(iface.poll(NOW, &mut net, &mut set).blocked);
        assert!(iface.poll(NOW, &mut net, &mut set).blocked);
        let (data, m) = set.get_mut::<udp::Socket>(rx).recv().unwrap();
        assert_eq!(data, b"once");
        assert_eq!(m.endpoint.ip(), ip(src));
        assert_eq!(m.meta.hop_limit, Some(1));
        net.blocked = false;
        iface.poll(NOW, &mut net, &mut set);
        assert!(!set.get::<udp::Socket>(rx).can_recv());
        let s = set.get_mut::<udp::Socket>(tx);
        s.set_multicast_hops(0);
        s.send_segmented_at(b"abcdefg", dst, 3, NOW, 1280).unwrap();
        iface.poll(NOW, &mut net, &mut set);
        for d in [&b"abc"[..], b"def", b"g"] {
            let (data, m) = set.get_mut::<udp::Socket>(rx).recv().unwrap();
            assert_eq!(data, d);
            assert_eq!(m.meta.hop_limit, Some(0));
            assert_eq!(m.meta.udp_segment_size, 0);
        }
        assert_eq!(net.tx.len(), 1);
        let s = set.get_mut::<udp::Socket>(tx);
        s.set_multicast_loop(false);
        s.set_multicast_hops(12);
        s.send_slice(b"wire", dst).unwrap();
        let mut meta = udp::UdpMetadata::from(dst);
        meta.meta.hop_limit = Some(8);
        s.send_slice(b"override", meta).unwrap();
        iface.poll(NOW, &mut net, &mut set);
        assert!(!set.get::<udp::Socket>(rx).can_recv());
        let hops: Vec<_> = net
            .tx
            .iter()
            .map(|(p, _)| IpPacket::parse(p).unwrap().header.hop_limit)
            .collect();
        assert_eq!(hops, [1, 12, 8]);
    }
}
#[test]
fn ingress_reassembles_before_fanout_and_splits_offloads_before_filters() {
    use trames_tcpip_core::iface::fragment_ip;
    for (any, g, src) in [
        ("0.0.0.0", "239.255.255.250", "192.0.2.1"),
        ("::", "ff02::c", "fe80::1"),
    ] {
        let mut iface = network();
        iface.set_any_ip(true);
        let mut set = SocketSet::new(vec![]);
        let mut net = Port::new();
        let group = ip(g);
        let src = ip(src);
        let x = set.add(socket(any, 5353, 8));
        let y = set.add(socket(any, 5353, 8));
        set.get_mut::<udp::Socket>(x).set_gro(true);
        net.receive_on(udp(src, group, b"no listener yet"), 5);
        iface.poll(NOW, &mut net, &mut set);
        assert!(!set.get::<udp::Socket>(x).can_recv());
        iface.join_multicast(group).unwrap();
        let data = vec![43; 3500];
        for p in fragment_ip(udp(src, group, &data), 1280, 35)
            .unwrap()
            .into_iter()
            .rev()
        {
            net.receive_on(p, 5);
        }
        let mut bad = udp(src, group, b"bad checksum");
        *bad.last_mut().unwrap() ^= 1;
        net.receive_on(bad, 5);
        net.rx.push_back((
            udp(src, group, b"onetwo"),
            PacketMeta {
                ingress_index: 5,
                udp_segment_size: 3,
                ..Default::default()
            },
        ));
        iface.poll(ms(10), &mut net, &mut set);
        for key in [x, y] {
            let s = set.get_mut::<udp::Socket>(key);
            assert_eq!(s.recv().unwrap().0, data);
            assert_eq!(s.recv().unwrap().0, b"one");
            assert_eq!(s.recv().unwrap().0, b"two");
            assert!(!s.can_recv());
        }
        iface.leave_multicast(group).unwrap();
        assert!(iface.leave_multicast(group).is_err());
    }
}

#[test]
fn ingress_control_is_link_scoped_and_scheduled_by_poll_at() {
    let mut iface = Interface::new(Config::default(), NOW);
    iface.enable_multicast(5);
    let g = ip("224.0.0.251");
    iface.join_multicast(g).unwrap();
    let mut set = SocketSet::new(vec![]);
    let mut net = Port::new();
    iface.poll(NOW, &mut net, &mut set);
    iface.poll(ms(1000), &mut net, &mut set);
    assert_eq!(iface.poll_at(ms(1000), &mut set), None);
    let q = query(Version::IgmpV2, None, &[], 10, 0);
    net.receive_on(q.clone(), 6);
    iface.poll(ms(2000), &mut net, &mut set);
    assert_eq!(iface.poll_at(ms(2000), &mut set), None);
    net.receive_on(q, 5);
    iface.poll(ms(2000), &mut net, &mut set);
    let when = iface.poll_at(ms(2000), &mut set).unwrap();
    assert!(when > ms(2000) && when <= ms(3000));
    iface.poll(when, &mut net, &mut set);
    assert!(
        matches!(wire::parse(&net.tx.last().unwrap().0),Ok(Message::Legacy{version:Version::IgmpV2,group,..}) if group==g)
    );
    assert_eq!(iface.poll_at(when, &mut set), Some(ms(262000)));
}

#[cfg(feature = "autoconf")]
#[test]
fn dad_and_restart_reannounce_without_stale_control() {
    use trames_tcpip_core::{
        ethernet::{
            Port as EthernetPort,
            autoconf::{Client, Settings},
        },
        wire::link::Ethernet,
    };
    let mut iface = Interface::new(Config::default(), NOW);
    let mut set = SocketSet::new(vec![]);
    let group = ip("ff02::fb");
    let node = ip("ff02::1:ff00:2");
    iface.join_multicast(group).unwrap();
    let port = EthernetPort::new([2, 0, 0, 0, 0, 2], 1500, 16).unwrap();
    let mut client = Client::new(
        port,
        Settings {
            dhcp_v4: false,
            interface_id: Some(2u64.to_be_bytes()),
            seed: 17,
        },
    )
    .unwrap();
    client.advance(NOW, &mut iface);
    iface.poll(NOW, &mut client, &mut set);
    assert!(iface.multicast_host().unwrap().listening(node));
    let mut reports = vec![];
    while let Some(frame) = client.complete() {
        let e = Ethernet::parse(&frame).unwrap();
        if let Ok(Message::Report(r)) = wire::parse(e.payload) {
            assert_eq!(e.destination, [0x33, 0x33, 0, 0, 0, 0x16]);
            assert!(
                IpPacket::parse(e.payload)
                    .unwrap()
                    .header
                    .source
                    .is_unspecified()
            );
            reports.extend(r.map(|r| r.group));
        }
    }
    assert!(reports.contains(&group) && reports.contains(&node));
    client.advance(ms(1000), &mut iface);
    while client.complete().is_some() {}
    client.advance(ms(2100), &mut iface);
    iface.poll(ms(2100), &mut client, &mut set);
    let mut usable = false;
    while let Some(frame) = client.complete() {
        let e = Ethernet::parse(&frame).unwrap();
        if wire::parse(e.payload).is_ok() {
            assert_eq!(
                IpPacket::parse(e.payload).unwrap().header.source,
                ip("fe80::2")
            );
            usable = true;
        }
    }
    assert!(usable);
    client.restart(ms(2200), &mut iface, 28);
    assert!(client.front().is_none());
    iface.poll(ms(2200), &mut client, &mut set);
    let e = Ethernet::parse(client.front().unwrap()).unwrap();
    assert!(
        IpPacket::parse(e.payload)
            .unwrap()
            .header
            .source
            .is_unspecified()
    );
    assert!(iface.multicast_host().unwrap().listening(group));
    assert!(iface.multicast_host().unwrap().listening(node));
}
#[test]
fn unicast_queries_must_be_addressed_to_this_interface() {
    let mut iface = network();
    iface.set_any_ip(true);
    let group = ip("239.1.2.3");
    iface.join_multicast(group).unwrap();
    let mut set = SocketSet::new(vec![]);
    let mut net = Port::new();
    iface.poll(NOW, &mut net, &mut set);
    iface.poll(ms(1000), &mut net, &mut set);
    net.tx.clear();
    for dst in ["192.0.2.4", "239.1.2.4", "192.0.2.2", "239.1.2.3"] {
        let mut p = query(Version::IgmpV3, None, &[], 0, 2);
        p[16..20].copy_from_slice(&octets(ip(dst)));
        ip::fill_v4_checksum(&mut p).unwrap();
        net.receive_on(p, 5);
        iface.poll(ms(2000), &mut net, &mut set);
        if dst.ends_with('4') {
            assert!(net.tx.is_empty());
        } else {
            assert_eq!(
                record(&net.tx.pop().unwrap().0),
                (Kind::IsExclude as u8, group, vec![])
            );
        }
    }
}

#[test]
fn replacing_a_socket_and_changing_link_cannot_leave_a_stale_listener() {
    let mut iface = network();
    let mut set = SocketSet::new(vec![]);
    let mut net = Port::new();
    let group = ip("239.1.2.3");
    let mut listener = socket("0.0.0.0", 5353, 8);
    listener.set_ingress_device(5);
    listener.join_multicast(group).unwrap();
    let key = set.add(listener);
    iface.poll(NOW, &mut net, &mut set);
    let listener = std::mem::replace(set.get_mut::<udp::Socket>(key), socket("0.0.0.0", 5353, 8));
    iface.poll(ms(20), &mut net, &mut set);
    assert!(!iface.multicast_host().unwrap().listening(group));
    *set.get_mut::<udp::Socket>(key) = listener;
    iface.poll(ms(21), &mut net, &mut set);
    assert!(iface.multicast_host().unwrap().listening(group));
    iface.enable_multicast(6);
    net.tx.clear();
    iface.poll(ms(22), &mut net, &mut set);
    assert!(!iface.multicast_host().unwrap().listening(group));
    assert!(net.tx.iter().all(|(p, _)| record(p).1 != group));
}

#[test]
fn explicit_multicast_source_per_family_and_message_override() {
    let mut iface = Interface::new(Config::default(), NOW);
    let mut set = SocketSet::new(vec![]);
    let mut net = Port::new();
    let mut sender = udp::Socket::new(PacketQueue::new(1, 128), PacketQueue::new(6, 4096));
    sender.bind(5353).unwrap();
    assert!(sender.set_multicast_source(ip("ff02::fb")).is_err());
    sender.set_multicast_source(ip("192.0.2.2")).unwrap();
    sender.set_multicast_source(ip("fe80::2")).unwrap();
    sender.send_slice(b"v6", (ip("ff02::c"), 1900)).unwrap();
    sender
        .send_slice(b"v4", (ip("239.255.255.250"), 1900))
        .unwrap();
    let mut meta = udp::UdpMetadata::from((ip("ff02::c"), 1900));
    meta.local_address = Some(ip("fe80::3"));
    sender.send_slice(b"override", meta).unwrap();
    set.add(sender);
    iface.poll(NOW, &mut net, &mut set);
    let emitted: Vec<_> = net
        .tx
        .iter()
        .map(|(p, _)| IpPacket::parse(p).unwrap().header.source)
        .collect();
    assert_eq!(emitted, [ip("fe80::2"), ip("192.0.2.2"), ip("fe80::3")]);
}
