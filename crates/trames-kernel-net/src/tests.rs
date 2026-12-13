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

#[test]
fn local_control_accounts_for_padding_before_install_and_never_drops_a_slot() {
    use alloc::{borrow::Cow, vec};
    for capacity in 0..=1160 {
        let mut scratch = [0xac; LOCAL_CONTROL_INLINE];
        let (out, lost) = local_control(
            &mut scratch,
            capacity,
            Some([1, 2, 3]),
            Some((35, [4, 5])),
            |slots| {
                assert_eq!(slots, capacity.saturating_sub(80) / 4);
                (
                    (0..slots.min(MAX_RIGHTS) as u32).collect(),
                    slots < MAX_RIGHTS,
                )
            },
        );
        let count = (capacity.saturating_sub(80) / 4).min(MAX_RIGHTS);
        assert_eq!(lost, count < MAX_RIGHTS);
        let len = if count > 0 {
            (80 + 4 * count).next_multiple_of(8).min(capacity)
        } else if capacity >= 48 {
            capacity.min(64)
        } else if capacity >= 16 {
            capacity.min(32)
        } else {
            0
        };
        assert_eq!(out.len(), len);
        assert_eq!(matches!(out, Cow::Borrowed(_)), len <= LOCAL_CONTROL_INLINE);
        if count > 0 {
            assert_eq!(&out[64..72], &((16 + 4 * count) as u64).to_le_bytes());
            assert_eq!(
                &out[76 + 4 * count..80 + 4 * count],
                &((count - 1) as u32).to_le_bytes()
            );
            assert!(out[80 + count * 4..].iter().all(|&v| v == 0));
        }
    }
    for capacity in [28, 29, 31, 32] {
        let mut scratch = [0xaa; LOCAL_CONTROL_INLINE];
        let (out, lost) = local_control(&mut scratch, capacity, Some([1, 2, 3]), None, |_| {
            (vec![], false)
        });
        assert!(!lost);
        assert_eq!(&out[..8], &28_u64.to_le_bytes());
        assert!(out[28..].iter().all(|&b| b == 0));
    }
}

#[test]
fn local_rights_limit_is_cumulative_and_preserves_late_faults() {
    use alloc::vec;
    let rights = |count: usize| {
        let mut bytes = vec![0; 16 + count * 4];
        bytes[..8].copy_from_slice(&((16 + count * 4) as u64).to_le_bytes());
        bytes[8] = 1;
        bytes[12] = 1;
        bytes
    };
    let mut headers = rights(128);
    headers.extend(rights(125));
    let read = |data: &[u8], fail: Option<usize>| {
        local_input(
            data.len() as u64,
            |off, bytes| {
                let at = off as usize;
                if fail == Some(at) {
                    return Err(NetError(14));
                }
                bytes.copy_from_slice(&data[at..at + bytes.len()]);
                Ok(())
            },
            |_| panic!(),
        )
    };
    assert_eq!(read(&headers, None).unwrap().len(), 253);
    headers.truncate(16 + 128 * 4);
    headers.extend(rights(126));
    assert_eq!(read(&headers, None), Err(NetError(22)));
    assert_eq!(read(&headers, Some(headers.len() - 4)), Err(NetError(14)));
}

#[test]
fn local_credential_error_precedes_import_of_later_rights() {
    let mut input = [0; 48];
    input[0] = 28;
    input[8] = 1;
    input[12] = 2;
    input[16] = 42;
    let result = local_input(
        input.len() as u64,
        |off, dst| {
            let at = off as usize;
            assert!(at < 28);
            dst.copy_from_slice(&input[at..at + dst.len()]);
            Ok(())
        },
        |ids| {
            assert_eq!(ids, [42, 0, 0]);
            Err(NetError(1))
        },
    );
    assert_eq!(result, Err(NetError(1)));
}
