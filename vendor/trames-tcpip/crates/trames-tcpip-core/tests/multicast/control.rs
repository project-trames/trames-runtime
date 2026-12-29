use super::*;
use Version::*;
use trames_tcpip_core::{
    multicast::{Mode, source_specific},
    wire::ndp::solicited_node,
};

#[test]
fn query_versions_units_and_compatibility() {
    for (v, code, ms) in [
        (IgmpV1, 0, 10000),
        (IgmpV2, 200, 20000),
        (IgmpV3, 0x91, 27200),
        (MldV1, 40000, 40000),
        (MldV2, 0x8001, 32776),
    ] {
        let q = query(v, None, &[], code, 12);
        let Message::Query(q) = wire::parse(&q).unwrap() else {
            panic!()
        };
        assert_eq!(q.version, v);
        assert_eq!(q.max_response, Duration::from_millis(ms));
        if v.modern() {
            assert!(q.suppress);
            assert_eq!(q.robustness, 4);
            assert_eq!(q.interval, Duration::from_secs(136));
        }
    }
    let mut h = Host::new(1);
    for v in [IgmpV2, MldV1] {
        let p = query(v, None, &[], 10, 0);
        let mut bad = p.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(h.ingest(NOW, &bad).is_err());
        assert!(h.version(v.ipv6()).modern());
        h.ingest(NOW, &p).unwrap();
        assert_eq!(h.version(v.ipv6()), v);
    }
    h.ingest(ms(100), &query(IgmpV1, None, &[], 0, 0)).unwrap();
    h.ingest(ms(200), &query(IgmpV2, None, &[], 10, 0)).unwrap();
    assert_eq!(h.version(false), IgmpV1);
    h.advance(ms(260000));
    assert_eq!(h.version(true), MldV2);
    h.advance(ms(260100));
    assert_eq!(h.version(false), IgmpV2);
    h.advance(ms(260200));
    assert_eq!(h.version(false), IgmpV3);
    assert_eq!(h.deadline(), None);
    h.set_compatibility(false, NOW);
    h.ingest(ms(280000), &query(IgmpV1, None, &[], 0, 0))
        .unwrap();
    assert_eq!(h.version(false), IgmpV3);
}

#[test]
fn source_union_and_filter_validation() {
    for (group, src1, src2, other, ssm, wrong) in [
        (
            "239.0.0.1",
            "192.0.2.1",
            "192.0.2.2",
            "192.0.2.3",
            "232.1.2.3",
            "::1",
        ),
        (
            "ff02::c",
            "fe80::1",
            "fe80::2",
            "fe80::3",
            "ff3e::1234",
            "127.0.0.1",
        ),
    ] {
        let [g, a, b, c, s, w] = [group, src1, src2, other, ssm, wrong].map(ip);
        assert!(source_specific(s));
        assert!(Filter::any().validate(s).is_err());
        assert!(Filter::include([a]).validate(s).is_ok());
        assert!(Filter::include([w]).validate(g).is_err());
        assert!(Filter::exclude([g]).validate(g).is_err());
        assert!(Filter::any().validate(a).is_err());
        let mut f = Filter::include([a]);
        f.merge(&Filter::include([b]));
        assert_eq!(f, Filter::include([a, b]));
        f.merge(&Filter::exclude([a, b, c]));
        assert_eq!(f, Filter::exclude([c]));
        f.merge(&Filter::exclude([b, c]));
        assert_eq!(f.mode, Mode::Exclude);
        assert!(f.accepts(b) && !f.accepts(c));
        f.merge(&Filter::include([c]));
        assert_eq!(f, Filter::any());
    }
}

#[test]
fn state_changes_survive_loss_and_merge_source_deltas() {
    for (v, g, a, b, c) in [
        (
            IgmpV3,
            ip("232.1.1.1"),
            ip("192.0.2.2"),
            ip("192.0.2.3"),
            ip("192.0.2.4"),
        ),
        (
            MldV2,
            ip("ff3e::1234"),
            ip("2001:db8::2"),
            ip("2001:db8::3"),
            ip("2001:db8::4"),
        ),
    ] {
        let mut h = Host::new(42);
        h.ingest(NOW, &query(v, None, &[], 5, 3)).unwrap();
        h.set_filter(NOW, g, Filter::include([a, b])).unwrap();
        expect(&mut h, NOW, Kind::Allow, g, &[a, b]);
        let again = h.deadline().unwrap();
        assert!(again > NOW && again <= ms(1000));
        expect(&mut h, again, Kind::Allow, g, &[a, b]);
        h.set_filter(again, g, Filter::include([a, c])).unwrap();
        expect(&mut h, again, Kind::Allow, g, &[a, c]);
        expect(&mut h, again, Kind::Block, g, &[b]);
        for _ in 0..2 {
            let at = h.deadline().unwrap();
            expect(&mut h, at, Kind::Allow, g, &[c]);
            expect(&mut h, at, Kind::Block, g, &[b]);
        }
        assert_eq!(h.deadline(), None);
        h.set_filter(ms(5000), g, Filter::default()).unwrap();
        assert!(!h.listening(g));
        expect(&mut h, ms(5000), Kind::Block, g, &[a, c]);
        h.restart(ms(6000), 18);
        assert_eq!(h.deadline(), None);
    }
}

#[test]
fn source_queries_are_merged_and_never_postpone_an_earlier_answer() {
    for (v, g, a, b, c) in [
        (
            IgmpV3,
            ip("239.1.1.1"),
            ip("192.0.2.2"),
            ip("192.0.2.3"),
            ip("192.0.2.4"),
        ),
        (
            MldV2,
            ip("ff02::c"),
            ip("2001:db8::2"),
            ip("2001:db8::3"),
            ip("2001:db8::4"),
        ),
    ] {
        let mut h = Host::new(1);
        h.set_filter(NOW, g, Filter::exclude([a])).unwrap();
        for at in [NOW, ms(1000)] {
            expect(&mut h, at, Kind::ToExclude, g, &[a]);
        }
        h.ingest(ms(1500), &query(v, Some(g), &[a, b], 5, 2))
            .unwrap();
        let deadline = h.deadline().unwrap();
        h.ingest(ms(1500), &query(v, Some(g), &[a, c], 120, 2))
            .unwrap();
        let at = h.deadline().unwrap();
        assert!(at <= deadline && at <= ms(2000));
        expect(&mut h, at, Kind::IsInclude, g, &[b, c]);
        h.ingest(ms(2100), &query(v, Some(g), &[a], 0, 2)).unwrap();
        assert_eq!(
            h.dispatch(ms(2100), 1500, 1500, |_| panic!()),
            Dispatch::Skipped
        );
        assert_eq!(h.deadline(), None);
        h.ingest(ms(3000), &query(v, Some(g), &[b], 5, 2)).unwrap();
        h.ingest(ms(3000), &query(v, None, &[], 0, 2)).unwrap();
        expect(&mut h, ms(3000), Kind::IsExclude, g, &[a]);
        assert_eq!(h.deadline(), None);
        assert!(h.ingest(ms(3100), &query(v, None, &[b], 0, 2)).is_err());
        assert!(h.ingest(ms(3100), &query(v, Some(g), &[g], 0, 2)).is_err());
        assert_eq!(h.deadline(), None);
    }
}

#[test]
fn legacy_suppression_last_reporter_and_return_to_modern() {
    for (v, g, src) in [
        (IgmpV1, ip("239.1.1.1"), ip("192.0.2.1")),
        (IgmpV2, ip("239.1.1.1"), ip("192.0.2.1")),
        (MldV1, ip("ff02::fb"), ip("fe80::1")),
    ] {
        let mut h = Host::new(34);
        let q = query(v, None, &[], if v == IgmpV1 { 0 } else { 10 }, 0);
        h.ingest(NOW, &q).unwrap();
        h.set_filter(NOW, g, Filter::any()).unwrap();
        assert!(
            matches!(wire::parse(&take(&mut h,NOW,1500)),Ok(Message::Legacy{version,group,leave:false}) if version==v&&group==g)
        );
        h.ingest(ms(10), &wire::legacy(src, g, v, false).unwrap())
            .unwrap();
        h.set_filter(ms(12), g, Filter::default()).unwrap();
        assert_eq!(h.deadline(), Some(ms(260000)));
        h.set_filter(ms(20), g, Filter::any()).unwrap();
        take(&mut h, ms(20), 1500);
        h.set_filter(ms(30), g, Filter::default()).unwrap();
        if v != IgmpV1 {
            assert!(
                matches!(wire::parse(&take(&mut h,ms(30),1500)),Ok(Message::Legacy{version,group,leave:true}) if version==v&&group==g)
            );
        }
        assert_eq!(h.deadline(), Some(ms(260000)));
        h.set_filter(ms(50), g, Filter::any()).unwrap();
        h.advance(ms(260000));
        expect(&mut h, ms(260000), Kind::ToExclude, g, &[]);
    }
}

#[test]
fn split_include_retry_and_truncated_exclude() {
    let g = ip("ff02::c");
    let sources: Vec<_> = (1..=8)
        .map(|n| IpAddr::V6(Ipv6Addr::from_bits(0x20010db8 << 96 | n)))
        .collect();
    let mut h = Host::new(10);
    h.set_filter(NOW, g, Filter::include(sources.clone()))
        .unwrap();
    assert_eq!(h.dispatch(NOW, 1500, 80, |_| panic!()), Dispatch::SmallMtu);
    let mut heard = Vec::new();
    for part in sources.chunks(3) {
        let mut refused = Vec::new();
        assert_eq!(
            h.dispatch(NOW, 1500, 124, |p| {
                refused = p;
                false
            }),
            Dispatch::Blocked
        );
        let accepted = take(&mut h, NOW, 124);
        assert_eq!(refused, accepted);
        let (k, group, s) = record(&accepted);
        assert_eq!(k, Kind::Allow as u8);
        assert_eq!(group, g);
        assert_eq!(s, part);
        heard.extend(s);
    }
    assert_eq!(heard, sources);
    assert!(h.deadline().unwrap() > NOW);
    h.set_filter(ms(1), g, Filter::exclude(sources.clone()))
        .unwrap();
    assert_eq!(
        record(&take(&mut h, ms(1), 124)),
        (Kind::ToExclude as u8, g, sources[..3].to_vec())
    );
    assert!(h.deadline().unwrap() > ms(1));
    assert!(!h.accepts(g, sources[7]));
}

#[test]
fn tentative_addresses_share_a_group_until_the_last_owner_leaves() {
    let a: Ipv6Addr = "fe80::ab:cafe".parse().unwrap();
    let b: Ipv6Addr = "2001:db8::ab:cafe".parse().unwrap();
    let node = IpAddr::V6(solicited_node(a));
    let mut h = Host::new(80);
    h.configure_with_tentative(NOW, [], [a, b]);
    let first = take(&mut h, NOW, 1500);
    assert_eq!(record(&first).1, node);
    assert!(
        IpPacket::parse(&first)
            .unwrap()
            .header
            .source
            .is_unspecified()
    );
    h.configure(ms(2), [a.into(), b.into()]);
    assert_eq!(
        IpPacket::parse(&take(&mut h, ms(2), 1500))
            .unwrap()
            .header
            .source,
        IpAddr::V6(a)
    );
    h.configure(ms(3), [b.into()]);
    assert!(h.listening(node));
    h.set_filter(ms(4), node, Filter::any()).unwrap();
    h.configure(ms(5), []);
    assert!(h.listening(node));
    h.set_filter(ms(6), node, Filter::default()).unwrap();
    expect(&mut h, ms(6), Kind::ToInclude, node, &[]);
    assert!(!h.listening(node));
    for permanent in [wire::ALL_NODES, wire::ALL_HOSTS, ip("ff01::1")] {
        assert!(h.listening(permanent));
        h.set_filter(ms(7), permanent, Filter::any()).unwrap();
    }
    h.restart(ms(8), 109);
    assert_eq!(h.deadline(), None);
}
#[test]
fn local_address_change_preserves_pending_source_withdrawal() {
    let mut h = Host::new(1);
    let g = ip("232.1.2.3");
    let a = ip("192.0.2.1");
    let b = ip("192.0.2.2");
    h.configure(NOW, [ip("192.0.2.10")]);
    h.set_filter(NOW, g, Filter::include([a, b])).unwrap();
    take(&mut h, NOW, 1500);
    take(&mut h, ms(1000), 1500);
    h.set_filter(ms(1100), g, Filter::include([a])).unwrap();
    expect(&mut h, ms(1100), Kind::Block, g, &[b]);
    h.configure(ms(1101), [ip("192.0.2.11")]);
    expect(&mut h, ms(1101), Kind::Allow, g, &[a]);
    expect(&mut h, ms(1101), Kind::Block, g, &[b]);
}
#[test]
fn embedding_can_match_linux_any_source_joins_in_ssm_ranges() {
    use trames_tcpip_core::multicast::SsmPolicy;
    for g in [ip("232.1.2.3"), ip("ff32::123")] {
        assert!(Host::new(5).set_filter(NOW, g, Filter::any()).is_err());
        let mut host = Host::with_ssm_policy(5, SsmPolicy::AllowAnySource);
        host.replace_filters(NOW, [(g, Filter::any())].into())
            .unwrap();
        expect(&mut host, NOW, Kind::ToExclude, g, &[]);
        host.restart(ms(100), 7);
        assert!(host.set_filter(ms(100), g, Filter::any()).is_ok());
        assert!(host.set_filter(ms(100), g, Filter::exclude([g])).is_err());
    }
}
