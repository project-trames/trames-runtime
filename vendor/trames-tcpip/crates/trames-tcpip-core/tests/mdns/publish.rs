use super::*;

#[test]
fn literal_dns_sd_labels_binary_attributes_and_publication_limits() {
    let p = publication();
    let s = &p.services[0];
    assert_eq!(s.instance, instance());
    assert_eq!(s.attribute("Flag"), Some(None));
    assert_eq!(s.attribute("PATH"), Some(Some(&b"/"[..])));
    assert_eq!(s.attribute("value"), Some(Some(&b""[..])));
    assert_eq!(s.attribute("icon"), Some(Some(&b"\0\xff"[..])));
    assert_eq!(s.attribute("absent"), None);
    for n in [
        "_tcp.local",
        "_http._sctp.local",
        "http._tcp.local",
        "_p._tcp.example",
        "_-x._udp.local",
        "_1._tcp.local",
    ] {
        assert_eq!(
            Service::new("name", name(n), 42),
            Err(Error::InvalidName),
            "{n}"
        );
    }
    for label in ["", "hello\n", &"a".repeat(64)] {
        assert_eq!(Service::new(label, kind(), 42), Err(Error::InvalidName));
    }
    let mut e = endpoint(Families::V4);
    let mut ad = p.clone();
    ad.services[0].txt = vec![vec![0; 256]];
    assert_eq!(e.publish(t(0), ad), Err(Error::InvalidRecord));
    let mut ad = p.clone();
    ad.services[0].txt = vec![vec![0; 255]; 6];
    assert_eq!(e.publish(t(0), ad), Err(Error::TooLarge));
    let mut ad = p.clone();
    ad.services.push(s.clone());
    assert_eq!(e.publish(t(0), ad), Err(Error::InvalidName));
    assert_eq!(e.status(), &Status::Idle);
    e.publish(t(0), p.clone()).unwrap();
    assert_eq!(e.publish(t(0), p), Err(Error::Busy));
    e.withdraw(t(0));
    assert_eq!(e.poll_at(), None);
}

#[test]
fn dual_probing_announcements_and_goodbye_commit_only_after_both_sends() {
    let mut p = endpoint(Families::Dual);
    p.publish(t(0), publication()).unwrap();
    let mut expected = p.poll_at().unwrap();
    assert!(expected <= t(250));
    for i in 0..6 {
        assert_eq!(p.poll_at(), Some(expected));
        let (v4, q) = send(&mut p, expected);
        assert_eq!(v4, SocketAddr::new(V4_GROUP, PORT));
        assert!(!p.dispatch(expected, |dst, body| {
            assert_eq!(dst.ip(), V6_GROUP);
            assert_eq!(Message::parse(body).unwrap(), q);
            false
        }));
        assert_eq!(p.poll_at(), Some(expected));
        let accepted = expected + Duration::from_millis(5);
        let (v6, retry) = send(&mut p, accepted);
        assert_eq!(v6.ip(), V6_GROUP);
        assert_eq!(retry, q);
        if i < 3 {
            assert_eq!(q.flags, 0);
            assert_eq!(q.questions.len(), 2);
            assert!(
                q.questions
                    .iter()
                    .all(|q| q.kind == rr::ANY && q.class == IN | HIGH_BIT)
            );
            assert_eq!(q.authorities.len(), 4);
            assert!(q.authorities.iter().all(|r| r.class == IN));
            assert_eq!(p.status(), &Status::Probing);
            expected = accepted + Duration::from_millis(250);
        } else {
            assert_eq!(q.flags, QR | AA);
            assert_eq!(q.answers.len(), 8);
            assert!(q.answers.iter().all(|r| (r.ttl == 0) == (i == 5)));
            assert_eq!(q.answers.iter().filter(|r| r.class == IN).count(), 2);
            expected = accepted + Duration::from_secs(1);
            if i == 4 {
                assert_eq!(p.poll_at(), None);
                p.withdraw(expected);
                assert_eq!(p.status(), &Status::Withdrawing);
            }
        }
    }
    assert_eq!(p.status(), &Status::Idle);
    assert_eq!(p.poll_at(), None);
}

#[test]
fn legacy_qu_shared_ptr_and_known_answer_suppression() {
    let mut p = published();
    let mut m = query(Question::new(kind(), rr::PTR));
    m.id = 1234;
    inject(&mut p, t(3000), 4199, &m);
    let (dst, a) = send(&mut p, t(3000));
    assert_eq!(dst, peer(4199));
    assert_eq!(a.id, 1234);
    assert_eq!(a.questions, m.questions);
    assert!(
        a.answers
            .iter()
            .chain(&a.additionals)
            .all(|r| r.class == IN && r.ttl <= 10)
    );
    assert_eq!(a.additionals.len(), 4);
    m.questions[0].class |= HIGH_BIT;
    inject(&mut p, t(3001), PORT, &m);
    let (dst, a) = send(&mut p, t(3001));
    assert_eq!(dst, peer(PORT));
    assert_eq!(a.id, 0);
    assert!(a.questions.is_empty());
    assert_eq!(a.answers[0].data, Data::Ptr(instance()));
    assert!(a.additionals.iter().all(|r| r.class == IN | HIGH_BIT));
    m.questions[0].class = IN;
    m.answers = a.answers.clone();
    m.answers[0].ttl = 2250;
    inject(&mut p, t(3002), PORT, &m);
    assert_eq!(p.poll_at(), None);
    m.answers[0].ttl = 2249;
    inject(&mut p, t(3002), PORT, &m);
    let (at, dst, a) = next(&mut p);
    assert!((t(3022)..=t(3122)).contains(&at));
    assert_eq!(dst.ip(), V4_GROUP);
    assert_eq!(a.answers.len(), 1);
    inject(&mut p, t(3200), PORT, &m);
    assert_eq!(p.poll_at(), None);
    m.flags = TC;
    inject(&mut p, t(4300), PORT, &m);
    assert!((t(4700)..=t(4800)).contains(&p.poll_at().unwrap()));
    let continuation = Message {
        answers: a.answers,
        ..Default::default()
    };
    inject(&mut p, t(4400), PORT, &continuation);
    assert_eq!(p.poll_at(), None);
}

#[test]
fn simultaneous_probes_use_wire_order_and_a_live_conflict_stops_publication() {
    let mut p = endpoint(Families::V4);
    p.publish(t(0), publication()).unwrap();
    let foreign = response(vec![Record::new(
        name("cat.local"),
        120,
        ip("192.0.2.8").into(),
    )]);
    inject(&mut p, t(0), PORT, &foreign);
    assert_eq!(p.status(), &Status::Probing);
    let (now, _, mut probe) = next(&mut p);
    probe.authorities.reverse();
    inject(&mut p, now, PORT, &probe);
    assert_eq!(p.poll_at(), Some(now + Duration::from_millis(250)));
    let v4 = probe
        .authorities
        .iter_mut()
        .find(|r| r.kind() == rr::A)
        .unwrap();
    v4.data = ip("192.0.2.9").into();
    inject(&mut p, now, PORT, &probe);
    assert_eq!(p.poll_at(), Some(now + Duration::from_secs(1)));
    let (now, _, _) = next(&mut p);
    inject(&mut p, now, PORT, &foreign);
    assert_eq!(p.status(), &Status::Conflict(name("cat.local")));
    assert_eq!(p.poll_at(), None);
    let mut renamed = publication();
    renamed.host = name("cat-2.local");
    p.publish(now, renamed).unwrap();
    assert_eq!(p.status(), &Status::Probing);
    let mut p = published();
    inject(&mut p, t(2900), PORT, &foreign);
    assert_eq!(p.status(), &Status::Probing);
    let (at, _, q) = next(&mut p);
    assert_eq!(q.flags, 0);
    inject(&mut p, at, PORT, &foreign);
    assert_eq!(p.status(), &Status::Conflict(name("cat.local")));
}
#[test]
fn nsec_is_scoped_to_unique_owners_and_suppresses_queries_for_missing_types() {
    let mut p = endpoint(Families::V4);
    let mut ad = publication();
    ad.addresses.truncate(1);
    p.publish(t(0), ad).unwrap();
    for _ in 0..5 {
        next(&mut p);
    }
    let q = Question::new(name("cat.local"), rr::AAAA);
    let msg = query(q.clone()).encode().unwrap();
    assert!(p.receive(t(3000), peer(PORT), V4_GROUP, 1, &msg));
    let (_, reply) = send(&mut p, t(3000));
    let Data::Nsec(nsec) = &reply.answers[0].data else {
        panic!("missing negative answer")
    };
    assert_eq!(nsec.next, q.name);
    assert!(nsec.contains(rr::A));
    assert!(!nsec.contains(rr::AAAA));
    assert!(!nsec.contains(rr::NSEC));
    inject(
        &mut p,
        t(3000),
        PORT,
        &query(Question::new(kind(), rr::AAAA)),
    );
    assert_eq!(p.poll_at(), None);
    let mut b = endpoint(Families::V4);
    b.query(t(3000), q.clone()).unwrap();
    inject(&mut b, t(3000), PORT, &reply);
    assert!(b.absent(t(3000), &q));
    assert!(b.records(t(3000), &q).is_empty());
    assert!(b.poll_at().unwrap() >= t(99000));
    let later = response(vec![Record::new(q.name.clone(), 20, ip("fd00::2").into())]);
    inject(&mut b, t(6000), PORT, &later);
    assert!(!b.absent(t(6000), &q));
    assert_eq!(b.records(t(6000), &q).len(), 1);
    assert!(!b.absent(t(26000), &q));
}
#[test]
fn stale_qu_refreshes_multicast_and_unicast_replies_require_recent_probe() {
    let mut p = published();
    let mut q = query(Question::new(name("cat.local"), rr::A));
    q.questions[0].class |= HIGH_BIT;
    inject(&mut p, t(40000), PORT, &q);
    let (dst, answer) = send(&mut p, t(40000));
    assert_eq!(dst.ip(), V4_GROUP);
    let mut b = endpoint(Families::V4);
    let bytes = answer.encode().unwrap();
    let dst = ip("192.0.2.3");
    assert!(!b.receive(t(0), peer(PORT), dst, 255, &bytes));
    let mut ad = publication();
    ad.addresses = vec![dst];
    b.publish(t(1), ad).unwrap();
    let (at, _, _) = next(&mut b);
    assert!(b.receive(at, peer(PORT), dst, 255, &bytes));
    assert_eq!(b.status(), &Status::Conflict(name("cat.local")));
}
