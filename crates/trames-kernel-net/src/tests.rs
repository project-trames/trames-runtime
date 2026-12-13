// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

#[test]
fn address_fields_keep_guest_and_wire_byte_order() {
    let v4 = SocketAddr::from(([192, 0, 2, 11], 0x1234));
    let mut bytes = encode_address(v4);
    assert_eq!(
        bytes,
        [2, 0, 0x12, 0x34, 192, 0, 2, 11, 0, 0, 0, 0, 0, 0, 0, 0]
    );
    bytes[8..].fill(0xff);
    assert_eq!(decode_address(&bytes), Ok(v4));
    let v6 = SocketAddr::V6(SocketAddrV6::new(
        Ipv6Addr::LOCALHOST,
        0x1234,
        0x01020304,
        0x5678,
    ));
    let mut bytes = encode_address(v6);
    assert_eq!(&bytes[..8], &[10, 0, 0x12, 0x34, 1, 2, 3, 4]);
    assert_eq!(&bytes[23..], &[1, 0x78, 0x56, 0, 0]);
    bytes.extend([0xff; 4]);
    assert_eq!(decode_address(&bytes), Ok(v6));
}

#[test]
fn malformed_lengths_keep_existing_error_order() {
    for (family, length) in [(2, 16), (10, 28)] {
        let mut data = [0; 28];
        data[0] = family;
        for n in 0..length {
            assert_eq!(decode_address(&data[..n]), Err(NetError(22)));
        }
        assert!(decode_address(&data[..length]).is_ok());
    }
    assert_eq!(decode_address(&[1, 0]), Err(NetError(97)));
}

#[test]
fn linger_distinguishes_disabled_and_immediate_close() {
    for value in [
        None,
        Some(Duration::ZERO),
        Some(Duration::from_secs(u32::MAX.into())),
    ] {
        let bytes = linger_bytes(value);
        assert_eq!(parse_linger(&bytes), Ok(value));
        for n in 0..8 {
            assert_eq!(parse_linger(&bytes[..n]), Err(NetError(22)));
        }
    }
    assert_eq!(
        parse_linger(&[0xff, 0xff, 0xff, 0xff, 7, 0, 0, 0, 5]),
        Ok(Some(Duration::from_secs(7)))
    );
}

#[test]
fn reservation_charges_only_its_original_namespace_until_drop() {
    let left = Arc::new(Quota::<1>::default());
    let right = Arc::new(Quota::<1>::with_limit(2));
    let held = left.reserve().unwrap();
    assert!(matches!(left.reserve(), Err(NetError(24))));
    let other = [right.reserve().unwrap(), right.reserve().unwrap()];
    assert_eq!(right.live(), 2);
    drop(held);
    assert_eq!(left.live(), 0);
    assert_eq!(right.live(), 2);
    drop(other);
    assert_eq!(right.live(), 0);
    assert!(Arc::new(Quota::<0>::default()).reserve().is_err());
}

#[test]
fn socket_timeout_keeps_disabled_immediate_and_invalid_values_distinct() {
    let timeval = |sec: i64, micros: i64| {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&sec.to_le_bytes());
        bytes[8..].copy_from_slice(&micros.to_le_bytes());
        bytes
    };
    for (seconds, micros) in [(0, 1), (1, 0), (i64::MAX, 999_999)] {
        let bytes = timeval(seconds, micros);
        let value = parse_timeout(bytes).unwrap();
        assert_eq!(timeout_bytes(value), bytes);
    }
    assert_eq!(parse_timeout([0; 16]), Ok(None));
    assert_eq!(parse_timeout(timeval(-1, 1)), Ok(Some(Duration::ZERO)));
    for micros in [-1, 1_000_000] {
        assert_eq!(parse_timeout(timeval(-1, micros)), Err(NetError(33)));
    }
    assert_eq!(
        socket_timestamp(1_234_567_890, true),
        timeval(1, 234_567_890)
    );
    assert_eq!(socket_timestamp(1_234_567_890, false), timeval(1, 234_567));
}

#[test]
fn short_address_clears_padding_when_reusing_storage() {
    let mut storage = [0xff; 28];
    let addr = SocketAddr::from(([192, 0, 2, 21], 17));
    assert_eq!(
        address_bytes(addr, &mut storage),
        &[2, 0, 0, 17, 192, 0, 2, 21, 0, 0, 0, 0, 0, 0, 0, 0]
    );
    assert_eq!(&storage[16..], &[0xff; 12]);
}
