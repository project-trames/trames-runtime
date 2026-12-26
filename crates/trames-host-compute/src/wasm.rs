// SPDX-License-Identifier: GPL-3.0-or-later
//! Wasm has no process FP control register. Decline all native arithmetic,
//! including operations whose rounding or status would differ on this host.
//! The interpreter owns the scalar and SIMD software fallbacks.
use super::*;

pub(super) fn save() -> (u64, u64) {
    (0, 0)
}
pub(super) fn restore(_: (u64, u64)) {}
pub(super) fn control(_: u32) {}
pub(super) fn status() -> u32 {
    0
}
pub(super) fn set_status(_: u32) {}

macro_rules! software {
    ($($name:ident($($arg:ty),*) -> $ret:ty;)*) => {
        $(pub(super) fn $name($(_: $arg),*) -> Option<$ret> { None })*
    }
}
software! {
    scalar(u32, FloatOp, u64, u64, u64) -> u64;
    vector_float(u32, bool, VectorFloatOp, u128, u128, u128) -> u128;
    vector_integer(u32, bool, IntegerOp, u128, u128, u128) -> u128;
    crypto(CryptoOp, u128, u128, u128) -> u128;
    polynomial_product(u32, u64, u64) -> u128;
    convert(u32, u32, u64) -> u64;
    convert_odd(u64) -> u32;
    crc(u32, bool, u32, u64) -> u32;
    crypto_extended(ExtendedCryptoOp, u128, u128, u128, u128, u32) -> u128;
    bfloat(BFloatOp, bool, u128, u128, u128) -> u128;
    multiply_long(bool, bool, bool, u128, u128, u128) -> u128;
    complex(u32, bool, bool, u32, u128, u128, u128) -> u128;
}
