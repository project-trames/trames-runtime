// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded ordinary ARM reads for the pure catalog; no 4KiB staging for a
//! short string and no Rust reference to concurrently modified guest bytes.
use trames_memory::read_guest_array;
fn zero(word: u64) -> bool {
    word.wrapping_sub(0x0101_0101_0101_0101) & !word & 0x8080_8080_8080_8080 != 0
}
pub(crate) unsafe fn first_zero(pointer: *const u8, len: usize) -> Option<usize> {
    let mut at = 0;
    while at + 8 <= len {
        let bytes = unsafe { read_guest_array::<8>(pointer.add(at)) };
        if zero(u64::from_le_bytes(bytes)) {
            return bytes.iter().position(|&v| v == 0).map(|i| at + i);
        }
        at += 8;
    }
    while at < len {
        if unsafe { read_guest_array::<1>(pointer.add(at)) }[0] == 0 {
            return Some(at);
        }
        at += 1;
    }
    None
}
pub(crate) unsafe fn compare(
    left: *const u8,
    right: *const u8,
    len: usize,
    strings: bool,
) -> Option<i32> {
    let mut at = 0;
    while at + 8 <= len {
        let a = unsafe { read_guest_array::<8>(left.add(at)) };
        let b = unsafe { read_guest_array::<8>(right.add(at)) };
        if a != b || strings && zero(u64::from_le_bytes(a)) {
            for (&a, &b) in a.iter().zip(&b) {
                if a != b {
                    return Some(a as i32 - b as i32);
                }
                if strings && a == 0 {
                    return Some(0);
                }
            }
        }
        at += 8;
    }
    while at < len {
        let a = unsafe { read_guest_array::<1>(left.add(at)) }[0];
        let b = unsafe { read_guest_array::<1>(right.add(at)) }[0];
        if a != b {
            return Some(a as i32 - b as i32);
        }
        if strings && a == 0 {
            return Some(0);
        }
        at += 1;
    }
    None
}
pub(crate) unsafe fn byte(
    pointer: *const u8,
    len: usize,
    value: u8,
    reverse: bool,
) -> Option<usize> {
    let repeated = u64::from_ne_bytes([value; 8]);
    if reverse {
        let mut end = len;
        while end >= 8 {
            end -= 8;
            let bytes = unsafe { read_guest_array::<8>(pointer.add(end)) };
            if zero(u64::from_le_bytes(bytes) ^ repeated) {
                return bytes.iter().rposition(|&x| x == value).map(|i| end + i);
            }
        }
        while end != 0 {
            end -= 1;
            if unsafe { read_guest_array::<1>(pointer.add(end)) }[0] == value {
                return Some(end);
            }
        }
    } else {
        let mut at = 0;
        while at + 8 <= len {
            let bytes = unsafe { read_guest_array::<8>(pointer.add(at)) };
            if zero(u64::from_le_bytes(bytes) ^ repeated) {
                return bytes.iter().position(|&x| x == value).map(|i| at + i);
            }
            at += 8;
        }
        while at < len {
            if unsafe { read_guest_array::<1>(pointer.add(at)) }[0] == value {
                return Some(at);
            }
            at += 1;
        }
    }
    None
}
#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    #[test]
    fn word_boundaries_and_early_nul_match_the_original_catalog_algorithms() {
        for len in 0..80 {
            for seed in 0u8..16 {
                let a: Vec<u8> = (0..len)
                    .map(|i| (i as u8).wrapping_mul(7).wrapping_add(seed))
                    .collect();
                let mut b = a.clone();
                if len != 0 {
                    b[len / 2] = b[len / 2].wrapping_add(1);
                }
                unsafe {
                    assert_eq!(first_zero(a.as_ptr(), len), trames_native::first_zero(&a));
                    assert_eq!(
                        compare(a.as_ptr(), b.as_ptr(), len, false).unwrap_or(0),
                        trames_native::compare(&a, &b)
                    );
                    assert_eq!(
                        compare(a.as_ptr(), b.as_ptr(), len, true),
                        trames_native::compare_strings(&a, &b)
                    );
                    assert_eq!(
                        byte(a.as_ptr(), len, seed, false),
                        trames_native::first_byte(&a, seed)
                    );
                    assert_eq!(
                        byte(a.as_ptr(), len, seed, true),
                        trames_native::last_byte(&a, seed)
                    );
                }
            }
        }
    }
}
