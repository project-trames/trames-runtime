use std::net::Ipv6Addr;
use trames_tcpip_wire::{
    Error,
    dhcpv6::*,
    domain::SearchList,
    ndp::{Preference, RouteInformation},
};

#[test]
fn dns_lists_distinguish_padding_labels_and_invalid_suffixes() {
    let names = b"\x03LAB\x07example\0\x03a.b\0";
    let got: Vec<_> = SearchList::parse(names, false)
        .unwrap()
        .map(|n| n.to_string())
        .collect();
    assert_eq!(got, ["lab.example", "a\\046b"]);
    let mut padded = names.to_vec();
    padded.resize(24, 0);
    assert_eq!(SearchList::parse(&padded, true).unwrap().count(), 2);
    assert!(SearchList::parse(&padded, false).is_err());
    padded[22] = 1;
    assert!(SearchList::parse(&padded, true).is_err());
    for bad in [
        &b""[..],
        b"\0",
        b"\x01a\0\xc0\x00",
        b"\x01a",
        b"\x03ab",
        b"\x40",
    ] {
        assert!(SearchList::parse(bad, false).is_err());
    }
    let mut max = [
        vec![63; 64],
        vec![63; 64],
        vec![63; 64],
        vec![61; 62],
        vec![0],
    ]
    .concat();
    assert_eq!(
        SearchList::parse(&max, false)
            .unwrap()
            .next()
            .unwrap()
            .encoded()
            .len(),
        255
    );
    max[192] = 62;
    max.push(0);
    assert!(SearchList::parse(&max, false).is_err());
}

#[test]
fn rio_validates_reserved_and_length_and_normalizes_host_bits() {
    let mut buf = [24, 2, 47, 8, 0, 0, 0, 90, 32, 1, 13, 184, 0, 3, 4, 5];
    let route = RouteInformation::parse(&buf).unwrap();
    assert_eq!(route.prefix, "2001:db8:2::".parse::<Ipv6Addr>().unwrap());
    assert_eq!(route.preference, Preference::High);
    assert_eq!(route.lifetime_secs, 90);
    for n in 0..16 {
        assert!(RouteInformation::parse(&buf[..n]).is_err());
    }
    buf[3] = 0x10;
    assert!(RouteInformation::parse(&buf).is_err());
    buf[3] = 0x18;
    buf[2] = 65;
    assert!(RouteInformation::parse(&buf).is_err());
    buf[2] = 0;
    buf[1] = 1;
    let default = RouteInformation::parse(&buf[..8]).unwrap();
    assert_eq!(default.prefix, Ipv6Addr::UNSPECIFIED);
    assert_eq!(default.preference, Preference::Low);
}

#[test]
fn nested_dhcpv6_round_trip_rejects_truncation_and_duplicates() {
    let mut b = [0; 100];
    let mut n = emit_header(&mut b, REPLY, [1, 2, 3]).unwrap();
    n += write_option(&mut b[n..], IA_NA, |ia| {
        ia[..4].copy_from_slice(&42u32.to_be_bytes());
        let mut addr = [0; 24];
        addr[..16].copy_from_slice(&"2001:db8::2".parse::<Ipv6Addr>().unwrap().octets());
        addr[19] = 10;
        addr[23] = 20;
        Ok(12 + emit_option(&mut ia[12..], IA_ADDR, &addr)?)
    })
    .unwrap();
    for end in 0..n {
        if end != 4 {
            assert!(Message::parse(&b[..end]).is_err());
        }
    }
    let m = Message::parse(&b[..n]).unwrap();
    assert_eq!(m.transaction, [1, 2, 3]);
    let ia = Association::parse(m.options.unique(IA_NA).unwrap().unwrap()).unwrap();
    assert_eq!(ia.id, 42);
    let a = Address::parse(ia.options.unique(IA_ADDR).unwrap().unwrap()).unwrap();
    assert_eq!((a.preferred, a.valid), (10, 20));
    n += emit_option(&mut b[n..], IA_NA, &[]).unwrap();
    assert_eq!(
        Message::parse(&b[..n]).unwrap().options.unique(IA_NA),
        Err(Error::Invalid)
    );
    b[15] = 5;
    b[19] = 4;
    assert!(Association::parse(&b[8..48]).is_err());
    b[43] = 21;
    assert!(Address::parse(&b[24..48]).is_err());
    assert!(emit_option(&mut b[..6], CLIENT_ID, &[1; 3]).is_err());
    assert!(write_option(&mut b, CLIENT_ID, |_| Ok(usize::MAX)).is_err());
    assert!(Message::parse(&[12, 1, 2, 3]).is_err());
}
