// SPDX-License-Identifier: GPL-3.0-or-later
//! Contiguous LD1/ST1 and ordered scalar transfers use the original page loans.
use super::*;
use std::sync::atomic::Ordering;

#[derive(Clone, Copy, Debug)]
pub(super) struct Structure {
    pub vectors: u8,
    pub bytes: u8,
    pub load: bool,
    pub post: bool,
    pub fast: bool,
}
#[derive(Clone, Copy, Debug)]
pub(super) struct Ordered {
    pub size: u8,
    pub opc: u8,
    pub offset: u64,
    pub fast: bool,
}
pub(super) fn decode(word: u32) -> Option<Instruction> {
    let op = if word & 0xbf200000 == 0x0c000000 {
        let vectors = match (word >> 12) & 15 {
            7 => 1,
            10 => 2,
            6 => 3,
            2 => 4,
            _ => return None,
        };
        let post = word & (1 << 23) != 0;
        if !post && (word >> 16) & 31 != 0 {
            return None;
        }
        Op::Structure(Structure {
            vectors,
            bytes: if word & (1 << 30) != 0 { 16 } else { 8 },
            load: word & (1 << 22) != 0,
            post,
            fast: true,
        })
    } else if matches!(
        word & 0x3ffffc00,
        0x08dffc00 | 0x08df7c00 | 0x38bfc000 | 0x089ffc00 | 0x089f7c00
    ) {
        let load = !matches!(word & 0x3ffffc00, 0x089ffc00 | 0x089f7c00);
        Op::Ordered(Ordered {
            size: 1 << (word >> 30),
            opc: load as u8,
            offset: 0,
            fast: true,
        })
    } else if word & 0x3f200c00 == 0x19000000 {
        let size = 1 << (word >> 30);
        let opc = ((word >> 22) & 3) as u8;
        if (opc == 2 && size == 8) || (opc == 3 && size >= 4) {
            return None;
        }
        Op::Ordered(Ordered {
            size,
            opc,
            offset: sign_extend(((word >> 12) & 511) as u64, 9),
            fast: true,
        })
    } else {
        return None;
    };
    Some(extensions::instruction(word, op, true))
}
#[inline(always)]
fn structure_address(cpu: &Cpu, ins: &Instruction, form: Structure) -> (u64, Option<u64>) {
    let address = cpu.slot_read(ins.rn.index());
    let next = form.post.then(|| {
        address.wrapping_add(if ins.rm.0 == 31 {
            form.bytes as u64 * form.vectors as u64
        } else {
            cpu.slot_read(ins.rm.index())
        })
    });
    (address, next)
}
#[inline(always)]
pub(super) fn structure_fast<const LOAD: bool, const BACKED: bool>(
    cpu: &mut Cpu,
    ins: &Instruction,
    form: Structure,
    data: &DataTlb,
) -> Option<()> {
    let (address, next) = structure_address(cpu, ins, form);
    let size = form.bytes as usize * form.vectors as usize;
    let mut buffered;
    let pointer = if BACKED {
        buffered = [0u8; 64];
        if !data.read_backed(address, &mut buffered[..size]) {
            return None;
        }
        buffered.as_mut_ptr()
    } else if LOAD {
        data.lookup_span::<false>(address, size)?
    } else {
        data.lookup_span::<true>(address, size)?
    };
    for index in 0..form.vectors as usize {
        let register = (ins.rd.index() + index) & 31;
        let p = pointer.wrapping_add(index * form.bytes as usize);
        // The CPU vector bank and resident private RAM do not alias. A direct
        // vector transfer keeps the payload out of scarce tail-ABI GPRs.
        let vector = cpu.vectors.as_mut_ptr().wrapping_add(register);
        unsafe {
            transfer_vector::<LOAD>(p, vector, form.bytes);
        }
    }
    if let Some(next) = next {
        cpu.slot_write(ins.rn.index(), next);
    }
    #[cfg(test)]
    data.structure_hits.set(data.structure_hits.get() + 1);
    Some(())
}
#[inline(always)]
unsafe fn transfer_vector<const LOAD: bool>(ram: *mut u8, vector: *mut u128, bytes: u8) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        if LOAD {
            if bytes == 16 {
                std::arch::asm!("ldr q0, [{ram}]", "str q0, [{vector}]", ram=in(reg) ram,
                    vector=in(reg) vector, out("v0") _, options(nostack, preserves_flags));
            } else {
                // Loading D clears the upper half of V, as guest LD1 .8B does.
                std::arch::asm!("ldr d0, [{ram}]", "str q0, [{vector}]", ram=in(reg) ram,
                    vector=in(reg) vector, out("v0") _, options(nostack, preserves_flags));
            }
        } else if bytes == 16 {
            std::arch::asm!("ldr q0, [{vector}]", "str q0, [{ram}]", ram=in(reg) ram,
                vector=in(reg) vector, out("v0") _, options(nostack, preserves_flags));
        } else {
            std::arch::asm!("ldr d0, [{vector}]", "str d0, [{ram}]", ram=in(reg) ram,
                vector=in(reg) vector, out("v0") _, options(nostack, preserves_flags));
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    unsafe {
        if LOAD {
            vector.write(if bytes == 16 {
                load_value::<16>(ram)
            } else {
                load_value::<8>(ram)
            });
        } else if bytes == 16 {
            store_value::<16>(ram, vector.read());
        } else {
            store_value::<8>(ram, vector.read());
        }
    }
}
pub(super) fn structure(
    cpu: &mut Cpu,
    ins: &Instruction,
    form: Structure,
    memory: &mut impl CpuMemory,
    pc: u64,
) -> Result<(), CpuFault> {
    let (address, next) = structure_address(cpu, ins, form);
    let size = form.bytes as usize * form.vectors as usize;
    let mut bytes = [0; 64];
    let fault = |error| CpuFault::Memory { pc, error };
    if form.load {
        memory.read(address, &mut bytes[..size]).map_err(fault)?;
    } else {
        for index in 0..form.vectors as usize {
            let value = cpu.vectors[(ins.rd.index() + index) & 31].to_le_bytes();
            let offset = index * form.bytes as usize;
            bytes[offset..offset + form.bytes as usize]
                .copy_from_slice(&value[..form.bytes as usize]);
        }
        memory.write(address, &bytes[..size]).map_err(fault)?;
    }
    if form.load {
        for index in 0..form.vectors as usize {
            let mut value = [0; 16];
            let offset = index * form.bytes as usize;
            value[..form.bytes as usize]
                .copy_from_slice(&bytes[offset..offset + form.bytes as usize]);
            cpu.vectors[(ins.rd.index() + index) & 31] = u128::from_le_bytes(value);
        }
    }
    if let Some(next) = next {
        cpu.slot_write(ins.rn.index(), next);
    }
    Ok(())
}
#[inline(always)]
pub(super) fn address(cpu: &Cpu, ins: &Instruction, offset: u64) -> u64 {
    cpu.slot_read(ins.rn.index()).wrapping_add(offset)
}
#[inline(always)]
fn loaded(raw: u64, form: Ordered) -> u64 {
    let value = if form.opc >= 2 {
        sign_extend(raw, form.size as u32 * 8)
    } else {
        raw
    };
    if form.opc == 3 {
        value as u32 as u64
    } else {
        value
    }
}
#[inline(always)]
pub(super) fn ordered_fast(
    cpu: &mut Cpu,
    ins: &Instruction,
    form: Ordered,
    data: &DataTlb,
) -> Option<()> {
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = (cpu, ins, form, data);
        None
    }
    #[cfg(target_arch = "aarch64")]
    {
        let address = address(cpu, ins, form.offset);
        let mask = (form.size as u64).wrapping_sub(1);
        if address & mask != 0 {
            return None;
        }
        let pointer = if form.opc == 0 {
            data.lookup_span::<true>(address, form.size as usize)?
        } else {
            data.lookup_span::<false>(address, form.size as usize)?
        };
        // The software loan contract permits unaligned host buffers. LDAR/STLR
        // require real host natural alignment as well as guest alignment.
        if pointer.addr() & mask as usize != 0 {
            return None;
        }
        unsafe {
            if form.opc == 0 {
                store_release(pointer, form.size, cpu.slot_read(ins.rd.index()));
            } else {
                cpu.slot_write(
                    ins.rd.index(),
                    loaded(load_acquire(pointer, form.size), form),
                );
            }
        }
        #[cfg(test)]
        data.ordered_hits.set(data.ordered_hits.get() + 1);
        Some(())
    }
}
#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn load_acquire(pointer: *mut u8, size: u8) -> u64 {
    let value: u64;
    macro_rules! read { ($op:literal, $reg:literal) => {
        // SAFETY: aligned readable resident RAM. No Rust atomic reference is
        // overlaid on an immutable byte allocation.
        unsafe { std::arch::asm!(concat!($op, " {v:", $reg, "}, [{p}]"), v=out(reg) value, p=in(reg) pointer, options(nostack, preserves_flags)); }
    }; }
    match size {
        1 => read!("ldarb", "w"),
        2 => read!("ldarh", "w"),
        4 => read!("ldar", "w"),
        8 => read!("ldar", "x"),
        _ => unsafe { std::hint::unreachable_unchecked() },
    }
    value
}
#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn store_release(pointer: *mut u8, size: u8, value: u64) {
    macro_rules! write { ($op:literal, $reg:literal) => {
        // SAFETY: aligned private writable RAM under the existing slice's dirty
        // and exclusive-monitor publication. STLR supplies the required order.
        unsafe { std::arch::asm!(concat!($op, " {v:", $reg, "}, [{p}]"), v=in(reg) value, p=in(reg) pointer, options(nostack, preserves_flags)); }
    }; }
    match size {
        1 => write!("stlrb", "w"),
        2 => write!("stlrh", "w"),
        4 => write!("stlr", "w"),
        8 => write!("stlr", "x"),
        _ => unsafe { std::hint::unreachable_unchecked() },
    }
}
pub(super) fn ordered(
    cpu: &mut Cpu,
    ins: &Instruction,
    form: Ordered,
    memory: &mut impl CpuMemory,
    pc: u64,
) -> Result<(), CpuFault> {
    let address = address(cpu, ins, form.offset);
    let fault = |error| CpuFault::Memory { pc, error };
    if address & (form.size as u64 - 1) != 0 {
        return Err(fault(trames_memory::MemoryError::Alignment(address)));
    }
    if form.opc == 0 {
        memory.fence(Ordering::Release);
        memory
            .write(
                address,
                &cpu.slot_read(ins.rd.index()).to_le_bytes()[..form.size as usize],
            )
            .map_err(fault)?;
    } else {
        let mut bytes = [0; 8];
        memory
            .read(address, &mut bytes[..form.size as usize])
            .map_err(fault)?;
        memory.fence(Ordering::Acquire);
        cpu.slot_write(ins.rd.index(), loaded(u64::from_le_bytes(bytes), form));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{Memory, Permissions};
    fn root(words: &[u32]) -> Memory {
        let mut root = Memory::default();
        root.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        root.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        for (index, &word) in words.iter().enumerate() {
            root.write_array(0x1000 + index as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        root.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        root.write_array(
            0x2000,
            std::array::from_fn::<_, 64, _>(|i| (i as u8).wrapping_mul(13).wrapping_add(0x80)),
        )
        .unwrap();
        root
    }
    fn compare(
        actual: &mut impl CpuMemory,
        expected: &mut Memory,
        base: u64,
        budget: u64,
        structure: Option<bool>,
    ) {
        let mut engine = crate::Engine::default();
        let mut cpu = Cpu::new(0x1000, base);
        for warm in 0..2 {
            cpu.pc = 0x1000;
            cpu.set_x(0, 0x8877665544332211);
            cpu.set_x(1, base);
            cpu.set_sp(base);
            cpu.set_x(2, 16);
            cpu.set_nzcv(11);
            for reg in 0..32 {
                cpu.set_vector(
                    reg,
                    u128::MAX.rotate_left(reg as u32)
                        ^ (0x00112233445566778899aabbccddeeffu128.wrapping_mul(reg as u128 + 1)),
                );
            }
            let mut oracle = cpu.clone();
            loop {
                let a = cpu.run_with_engine(&mut engine, actual, budget);
                let b = oracle.run_reference(expected, budget);
                assert_eq!(
                    format!("{a:?}"),
                    format!("{b:?}"),
                    "warm={warm} base={base:x}"
                );
                assert_eq!(
                    cpu.architectural_state(),
                    oracle.architectural_state(),
                    "warm={warm} base={base:x} budget={budget}"
                );
                if !matches!(a, SliceOutcome::Yield { .. }) {
                    break;
                }
            }
            assert_eq!(
                actual.read_array::<64>(0x2000).unwrap(),
                expected.read_array::<64>(0x2000).unwrap()
            );
        }
        if budget >= 1024 && base & 4095 < 32 && structure.is_some() {
            let data = engine.decoded.data.as_ref().unwrap();
            if structure == Some(true) {
                assert!(data.structure_hits.get() > 0);
            } else {
                #[cfg(target_arch = "aarch64")]
                assert!(data.ordered_hits.get() > 0);
            }
        }
    }
    #[test]
    fn ordered_widths_signed_forms_zr_sp_and_warm_loans_match_the_oracle() {
        for power in 0..4 {
            let mut forms = vec![
                (0x08dffc00, 0),
                (0x08df7c00, 0),
                (0x38bfc000, 0),
                (0x089ffc00, 0),
                (0x089f7c00, 0),
            ];
            for opc in 0..4 {
                if (opc == 2 && power == 3) || (opc == 3 && power >= 2) {
                    continue;
                }
                forms.push((0x19000000 | (opc << 22) | (0x1f8 << 12), -8));
            }
            for (encoding, offset) in forms {
                for (rt, rn) in [(0, 1), (31, 31)] {
                    let word = encoding | (power << 30) | (rn << 5) | rt;
                    assert!(decode(word).is_some(), "{word:08x}");
                    for budget in (1..=16).chain(std::iter::once(2048)) {
                        for tagged in [0, 0xab00000000000000] {
                            let base = (0x2000u64.wrapping_sub(offset as i64 as u64)) | tagged;
                            let mut actual = root(&[word, word, 0xd4000001]);
                            let mut expected = root(&[word, word, 0xd4000001]);
                            compare(&mut actual, &mut expected, base, budget, Some(false));
                            let mut root = root(&[word, word, 0xd4000001]);
                            let mut expected = self::root(&[word, word, 0xd4000001]);
                            let mut view = root.parallel_view(&mut Default::default()).unwrap();
                            assert!(unsafe {
                                trames_memory::parallel::View::try_private_epoch(&mut [&mut view])
                            });
                            compare(&mut view, &mut expected, base, budget, Some(false));
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn contiguous_structures_wrap_vector_31_and_keep_fault_writeback_precise() {
        for q in 0..2 {
            for (opcode, count) in [(7, 1), (10, 2), (6, 3), (2, 4)] {
                for size in 0..4 {
                    for load in 0..2 {
                        for (rt, rn) in [(0, 1), (31, 31)] {
                            let word = 0x0c000000
                                | (q << 30)
                                | (load << 22)
                                | (opcode << 12)
                                | (size << 10)
                                | (rn << 5)
                                | rt;
                            assert!(
                                matches!(decode(word).unwrap().op, Op::Structure(Structure { vectors, .. }) if vectors == count)
                            );
                            for budget in (1..=16).chain(std::iter::once(2048)) {
                                let mut actual = root(&[word, word, 0xd4000001]);
                                let mut expected = root(&[word, word, 0xd4000001]);
                                compare(&mut actual, &mut expected, 0x2000, budget, Some(true));
                            }
                            for rm in [2, 31] {
                                let post = word | (1 << 23) | (rm << 16);
                                for base in [0x2000, 0x2ff8, 0x9000] {
                                    let mut actual = root(&[post, 0xd4000001]);
                                    let mut expected = root(&[post, 0xd4000001]);
                                    // A single post-index access can leave the page; no hit assertion.
                                    compare(&mut actual, &mut expected, base, 1, None);
                                    let mut actual = root(&[post, 0xd4000001]);
                                    let mut expected = root(&[post, 0xd4000001]);
                                    compare(&mut actual, &mut expected, base, 4096, None);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn ordered_and_structure_code_stores_revoke_the_warmed_next_instruction() {
        for word in [0x889ffc20, 0x4c007020] {
            // STLR W0 / ST1 V0.16B, [X1].
            for budget in (1..=16).chain(std::iter::once(2048)) {
                let words = [word, 0xd4000001];
                let mut actual = root(&words);
                let mut expected = root(&words);
                let rwx = Permissions {
                    read: true,
                    write: true,
                    execute: true,
                };
                actual.protect(0x1000, PAGE_SIZE, rwx).unwrap();
                expected.protect(0x1000, PAGE_SIZE, rwx).unwrap();
                let mut engine = crate::Engine::default();
                let mut cpu = Cpu::new(0x1004, 0);
                assert!(matches!(
                    cpu.run_with_engine(&mut engine, &mut actual, 1),
                    SliceOutcome::Syscall { .. }
                ));
                cpu.pc = 0x1000;
                cpu.set_x(0, 0xd4200000);
                cpu.set_x(1, 0x1004);
                cpu.set_vector(0, 0xd4200000);
                let mut oracle = cpu.clone();
                loop {
                    let a = cpu.run_with_engine(&mut engine, &mut actual, budget);
                    let b = oracle.run_reference(&mut expected, budget);
                    assert_eq!(format!("{a:?}"), format!("{b:?}"));
                    assert_eq!(cpu.architectural_state(), oracle.architectural_state());
                    if matches!(a, SliceOutcome::Fault(_)) {
                        assert!(matches!(
                            a,
                            SliceOutcome::Fault(CpuFault::Trap {
                                pc: 0x1004,
                                signal: 5,
                                ..
                            })
                        ));
                        assert_eq!(cpu.fault_retired(), if budget == 1 { 0 } else { 1 });
                        break;
                    }
                }
            }
        }
    }
}
