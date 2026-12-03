// SPDX-License-Identifier: GPL-3.0-or-later
//! Reached, adjacent words only; compact metadata never fetches ahead.
use super::*;
#[derive(Clone, Copy, Debug)]
pub(super) struct TestBranch {
    pub value: u64,
    pub offset: u64,
    pub condition: u8,
    pub immediate: bool,
    pub invert: bool,
    pub kind: u8,
    pub amount: u8,
}
#[derive(Clone, Copy, Debug)]
pub(super) struct LoadBranch {
    pub offset: u64,
    pub branch: u64,
    pub size: u8,
    pub nonzero: bool,
    pub wide: bool,
    pub fast: bool,
}
#[derive(Clone, Copy, Debug)]
pub(super) struct Pair2 {
    pub offset: u64,
    pub offset2: u64,
    pub delta: i8,
    pub third: Register,
    pub fourth: Register,
    pub flags: u8,
}
impl Pair2 {
    #[inline(always)]
    pub fn load(self) -> bool {
        self.flags & 1 != 0
    }
    #[inline(always)]
    pub fn writeback(self) -> bool {
        self.flags & 2 != 0
    }
    #[inline(always)]
    pub fn post(self) -> bool {
        self.flags & 4 != 0
    }
    #[inline(always)]
    pub fn writeback2(self) -> bool {
        self.flags & 8 != 0
    }
    #[inline(always)]
    pub fn fast(self) -> bool {
        self.flags & 32 != 0
    }
}
const _: () = assert!(std::mem::size_of::<Pair2>() == 24);
pub(super) fn follow(mut first: Instruction, second: Instruction) -> Option<Instruction> {
    match (first.op, second.op) {
        (Op::LogicalImmediate { opc: 3, value }, Op::ConditionalBranch { offset, condition })
            if first.rd.0 == 33 =>
        {
            first.op = Op::TestFlagsBranch(TestBranch {
                value,
                offset,
                condition,
                immediate: true,
                invert: false,
                kind: 0,
                amount: 0,
            });
        }
        (
            Op::LogicalShift {
                opc: 3,
                invert,
                kind,
                amount,
            },
            Op::ConditionalBranch { offset, condition },
        ) if first.rd.0 == 33 => {
            first.op = Op::TestFlagsBranch(TestBranch {
                value: 0,
                offset,
                condition,
                immediate: false,
                invert,
                kind,
                amount,
            });
        }
        (
            Op::MemoryImmediate {
                addressing: Addressing::Offset(offset),
                size,
                opc: 1,
                vector: false,
            }
            | Op::CheckedMemoryImmediate {
                addressing: Addressing::Offset(offset),
                size,
                opc: 1,
                vector: false,
            },
            Op::CompareBranch {
                offset: branch,
                nonzero,
            },
        ) if matches!(size, 1 | 4 | 8) && first.rd.0 < 31 && first.rd.0 == second.rd.0 => {
            first.op = Op::LoadBranch(LoadBranch {
                offset,
                branch,
                size,
                nonzero,
                wide: second.wide,
                fast: matches!(first.op, Op::MemoryImmediate { .. }),
            });
        }
        (
            Op::Pair {
                offset,
                second: r2,
                load,
                vector: false,
                size: 8,
                signed: false,
                writeback,
                post,
            }
            | Op::CheckedPair {
                offset,
                second: r2,
                load,
                vector: false,
                size: 8,
                signed: false,
                writeback,
                post,
            },
            Op::Pair {
                offset: offset2,
                second: r4,
                load: load2,
                vector: false,
                size: 8,
                signed: false,
                writeback: writeback2,
                post: post2,
            }
            | Op::CheckedPair {
                offset: offset2,
                second: r4,
                load: load2,
                vector: false,
                size: 8,
                signed: false,
                writeback: writeback2,
                post: post2,
            },
        ) if load == load2
            && first.rn.0 == second.rn.0
            && (!load || (first.rd.0 != first.rn.0 && r2.0 != first.rn.0)) =>
        {
            let a = if post { 0 } else { offset };
            let b = (if writeback { offset } else { 0u64 }).wrapping_add(if post2 {
                0
            } else {
                offset2
            });
            let delta = b.wrapping_sub(a) as i64;
            // One complete resident span, including both 16-byte operands.
            if !(-48..=48).contains(&delta) {
                return None;
            }
            let form = Pair2 {
                offset,
                offset2,
                delta: delta as i8,
                third: second.rd,
                fourth: r4,
                flags: load as u8
                    | ((writeback as u8) << 1)
                    | ((post as u8) << 2)
                    | ((writeback2 as u8) << 3)
                    | ((post2 as u8) << 4)
                    | (((matches!(first.op, Op::Pair { .. })
                        && matches!(second.op, Op::Pair { .. })) as u8)
                        << 5),
            };
            first.rm = r2;
            first.op = Op::Pair2(form);
        }
        _ => return None,
    }
    Some(first)
}
#[inline(always)]
pub(super) fn test_flags(
    cpu: &mut Cpu,
    ins: &Instruction,
    form: TestBranch,
    flags: &mut ConditionFlags,
) {
    let rhs = if form.immediate {
        form.value
    } else {
        let value = shifted(
            cpu.slot_read(ins.rm.index()),
            form.kind as u32,
            form.amount as u32,
            ins.wide,
        );
        if form.invert {
            !value
        } else {
            value
        }
    };
    cpu.decoded_logical(ins, rhs, 3, false, flags);
}
#[inline(always)]
pub(super) fn load_taken(value: u64, form: LoadBranch) -> bool {
    ((if form.wide {
        value
    } else {
        value as u32 as u64
    }) != 0)
        == form.nonzero
}
#[inline(always)]
pub(super) fn load_fast<const READER: bool>(
    cpu: &mut Cpu,
    ins: &Instruction,
    form: LoadBranch,
    data: &DataTlb,
) -> Option<u64> {
    let address = cpu.slot_read(ins.rn.index()).wrapping_add(form.offset);
    let read = |pointer: *const u8| unsafe {
        match form.size {
            1 => load_value::<1>(pointer.cast_mut()),
            4 => load_value::<4>(pointer.cast_mut()),
            8 => load_value::<8>(pointer.cast_mut()),
            _ => std::hint::unreachable_unchecked(),
        }
    };
    let value = if READER {
        data.with_read(address, form.size as usize, read)?
    } else {
        read(data.lookup_span::<false>(address, form.size as usize)?)
    } as u64;
    cpu.slot_write(ins.rd.index(), value);
    #[cfg(test)]
    data.load_branch_hits.set(data.load_branch_hits.get() + 1);
    Some(value)
}
#[cold]
#[inline(never)]
pub(super) fn load(
    cpu: &mut Cpu,
    ins: &Instruction,
    form: LoadBranch,
    memory: &mut impl CpuMemory,
    remaining: u64,
    pc: u64,
) -> Result<(u64, u64), CpuFault> {
    let address = cpu.slot_read(ins.rn.index()).wrapping_add(form.offset);
    let value = super::super::load_store::read_operand(memory, address, form.size as usize)
        .map_err(|error| CpuFault::Memory { pc, error })? as u64;
    cpu.slot_write(ins.rd.index(), value);
    Ok(if remaining < 2 {
        (1, pc.wrapping_add(4))
    } else {
        (
            2,
            pc.wrapping_add(if load_taken(value, form) {
                4u64.wrapping_add(form.branch)
            } else {
                8
            }),
        )
    })
}
#[cold]
#[inline(never)]
pub(super) fn pair(
    cpu: &mut Cpu,
    ins: &Instruction,
    memory: &mut impl CpuMemory,
    remaining: u64,
    flags: &mut ConditionFlags,
    pc: u64,
) -> Result<(Event, u64, u64), CpuFault> {
    let Op::Pair2(form) = ins.op else {
        unsafe { std::hint::unreachable_unchecked() }
    };
    cpu.execute_decoded::<_, 23>(&first_pair(ins, form), memory, remaining, flags, pc)
}
pub(super) fn first_pair(ins: &Instruction, form: Pair2) -> Instruction {
    Instruction {
        op: Op::Pair {
            offset: form.offset,
            second: ins.rm,
            size: 8,
            load: form.load(),
            vector: false,
            signed: false,
            writeback: form.writeback(),
            post: form.post(),
        },
        ..*ins
    }
}
#[inline(always)]
pub(super) fn pair_fast<const READER: bool>(
    cpu: &mut Cpu,
    ins: &Instruction,
    form: Pair2,
    data: &DataTlb,
) -> Option<()> {
    let base = cpu.slot_read(ins.rn.index());
    let first_address = base.wrapping_add(if form.post() { 0 } else { form.offset });
    let delta = form.delta as isize;
    let lowest = first_address.wrapping_add(if delta < 0 { delta as u64 } else { 0 });
    let span = 16 + delta.unsigned_abs();
    let cached = if READER {
        if (lowest & 4095) as usize + span > 4096 {
            return None;
        }
        let read = |pointer: *const u8| unsafe {
            (
                load_value::<8>(pointer.cast_mut()) as u64,
                load_value::<8>(pointer.add(8).cast_mut()) as u64,
            )
        };
        // Preserve the two original guarded observations before publishing
        // registers. Overlap and a second-operand residency miss keep their
        // original retry/fault behavior without temporary byte buffers.
        (
            data.with_read(first_address, 16, read)?,
            data.with_read(first_address.wrapping_add(delta as u64), 16, read)?,
        )
    } else {
        ((0, 0), (0, 0))
    };
    let (first, second) = if READER {
        (std::ptr::null_mut(), std::ptr::null_mut())
    } else {
        let pointer = if form.load() {
            data.lookup_span::<false>(lowest, span)?
        } else {
            data.lookup_span::<true>(lowest, span)?
        };
        let first = pointer.wrapping_add(if delta < 0 { delta.unsigned_abs() } else { 0 });
        (first, first.wrapping_offset(delta))
    };
    // The entire span is in one private, borrowed page. Execute writebacks and
    // source reads in original order, including a second store of the new base.
    unsafe {
        let registers = cpu.registers.0.as_mut_ptr();
        if READER {
            cpu.slot_write(ins.rd.index(), cached.0 .0);
            cpu.slot_write(ins.rm.index(), cached.0 .1);
        } else if form.load() {
            transfer_pair::<true>(
                first,
                registers.add(ins.rd.index()),
                registers.add(ins.rm.index()),
            );
        } else {
            transfer_pair::<false>(
                first,
                registers.add(ins.rd.index()),
                registers.add(ins.rm.index()),
            );
        }
    }
    if form.writeback() {
        cpu.slot_write(ins.rn.index(), base.wrapping_add(form.offset));
    }
    unsafe {
        // Reborrow the bank after writeback; no derived raw register pointer is
        // reused across a mutable CPU access.
        let registers = cpu.registers.0.as_mut_ptr();
        if READER {
            cpu.slot_write(form.third.index(), cached.1 .0);
            cpu.slot_write(form.fourth.index(), cached.1 .1);
        } else if form.load() {
            transfer_pair::<true>(
                second,
                registers.add(form.third.index()),
                registers.add(form.fourth.index()),
            );
        } else {
            transfer_pair::<false>(
                second,
                registers.add(form.third.index()),
                registers.add(form.fourth.index()),
            );
        }
    }
    if form.writeback2() {
        cpu.slot_write(
            ins.rn.index(),
            base.wrapping_add(if form.writeback() { form.offset } else { 0 })
                .wrapping_add(form.offset2),
        );
    }
    #[cfg(test)]
    data.pair2_hits.set(data.pair2_hits.get() + 1);
    Some(())
}

#[inline(always)]
unsafe fn transfer_pair<const LOAD: bool>(ram: *mut u8, first: *mut u64, second: *mut u64) {
    // All pointers are disjoint private RAM/CPU slots. Bitwise vector moves
    // avoid carrying two payload GPRs across the preserve-none tail arguments.
    #[cfg(target_arch = "aarch64")]
    unsafe {
        if LOAD {
            std::arch::asm!("ldr q0, [{ram}]", "str d0, [{first}]", "dup v1.2d, v0.d[1]", "str d1, [{second}]",
                ram=in(reg) ram, first=in(reg) first, second=in(reg) second,
                out("v0") _, out("v1") _, options(nostack, preserves_flags));
        } else {
            std::arch::asm!("ldr d0, [{first}]", "ldr d1, [{second}]", "ins v0.d[1], v1.d[0]", "str q0, [{ram}]",
                ram=in(reg) ram, first=in(reg) first, second=in(reg) second,
                out("v0") _, out("v1") _, options(nostack, preserves_flags));
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    unsafe {
        if LOAD {
            let a = load_value::<8>(ram) as u64;
            let b = load_value::<8>(ram.add(8)) as u64;
            first.write(a);
            second.write(b);
        } else {
            store_value::<8>(ram, first.read() as u128);
            store_value::<8>(ram.add(8), second.read() as u128);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{Memory, Permissions};
    fn memory(words: &[u32], pages: u64) -> Memory {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.map(0x4000, PAGE_SIZE * pages, Permissions::RW).unwrap();
        for (i, w) in words.iter().enumerate() {
            m.write_array(0x1000 + i as u64 * 4, w.to_le_bytes())
                .unwrap();
        }
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        for i in 0..PAGE_SIZE * pages / 8 {
            m.write_array(
                0x4000 + i * 8,
                (i.wrapping_mul(0x1234567800010001)).to_le_bytes(),
            )
            .unwrap();
        }
        m
    }
    fn cpu(base: u64) -> Cpu {
        let mut c = Cpu::new(0x1000, base);
        for r in 0..31 {
            c.set_x(r, (r as u64).wrapping_mul(0xf010000023));
        }
        c.set_x(9, 3);
        c.set_x(10, base);
        c.set_x(11, 0x4000);
        c.set_nzcv(15);
        c
    }
    fn compare(
        actual: &mut impl CpuMemory,
        expected: &mut Memory,
        initial: &Cpu,
        budget: u64,
    ) -> (usize, usize) {
        let mut engine = crate::Engine::default();
        for enabled in [true, false, true] {
            for _warm in 0..2 {
                let mut c = initial.clone();
                c.set_interpreter_fusion(enabled);
                let mut oracle = initial.clone();
                for _slice in 0..32 {
                    let a = c.run_with_engine(&mut engine, actual, budget);
                    let b = oracle.run_reference(expected, budget);
                    assert_eq!(
                        format!("{a:?}"),
                        format!("{b:?}"),
                        "budget={budget} fusion={enabled}"
                    );
                    assert_eq!(
                        c.architectural_state(),
                        oracle.architectural_state(),
                        "budget={budget} fusion={enabled}"
                    );
                    if !matches!(a, SliceOutcome::Yield { .. }) {
                        break;
                    }
                }
                let mut a = vec![0; 4096];
                let mut b = vec![0; 4096];
                actual.read(0x4000, &mut a).unwrap();
                expected.read(0x4000, &mut b).unwrap();
                assert_eq!(a, b, "RAM budget={budget} fusion={enabled}");
            }
        }
        let d = engine.decoded.data.as_ref().unwrap();
        (d.load_branch_hits.get(), d.pair2_hits.get())
    }
    fn check(words: &[u32], initial: &Cpu, pages: u64) -> (usize, usize) {
        let mut hits = (0, 0);
        for budget in (1..=16).chain([1024, 2048]) {
            let mut m = memory(words, pages);
            let mut oracle = memory(words, pages);
            let h = compare(&mut m, &mut oracle, initial, budget);
            hits.0 += h.0;
            hits.1 += h.1;
            let mut root = memory(words, pages);
            let mut oracle = memory(words, pages);
            let mut view = root.parallel_view(&mut Default::default()).unwrap();
            assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
            let h = compare(&mut view, &mut oracle, initial, budget);
            hits.0 += h.0;
            hits.1 += h.1;
        }
        hits
    }
    fn tail(first: u32, second: u32) -> [u32; 6] {
        [
            first, second, 0xd503201f, 0x71000529, 0x54ffff81, 0xd4000001,
        ]
    }
    #[test]
    fn tst_branch_fusion_preserves_every_condition_width_shift_and_exact_credit() {
        for wide in [false, true] {
            for condition in 0..16 {
                for (rn, rm) in [(0, 1), (31, 31), (30, 0)] {
                    for kind in 0..4 {
                        for invert in [false, true] {
                            let amount = if wide { 63 } else { 31 };
                            let first = 0x6a00001f
                                | ((wide as u32) << 31)
                                | ((invert as u32) << 21)
                                | (kind << 22)
                                | (amount << 10)
                                | (rm << 16)
                                | (rn << 5);
                            let branch = 0x54000040 | condition;
                            let fused =
                                follow(Instruction::decode(first), Instruction::decode(branch))
                                    .unwrap();
                            let row = CompactInst::pack(fused, 7);
                            assert_eq!(row.tag, 53);
                            check(&tail(first, branch), &cpu(0x4100), 2);
                        }
                    }
                }
                for mask in [0u32, 0x1000, 0x7c00, 0xfc00] {
                    let first = 0x7200001f
                        | ((wide as u32) << 31)
                        | (if wide { 1 << 22 } else { 0 })
                        | mask;
                    if matches!(Instruction::decode(first).op, Op::LogicalImmediate { .. }) {
                        check(&tail(first, 0x54000040 | condition), &cpu(0x4100), 2);
                    }
                }
            }
        }
        // Backward branch displacement is packed independently from a full u64 mask.
        for offset in [4u64, 0x0f_fffc, 0xffff_ffff_fff0_0000, u64::MAX - 3] {
            let mut ins = Instruction::decode(0xf240001f);
            ins.op = Op::TestFlagsBranch(TestBranch {
                value: 0xff00ff00ff00ff00,
                offset,
                condition: 15,
                immediate: true,
                invert: false,
                kind: 0,
                amount: 0,
            });
            let row = CompactInst::pack(ins, 9);
            let decoded = row.expand::<53>(0);
            let Op::TestFlagsBranch(form) = decoded.op else {
                panic!("tag")
            };
            assert_eq!(form.value, 0xff00ff00ff00ff00);
            assert_eq!(form.offset, offset);
        }
    }
    #[test]
    fn load_cbz_fusion_uses_loaded_width_and_preserves_fault_destinations() {
        let mut total_hits = 0;
        for size in [1u32, 4, 8] {
            for offset in [0, 8, 255] {
                for nonzero in [false, true] {
                    for branch_wide in [false, true] {
                        let first =
                            0x39400000 | (size.trailing_zeros() << 30) | (offset << 10) | (10 << 5);
                        let second =
                            0x34000040 | ((branch_wide as u32) << 31) | ((nonzero as u32) << 24);
                        total_hits += check(&tail(first, second), &cpu(0x4100), 2).0;
                    }
                }
            }
        }
        assert!(total_hits > 0);
        for address in [0x4fff, 0x5000, 0x4ffc, 0xab00_0000_0000_4ffc] {
            check(&tail(0xf9400140, 0xb4000040), &cpu(address), 1);
        }
        // A 64-bit nonzero value with zero low W bits must take CBZ W0.
        let mut m = memory(&tail(0xf9400140, 0x34000040), 1);
        let mut oracle = memory(&tail(0xf9400140, 0x34000040), 1);
        for p in [&mut m, &mut oracle] {
            p.write_array(0x4100, (1u64 << 40).to_le_bytes()).unwrap();
        }
        compare(&mut m, &mut oracle, &cpu(0x4100), 2048);
    }
    fn pair(load: bool, rn: u32, r1: u32, r2: u32, offset: i32, mode: u32) -> u32 {
        0xa8000000
            | ((load as u32) << 22)
            | (mode << 23)
            | (((offset / 8) as u32 & 127) << 15)
            | (r2 << 10)
            | (rn << 5)
            | r1
    }
    #[test]
    fn pair2_fusion_matches_aliases_writeback_overlap_zero_sp_and_cross_page_faults() {
        let mut total_hits = 0;
        for load in [false, true] {
            for rn in [10, 31] {
                for regs in [(0, 1, 2, 3), (31, 31, 31, 31), (0, 1, 0, 1), (0, 1, 10, 2)] {
                    for (offset, mode, offset2, mode2) in [
                        (0, 2, 16, 2),
                        (-32, 3, 16, 2),
                        (32, 1, -16, 2),
                        (0, 2, 8, 2),
                        (0, 2, -16, 2),
                        (0, 2, 16, 1),
                    ] {
                        let a = pair(load, rn, regs.0, regs.1, offset, mode);
                        let b = pair(load, rn, regs.2, regs.3, offset2, mode2);
                        if matches!(Instruction::decode(b).op, Op::FallbackWrite) {
                            continue;
                        }
                        let words = [a, b, 0x71000529, 0x54ffffa1, 0xd4000001];
                        total_hits += check(&words, &cpu(0x4100), 2).1;
                    }
                }
            }
            let words = [
                pair(load, 10, 0, 1, 0, 2),
                pair(load, 10, 2, 3, 16, 2),
                0xd4000001,
            ];
            check(&words, &cpu(0x4ff0), 1);
        }
        assert!(total_hits > 0);
        // A first load of the base cannot be fused across the dependent address.
        let a = Instruction::decode(pair(true, 10, 10, 1, 0, 2));
        let b = Instruction::decode(pair(true, 10, 2, 3, 16, 2));
        assert!(follow(a, b).is_none());
    }
    #[test]
    fn pair2_cold_admission_respects_active_exclusive_granules() {
        for overlapping in [false, true] {
            let words = [
                0xc85f7d60,
                pair(false, 10, 1, 2, 0, 2),
                pair(false, 10, 3, 4, 16, 2),
                0xc8057d62,
                0x71000529,
                0x54ffff61,
                0xd4000001,
            ];
            check(&words, &cpu(if overlapping { 0x4000 } else { 0x4040 }), 1);
        }
    }
    #[test]
    fn load_cbz_alias_and_mode_changes_reuse_reached_pages_without_stale_options() {
        let words = tail(0xf9400000, 0xb5000040); // LDR X0,[X0]; CBNZ X0.
        let mut memory = memory(&words, 1);
        memory.write_array(0x4100, 0x4100u64.to_le_bytes()).unwrap();
        let mut engine = crate::Engine::default();
        for (enabled, extensions) in [
            (true, true),
            (false, true),
            (true, false),
            (false, false),
            (true, true),
        ] {
            let mut actual = cpu(0x4100);
            actual.set_x(0, 0x4100);
            let mut oracle = actual.clone();
            actual.set_interpreter_fusion(enabled);
            actual.set_interpreter_cached_extensions(extensions);
            let before = engine
                .decoded
                .data
                .as_ref()
                .map_or(0, |d| d.load_branch_hits.get());
            let a = actual.run_with_engine(&mut engine, &mut memory, 2048);
            let b = oracle.run_reference(&mut memory, 2048);
            assert_eq!(format!("{a:?}"), format!("{b:?}"));
            assert_eq!(actual.architectural_state(), oracle.architectural_state());
            assert_eq!(
                engine.decoded.data.as_ref().unwrap().load_branch_hits.get() > before,
                enabled
            );
        }
        // A base/destination alias follows different pages and carries tagged pointers.
        let mut memory = self::memory(&words, 2);
        memory
            .write_array(0x4100, 0xab00_0000_0000_5100u64.to_le_bytes())
            .unwrap();
        memory
            .write_array(0x5100, 0xcd00_0000_0000_4200u64.to_le_bytes())
            .unwrap();
        memory.write_array(0x4200, 0u64.to_le_bytes()).unwrap();
        for budget in (1..=16).chain([2048]) {
            let mut actual = cpu(0x4100);
            actual.set_x(0, 0x4100);
            let mut oracle = actual.clone();
            let mut engine = crate::Engine::default();
            loop {
                let a = actual.run_with_engine(&mut engine, &mut memory, budget);
                let b = oracle.run_reference(&mut memory, budget);
                assert_eq!(format!("{a:?}"), format!("{b:?}"));
                assert_eq!(actual.architectural_state(), oracle.architectural_state());
                if !matches!(a, SliceOutcome::Yield { .. }) {
                    break;
                }
            }
        }
    }
    #[test]
    fn warmed_pair2_code_stores_refetch_after_each_original_instruction() {
        let words = [
            pair(false, 10, 0, 1, 0, 2),
            pair(false, 10, 2, 3, 16, 2),
            0xd4000001,
        ];
        for base in [0x1004, 0x0ff0] {
            for budget in (1..=16).chain([2048]) {
                let mut actual = memory(&words, 1);
                let mut expected = memory(&words, 1);
                for m in [&mut actual, &mut expected] {
                    m.map(0, PAGE_SIZE, Permissions::RW).unwrap();
                    m.protect(
                        0x1000,
                        PAGE_SIZE,
                        Permissions {
                            read: true,
                            write: true,
                            execute: true,
                        },
                    )
                    .unwrap();
                }
                let mut engine = crate::Engine::default();
                let mut warm = cpu(0x4100);
                warm.run_with_engine(&mut engine, &mut actual, 2048);
                let mut oracle = cpu(0x4100);
                oracle.run_reference(&mut expected, 2048);
                let mut c = cpu(base);
                let mut oracle = c.clone();
                for state in [&mut c, &mut oracle] {
                    state.set_x(0, 0xd503201fd4200000);
                    state.set_x(1, 0xd503201fd503201f);
                    state.set_x(2, 0xd503201fd503201f);
                    state.set_x(3, 0xd503201fd4200000);
                }
                loop {
                    let a = c.run_with_engine(&mut engine, &mut actual, budget);
                    let b = oracle.run_reference(&mut expected, budget);
                    assert_eq!(format!("{a:?}"), format!("{b:?}"));
                    assert_eq!(c.architectural_state(), oracle.architectural_state());
                    if !matches!(a, SliceOutcome::Yield { .. }) {
                        break;
                    }
                }
                assert_eq!(c.pc, if base == 0x1004 { 0x1004 } else { 0x1008 });
            }
        }
    }
    #[test]
    fn fusion_never_fetches_an_unreached_neighbor_or_crosses_a_code_page() {
        let first = 0xf9400140u32;
        let mut m = memory(&[], 1);
        m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write_array(0x1ffc, first.to_le_bytes()).unwrap();
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut expected = m.clone();
        let mut c = cpu(0x4100);
        c.pc = 0x1ffc;
        let mut oracle = c.clone();
        let a = c.run_slice(&mut m, 2048);
        let b = oracle.run_reference(&mut expected, 2048);
        assert_eq!(format!("{a:?}"), format!("{b:?}"));
        assert_eq!(c.architectural_state(), oracle.architectural_state());
        assert_eq!(c.pc, 0x2000);
    }
}
