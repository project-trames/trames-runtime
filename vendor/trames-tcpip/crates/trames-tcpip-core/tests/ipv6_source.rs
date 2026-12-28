use std::net::{IpAddr, Ipv6Addr};
use trames_tcpip_core::{
    iface::{Interface, IpCidr, Ipv6Source, select_ipv6_source},
    time::Instant,
};

fn src(ip: &str) -> Ipv6Source {
    Ipv6Source::new(ip.parse().unwrap(), 64)
}

#[test]
fn rule_order_and_ties() {
    let choose = |dst: &str, s: &[Ipv6Source]| {
        select_ipv6_source(dst.parse().unwrap(), s.iter().copied(), true)
    };
    let mut local = src("fe80::10");
    let mut global = src("2001:db8:1::10");
    let mut other = src("2001:db8:3::10");
    let mut ula = src("fd00:1::10");
    assert_eq!(choose("::1", &[global, src("::"), src("ff02::1")]), None);
    local.deprecated = true;
    assert_eq!(choose("ff02::1", &[global, local]), Some(local.address));
    assert_eq!(choose("ff0e::1", &[local, global]), Some(global.address));
    global.deprecated = true;
    assert_eq!(
        choose("2001:db8:1::10", &[other, global]),
        Some(global.address)
    );
    assert_eq!(
        choose("2001:db8:1::9", &[global, other]),
        Some(other.address)
    );
    global.deprecated = false;
    assert_eq!(
        choose("2001:db8:2::1", &[global, other]),
        Some(other.address)
    );
    assert_eq!(choose("fd22:1::1", &[global, ula]), Some(ula.address));
    ula.temporary = true;
    assert_eq!(choose("2001:db8::9", &[ula, global]), Some(global.address));
    ula.advertised_by_next_hop = true;
    assert_eq!(choose("2001:db8::9", &[ula, global]), Some(ula.address));
    ula.deprecated = true;
    assert_eq!(choose("2001:db8::9", &[ula, global]), Some(global.address));
    other.temporary = true;
    assert_eq!(
        choose("2001:db8:1::9", &[global, other]),
        Some(other.address)
    );
    assert_eq!(
        select_ipv6_source("2001:db8:3::1".parse().unwrap(), [other, global], false),
        Some(global.address)
    );
    let near = src("2001:db8:1::99");
    assert_eq!(
        choose("2001:db8:1::98", &[global, near]),
        Some(global.address)
    );
    assert_eq!(
        choose("2001:db8:1::98", &[near, global]),
        Some(near.address)
    );
    let bad = Ipv6Source::new(Ipv6Addr::UNSPECIFIED, 128);
    assert_eq!(choose("fe80::1", &[bad, src("::1"), src("ff02::1")]), None);
}

#[test]
fn static_interfaces_get_scope_and_label_selection_without_autoconf() {
    let mut i = Interface::new(Default::default(), Instant::ZERO);
    i.update_ip_addrs(|a| {
        for s in ["fd00:1::10", "2001:db8:1::10", "fe80::10"] {
            a.push(IpCidr::new(s.parse().unwrap(), 64));
        }
    });
    for (dest, expected) in [
        ("fe80::123", "fe80::10"),
        ("ff02::123", "fe80::10"),
        ("fd00:55::2", "fd00:1::10"),
        ("2001:db8:2::55", "2001:db8:1::10"),
    ] {
        assert_eq!(
            i.context().source_for(dest.parse().unwrap()),
            Some(expected.parse::<IpAddr>().unwrap())
        );
    }
}
#[test]
fn native_linux_source_matrix() {
    for line in include_str!("ipv6-sources.tsv")
        .lines()
        .filter(|l| !l.starts_with('#'))
    {
        let mut fields = line.split_ascii_whitespace();
        let case = fields.next().unwrap();
        let dst = fields.next().unwrap().parse::<Ipv6Addr>().unwrap();
        let expected = fields.next().unwrap().parse::<Ipv6Addr>().unwrap();
        let sources = fields.map(|addr| Ipv6Source {
            deprecated: addr.starts_with('!'),
            ..src(addr.trim_start_matches('!'))
        });
        assert_eq!(
            select_ipv6_source(dst, sources, true),
            Some(expected),
            "{case}"
        );
    }
}
