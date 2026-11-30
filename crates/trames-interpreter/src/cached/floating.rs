// SPDX-License-Identifier: GPL-3.0-or-later
//! Predecoded S/D scalar operations over the original vector and GPR banks.
use super::*;
use crate::soft_float::{DOUBLE, SINGLE};

#[derive(Clone, Copy, Debug)]
pub(super) struct Scalar {
    pub kind: u8,
    pub bits: u8,
    pub ra: u8,
    pub neg: u8,
    pub value: u64,
}
#[derive(Clone, Copy, Debug)]
pub(super) struct Compare {
    pub bits: u8,
    pub signaling: bool,
    pub zero: bool,
}
#[derive(Clone, Copy, Debug)]
pub(super) struct Convert {
    pub bits: u8,
    pub wide: bool,
    pub unsigned: bool,
    pub to_integer: bool,
    pub rounding: u8,
    pub scale: u8,
}

fn immediate(value: u32, bits: u8) -> u64 {
    let (frac, exponent) = if bits == 64 { (52, 11) } else { (23, 8) };
    let sign = ((value >> 7) as u64) << (frac + exponent);
    let e = (((value >> 6) & 1) ^ 1) << (exponent - 1)
        | if value & 64 != 0 {
            ((1 << (exponent - 3)) - 1) << 2
        } else {
            0
        }
        | ((value >> 4) & 3);
    sign | ((e as u64) << frac) | (((value & 15) as u64) << (frac - 4))
}
pub(super) fn decode(word: u32) -> Option<Instruction> {
    let bits = match (word >> 22) & 3 {
        0 => 32,
        1 => 64,
        _ => return None,
    };
    let mut scalar = Scalar {
        kind: 0,
        bits,
        ra: 0,
        neg: 0,
        value: 0,
    };
    let op = if matches!(word & 0xfffffc00, 0x1e260000 | 0x9e660000) {
        scalar.kind = 3;
        Op::FloatScalar(scalar)
    } else if matches!(word & 0xfffffc00, 0x1e270000 | 0x9e670000) {
        scalar.kind = 2;
        Op::FloatScalar(scalar)
    } else if word & 0xff201fe0 == 0x1e201000 {
        scalar.kind = 1;
        scalar.value = immediate((word >> 13) & 255, bits);
        Op::FloatScalar(scalar)
    } else if word & 0xff207c00 == 0x1e204000 {
        scalar.kind = match (word >> 15) & 63 {
            0 => 0,
            1 => 4,
            2 => 5,
            3 => 6,
            _ => return None,
        };
        Op::FloatScalar(scalar)
    } else if word & 0xff200c00 == 0x1e200800 {
        scalar.kind = match (word >> 12) & 15 {
            0 => 9,
            1 => 10,
            2 => 7,
            3 => 8,
            _ => return None,
        };
        Op::FloatScalar(scalar)
    } else if word & 0xff000000 == 0x1f000000 {
        scalar.kind = 11;
        scalar.ra = ((word >> 10) & 31) as u8;
        let n1 = ((word >> 21) & 1) as u8;
        let n0 = ((word >> 15) & 1) as u8;
        scalar.neg = (n1 ^ n0) | (n1 << 1);
        Op::FloatScalar(scalar)
    } else if word & 0xff20fc07 == 0x1e202000 {
        let zero = word & 8 != 0;
        if zero && (word >> 16) & 31 != 0 {
            return None;
        }
        Op::FloatCompare(Compare {
            bits,
            signaling: word & 16 != 0,
            zero,
        })
    } else if (word & 0x7f200000 == 0x1e200000 && word & 0xfc00 == 0)
        || word & 0x7f200000 == 0x1e000000
    {
        let code = (word >> 16) & 31;
        let fixed = word & (1 << 21) == 0;
        let scale = if fixed {
            (64 - ((word >> 10) & 63)) as u8
        } else {
            0
        };
        let wide = word >> 31 != 0;
        if scale > if wide { 64 } else { 32 } {
            return None;
        }
        let to_integer = if matches!(code, 2 | 3) {
            false
        } else if (fixed && matches!(code, 24 | 25))
            || (!fixed && matches!(code, 0 | 1 | 4 | 5 | 8 | 9 | 16 | 17 | 24 | 25))
        {
            true
        } else {
            return None;
        };
        Op::FloatConvert(Convert {
            bits,
            wide,
            unsigned: code & 1 != 0,
            to_integer,
            rounding: if fixed {
                3
            } else if code & 6 == 4 {
                4
            } else {
                ((code >> 3) & 3) as u8
            },
            scale,
        })
    } else {
        return None;
    };
    Some(extensions::instruction(word, op, bits == 64))
}

#[inline(always)]
pub(super) fn scalar_fast(cpu: &mut Cpu, ins: &Instruction, form: Scalar) -> Option<()> {
    let rd = ins.rd.index();
    let rn = ins.rn.index();
    let rm = ins.rm.index();
    let mask = width_mask(form.bits == 64);
    let vector = |reg: usize| unsafe { *cpu.vectors.get_unchecked(reg) } as u64 & mask;
    let value = match form.kind {
        0 => vector(rn),
        1 => form.value,
        2 => cpu.slot_read(rn) & mask,
        3 => {
            let value = vector(rn);
            cpu.slot_write(rd, value);
            return Some(());
        }
        4 => vector(rn) & !(1 << (form.bits - 1)),
        5 => vector(rn) ^ (1 << (form.bits - 1)),
        6..=11 => {
            use trames_compute::FloatOp as F;
            let operation = match form.kind {
                6 => F::Sqrt,
                7 => F::Add,
                8 => F::Sub,
                9 => F::Mul,
                10 => F::Div,
                _ => F::Fma,
            };
            let mut a = vector(rn);
            let b = if form.kind == 6 { 0 } else { vector(rm) };
            let mut c = if form.kind == 11 {
                vector(form.ra as usize)
            } else {
                0
            };
            let sign = 1 << (form.bits - 1);
            if form.neg & 1 != 0 {
                a ^= sign;
            }
            if form.neg & 2 != 0 {
                c ^= sign;
            }
            trames_compute::scalar_core(form.bits as u32, operation, a, b, c)?
        }
        _ => unsafe { std::hint::unreachable_unchecked() },
    };
    // SAFETY: scalar FP destinations retain original five-bit vector fields.
    unsafe {
        *cpu.vectors.get_unchecked_mut(rd) = value as u128;
    }
    Some(())
}
pub(super) fn scalar(cpu: &mut Cpu, ins: &Instruction, form: Scalar) {
    if scalar_fast(cpu, ins, form).is_some() {
        return;
    }
    let fmt = if form.bits == 64 { DOUBLE } else { SINGLE };
    let mut flags = 0;
    let a = fmt.unpack(cpu.vectors[ins.rn.index()] as u64, cpu.fpcr, &mut flags);
    let mut other = 0;
    let b = fmt.unpack(cpu.vectors[ins.rm.index()] as u64, cpu.fpcr, &mut other);
    let mode = (cpu.fpcr >> 22) & 3;
    let value = match form.kind {
        6 => fmt.sqrt(a, mode, cpu.fpcr, &mut flags),
        7 => {
            flags |= other;
            fmt.add(a, b, mode, cpu.fpcr, &mut flags)
        }
        8 => {
            flags |= other;
            fmt.sub(a, b, mode, cpu.fpcr, &mut flags)
        }
        9 => {
            flags |= other;
            fmt.mul(a, b, mode, cpu.fpcr, &mut flags)
        }
        10 => {
            flags |= other;
            fmt.div(a, b, mode, cpu.fpcr, &mut flags)
        }
        11 => {
            flags |= other;
            let c = fmt.unpack(cpu.vectors[form.ra as usize] as u64, cpu.fpcr, &mut flags);
            fmt.fma(
                a,
                b,
                c,
                form.neg & 1 != 0,
                form.neg & 2 != 0,
                mode,
                cpu.fpcr,
                &mut flags,
            )
        }
        _ => unsafe { std::hint::unreachable_unchecked() },
    };
    cpu.vectors[ins.rd.index()] = value as u128;
    cpu.fpsr |= flags;
}
#[inline(always)]
pub(super) fn compare_fast(
    cpu: &Cpu,
    ins: &Instruction,
    form: Compare,
    flags: &mut ConditionFlags,
) -> Option<()> {
    let a = unsafe { *cpu.vectors.get_unchecked(ins.rn.index()) } as u64;
    let b = if form.zero {
        0
    } else {
        (unsafe { *cpu.vectors.get_unchecked(ins.rm.index()) }) as u64
    };
    flags.set(trames_compute::compare_float(
        form.bits as u32,
        form.signaling,
        a,
        b,
    )?);
    Some(())
}
pub(super) fn compare(cpu: &mut Cpu, ins: &Instruction, form: Compare, flags: &mut ConditionFlags) {
    if compare_fast(cpu, ins, form, flags).is_some() {
        return;
    }
    let fmt = if form.bits == 64 { DOUBLE } else { SINGLE };
    let mut status = 0;
    let a = fmt.unpack(cpu.vectors[ins.rn.index()] as u64, cpu.fpcr, &mut status);
    let b = fmt.unpack(
        if form.zero {
            0
        } else {
            cpu.vectors[ins.rm.index()] as u64
        },
        cpu.fpcr,
        &mut status,
    );
    flags.set(fmt.compare(a, b, form.signaling, &mut status));
    cpu.fpsr |= status;
}
#[inline(always)]
pub(super) fn convert_fast(cpu: &mut Cpu, ins: &Instruction, form: Convert) -> Option<()> {
    if form.scale != 0 {
        return None;
    }
    if form.to_integer {
        let input = unsafe { *cpu.vectors.get_unchecked(ins.rn.index()) } as u64;
        let value = trames_compute::float_to_integer(
            form.bits as u32,
            form.wide,
            form.unsigned,
            form.rounding,
            input,
        )?;
        cpu.slot_write(ins.rd.index(), value);
    } else {
        let input = cpu.slot_read(ins.rn.index());
        let value =
            trames_compute::integer_to_float(form.bits as u32, form.wide, form.unsigned, input)?;
        unsafe {
            *cpu.vectors.get_unchecked_mut(ins.rd.index()) = value as u128;
        }
    }
    Some(())
}
pub(super) fn convert(cpu: &mut Cpu, ins: &Instruction, form: Convert) {
    if convert_fast(cpu, ins, form).is_some() {
        return;
    }
    let fmt = if form.bits == 64 { DOUBLE } else { SINGLE };
    let mut flags = 0;
    let width = if form.wide { 64 } else { 32 };
    if form.to_integer {
        let a = fmt.unpack(cpu.vectors[ins.rn.index()] as u64, cpu.fpcr, &mut flags);
        let value = fmt.to_integer(
            a,
            width,
            form.unsigned,
            form.scale as u32,
            form.rounding as u32,
            &mut flags,
        );
        cpu.slot_put(ins.rd.index(), value, form.wide, false);
    } else {
        let raw = cpu.slot_read(ins.rn.index()) & width_mask(form.wide);
        let sign = !form.unsigned && raw & (1 << (width - 1)) != 0;
        let mag = if sign {
            if form.wide {
                raw.wrapping_neg()
            } else {
                (raw as u32).wrapping_neg() as u64
            }
        } else {
            raw
        };
        let value = fmt.pack(
            sign,
            mag as u128,
            -(form.scale as i32),
            (cpu.fpcr >> 22) & 3,
            cpu.fpcr,
            &mut flags,
        );
        cpu.vectors[ins.rd.index()] = value as u128;
    }
    cpu.fpsr |= flags;
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{Memory, Permissions};
    #[test]
    fn scalar_fp_cache_matches_step_for_nan_rounding_aliases_and_both_dispatch_modes() {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut engine = crate::Engine::default();
        let mut cpu = Cpu::new(0x1000, 0x2000);
        for double in [false, true] {
            let format = if double { 1 << 22 } else { 0 };
            let mut words = vec![
                0x1e204020, 0x1e20c020, 0x1e214020, 0x1e21c020, 0x1e222820, 0x1e223820, 0x1e220820,
                0x1e221820, 0x1e222020, 0x1e222030, 0x1e202028, 0x1e202038,
            ];
            for sign in [0, 1 << 15, 1 << 21, (1 << 21) | (1 << 15)] {
                words.push(0x1f020c20 | sign);
            }
            for wide in [0, 1 << 31] {
                for op in [0, 1, 2, 3, 4, 5, 8, 9, 16, 17, 24, 25] {
                    words.push(0x1e200020 | (op << 16) | wide);
                }
                for scale in [1, 16, 32] {
                    for op in [2, 3, 24, 25] {
                        words.push(0x1e000020 | (op << 16) | ((64 - scale) << 10) | wide);
                    }
                }
            }
            words.push(if double { 0x9e660020 } else { 0x1e260020 });
            words.push(if double { 0x9e670020 } else { 0x1e270020 });
            let values: &[u64] = if double {
                &[
                    0,
                    0x8000000000000000,
                    1,
                    0x8000000000000001,
                    0x3ff8000000000000,
                    0xbff8000000000000,
                    0x7ff0000000000000,
                    0xfff0000000000000,
                    0x7ff8000012345678,
                    0x7ff0000012345678,
                    0x7fefffffffffffff,
                ]
            } else {
                &[
                    0, 0x80000000, 1, 0x80000001, 0x3fc00000, 0xbfc00000, 0x7f800000, 0xff800000,
                    0x7fc01234, 0x7f801234, 0x7f7fffff,
                ]
            };
            for original in words {
                let word = original | format;
                assert!(decode(word).is_some(), "{word:08x}");
                for high in [false, true] {
                    let op = decode(word).unwrap().op;
                    let mut word = (word & !(31 << 5)) | ((if high { 31 } else { 1 }) << 5);
                    if !matches!(op, Op::FloatCompare(_)) {
                        word = (word & !31) | if high { 31 } else { 0 };
                    }
                    if matches!(
                        op,
                        Op::FloatScalar(Scalar { kind: 7..=11, .. })
                            | Op::FloatCompare(Compare { zero: false, .. })
                    ) {
                        word = (word & !(31 << 16)) | ((if high { 31 } else { 2 }) << 16);
                    }
                    if matches!(op, Op::FloatScalar(Scalar { kind: 11, .. })) {
                        word = (word & !(31 << 10)) | ((if high { 31 } else { 3 }) << 10);
                    }
                    memory.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
                    memory.write_array(0x1000, word.to_le_bytes()).unwrap();
                    memory
                        .write_array(0x1004, 0xd4000001u32.to_le_bytes())
                        .unwrap();
                    memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
                    for fpcr in [
                        0, 0x00400000, 0x00800000, 0x00c00000, 0x01000000, 0x02000000, 0x03000000,
                    ] {
                        for (sample, &value) in values.iter().enumerate() {
                            for budget in (1..=16).chain(std::iter::once(2048)) {
                                cpu.pc = 0x1000;
                                cpu.fpcr = fpcr;
                                cpu.fpsr = 0x08000010;
                                cpu.set_nzcv(11);
                                for reg in 0..31 {
                                    cpu.set_x(reg, (u64::MAX >> sample) ^ ((reg as u64) << 31));
                                }
                                for reg in 0..32 {
                                    cpu.set_vector(
                                        reg,
                                        (u128::MAX << 64)
                                            | values[(sample + reg) % values.len()] as u128,
                                    );
                                }
                                cpu.set_vector(
                                    if high { 31 } else { 1 },
                                    (u128::MAX << 64) | value as u128,
                                );
                                let mut oracle = cpu.clone();
                                let actual = cpu.run_with_engine(&mut engine, &mut memory, budget);
                                let expected = oracle.run_reference(&mut memory, budget);
                                assert_eq!(
                                    format!("{actual:?}"),
                                    format!("{expected:?}"),
                                    "{word:08x}/{fpcr:x}"
                                );
                                assert_eq!(
                                    cpu.architectural_state(),
                                    oracle.architectural_state(),
                                    "{word:08x}/{fpcr:x}/{value:x}/{budget}"
                                );
                            }
                        }
                    }
                }
            }
            for immediate in 0..256 {
                let word = 0x1e20101f | format | (immediate << 13);
                memory.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
                memory.write_array(0x1000, word.to_le_bytes()).unwrap();
                memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
                cpu.pc = 0x1000;
                let mut oracle = cpu.clone();
                cpu.run_with_engine(&mut engine, &mut memory, 2048);
                oracle.run_reference(&mut memory, 2048);
                assert_eq!(
                    cpu.architectural_state(),
                    oracle.architectural_state(),
                    "imm {word:08x}"
                );
            }
        }
    }
}
