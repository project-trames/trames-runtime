#![cfg(feature = "dns")]
use std::net::{IpAddr, SocketAddr};
use trames_tcpip_core::{
    dns::*,
    time::{Duration, Instant},
    wire::dns::{self as wire, Message, QR, Soa, TC},
};
fn t(ms: u64) -> Instant {
    Instant::from_millis(ms)
}
fn name(s: &str) -> Name {
    s.parse().unwrap()
}
fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}
fn server() -> SocketAddr {
    "192.0.2.1:53".parse().unwrap()
}
fn resolver() -> Resolver {
    Resolver::new(Config::from_servers(&[server().ip()])).unwrap()
}
fn send(r: &mut Resolver, at: u64, id: u16) -> (SocketAddr, Transport, Message) {
    let mut tx = None;
    assert!(r.dispatch(t(at), id, |x| {
        tx = Some((x.server, x.transport, Message::parse(x.body).unwrap()));
        true
    }));
    let (addr, tr, mut message) = tx.unwrap();
    message.flags |= QR;
    (addr, tr, message)
}
fn reply(r: &mut Resolver, at: u64, q: Message) {
    assert!(r.receive(t(at), server(), Transport::Udp, &q.encode().unwrap()));
}
fn address(q: &mut Message, addr: &str, ttl: u32) {
    q.answers.push(Record::new(
        q.questions[0].name.clone(),
        ttl,
        ip(addr).into(),
    ))
}
fn soa(q: &mut Message) {
    q.authorities.push(Record::new(
        name("example"),
        30,
        Data::Soa(Soa {
            primary: name("ns.example"),
            mailbox: name("mail.example"),
            serial: 1,
            refresh: 900,
            retry: 120,
            expire: 3600,
            minimum: 3,
        }),
    ));
}
#[test]
fn transaction_matching_backpressure_and_tcp_retry() {
    let mut r = resolver();
    let key = r.lookup(t(0), name("www.example"), rr::A).unwrap();
    assert!(!r.dispatch(t(0), 30, |_| false));
    assert_eq!(r.poll_at(t(80)), Some(t(80)));
    let (addr, tr, mut q) = send(&mut r, 80, 31);
    assert_eq!(tr, Transport::Udp);
    assert_eq!(r.poll_at(t(80)), Some(t(2080)));
    address(&mut q, "192.0.2.42", 100);
    let wire = q.encode().unwrap();
    assert!(!r.receive(t(81), "192.0.2.2:53".parse().unwrap(), tr, &wire));
    assert!(!r.receive(t(81), "192.0.2.1:54".parse().unwrap(), tr, &wire));
    assert!(!r.receive(t(81), addr, Transport::Tcp, &wire));
    for at in [0, 2, 12, 16, 28] {
        let mut bad = wire.clone();
        bad[at] ^= 0x80;
        assert!(!r.receive(t(81), addr, tr, &bad), "{at}");
    }
    assert!(!r.failed(key, 7));
    assert!(!r.ready(key));
    q.flags |= TC;
    let mut cut = q.encode().unwrap();
    cut.pop();
    assert!(r.receive(t(82), addr, tr, &cut));
    let (dst, mode, mut retry) = send(&mut r, 82, 32);
    assert_eq!((dst, mode), (addr, Transport::Tcp));
    assert_eq!(q.questions, retry.questions);
    assert!(!r.receive(t(83), addr, tr, &wire));
    address(&mut retry, "192.0.2.43", 100);
    assert!(r.receive(t(84), dst, mode, &retry.encode().unwrap()));
    assert_eq!(
        r.take(key).unwrap().unwrap().addresses().next(),
        Some(ip("192.0.2.43"))
    );
    assert_eq!(r.take(key), None);
    assert_eq!(r.poll_at(t(100)), None);
}
#[test]
fn bounded_retries_failover_and_duplicate_ids() {
    let other = "[2001:db8::1]:53".parse().unwrap();
    let mut r = Resolver::new(Config {
        servers: vec![server(), other],
        capacity: 2,
        ..Config::default()
    })
    .unwrap();
    let a = r.lookup(t(0), name("a"), rr::PTR).unwrap();
    let b = r.lookup(t(0), name("b"), rr::TXT).unwrap();
    assert_eq!(r.lookup(t(0), name("c"), rr::TXT), Err(Error::Full));
    let mut first = send(&mut r, 0, 0xffff).2;
    let second = send(&mut r, 0, 0xffff).2;
    assert_ne!(first.id, second.id);
    assert!(r.cancel(b));
    assert!(!r.cancel(b));
    first.flags |= 2;
    reply(&mut r, 5, first);
    assert_eq!(send(&mut r, 5, 4).0, other);
    r.advance(t(2005));
    assert_eq!(send(&mut r, 2005, 5).0, server());
    assert_eq!(r.poll_at(t(2005)), Some(t(6005)));
    assert!(r.failed(a, 5));
    assert_eq!(send(&mut r, 2006, 6).0, other);
    r.advance(t(6006));
    assert_eq!(r.take(a), Some(Err(Error::Timeout)));
    assert_eq!(r.poll_at(t(6006)), None);
}
#[test]
fn follows_aliases_across_messages_and_limits_cached_ttls() {
    let mut r = resolver();
    let key = r.lookup(t(0), name("Alias.example"), rr::AAAA).unwrap();
    let mut q = send(&mut r, 0, 1).2;
    q.answers.push(Record::new(
        name("ALIAS.EXAMPLE"),
        7,
        Data::Cname(name("middle.example")),
    ));
    q.additionals.push(Record::new(
        name("real.example"),
        120,
        ip("fd00::bad").into(),
    ));
    reply(&mut r, 0, q);
    let mut q = send(&mut r, 1000, 2).2;
    assert_eq!(q.questions[0].name, name("middle.example"));
    q.answers
        .push(Record::new(name("real.example"), 30, ip("fd00::1").into()));
    q.answers.push(Record::new(
        name("middle.example"),
        10,
        Data::Cname(name("real.example")),
    ));
    reply(&mut r, 1000, q);
    let a = r.take(key).unwrap().unwrap();
    assert_eq!(a.canonical, name("real.EXAMPLE"));
    assert_eq!(a.records[0].ttl, 6);
    for (owner, ttl) in [
        ("alias.example", 3),
        ("Middle.example", 7),
        ("real.example", 27),
    ] {
        let key = r.lookup(t(4000), name(owner), rr::AAAA).unwrap();
        let a = r.take(key).unwrap().unwrap();
        assert_eq!(a.records[0].ttl, ttl);
        assert_eq!(a.addresses().collect::<Vec<_>>(), [ip("fd00::1")]);
    }
    let key = r.lookup(t(7000), name("alias.example"), rr::AAAA).unwrap();
    assert!(!r.ready(key));
    let mut q = send(&mut r, 7000, 3).2;
    q.answers.push(Record::new(
        name("alias.example"),
        30,
        Data::Cname(name("test.example")),
    ));
    q.answers.push(Record::new(
        name("test.example"),
        30,
        Data::Cname(name("alias.example")),
    ));
    reply(&mut r, 7000, q);
    assert_eq!(r.take(key), Some(Err(Error::AliasLoop)));
    let new = r.lookup(t(7100), name("alias.example"), rr::AAAA).unwrap();
    assert!(!r.ready(new));
    assert_eq!(
        send(&mut r, 7100, 4).2.questions[0].name,
        name("alias.example")
    );
}
#[test]
fn negative_ttl_is_zone_scoped_and_nodata_is_type_specific() {
    for code in [0, 3] {
        let mut r = resolver();
        let key = r.lookup(t(0), name("empty.example"), rr::A).unwrap();
        let mut q = send(&mut r, 0, 6).2;
        q.flags |= code;
        soa(&mut q);
        reply(&mut r, 20, q);
        let err = if code == 0 {
            Error::NoData
        } else {
            Error::NameError
        };
        assert_eq!(r.take(key), Some(Err(err)));
        let cached = r.lookup(t(3019), name("empty.example"), rr::A).unwrap();
        assert_eq!(r.take(cached), Some(Err(err)));
        let other = r.lookup(t(3019), name("empty.example"), rr::AAAA).unwrap();
        assert_eq!(r.ready(other), code == 3);
        r.cancel(other);
        let fresh = r.lookup(t(3020), name("empty.example"), rr::A).unwrap();
        assert!(!r.ready(fresh));
        let mut q = send(&mut r, 3020, 7).2;
        soa(&mut q);
        q.authorities[0].name = name("other");
        reply(&mut r, 3020, q);
        assert_eq!(r.take(fresh), Some(Err(Error::NoData)));
        let key = r.lookup(t(3021), name("empty.example"), rr::A).unwrap();
        assert!(!r.ready(key));
    }
}
#[test]
fn search_order_terminal_dot_and_network_invalidation() {
    let mut r = Resolver::new(Config {
        servers: vec![server()],
        search: vec![name("lan.example"), name("example")],
        ..Default::default()
    })
    .unwrap();
    let key = r.search(t(0), "printer", rr::A).unwrap();
    let mut q = send(&mut r, 0, 101).2;
    assert_eq!(q.questions[0].name, name("printer.lan.example"));
    q.flags |= 3;
    reply(&mut r, 0, q);
    let mut q = send(&mut r, 1, 102).2;
    assert_eq!(q.questions[0].name, name("printer.example"));
    address(&mut q, "192.0.2.20", 90);
    reply(&mut r, 2, q);
    assert_eq!(
        r.take(key).unwrap().unwrap().canonical,
        name("printer.example")
    );
    let cached = r.search(t(5), "printer.example", rr::A).unwrap();
    assert!(r.ready(cached));
    let abs = r.search(t(5), "printer.", rr::A).unwrap();
    let mut q = send(&mut r, 5, 103).2;
    assert_eq!(q.questions[0].name, name("printer"));
    q.flags |= 3;
    reply(&mut r, 5, q);
    assert_eq!(r.take(abs), Some(Err(Error::NameError)));
    r.reset(r.config().clone()).unwrap();
    assert_eq!(r.take(cached), Some(Err(Error::NetworkChanged)));
    let k = r.lookup(t(5), name("printer.example"), rr::A).unwrap();
    assert!(!r.ready(k));
}
#[path = "dns/link.rs"]
mod link;
#[path = "dns/transport.rs"]
mod transport;
#[test]
fn local_names_stay_on_link_even_through_search_and_cached_aliases() {
    let mut config = Config::from_servers(&[server().ip()]);
    config.search.push(name("Local"));
    let mut r = Resolver::new(config.clone()).unwrap();
    assert_eq!(
        r.lookup(t(0), name("host.LOCAL."), rr::A),
        Err(Error::InvalidQuestion)
    );
    assert_eq!(
        r.search(t(0), "host.local", rr::A),
        Err(Error::InvalidQuestion)
    );
    for kind in [rr::CNAME, rr::A] {
        let key = r.search(t(0), "host", kind).unwrap();
        let mut q = send(&mut r, 0, kind).2;
        assert_eq!(q.questions[0].name, name("host"));
        q.answers.push(Record::new(
            name("host"),
            60,
            Data::Cname(name("device.local")),
        ));
        reply(&mut r, 0, q);
        let res = r.take(key).unwrap();
        if kind == rr::A {
            assert_eq!(res, Err(Error::InvalidQuestion));
        } else {
            assert_eq!(res.unwrap().records[0].ttl, 0);
        }
        assert_eq!(r.poll_at(t(0)), None);
    }
    config.allow_local = true;
    r.reset(config).unwrap();
    r.search(t(1), "host", rr::A).unwrap();
    assert_eq!(send(&mut r, 1, 2).2.questions[0].name, name("host.local"));
}
