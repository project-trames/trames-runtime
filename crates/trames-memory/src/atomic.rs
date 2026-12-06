// SPDX-License-Identifier: GPL-3.0-or-later
//! Typed guest atomics: no retry of opaque, once-only callbacks.
#[derive(Clone, Copy, Debug)]
pub enum AtomicOp {
    CompareExchange { expected: u128, replacement: u128 },
    Add(u128),
    Clear(u128),
    Xor(u128),
    Set(u128),
    SignedMax(u128),
    SignedMin(u128),
    Max(u128),
    Min(u128),
    Swap(u128),
}
impl AtomicOp {
    #[inline(always)]
    pub(crate) fn apply(self, old: u128, len: usize) -> (u128, bool) {
        let bits = len * 8;
        let mask = u128::MAX >> (128 - bits);
        let signed = |x: u128| ((x << (128 - bits)) as i128) >> (128 - bits);
        let next = match self {
            Self::CompareExchange {
                expected,
                replacement,
            } => {
                return if old == expected & mask {
                    (replacement & mask, true)
                } else {
                    (old, false)
                };
            }
            Self::Add(x) => old.wrapping_add(x),
            Self::Clear(x) => old & !x,
            Self::Xor(x) => old ^ x,
            Self::Set(x) => old | x,
            Self::SignedMax(x) => {
                if signed(old) > signed(x) {
                    old
                } else {
                    x
                }
            }
            Self::SignedMin(x) => {
                if signed(old) < signed(x) {
                    old
                } else {
                    x
                }
            }
            Self::Max(x) => old.max(x & mask),
            Self::Min(x) => old.min(x & mask),
            Self::Swap(x) => x,
        };
        (next & mask, true)
    }
}
#[cfg(target_arch = "aarch64")]
pub(crate) mod hardware {
    use super::AtomicOp;
    use core::arch::asm;
    /// Ordered access to canonical RAM, with no reference to guest bytes.
    pub(crate) unsafe fn ordered_load(pointer: *const u8, len: usize) -> u64 {
        let value: u64;
        unsafe {
            match len {
                1 => {
                    asm!("ldarb {value:w}, [{pointer}]", value=out(reg) value, pointer=in(reg) pointer, options(nostack, preserves_flags))
                }
                2 => {
                    asm!("ldarh {value:w}, [{pointer}]", value=out(reg) value, pointer=in(reg) pointer, options(nostack, preserves_flags))
                }
                4 => {
                    asm!("ldar {value:w}, [{pointer}]", value=out(reg) value, pointer=in(reg) pointer, options(nostack, preserves_flags))
                }
                8 => {
                    asm!("ldar {value}, [{pointer}]", value=out(reg) value, pointer=in(reg) pointer, options(nostack, preserves_flags))
                }
                _ => unreachable!(),
            }
        }
        value
    }
    pub(crate) unsafe fn ordered_store(pointer: *mut u8, len: usize, value: u64) {
        unsafe {
            match len {
                1 => {
                    asm!("stlrb {value:w}, [{pointer}]", value=in(reg) value, pointer=in(reg) pointer, options(nostack, preserves_flags))
                }
                2 => {
                    asm!("stlrh {value:w}, [{pointer}]", value=in(reg) value, pointer=in(reg) pointer, options(nostack, preserves_flags))
                }
                4 => {
                    asm!("stlr {value:w}, [{pointer}]", value=in(reg) value, pointer=in(reg) pointer, options(nostack, preserves_flags))
                }
                8 => {
                    asm!("stlr {value}, [{pointer}]", value=in(reg) value, pointer=in(reg) pointer, options(nostack, preserves_flags))
                }
                _ => unreachable!(),
            }
        }
    }
    /// Storage is retained, naturally aligned and bounded; no Rust guest byte
    /// reference exists. Caller executes no host exclusive operation between
    /// load/store. Plain host accesses retain ARM's ordinary weak ordering.
    #[inline(always)]
    pub(crate) unsafe fn load(pointer: *mut u8, len: usize) -> u128 {
        let first: u64;
        macro_rules! scalar { ($instruction:literal, $reg:literal) => { unsafe {
            asm!(concat!($instruction, " {value:", $reg, "}, [{pointer}]"), value=out(reg) first,
                pointer=in(reg) pointer, options(nostack, preserves_flags));
        } }; }
        match len {
            1 => scalar!("ldxrb", "w"),
            2 => scalar!("ldxrh", "w"),
            4 => scalar!("ldxr", "w"),
            8 => scalar!("ldxr", "x"),
            16 => {
                let second: u64;
                unsafe {
                    asm!("ldxp {first}, {second}, [{pointer}]", first=out(reg) first,
                    second=out(reg) second, pointer=in(reg) pointer, options(nostack, preserves_flags));
                }
                return first as u128 | (second as u128) << 64;
            }
            _ => unreachable!(),
        }
        first as u128
    }
    #[inline(always)]
    pub(crate) unsafe fn store(pointer: *mut u8, len: usize, value: u128) -> bool {
        let failed: u32;
        macro_rules! scalar { ($instruction:literal, $reg:literal) => { unsafe {
            asm!(concat!($instruction, " {failed:w}, {value:", $reg, "}, [{pointer}]"),
                failed=out(reg) failed, value=in(reg) value as u64, pointer=in(reg) pointer,
                options(nostack, preserves_flags));
        } }; }
        match len {
            1 => scalar!("stxrb", "w"),
            2 => scalar!("stxrh", "w"),
            4 => scalar!("stxr", "w"),
            8 => scalar!("stxr", "x"),
            16 => unsafe {
                asm!("stxp {failed:w}, {first}, {second}, [{pointer}]",
                failed=out(reg) failed, first=in(reg) value as u64,
                second=in(reg) (value >> 64) as u64, pointer=in(reg) pointer,
                options(nostack, preserves_flags));
            },
            _ => unreachable!(),
        }
        failed == 0
    }
    #[inline]
    pub(crate) unsafe fn update(pointer: *mut u8, len: usize, operation: AtomicOp) -> (u128, bool) {
        loop {
            let old = unsafe { load(pointer, len) };
            let (new, write) = operation.apply(old, len);
            // A successful pair store also validates a failed compare's 128-bit
            // observation: LDXP alone need not be single-copy atomic. Writing
            // the unchanged value may invalidate peer monitors, as allowed for
            // a failed CAS. No arbitrary callback or lock occurs in this loop.
            if unsafe { store(pointer, len, new) } {
                return (old, write);
            }
        }
    }
}
