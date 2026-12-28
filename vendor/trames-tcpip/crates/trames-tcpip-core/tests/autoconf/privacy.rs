use super::*;
use routers::{addr, advertisement, pio};
use std::sync::atomic::{AtomicU32, Ordering};
use trames_tcpip_core::ethernet::autoconf::{Ipv6Options, TemporaryAddresses};

const ROUTER: &str = "fe80::1";
const PUBLIC: &str = "2001:db8:1::2";
fn next() -> Option<[u8; 8]> {
    static ID: AtomicU32 = AtomicU32::new(100);
    Some(u64::from(ID.fetch_add(1, Ordering::Relaxed)).to_be_bytes())
}
fn setup(random_iid: fn() -> Option<[u8; 8]>, prefer_temporary: bool) -> (Client, Interface) {
    let mut c = Client::with_ipv6(
        Port::new(MAC, 1500, 16).unwrap(),
        Settings {
            dhcp_v4: false,
            interface_id: Some(2u64.to_be_bytes()),
            seed: 17,
        },
        Ipv6Options {
            temporary: Some(TemporaryAddresses {
                random_iid,
                prefer_temporary,
            }),
            ..Default::default()
        },
    )
    .unwrap();
    let mut i = Interface::new(Default::default(), ms(0));
    c.advance(ms(1000), &mut i);
    c.complete().unwrap();
    c.advance(ms(2000), &mut i);
    c.complete().unwrap();
    (c, i)
}
fn announce(c: &mut Client, preferred: u32) {
    let msg = advertisement(ROUTER, 0, 0, &pio("2001:db8:1::", u32::MAX, preferred));
    c.ingest(&msg, Default::default()).unwrap();
}
fn source(i: &mut Interface) -> Ipv6Addr {
    match i
        .context()
        .source_for(addr("2001:db8:1::a").into())
        .unwrap()
    {
        IpAddr::V6(ip) => ip,
        _ => panic!(),
    }
}
fn ns(c: &mut Client) -> Ipv6Addr {
    Neighbor::parse(&ip(&c.complete().unwrap())).unwrap().target
}
#[test]
fn privacy_rotates_after_dad_but_old_addresses_expire_at_original_cap() {
    let (mut c, mut i) = setup(next, true);
    announce(&mut c, u32::MAX);
    c.advance(ms(2000), &mut i);
    assert_eq!(ns(&mut c), addr(PUBLIC));
    let first = ns(&mut c);
    assert!(!c.is_temporary(first));
    c.advance(ms(3000), &mut i);
    assert!(c.is_temporary(first));
    assert_eq!(source(&mut i), first);
    for t in [6000, 10000] {
        c.advance(ms(t), &mut i);
        assert_eq!(ip(&c.complete().unwrap()).payload[0], 133);
    }
    let rotation = c.poll_at().unwrap();
    assert!((ms(51_830_000)..ms(86_400_000)).contains(&rotation));
    announce(&mut c, u32::MAX);
    c.advance(ms(10000), &mut i);
    assert_eq!(c.poll_at(), Some(rotation));
    c.advance(rotation, &mut i);
    let second = ns(&mut c);
    assert_ne!(first, second);
    assert_eq!(source(&mut i), first);
    c.advance(c.poll_at().unwrap(), &mut i);
    assert_eq!(source(&mut i), second);
    assert!(c.is_temporary(first));
    assert!(c.is_temporary(second));
    announce(&mut c, u32::MAX);
    c.advance(ms(172_801_999), &mut i);
    assert!(c.is_temporary(first));
    c.advance(ms(172_802_000), &mut i);
    assert!(!c.is_temporary(first));
    c.restart(ms(172_803_000), &mut i, 66);
    assert!(!c.is_temporary(second));
    assert!(i.ip_addrs().is_empty());
}
#[test]
fn failed_temporary_dad_retries_are_bounded_and_stable_address_survives() {
    let (mut c, mut i) = setup(next, true);
    announce(&mut c, 600);
    c.advance(ms(2000), &mut i);
    assert_eq!(ns(&mut c), addr(PUBLIC));
    for _ in 0..3 {
        let ip = ns(&mut c);
        let mut body = [0; 32];
        let n = Neighbor {
            target: ip,
            mac: Some(SERVER),
            advertisement: Some(Flags::default()),
        }
        .emit(ip, addr("ff02::1"), &mut body)
        .unwrap();
        c.ingest(
            &v6_frame(ip, addr("ff02::1"), &body[..n]),
            Default::default(),
        )
        .unwrap();
        c.advance(ms(2000), &mut i);
    }
    assert_eq!(c.temporary_failures(), 1);
    assert_eq!(c.conflicts(), 3);
    announce(&mut c, 600);
    c.advance(ms(3000), &mut i);
    assert!(c.front().is_none());
    assert_eq!(source(&mut i), addr(PUBLIC));
    assert_eq!(i.ip_addrs().len(), 2);
    assert!(c.poll_at().unwrap() > ms(3000));
}
#[test]
fn temporary_policy_allows_stable_preference_and_no_weak_random_fallback() {
    for (gen_id, expected) in [
        (next as fn() -> Option<[u8; 8]>, 3usize),
        (|| None, 2),
        (|| Some([0; 8]), 2),
    ] {
        let (mut c, mut i) = setup(gen_id, false);
        announce(&mut c, 5);
        c.advance(ms(2000), &mut i);
        assert_eq!(ns(&mut c), addr(PUBLIC));
        assert!(c.front().is_none());
        assert_eq!(c.temporary_failures(), 0);
        announce(&mut c, 600);
        c.advance(ms(2000), &mut i);
        while c.complete().is_some() {}
        c.advance(ms(3000), &mut i);
        assert_eq!(source(&mut i), addr(PUBLIC));
        assert_eq!(i.ip_addrs().len(), expected);
        assert_eq!(c.temporary_failures(), 3 - expected);
        announce(&mut c, 0);
        c.advance(ms(3000), &mut i);
        assert!(c.front().is_none());
    }
}
