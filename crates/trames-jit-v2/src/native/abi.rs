// SPDX-License-Identifier: GPL-3.0-or-later
use std::sync::atomic::AtomicU32;

pub const CTX: u8 = 28;
pub const SCRATCH: [u8; 3] = [16, 17, 30];
/// 25 resident guest registers (including SP); Android x18 is never allocated.
pub const MAP: [Option<u8>; 32] = [
    Some(0),
    Some(1),
    Some(2),
    Some(3),
    Some(4),
    Some(5),
    Some(6),
    Some(7),
    Some(8),
    Some(9),
    Some(10),
    Some(11),
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    Some(19),
    Some(20),
    Some(21),
    Some(22),
    Some(23),
    Some(24),
    Some(25),
    Some(26),
    Some(12),
    Some(13),
    Some(14),
    Some(15),
    Some(29),
];

#[derive(Default)]
#[repr(C, align(64))]
pub struct Context {
    pub cold: [u64; 7],
    pub stop: *const AtomicU32,
    pub tpidr_el0: u64,
    pub tpidr2_el0: u64,
    pub ibtc: usize,
    pub sp_guard_min: usize,
    pub pc: u64,
    pub nzcv: u64,
    pub sp_guest: u64,
    pub exit: u64,
    pub gpr: *mut u64,
    pub vectors: *mut u128,
    pub fp_active: u64,
    pub fpcr: u64,
    pub fpsr: u64,
    pub host_fpcr: u64,
    pub host_fpsr: u64,
    pub host_sp: usize,
    pub leave: usize,
    pub ensure_fp: usize,
    pub membase: usize,
    pub retired: u64,
    pub fault_address: u64,
    pub budget: u64,
    pub deadline: u64,
    pub ras_base: usize,
    pub fault_instruction: u64,
}

pub const NEXT: u64 = 0;
pub const BAIL: u64 = 1;
pub const SYSCALL: u64 = 2;
pub const MEMORY: u64 = 3;
pub const YIELD: u64 = 4;

const _: () = {
    assert!(std::mem::offset_of!(Context, cold) == 0);
    assert!(std::mem::offset_of!(Context, stop) == 56);
    assert!(std::mem::offset_of!(Context, pc) == 96);
    assert!(std::mem::offset_of!(Context, gpr) == 128);
    assert!(std::mem::offset_of!(Context, host_sp) == 184);
    assert!(std::mem::size_of::<Context>() <= 4096);
};

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mapping_is_injective_and_never_allocates_platform_or_scratch_registers() {
        let mut used = [false; 32];
        for physical in MAP.into_iter().flatten() {
            assert!(![16, 17, 18, 27, 28, 30, 31].contains(&physical));
            assert!(!used[physical as usize]);
            used[physical as usize] = true;
        }
        assert_eq!(used.into_iter().filter(|x| *x).count(), 25);
    }
}
