use super::*;
use routers::{addr, advertisement, pio};
use std::sync::atomic::{AtomicU32, Ordering};
use trames_tcpip_core::{
    ethernet::autoconf::{Dhcpv6Config, Dhcpv6Mode, Dhcpv6State::*, Ipv6Options},
    wire::{dhcpv6 as d, transport},
};

const ID: u32 = 0x8675309;
const DUID: &[u8] = &[0, 3, 0, 1, 2, 0, 0, 0, 0, 2];
const FIRST: &[u8] = &[0, 3, 0, 1, 2, 0, 0, 0, 0, 1];
const SECOND: &[u8] = &[0, 3, 0, 1, 2, 0, 0, 0, 0, 5];
const HOST: &str = "2001:db8:8::cafe";
const EXTRA: &str = "2001:db8:9::1234";
const DNS: &str = "2001:db8:8::53";

fn xid() -> [u8; 3] {
    static ID: AtomicU32 = AtomicU32::new(3);
    ID.fetch_add(1, Ordering::Relaxed).to_le_bytes()[..3]
        .try_into()
        .unwrap()
}

fn setup(mode: Dhcpv6Mode, limit: usize) -> (Client, Interface) {
    let config = Dhcpv6Config {
        mode,
        duid: DUID.to_vec(),
        iaid: ID,
        transaction_id: xid,
    };
    let mut c = Client::with_ipv6(
        Port::new(MAC, 1500, limit).unwrap(),
        Settings {
            dhcp_v4: false,
            interface_id: Some(2u64.to_be_bytes()),
            seed: 17,
        },
        Ipv6Options {
            dhcp: Some(config),
            temporary: None,
        },
    )
    .unwrap();
    let mut i = Interface::new(Default::default(), ms(0));
    c.advance(ms(1000), &mut i);
    assert_eq!(ip(&c.complete().unwrap()).payload[0], 135);
    c.advance(ms(2000), &mut i);
    assert_eq!(ip(&c.complete().unwrap()).payload[0], 133);
    (c, i)
}
fn message(frame: &[u8], kind: u8) -> d::Message<'_> {
    let p = ip(frame);
    assert_eq!(p.header.source, addr("fe80::2"));
    assert_eq!(p.header.destination, d::ALL_SERVERS);
    assert!(transport::valid_checksum(
        p.header.source,
        p.header.destination,
        UDP,
        p.payload
    ));
    let u = Udp::parse(p.payload).unwrap();
    assert_eq!((u.src_port, u.dst_port), (546, 547));
    let m = d::Message::parse(u.payload).unwrap();
    assert_eq!(m.kind, kind);
    assert_eq!(m.options.unique(d::CLIENT_ID).unwrap(), Some(DUID));
    m
}
fn next(c: &mut Client, i: &mut Interface, kind: u8) -> Vec<u8> {
    for _ in 0..12 {
        if let Some(f) = c.complete() {
            if ip(&f).header.protocol == UDP {
                message(&f, kind);
                return f;
            }
        } else {
            c.advance(c.poll_at().unwrap(), i);
        }
    }
    panic!("missing DHCPv6 {kind}");
}
fn option(b: &mut Vec<u8>, code: u16, value: &[u8]) {
    let n = b.len();
    b.resize(n + 4 + value.len(), 0);
    d::emit_option(&mut b[n..], code, value).unwrap();
}
fn ia(id: u32, t1: u32, t2: u32, entries: &[(&str, u32, u32)]) -> Vec<u8> {
    let mut b: Vec<_> = [id, t1, t2]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect();
    for &(ip, preferred, valid) in entries {
        let mut a = addr(ip).octets().to_vec();
        a.extend(preferred.to_be_bytes());
        a.extend(valid.to_be_bytes());
        option(&mut b, d::IA_ADDR, &a);
    }
    b
}
fn response(kind: u8, tx: [u8; 3], server: &[u8], opts: &[(u16, &[u8])]) -> Vec<u8> {
    let mut b = vec![kind];
    b.extend(tx);
    option(&mut b, d::CLIENT_ID, DUID);
    option(&mut b, d::SERVER_ID, server);
    for &(code, data) in opts {
        option(&mut b, code, data);
    }
    let h = IpHeader::new(addr("fe80::1").into(), addr("fe80::2").into(), UDP);
    let mut f = vec![0; 48 + b.len()];
    let n = Udp {
        src_port: 547,
        dst_port: 546,
        payload: &b,
    }
    .emit(h.source, h.destination, &mut f[40..])
    .unwrap();
    h.emit(&mut f, n).unwrap();
    frame(0x86dd, MAC, &f)
}
fn requested(m: d::Message<'_>) -> Vec<Ipv6Addr> {
    let value = d::Association::parse(m.options.unique(d::IA_NA).unwrap().unwrap()).unwrap();
    assert_eq!((value.id, value.t1, value.t2), (ID, 0, 0));
    value
        .options
        .filter(|(code, _)| *code == d::IA_ADDR)
        .map(|(_, a)| d::Address::parse(a).unwrap().address)
        .collect()
}

fn request(c: &mut Client, i: &mut Interface) -> [u8; 3] {
    let sol = next(c, i, d::SOLICIT);
    let msg = message(&sol, d::SOLICIT);
    assert!(requested(msg).is_empty());
    assert_eq!(msg.options.unique(d::SERVER_ID).unwrap(), None);
    let offer = ia(ID, 8, 15, &[(HOST, 18, 20)]);
    let packet = response(
        d::ADVERTISE,
        msg.transaction,
        FIRST,
        &[(d::IA_NA, &offer), (d::PREFERENCE, &[255])],
    );
    c.ingest(&packet, Default::default()).unwrap();
    let req = next(c, i, d::REQUEST);
    let r = message(&req, d::REQUEST);
    assert_ne!(r.transaction, msg.transaction);
    assert_eq!(r.options.unique(d::SERVER_ID).unwrap(), Some(FIRST));
    assert_eq!(requested(r), [addr(HOST)]);
    r.transaction
}
fn bind(c: &mut Client, i: &mut Interface, entries: &[(&str, u32, u32)]) {
    let tx = request(c, i);
    c.advance(ms(3000), i);
    let assignment = ia(ID, 8, 15, entries);
    let reply = response(
        d::REPLY,
        tx,
        FIRST,
        &[
            (d::IA_NA, &assignment),
            (d::DNS_SERVERS, &addr(DNS).octets()),
            (d::DOMAIN_LIST, b"\x03dev\x07example\0"),
        ],
    );
    c.ingest(&reply, Default::default()).unwrap();
    c.advance(ms(3000), i);
    assert_eq!(c.dhcpv6_state(), Some(Bound));
    assert_eq!(c.dhcpv6_leases().count(), 0);
    for (expected, _, _) in entries {
        let f = c.complete().unwrap();
        assert_eq!(Neighbor::parse(&ip(&f)).unwrap().target, addr(expected));
    }
}
#[test]
fn managed_and_slaac_coexist_renew_rebind_and_expire_independently() {
    let (mut c, mut i) = setup(Dhcpv6Mode::Auto, 16);
    assert_eq!(c.dhcpv6_state(), Some(Waiting));
    c.ingest(
        &advertisement("fe80::1", 0xc0, 120, &pio("2001:db8:1::", 200, 100)),
        Default::default(),
    )
    .unwrap();
    c.advance(ms(2000), &mut i);
    bind(&mut c, &mut i, &[(HOST, 18, 20)]);
    assert_eq!(c.search_domains(), ["dev.example"]);
    assert_eq!(c.dns_servers(), [IpAddr::V6(addr(DNS))]);
    c.advance(ms(4000), &mut i);
    let lease = c.dhcpv6_leases().next().unwrap();
    assert_eq!(lease.address, addr(HOST));
    assert_eq!(lease.renew_at, ms(11000));
    assert_eq!(lease.rebind_at, ms(18000));
    assert_eq!(lease.expires_at, ms(23000));
    assert_eq!(i.ip_addrs().len(), 3);
    assert_eq!(
        c.port().next_hop(addr(DNS).into()),
        Some(addr("fe80::1").into())
    );
    c.advance(lease.renew_at, &mut i);
    assert_eq!(c.dhcpv6_state(), Some(Renewing));
    let pkt = next(&mut c, &mut i, d::RENEW);
    let renew = message(&pkt, d::RENEW);
    assert_eq!(renew.options.unique(d::SERVER_ID).unwrap(), Some(FIRST));
    assert_eq!(requested(renew), [addr(HOST)]);
    let extended = ia(ID, 0, 0, &[(HOST, 60, 100)]);
    let wrong = response(
        d::REPLY,
        renew.transaction,
        SECOND,
        &[(d::IA_NA, &extended)],
    );
    c.ingest(&wrong, Default::default()).unwrap();
    assert_eq!(c.dhcpv6_state(), Some(Renewing));
    c.advance(lease.rebind_at, &mut i);
    assert_eq!(c.dhcpv6_state(), Some(Rebinding));
    let pkt = next(&mut c, &mut i, d::REBIND);
    let rebind = message(&pkt, d::REBIND);
    assert_ne!(renew.transaction, rebind.transaction);
    assert_eq!(rebind.options.unique(d::SERVER_ID).unwrap(), None);
    let answer = response(
        d::REPLY,
        rebind.transaction,
        SECOND,
        &[(d::IA_NA, &extended)],
    );
    c.ingest(&answer, Default::default()).unwrap();
    c.advance(ms(18000), &mut i);
    assert_eq!(c.dhcpv6_state(), Some(Bound));
    let next_lease = c.dhcpv6_leases().next().unwrap();
    assert_eq!(next_lease.renew_at, ms(48000));
    assert_eq!(next_lease.rebind_at, ms(66000));
    assert_eq!(next_lease.expires_at, ms(118000));
    assert!(c.search_domains().is_empty() && c.dns_servers().is_empty());
    assert!(c.front().is_none());
    c.advance(next_lease.expires_at, &mut i);
    assert_eq!(c.dhcpv6_state(), Some(Soliciting));
    assert!(c.dhcpv6_leases().next().is_none());
    assert_eq!(i.ip_addrs().len(), 2);
    assert_eq!(c.port().config().gateway_v6, Some(addr("fe80::1")));
}

#[test]
fn decline_one_duplicate_preserves_the_other_binding_and_restarts_cleanly() {
    let (mut c, mut i) = setup(Dhcpv6Mode::Stateful, 8);
    bind(&mut c, &mut i, &[(HOST, 18, 20), (EXTRA, 19, 22)]);
    let target = addr(HOST);
    let mut body = [0; 32];
    let n = Neighbor {
        target,
        mac: Some(SERVER),
        advertisement: Some(Flags::default()),
    }
    .emit(target, addr("ff02::1"), &mut body)
    .unwrap();
    c.ingest(
        &v6_frame(target, addr("ff02::1"), &body[..n]),
        Default::default(),
    )
    .unwrap();
    c.advance(ms(3000), &mut i);
    assert_eq!(c.conflicts(), 1);
    let pkt = next(&mut c, &mut i, d::DECLINE);
    let decline = message(&pkt, d::DECLINE);
    assert_eq!(requested(decline), [target]);
    assert_eq!(decline.options.unique(d::SERVER_ID).unwrap(), Some(FIRST));
    c.ingest(
        &response(d::REPLY, decline.transaction, FIRST, &[]),
        Default::default(),
    )
    .unwrap();
    c.advance(ms(4000), &mut i);
    assert_eq!(c.dhcpv6_state(), Some(Bound));
    assert_eq!(c.dhcpv6_leases().next().unwrap().address, addr(EXTRA));
    assert_eq!(i.ip_addrs().len(), 2);
    assert_eq!(c.port().config().gateway_v6, None);
    assert_eq!(c.port().next_hop(addr("2001:db8:9::1").into()), None);
    c.restart(ms(4001), &mut i, 11);
    assert_eq!(c.dhcpv6_state(), Some(Waiting));
    assert_eq!(c.dhcpv6_leases().count(), 0);
    assert!(i.ip_addrs().is_empty() && c.dns_servers().is_empty());
}

#[test]
fn information_refresh_uses_minimum_then_managed_ra_upgrades_the_link() {
    let (mut c, mut i) = setup(Dhcpv6Mode::Auto, 8);
    c.ingest(
        &advertisement("fe80::1", 0x40, 3600, &[]),
        Default::default(),
    )
    .unwrap();
    c.advance(ms(2000), &mut i);
    let pkt = next(&mut c, &mut i, d::INFORMATION_REQUEST);
    let info = message(&pkt, d::INFORMATION_REQUEST);
    assert_eq!(info.options.unique(d::IA_NA).unwrap(), None);
    c.advance(ms(3000), &mut i);
    let r = response(
        d::REPLY,
        info.transaction,
        FIRST,
        &[
            (d::DNS_SERVERS, &addr(DNS).octets()),
            (d::DOMAIN_LIST, b"\x03dev\0"),
            (d::REFRESH_TIME, &1u32.to_be_bytes()),
        ],
    );
    c.ingest(&r, Default::default()).unwrap();
    c.advance(ms(3000), &mut i);
    assert_eq!(c.dhcpv6_state(), Some(Configured));
    assert_eq!(c.search_domains(), ["dev"]);
    assert_eq!(c.poll_at(), Some(ms(603_000)));
    assert_eq!(i.ip_addrs().len(), 1);
    let pkt = next(&mut c, &mut i, d::INFORMATION_REQUEST);
    let info2 = message(&pkt, d::INFORMATION_REQUEST);
    assert_ne!(info2.transaction, info.transaction);
    c.ingest(
        &response(d::REPLY, info2.transaction, SECOND, &[]),
        Default::default(),
    )
    .unwrap();
    c.advance(ms(604_000), &mut i);
    assert!(c.dns_servers().is_empty() && c.search_domains().is_empty());
    c.ingest(
        &advertisement("fe80::1", 0x80, 3600, &[]),
        Default::default(),
    )
    .unwrap();
    c.advance(ms(604_000), &mut i);
    assert_eq!(c.dhcpv6_state(), Some(Soliciting));
}

#[test]
fn offers_are_collected_and_retries_keep_xid_while_stale_or_invalid_replies_do_nothing() {
    let (mut c, mut i) = setup(Dhcpv6Mode::Stateful, 8);
    let f = next(&mut c, &mut i, d::SOLICIT);
    let m = message(&f, d::SOLICIT);
    let ia1 = ia(ID, 8, 15, &[(HOST, 18, 20)]);
    let ia2 = ia(ID, 8, 15, &[(EXTRA, 18, 20)]);
    for (id, val, pref) in [(FIRST, &ia1, 1), (SECOND, &ia2, 50)] {
        c.ingest(
            &response(
                d::ADVERTISE,
                m.transaction,
                id,
                &[(d::IA_NA, val), (d::PREFERENCE, &[pref])],
            ),
            Default::default(),
        )
        .unwrap();
        c.advance(ms(3000), &mut i);
        assert_eq!(c.dhcpv6_state(), Some(Soliciting));
        assert!(c.front().is_none());
    }
    let f = next(&mut c, &mut i, d::REQUEST);
    let req = message(&f, d::REQUEST);
    assert_eq!(req.options.unique(d::SERVER_ID).unwrap(), Some(SECOND));
    assert_eq!(requested(req), [addr(EXTRA)]);
    let mut broken = response(d::REPLY, req.transaction, SECOND, &[(d::IA_NA, &ia2)]);
    broken[60] ^= 1;
    assert!(c.ingest(&broken, Default::default()).is_err());
    let invalid = ia(ID, 50, 3, &[(EXTRA, 18, 20)]);
    let wrong = ia(ID + 1, 8, 15, &[(HOST, 18, 20)]);
    for opts in [
        vec![(d::IA_NA, &invalid[..])],
        vec![(d::CLIENT_ID, DUID), (d::IA_NA, &ia2)],
        vec![(d::IA_NA, &ia2), (d::DOMAIN_LIST, b"\x01a\xc0\x03")],
    ] {
        assert!(
            c.ingest(
                &response(d::REPLY, req.transaction, SECOND, &opts),
                Default::default()
            )
            .is_err()
        );
    }
    for (tx, val) in [(req.transaction, wrong), (m.transaction, ia1)] {
        c.ingest(
            &response(d::REPLY, tx, SECOND, &[(d::IA_NA, &val)]),
            Default::default(),
        )
        .unwrap();
    }
    assert_eq!(c.dhcpv6_state(), Some(Requesting));
    let f = next(&mut c, &mut i, d::REQUEST);
    let retry = message(&f, d::REQUEST);
    assert_eq!(req.transaction, retry.transaction);
    assert_ne!(
        retry.options.unique(d::ELAPSED_TIME).unwrap(),
        Some(&[0, 0][..])
    );
    assert_eq!(i.ip_addrs().len(), 1);
}
#[test]
fn missing_binding_requests_again_and_zero_valid_lifetime_withdraws_immediately() {
    let (mut c, mut i) = setup(Dhcpv6Mode::Stateful, 8);
    bind(&mut c, &mut i, &[(HOST, 18, 20)]);
    c.advance(ms(4000), &mut i);
    c.advance(ms(11000), &mut i);
    let pkt = next(&mut c, &mut i, d::RENEW);
    let tx = message(&pkt, d::RENEW).transaction;
    let mut missing = ia(ID, 0, 0, &[]);
    option(&mut missing, d::STATUS_CODE, &[0, 3]);
    c.ingest(
        &response(d::REPLY, tx, FIRST, &[(d::IA_NA, &missing)]),
        Default::default(),
    )
    .unwrap();
    c.advance(ms(11000), &mut i);
    let pkt = next(&mut c, &mut i, d::REQUEST);
    let r = message(&pkt, d::REQUEST);
    assert_eq!(requested(r), [addr(HOST)]);
    assert_eq!(c.dhcpv6_leases().count(), 1);
    let remove = ia(ID, 0, 0, &[(HOST, 0, 0)]);
    c.ingest(
        &response(d::REPLY, r.transaction, FIRST, &[(d::IA_NA, &remove)]),
        Default::default(),
    )
    .unwrap();
    c.advance(ms(11000), &mut i);
    assert_eq!(c.dhcpv6_state(), Some(Soliciting));
    assert_eq!(i.ip_addrs().len(), 1);
    assert!(c.dns_servers().is_empty());
}

#[test]
fn full_device_does_not_spin_or_prevent_expiration() {
    let (mut c, mut i) = setup(Dhcpv6Mode::Stateful, 1);
    bind(&mut c, &mut i, &[(HOST, 18, 20)]);
    c.advance(ms(4000), &mut i);
    c.advance(ms(6000), &mut i);
    assert_eq!(ip(c.front().unwrap()).payload[0], 133);
    c.advance(ms(11000), &mut i);
    assert_eq!(c.dhcpv6_state(), Some(Renewing));
    assert_eq!(c.poll_at(), Some(ms(18000)));
    c.advance(ms(18000), &mut i);
    assert_eq!(c.dhcpv6_state(), Some(Rebinding));
    assert_eq!(c.poll_at(), Some(ms(21000)));
    c.advance(ms(21000), &mut i);
    assert_eq!(c.poll_at(), Some(ms(23000)));
    c.advance(ms(23000), &mut i);
    assert_eq!(c.dhcpv6_state(), Some(Soliciting));
    assert_eq!(c.poll_at(), None);
    assert_eq!(i.ip_addrs().len(), 1);
    assert!(c.dns_servers().is_empty());
    c.complete().unwrap();
    assert!(c.poll_at().unwrap() <= ms(24000));
}

#[test]
fn information_only_client_never_requests_an_address_even_after_managed_ra() {
    let (mut c, mut i) = setup(Dhcpv6Mode::Stateless, 8);
    c.ingest(
        &advertisement("fe80::1", 0x80, 3600, &[]),
        Default::default(),
    )
    .unwrap();
    let f = next(&mut c, &mut i, d::INFORMATION_REQUEST);
    let m = message(&f, d::INFORMATION_REQUEST);
    let inf = u32::MAX.to_be_bytes();
    let unsolicited = ia(ID, 0, 0, &[(HOST, 1000, 2000)]);
    c.ingest(
        &response(
            d::REPLY,
            m.transaction,
            SECOND,
            &[
                (d::REFRESH_TIME, &inf),
                (d::DNS_SERVERS, &addr(DNS).octets()),
                (d::IA_NA, &unsolicited),
            ],
        ),
        Default::default(),
    )
    .unwrap();
    c.advance(ms(3100), &mut i);
    assert_eq!(c.dhcpv6_state(), Some(Configured));
    assert_eq!(c.dhcpv6_leases().count(), 0);
    assert_eq!(c.dns_servers(), [IpAddr::V6(addr(DNS))]);
    assert_eq!(c.poll_at(), Some(ms(3602000)));
}
#[test]
fn blocked_renew_is_replaced_by_rebind_then_removed_on_expiration() {
    let (mut c, mut i) = setup(Dhcpv6Mode::Stateful, 1);
    c.ingest(
        &advertisement("fe80::1", 0x80, 3600, &[]),
        Default::default(),
    )
    .unwrap();
    c.advance(ms(2000), &mut i);
    bind(&mut c, &mut i, &[(HOST, 18, 20)]);
    c.advance(ms(4000), &mut i);
    c.advance(ms(11000), &mut i);
    let renew = message(c.front().unwrap(), d::RENEW).transaction;
    assert_eq!(c.poll_at(), Some(ms(18000)));
    c.advance(ms(18000), &mut i);
    let rebind = message(c.front().unwrap(), d::REBIND);
    assert_ne!(renew, rebind.transaction);
    assert_eq!(requested(rebind), [addr(HOST)]);
    c.advance(ms(23000), &mut i);
    assert_eq!(c.dhcpv6_state(), Some(Soliciting));
    assert!(c.dhcpv6_leases().next().is_none());
    let f = next(&mut c, &mut i, d::SOLICIT);
    assert!(requested(message(&f, d::SOLICIT)).is_empty());
}

#[test]
fn queued_solicit_does_not_retransmit_or_accept_an_early_response() {
    let (mut c, mut i) = setup(Dhcpv6Mode::Stateful, 8);
    c.ingest(
        &advertisement("fe80::1", 0x80, 3600, &[]),
        Default::default(),
    )
    .unwrap();
    c.advance(ms(3000), &mut i);
    let tx = message(c.front().unwrap(), d::SOLICIT).transaction;
    c.advance(ms(33000), &mut i);
    let adv = response(
        d::ADVERTISE,
        tx,
        FIRST,
        &[
            (d::IA_NA, &ia(ID, 8, 15, &[(HOST, 18, 20)])),
            (d::PREFERENCE, &[255]),
        ],
    );
    c.ingest(&adv, Default::default()).unwrap();
    c.advance(ms(33000), &mut i);
    assert_eq!(c.dhcpv6_state(), Some(Soliciting));
    assert_eq!(c.poll_at(), Some(ms(3602000)));
    c.complete().unwrap();
    assert!(c.front().is_none());
    assert!((ms(34001)..=ms(34100)).contains(&c.poll_at().unwrap()));
    c.ingest(&adv, Default::default()).unwrap();
    c.advance(ms(33000), &mut i);
    assert_eq!(c.dhcpv6_state(), Some(Requesting));
    assert_eq!(
        requested(message(&c.complete().unwrap(), d::REQUEST)),
        [addr(HOST)]
    );
}
#[test]
fn invalid_lease_lifetimes_do_not_block_other_addresses_in_the_association() {
    let (mut c, mut i) = setup(Dhcpv6Mode::Stateful, 8);
    let tx = request(&mut c, &mut i);
    let values = ia(ID, 8, 15, &[(HOST, 60, 30), (EXTRA, 18, 20)]);
    c.ingest(
        &response(d::REPLY, tx, FIRST, &[(d::IA_NA, &values)]),
        Default::default(),
    )
    .unwrap();
    c.advance(ms(3000), &mut i);
    assert_eq!(
        Neighbor::parse(&ip(&c.complete().unwrap())).unwrap().target,
        addr(EXTRA)
    );
    assert!(c.front().is_none());
    c.advance(ms(4000), &mut i);
    assert_eq!(
        c.dhcpv6_leases().map(|l| l.address).collect::<Vec<_>>(),
        [addr(EXTRA)]
    );
}

#[test]
fn conflicting_retry_limits_in_unsuccessful_offers_use_the_default() {
    for (second, capped) in [(60u32, true), (0, true), (61, false)] {
        let (mut c, mut i) = setup(Dhcpv6Mode::Stateful, 8);
        c.ingest(
            &advertisement("fe80::1", 0x80, 3600, &[]),
            Default::default(),
        )
        .unwrap();
        let first = next(&mut c, &mut i, d::SOLICIT);
        let tx = message(&first, d::SOLICIT).transaction;
        for (id, n) in [(FIRST, 60u32), (SECOND, second)] {
            let ad = response(
                d::ADVERTISE,
                tx,
                id,
                &[(d::STATUS_CODE, &[0, 2]), (d::SOL_MAX_RT, &n.to_be_bytes())],
            );
            c.ingest(&ad, Default::default()).unwrap();
        }
        for _ in 0..7 {
            let f = next(&mut c, &mut i, d::SOLICIT);
            assert_eq!(message(&f, d::SOLICIT).transaction, tx);
        }
        let deadline = c.poll_at().unwrap();
        let f = next(&mut c, &mut i, d::SOLICIT);
        assert_eq!(message(&f, d::SOLICIT).transaction, tx);
        let interval = (c.poll_at().unwrap() - deadline).as_secs();
        if capped {
            assert!((54..=66).contains(&interval));
        } else {
            assert!(interval > 100);
        }
    }
}
#[cfg(feature = "dns")]
#[test]
fn resolver_uses_dhcpv6_search_list_and_stops_using_expired_servers() {
    use trames_tcpip_core::dns::{Config, Error, Question, Resolver, rr};
    let (mut c, mut i) = setup(Dhcpv6Mode::Auto, 16);
    let mut r = Resolver::new(Config::from_client(&c)).unwrap();
    assert_eq!(r.search(ms(0), "printer", rr::AAAA), Err(Error::NoServers));
    c.ingest(
        &advertisement("fe80::1", 0xc0, 120, &pio("2001:db8:1::", 200, 100)),
        Default::default(),
    )
    .unwrap();
    c.advance(ms(2000), &mut i);
    bind(&mut c, &mut i, &[(HOST, 18, 20)]);
    r.reset(Config::from_client(&c)).unwrap();
    let k = r.search(ms(4000), "printer", rr::AAAA).unwrap();
    assert!(r.dispatch(ms(4000), 11, |x| {
        assert_eq!(x.server.ip(), IpAddr::V6(addr(DNS)));
        assert_eq!(x.server.port(), 53);
        let (q, end) = Question::single(x.body).unwrap();
        assert_eq!(q.name, "printer.dev.example".parse().unwrap());
        assert_eq!(end, x.body.len());
        true
    }));
    c.advance(ms(24000), &mut i);
    assert!(c.dns_servers().is_empty());
    r.reset(Config::from_client(&c)).unwrap();
    assert_eq!(r.take(k), Some(Err(Error::NetworkChanged)));
    assert_eq!(
        r.search(ms(24000), "printer", rr::AAAA),
        Err(Error::NoServers)
    );
    assert_eq!(r.poll_at(ms(24000)), None);
}
