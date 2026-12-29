use super::*;
fn addr(v: &str, ttl: u32) -> Record {
    let mut r = Record::new(name("cat.local"), ttl, ip(v).into());
    r.class |= HIGH_BIT;
    r
}
fn q() -> Question {
    Question::new(name("cat.local"), rr::A)
}

#[test]
fn split_replies_trigger_only_relevant_followups_and_expire_independently() {
    let mut b = endpoint(Families::V4);
    let browse = b.browse(t(0), kind()).unwrap();
    assert_eq!(b.browse(t(0), kind()).unwrap(), browse);
    let (_, dst, m) = next(&mut b);
    assert_eq!(dst, SocketAddr::new(V4_GROUP, PORT));
    assert_eq!(m.questions, std::slice::from_ref(&browse));
    let ptr = Record::new(kind(), 120, Data::Ptr(instance()));
    let unrelated = Record::new(kind(), 120, Data::Ptr(name("other._ssh._tcp.local")));
    inject(
        &mut b,
        t(200),
        PORT,
        &response(vec![ptr.clone(), unrelated]),
    );
    assert!(b.services(t(200), &kind()).is_empty());
    let mut need = vec![];
    for _ in 0..2 {
        let (at, _, m) = next(&mut b);
        assert!(at < t(321));
        assert_eq!(m.questions[0].name, instance());
        need.push(m.questions[0].kind)
    }
    need.sort_unstable();
    assert_eq!(need, [rr::TXT, rr::SRV]);
    let srv = Record::new(
        instance(),
        20,
        Data::Srv {
            priority: 0,
            weight: 1,
            port: 80,
            target: name("cat.local"),
        },
    );
    let txt = Record::new(instance(), 5, Data::Txt(vec![b"key=a=b".to_vec()]));
    let forged = Record::new(
        name("other._ssh._tcp.local"),
        1,
        Data::Srv {
            priority: 0,
            weight: 1,
            port: 80,
            target: name("other.local"),
        },
    );
    inject(&mut b, t(400), PORT, &response(vec![txt, forged, srv]));
    assert!(b.services(t(400), &kind()).is_empty());
    let mut need = vec![];
    for _ in 0..2 {
        let (at, _, m) = next(&mut b);
        assert!(at < t(521));
        assert_eq!(m.questions[0].name, name("cat.local"));
        need.push(m.questions[0].kind)
    }
    need.sort_unstable();
    assert_eq!(need, [rr::A, rr::AAAA]);
    inject(
        &mut b,
        t(600),
        PORT,
        &response(vec![addr("192.0.2.3", 10), addr("fd00::3", 15)]),
    );
    let s = b.services(t(600), &kind()).pop().unwrap();
    assert_eq!(s.service.attribute("KEY"), Some(Some(&b"a=b"[..])));
    assert_eq!(s.addresses.len(), 2);
    assert_eq!(s.expires, t(5400));
    let (at, _, m) = next(&mut b);
    assert!(at >= t(1020) && at <= t(1120));
    assert_eq!(m.questions, std::slice::from_ref(&browse));
    assert!(m.answers.iter().any(|r| r.data == ptr.data && r.ttl == 119));
    assert!(b.services(t(5400), &kind())[0].service.txt.is_empty());
    assert_eq!(b.services(t(10600), &kind())[0].addresses, [ip("fd00::3")]);
    assert!(b.services(t(15600), &kind()).is_empty());
    assert!(b.stop(t(15600), &browse));
    assert!(!b.stop(t(15600), &browse));
    assert_eq!(b.poll_at(), None);
}

#[test]
fn grace_period_allows_multi_packet_rrsets_and_goodbye_rescue() {
    let mut b = endpoint(Families::V4);
    let one = addr("192.0.2.1", 12);
    let two = addr("192.0.2.2", 12);
    let three = addr("192.0.2.3", 12);
    for (ms, r) in [(0, one), (2500, two.clone()), (2800, three.clone())] {
        inject(&mut b, t(ms), PORT, &response(vec![r]));
    }
    assert_eq!(b.records(t(3499), &q()).len(), 3);
    assert_eq!(b.records(t(3500), &q()).len(), 2);
    inject(&mut b, t(3800), PORT, &response(vec![addr("192.0.2.2", 0)]));
    assert_eq!(b.records(t(4799), &q()).len(), 2);
    inject(&mut b, t(4799), PORT, &response(vec![two, three]));
    assert_eq!(b.records(t(5800), &q()).len(), 2);
    inject(
        &mut b,
        t(6000),
        PORT,
        &response(vec![addr("192.0.2.2", 0), addr("192.0.2.5", 0)]),
    );
    assert_eq!(b.records(t(7000), &q()).len(), 1);
    assert_eq!(b.records(t(7000), &q())[0].data, ip("192.0.2.3").into());
    b.advance(t(17000));
    assert!(b.records(t(17000), &q()).is_empty());
}
#[test]
fn continuous_query_refreshes_at_four_ttl_fractions_then_expires() {
    let mut b = endpoint(Families::V4);
    b.query(t(0), q()).unwrap();
    let (at, _, _) = next(&mut b);
    assert!((t(20)..=t(120)).contains(&at));
    inject(
        &mut b,
        t(200),
        PORT,
        &response(vec![addr("192.0.2.1", 100)]),
    );
    for begin in [80200, 85200, 90200, 95200] {
        let (at, _, m) = next(&mut b);
        assert!((t(begin)..=t(begin + 2000)).contains(&at), "{at:?}");
        assert_eq!(m.questions, [q()]);
        assert!(m.answers.is_empty())
    }
    assert_eq!(b.poll_at(), Some(t(100200)));
    b.advance(t(100200));
    assert!(b.records(t(100200), &q()).is_empty());
    let (_, _, m) = next(&mut b);
    assert_eq!(m.questions, [q()]);
}
#[test]
fn link_scope_invalid_datagrams_and_capacity_are_enforced() {
    let mut b = Endpoint::new(
        Config {
            families: Families::V4,
            cache_entries: 1,
            questions: 1,
            replies: 1,
        },
        5,
    )
    .unwrap();
    let data = response(vec![addr("192.0.2.1", 20)]).encode().unwrap();
    for (src, dst, hops) in [
        (peer(PORT), V4_GROUP, 254),
        (peer(9999), V4_GROUP, 255),
        (peer(PORT), V6_GROUP, 255),
        (peer(PORT), ip("224.0.0.1"), 255),
        (SocketAddr::new(V4_GROUP, PORT), V4_GROUP, 255),
        (SocketAddr::new(ip("fd00::1"), PORT), V6_GROUP, 255),
    ] {
        assert!(!b.receive(t(0), src, dst, hops, &data));
    }
    for i in 0..data.len() {
        assert!(!b.receive(t(0), peer(PORT), V4_GROUP, 255, &data[..i]));
    }
    assert!(b.records(t(0), &q()).is_empty());
    assert_eq!(
        b.query(t(0), Question::new(name("host.example"), rr::A)),
        Err(Error::InvalidName)
    );
    b.query(t(0), q()).unwrap();
    assert_eq!(b.browse(t(0), kind()), Err(Error::Full));
    inject(
        &mut b,
        t(1),
        PORT,
        &response(vec![addr("192.0.2.1", 10), addr("192.0.2.2", 30)]),
    );
    assert_eq!(b.records(t(1), &q()).len(), 1);
    assert_eq!(b.records(t(1), &q())[0].data, ip("192.0.2.2").into());
    assert!(b.stop(t(1), &q()));
    assert_eq!(b.poll_at(), None);
}
