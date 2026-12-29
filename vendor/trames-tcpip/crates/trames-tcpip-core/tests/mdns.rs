#![cfg(feature = "mdns")]
#[path = "mdns/browse.rs"]
mod browse;
#[path = "dns/link.rs"]
mod link;
#[path = "mdns/publish.rs"]
mod publish;
use std::net::{IpAddr, SocketAddr};
use trames_tcpip_core::{
    mdns::*,
    time::{Duration, Instant},
    wire::dns::{AA, HIGH_BIT, IN, Message, QR, TC},
};
fn t(ms: u64) -> Instant {
    Instant::from_millis(ms)
}
fn name(s: &str) -> Name {
    s.parse().unwrap()
}
fn kind() -> Name {
    name("_http._tcp.local.")
}
fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}
fn peer(port: u16) -> SocketAddr {
    SocketAddr::new(ip("192.0.2.2"), port)
}
fn instance() -> Name {
    kind().prepend("喵.1".as_bytes()).unwrap()
}
fn publication() -> Publication {
    let mut http = Service::new("喵.1", kind(), 8080).unwrap();
    http.txt = vec![
        b"path=/".to_vec(),
        b"flag".to_vec(),
        b"value=".to_vec(),
        b"icon=\0\xff".to_vec(),
    ];
    Publication {
        host: name("cat.local"),
        addresses: vec![ip("192.0.2.1"), ip("fd00::1")],
        services: vec![http],
    }
}
fn endpoint(families: Families) -> Endpoint {
    Endpoint::new(
        Config {
            families,
            ..Default::default()
        },
        8324,
    )
    .unwrap()
}
fn send(e: &mut Endpoint, at: Instant) -> (SocketAddr, Message) {
    let mut out = None;
    assert!(
        e.dispatch(at, |addr, bytes| {
            out = Some((addr, Message::parse(bytes).unwrap()));
            true
        }),
        "at {at:?} next {:?}",
        e.poll_at()
    );
    out.unwrap()
}
fn next(e: &mut Endpoint) -> (Instant, SocketAddr, Message) {
    let now = e.poll_at().unwrap();
    let (addr, m) = send(e, now);
    (now, addr, m)
}
fn inject(e: &mut Endpoint, at: Instant, port: u16, message: &Message) {
    assert!(e.receive(at, peer(port), V4_GROUP, 255, &message.encode().unwrap()));
}
fn response(answers: Vec<Record>) -> Message {
    Message {
        flags: QR | AA,
        answers,
        ..Default::default()
    }
}
fn query(q: Question) -> Message {
    Message {
        questions: vec![q],
        ..Default::default()
    }
}
fn published() -> Endpoint {
    let mut p = endpoint(Families::V4);
    p.publish(t(0), publication()).unwrap();
    for _ in 0..5 {
        next(&mut p);
    }
    assert_eq!(p.status(), &Status::Announced);
    assert_eq!(p.poll_at(), None);
    p
}

#[test]
fn actual_udp_memberships_deliver_service_and_withdraw_on_both_families() {
    use link::Side;
    use trames_tcpip_core::socket::udp;
    for family in [Families::V4, Families::V6, Families::Dual] {
        let (mut a, mut b) = (Side::new(1), Side::new(2));
        let mut p = endpoint(family);
        let mut client = endpoint(family);
        let ad = publication();
        p.publish(t(0), ad.clone()).unwrap();
        let browse = client.browse(t(0), kind()).unwrap();
        let x = a.set.add(p.socket());
        let y = b.set.add(client.socket());
        for ms in (0..4000).step_by(5) {
            let now = t(ms);
            if ms == 2300 {
                p.withdraw(now)
            }
            p.drive(now, a.set.get_mut::<udp::Socket>(x));
            client.drive(now, b.set.get_mut::<udp::Socket>(y));
            a.step(now, &mut b, false);
            b.step(now, &mut a, false);
            if ms == 2200 || ms == 3100 {
                let found = client.services(now, &kind());
                assert_eq!(found.len(), 1, "{family:?} t={ms}");
                assert_eq!(found[0].service, ad.services[0]);
                assert_eq!(found[0].host, ad.host);
                assert!(
                    ad.addresses
                        .iter()
                        .all(|addr| found[0].addresses.contains(addr))
                );
                assert_eq!(
                    client.records(now, &Question::new(enumeration(), rr::PTR))[0].data,
                    Data::Ptr(kind())
                );
                assert_eq!(
                    client.records(now, &Question::new(Name::reverse(ip("fd00::1")), rr::PTR))[0]
                        .data,
                    Data::Ptr(ad.host.clone())
                );
            }
        }
        assert_eq!(p.status(), &Status::Idle);
        assert!(client.services(t(4000), &kind()).is_empty());
        assert!(client.stop(t(4000), &browse));
        assert_eq!(client.poll_at(), None);
    }
}
