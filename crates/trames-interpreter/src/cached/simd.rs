// SPDX-License-Identifier: GPL-3.0-or-later
//! Small predecoded libc vector set. Other AdvSIMD forms keep the pure fallback.
use super::*;
#[derive(Clone, Copy, Debug)]
pub(super) struct Vector {
    pub kind: u8,
    pub bits: u8,
    pub wide: bool,
    pub lane: u8,
    pub value: u64,
}
fn repeat(value: u64, bits: u32) -> u64 {
    if bits == 64 {
        return value;
    }
    let mut out = 0;
    for shift in (0..64).step_by(bits as usize) {
        out |= value << shift;
    }
    out
}
pub(super) fn decode(word: u32) -> Option<Instruction> {
    let mut form = Vector {
        kind: 0,
        bits: 8,
        wide: word & (1 << 30) != 0,
        lane: 0,
        value: 0,
    };
    let logic = match word & 0xbfe0fc00 {
        0x0e201c00 => Some(0),
        0x0ea01c00 => Some(1),
        0x2e201c00 => Some(2),
        0x0e601c00 => Some(3),
        _ => None,
    };
    if let Some(kind) = logic {
        form.kind = kind;
    } else if matches!(word & 0xbfe0fc00, 0x0e000400 | 0x0e000c00) {
        let imm = (word >> 16) & 31;
        if imm == 0 || imm.trailing_zeros() > 3 {
            return None;
        }
        let power = imm.trailing_zeros();
        form.bits = 8 << power;
        if form.bits == 64 && !form.wide {
            return None;
        }
        form.kind = if word & 0x800 != 0 { 4 } else { 5 };
        form.lane = ((imm >> (power + 1)) * form.bits as u32) as u8;
        form.value = repeat(1, form.bits as u32);
    } else if word & 0x9ff80c00 == 0x0f000400 {
        let immediate = ((((word >> 16) & 7) << 5) | ((word >> 5) & 31)) as u64;
        let mode = (word >> 12) & 15;
        let invert = word & (1 << 29) != 0;
        let (element, bits) = match mode {
            0..=7 => (immediate << ((mode >> 1) * 8), 32),
            8..=11 => (immediate << (((mode >> 1) & 1) * 8), 16),
            12 => ((immediate << 8) | 255, 32),
            13 => ((immediate << 16) | 65535, 32),
            14 if !invert => (immediate, 8),
            14 => {
                let mut value = 0;
                for i in 0..8 {
                    if immediate & (1 << i) != 0 {
                        value |= 255 << (i * 8);
                    }
                }
                (value, 64)
            }
            _ => return None,
        };
        let merge = mode < 12 && mode & 1 != 0;
        form.kind = if merge {
            if invert {
                8
            } else {
                7
            }
        } else {
            6
        };
        form.value = repeat(element, bits);
        if !merge && invert && mode != 14 {
            form.value = !form.value;
        }
    } else {
        let key = word & 0xbf20fc00;
        form.bits = 8 << ((word >> 22) & 3);
        form.kind = match key {
            0x0e208400 => 9,
            0x2e208400 => 10,
            0x2e208c00 => 11,
            0x2e203400 => 12,
            0x2e20ac00 => 13,
            _ => 255,
        };
        if form.kind != 255 {
            if form.bits == 64 && (!form.wide || form.kind == 13) {
                return None;
            }
        } else if word & 0xbf3ffc00 == 0x2e30a800 {
            form.kind = 14;
            if form.bits == 64 || (form.bits == 32 && !form.wide) {
                return None;
            }
        } else if word & 0xbf80fc00 == 0x0f008400 {
            let immediate = (word >> 16) & 127;
            if !(8..64).contains(&immediate) {
                return None;
            }
            form.kind = 15;
            form.bits = 1 << (31 - immediate.leading_zeros());
            form.lane = (2 * form.bits as u32 - immediate) as u8;
            let bits = form.bits as u32 * 2;
            let shift = (-(form.lane as i64)) as u64 & ones(bits);
            form.value = repeat(shift, bits);
        } else {
            return None;
        }
    }
    Some(extensions::instruction(word, Op::Vector(form), form.wide))
}
#[inline(always)]
pub(super) fn fast(cpu: &mut Cpu, ins: &Instruction, form: Vector) -> Option<()> {
    let rd = ins.rd.index();
    let rn = ins.rn.index();
    let rm = ins.rm.index();
    // SAFETY: vector fields retain five-bit registers; GPR DUP is separately
    // resolved to a scalar source and never enters these vector reads.
    let old = unsafe { *cpu.vectors.get_unchecked(rd) };
    let a = if form.kind == 4 {
        0
    } else {
        unsafe { *cpu.vectors.get_unchecked(rn) }
    };
    let b = unsafe { *cpu.vectors.get_unchecked(rm) };
    let full = (form.value as u128) | ((form.value as u128) << 64);
    let value = match form.kind {
        0 => a & b,
        1 => a | b,
        2 => a ^ b,
        3 => a & !b,
        4 | 5 => {
            let source = if form.kind == 4 {
                cpu.slot_read(rn)
            } else {
                (a >> form.lane) as u64
            };
            let value = (source & ones(form.bits as u32)).wrapping_mul(form.value);
            (value as u128) | ((value as u128) << 64)
        }
        6 => full,
        7 => old | full,
        8 => old & !full,
        9..=15 => {
            use trames_compute::VectorCoreOp as V;
            let operation = match form.kind {
                9 => V::Add,
                10 => V::Sub,
                11 => V::Equal,
                12 => V::UnsignedGreater,
                13 => V::UnsignedPairMin,
                14 => V::UnsignedMaxAcross,
                _ => V::ShiftNarrow,
            };
            trames_compute::vector_core(
                form.bits as u32,
                form.wide,
                operation,
                a,
                b,
                old,
                form.value,
            )?
        }
        _ => unsafe { std::hint::unreachable_unchecked() },
    };
    unsafe {
        *cpu.vectors.get_unchecked_mut(rd) = if form.wide {
            value
        } else {
            value & u64::MAX as u128
        };
    }
    Some(())
}
pub(super) fn execute(cpu: &mut Cpu, ins: &Instruction, form: Vector) {
    if fast(cpu, ins, form).is_some() {
        return;
    }
    let a = cpu.vectors[ins.rn.index()];
    let b = cpu.vectors[ins.rm.index()];
    let bits = form.bits as u32;
    let mask = ones(bits);
    let width = if form.wide { 128 } else { 64 };
    let mut result = 0;
    match form.kind {
        9..=12 => {
            for lane in 0..width / bits {
                let a = (a >> (lane * bits)) as u64 & mask;
                let b = (b >> (lane * bits)) as u64 & mask;
                let value = match form.kind {
                    9 => a.wrapping_add(b),
                    10 => a.wrapping_sub(b),
                    11 => {
                        if a == b {
                            mask
                        } else {
                            0
                        }
                    }
                    _ => {
                        if a > b {
                            mask
                        } else {
                            0
                        }
                    }
                } & mask;
                result |= (value as u128) << (lane * bits);
            }
        }
        13 => {
            for (source, value) in [a, b].into_iter().enumerate() {
                let lanes = width / bits;
                for pair in 0..lanes / 2 {
                    let a = (value >> (2 * pair * bits)) as u64 & mask;
                    let b = (value >> ((2 * pair + 1) * bits)) as u64 & mask;
                    result |= (a.min(b) as u128) << ((source as u32 * lanes / 2 + pair) * bits);
                }
            }
        }
        14 => {
            let mut value = 0;
            for lane in 0..width / bits {
                value = value.max((a >> (lane * bits)) as u64 & mask);
            }
            result = value as u128;
        }
        15 => {
            for lane in 0..64 / bits {
                let value = ((a >> (lane * bits * 2 + form.lane as u32)) as u64) & mask;
                result |= (value as u128) << (lane * bits);
            }
            if form.wide {
                result = (cpu.vectors[ins.rd.index()] & u64::MAX as u128) | (result << 64);
            }
        }
        _ => unsafe { std::hint::unreachable_unchecked() },
    }
    cpu.vectors[ins.rd.index()] = result;
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{Memory, Permissions};
    #[test]
    fn libc_simd_cache_matches_scalar_oracle_for_modes_lanes_and_aliases() {
        let mut words = Vec::new();
        for q in [0, 1 << 30] {
            for (rd, rn, rm) in [(0, 1, 2), (31, 31, 31)] {
                for key in [0x0e201c00, 0x0ea01c00, 0x2e201c00, 0x0e601c00] {
                    words.push(key | q | rd | (rn << 5) | (rm << 16));
                }
                for power in 0..4 {
                    for key in [0x0e208400, 0x2e208400, 0x2e208c00, 0x2e203400, 0x2e20ac00] {
                        if power == 3 && (q == 0 || key == 0x2e20ac00) {
                            continue;
                        }
                        words.push(key | q | (power << 22) | rd | (rn << 5) | (rm << 16));
                    }
                    if power < 3 && (power != 2 || q != 0) {
                        words.push(0x2e30a800 | q | (power << 22) | rd | (rn << 5));
                    }
                }
                for immediate in 1u32..32 {
                    if immediate.trailing_zeros() > 3 || immediate.trailing_zeros() == 3 && q == 0 {
                        continue;
                    }
                    for key in [0x0e000400, 0x0e000c00] {
                        words.push(key | q | (immediate << 16) | rd | (rn << 5));
                    }
                }
                for immediate in 8..64 {
                    words.push(0x0f008400 | q | (immediate << 16) | rd | (rn << 5));
                }
            }
            for mode in 0..15 {
                for invert in [0, 1 << 29] {
                    for immediate in [0, 1, 0x7f, 0x80, 0xff] {
                        words.push(
                            0x0f000400
                                | q
                                | invert
                                | (mode << 12)
                                | (((immediate >> 5) & 7) << 16)
                                | ((immediate & 31) << 5)
                                | 31,
                        );
                    }
                }
            }
        }
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory
            .write_array(0x1004, 0xd4000001u32.to_le_bytes())
            .unwrap();
        let mut engine = crate::Engine::default();
        let mut cpu = Cpu::new(0x1000, 0x2000);
        for word in words {
            assert!(decode(word).is_some(), "{word:08x}");
            memory.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
            memory.write_array(0x1000, word.to_le_bytes()).unwrap();
            memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
            for value in [
                0,
                u128::MAX,
                0x0011ff228033fe447f55fd66aa77fc88,
                0xfedcba98765432100123456789abcdef,
            ] {
                for budget in (1..=16).chain(std::iter::once(2048)) {
                    cpu.pc = 0x1000;
                    cpu.set_nzcv(11);
                    cpu.fpsr = 0x08000010;
                    for reg in 0..31 {
                        cpu.set_x(reg, (value as u64).rotate_left(reg as u32));
                    }
                    for reg in 0..32 {
                        cpu.set_vector(reg, value.rotate_left(reg as u32 * 3));
                    }
                    let mut oracle = cpu.clone();
                    let a = cpu.run_with_engine(&mut engine, &mut memory, budget);
                    let b = oracle.run_reference(&mut memory, budget);
                    assert_eq!(format!("{a:?}"), format!("{b:?}"), "{word:08x}");
                    assert_eq!(
                        cpu.architectural_state(),
                        oracle.architectural_state(),
                        "{word:08x}/{value:x}/{budget}"
                    );
                }
            }
        }
    }
}
