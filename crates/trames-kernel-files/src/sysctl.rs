// SPDX-License-Identifier: GPL-3.0-or-later
//! Numeric procfs controls. Parsing never borrows the destination object.
use crate::Errno;
type Result<T> = core::result::Result<T, Errno>;

pub fn parse_sysctl_integer(bytes: &[u8]) -> Result<(u32, usize)> {
    let (value, consumed) = parse_sysctl_signed_integer(bytes)?;
    Ok((u32::try_from(value).map_err(|_| Errno(22))?, consumed))
}
pub fn parse_sysctl_signed_integer(bytes: &[u8]) -> Result<(i32, usize)> {
    let (number, consumed) = token(bytes)?;
    Ok((parse_kernel_i32(number).map_err(|_| Errno(22))?, consumed))
}
fn token(bytes: &[u8]) -> Result<(&str, usize)> {
    let bytes = &bytes[..bytes.len().min(4095)];
    let start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .ok_or(Errno(22))?;
    let end = bytes[start..]
        .iter()
        .position(|byte| matches!(byte, b' ' | b'\t' | b'\n'))
        .map_or(bytes.len(), |end| start + end);
    let number = &bytes[start..end];
    if number.starts_with(b"+") {
        return Err(Errno(22));
    }
    let value = core::str::from_utf8(number).map_err(|_| Errno(22))?;
    let consumed = bytes[end..]
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .map_or(bytes.len(), |tail| end + tail);
    Ok((value, consumed))
}
/// Linux kstrtoint with base zero, after the caller handles its input buffer.
pub fn parse_kernel_i32(input: &str) -> Result<i32> {
    let (negative, digits) = if let Some(s) = input.strip_prefix('-') {
        (true, s)
    } else {
        (false, input.strip_prefix('+').unwrap_or(input))
    };
    let (radix, digits) = base(digits)?;
    let magnitude = i64::from_str_radix(digits, radix).map_err(|_| Errno(34))?;
    i32::try_from(if negative { -magnitude } else { magnitude }).map_err(|_| Errno(34))
}
fn base(digits: &str) -> Result<(u32, &str)> {
    let (radix, digits) = if let Some(s) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        (16, s)
    } else if digits.starts_with('0') && digits.len() > 1 {
        (8, digits)
    } else {
        (10, digits)
    };
    if digits.is_empty() || !digits.bytes().all(|b| (b as char).is_digit(radix)) {
        return Err(Errno(22));
    }
    Ok((radix, digits))
}

/// A strict numeric write consumes the input at a nonzero offset without
/// updating the object. Return the actual accepted prefix for the first write.
pub fn unsigned(bytes: &[u8], offset: u64, min: u64, max: u64) -> Result<(Option<u64>, usize)> {
    if offset != 0 || bytes.is_empty() {
        return Ok((None, bytes.len()));
    }
    let (number, consumed) = token(bytes)?;
    let (radix, digits) = base(number)?;
    let value = u64::from_str_radix(digits, radix).map_err(|_| Errno(22))?;
    if !(min..=max).contains(&value) {
        return Err(Errno(22));
    }
    Ok((Some(value), consumed))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sysctl_integer_boundaries_and_shared_base_zero_rules() {
        assert_eq!(parse_kernel_i32("-0x80000000"), Ok(i32::MIN));
        assert_eq!(parse_kernel_i32("+020"), Ok(16));
        assert_eq!(parse_kernel_i32("2147483648"), Err(Errno(34)));
        assert_eq!(parse_sysctl_integer(b" 010  7"), Ok((8, 6)));
        assert_eq!(parse_sysctl_signed_integer(b"-0X2\n"), Ok((-2, 5)));
        assert_eq!(
            unsigned(b"0x7fffffffffffffff\n", 0, 1, i64::MAX as u64),
            Ok((Some(i64::MAX as u64), 19))
        );
        assert_eq!(unsigned(b" \t0x10 \nmore", 0, 1, 16), Ok((Some(16), 8)));
    }
    #[test]
    fn sysctl_rejects_invalid_first_writes_and_ignores_later_writes() {
        for raw in [
            b"-1".as_slice(),
            b"+1",
            b"08",
            b"0",
            b"17",
            b"1x",
            b"0x",
            b"18446744073709551616",
            b" ",
            b"\xff",
        ] {
            assert_eq!(unsigned(raw, 0, 1, 16), Err(Errno(22)));
            assert_eq!(unsigned(raw, 1, 1, 16), Ok((None, raw.len())));
        }
        assert_eq!(unsigned(b"", 0, 1, 16), Ok((None, 0)));
    }
}
