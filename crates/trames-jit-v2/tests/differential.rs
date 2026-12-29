// SPDX-License-Identifier: GPL-3.0-or-later
#![recursion_limit = "512"]
use trames_engine::{Cpu as Backend, SliceOutcome};
use trames_execution::{Aarch64State, Registers};
use trames_jit_v2::{Cpu, Engine, NATIVE_COMPILED};
use trames_memory::{Memory, Permissions, PAGE_SIZE};

fn memory(words: &[u32]) -> Memory {
    let mut m = Memory::default();
    m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    for (i, word) in words.iter().enumerate() {
        m.write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
            .unwrap();
    }
    m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    m.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
    m
}
fn initial() -> Aarch64State {
    let mut s = Aarch64State {
        pc: 0x1000,
        sp: 0x2ff0,
        nzcv: 0xb0000000,
        tpidr_el0: 0x123456789,
        tpidr2_el0: 0xfedcba,
        fpsr: 0x10,
        ..Default::default()
    };
    let mut seed = 0x1234567812345678u64;
    for r in &mut s.registers {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        *r = seed;
    }
    for (i, r) in s.vectors.iter_mut().enumerate() {
        *r = ((i as f64 + 0.125).to_bits() as u128) * ((1u128 << 64) + 1);
    }
    s
}
fn compare(words: &[u32], state: &Aarch64State, budget: u64) -> Engine {
    compare_with_data(words, state, budget, false)
}
fn compare_with_data(
    words: &[u32],
    state: &Aarch64State,
    budget: u64,
    initialized: bool,
) -> Engine {
    let mut a = memory(words);
    let mut b = memory(words);
    if initialized {
        let data: Vec<u8> = (0..PAGE_SIZE).map(|i| 0x80 | i as u8).collect();
        a.write(0x2000, &data).unwrap();
        b.write(0x2000, &data).unwrap();
    }
    let mut cpu = Cpu::new(0, 0);
    let mut reference = trames_interpreter::Cpu::new(0, 0);
    cpu.restore_architectural_state(state);
    reference.restore_architectural_state(state);
    let mut engine = Engine::default();
    engine.set_statistics(true);
    let actual = cpu.run_cooperative(&mut engine, &mut a, budget);
    let expected = reference.run_slice(&mut b, budget);
    assert_eq!(format!("{actual:?}"), format!("{expected:?}"), "{words:x?}");
    assert_eq!(
        cpu.architectural_state(),
        reference.architectural_state(),
        "{words:x?}"
    );
    assert_eq!(cpu.fault_retired(), reference.fault_retired(), "{words:x?}");
    let mut aa = [0u8; PAGE_SIZE as usize];
    let mut bb = aa;
    a.read(0x2000, &mut aa).unwrap();
    b.read(0x2000, &mut bb).unwrap();
    if let Some(at) = aa.iter().zip(&bb).position(|(a, b)| a != b) {
        panic!(
            "memory difference {words:x?} at {at:x}: {} != {}",
            aa[at], bb[at]
        );
    }
    engine
}

#[test]
fn resident_cold_sp_zero_flags_and_lazy_fp_match_whole_state() {
    // ADDS cold/cold/cold; MADD three cold sources + distinct cold destination;
    // ADD SP; SUBS XZR,SP; MOVK; FADD; integer after FP; SVC.
    let words = [
        0xab0e01ac, 0x9b0e3daf, 0x910043ff, 0xf10003ff, 0xf2b579b2, 0x1e622820, 0x8b1c037e,
        0xd4000001,
    ];
    let engine = compare(&words, &initial(), 100);
    if NATIVE_COMPILED {
        assert_eq!(engine.stats.native_instructions, words.len() as u64);
        assert_eq!(engine.stats.fallback_instructions, 0);
    }
}

#[test]
fn fp_arithmetic_preserves_software_modeled_control_and_sticky_status_bits() {
    for fpcr in [0, 1 << 22, 2 << 22, 3 << 22, 1 << 24, 1 << 25, 0x80000000] {
        let mut s = initial();
        s.fpcr = fpcr;
        s.fpsr = 0x80000010;
        compare(&[0x1e622820, 0x1e621820, 0x1e623820, 0xd4000001], &s, 100);
    }
}

#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
#[test]
fn entry_preserves_host_fp_environment() {
    let mut m = memory(&[0x1e622820, 0x1e621820, 0xd4000001]);
    let mut cpu = Cpu::new(0, 0);
    let mut s = initial();
    s.fpcr = (1 << 24) | (2 << 22);
    s.fpsr = 0x1f;
    cpu.restore_architectural_state(&s);
    let mut engine = Engine::default();
    unsafe {
        let (fpcr, fpsr): (u64, u64);
        std::arch::asm!("mrs {a}, fpcr", "mrs {b}, fpsr", a = out(reg) fpcr, b = out(reg) fpsr, options(nomem, nostack, preserves_flags));
        let outcome = cpu.run_cooperative(&mut engine, &mut m, 100);
        let (after_fpcr, after_fpsr): (u64, u64);
        std::arch::asm!("mrs {a}, fpcr", "mrs {b}, fpsr", a = out(reg) after_fpcr, b = out(reg) after_fpsr, options(nomem, nostack, preserves_flags));
        assert!(matches!(outcome, SliceOutcome::Syscall { instructions: 3 }));
        assert_eq!((after_fpcr, after_fpsr), (fpcr, fpsr));
    }
}

#[test]
fn all_integer_register_aliases_and_flags() {
    for d in 0..32 {
        for n in [0, 12, 13, 14, 15, 16, 17, 18, 27, 28, 29, 30, 31] {
            for base in [0x8b000000, 0xab000000, 0xca000000, 0x9a800000, 0x9b000000] {
                let word =
                    base | (14 << 16) | ((13 << 10) * u32::from(base == 0x9b000000)) | (n << 5) | d;
                compare(&[word, 0xd4000001], &initial(), 100);
            }
        }
    }
}

#[test]
fn precise_mode_never_enters_generated_code() {
    let mut m = memory(&[0x91000400, 0x91000400, 0xd4000001]);
    let mut cpu = Cpu::new(0x1000, 0x2ff0);
    let mut engine = Engine::default();
    engine.set_statistics(true);
    assert!(matches!(
        cpu.run(&mut engine, &mut m, 1),
        SliceOutcome::Yield { instructions: 1 }
    ));
    assert_eq!(cpu.x(0), 1);
    assert_eq!(cpu.pc(), 0x1004);
    assert_eq!(engine.stats.native_entries, 0);
}

#[test]
fn fallback_fault_and_native_hlt_preserve_dirty_prefix_and_pc() {
    compare(&[0x91000400, 0, 0xd4000001], &initial(), 100);
    compare(&[0x91000400, 0xd4200000], &initial(), 100);
    let mut m = memory(&[0x91000400, 0xd44a8a40]);
    let mut cpu = Cpu::new(0x1000, 0x2ff0);
    cpu.set_native_calls(true);
    assert!(matches!(
        cpu.run_cooperative(&mut Engine::default(), &mut m, 100),
        SliceOutcome::NativeCall {
            instructions: 1,
            pc: 0x1004,
            ..
        }
    ));
    assert_eq!(cpu.x(0), 1);
    assert_eq!(cpu.pc(), 0x1004);
}

#[test]
fn conditional_and_indirect_exits_do_not_damage_flags_or_lr_source() {
    for flags in 0..16 {
        let mut s = initial();
        s.nzcv = flags << 28;
        for cond in 0..16 {
            compare(&[0x54000040 | cond], &s, 1);
        }
        for r in [0, 12, 17, 18, 27, 30, 31] {
            for base in [0xb4000040, 0xb5000040, 0xb6f80040, 0xb7f80040] {
                compare(&[base | r], &s, 1);
            }
        }
    }
    for r in [0, 12, 18, 27, 30] {
        compare(&[0xd63f0000 | (r << 5)], &initial(), 1);
        compare(&[0xd65f0000 | (r << 5)], &initial(), 1);
    }
}

#[test]
fn mutable_code_is_refetched_and_old_interrupts_are_inert() {
    let mut m = memory(&[0x91000400, 0xd4000001]);
    let mut cpu = Cpu::new(0x1000, 0x2ff0);
    let mut engine = Engine::default();
    let stale = Cpu::begin_execution(&mut engine).unwrap().unwrap();
    Cpu::finish_execution(&mut engine);
    Cpu::begin_execution(&mut engine).unwrap();
    stale.request_exit();
    cpu.run_cooperative(&mut engine, &mut m, 100);
    assert_eq!(cpu.x(0), 1);
    m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write_array(0x1000, 0x91000800u32.to_le_bytes()).unwrap();
    m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    cpu.set_pc(0x1000);
    cpu.run_cooperative(&mut engine, &mut m, 100);
    assert_eq!(cpu.x(0), 3);
    if NATIVE_COMPILED {
        let stop = Cpu::execution_interrupt(&mut engine).unwrap().unwrap();
        stop.request_exit();
        cpu.set_pc(0x1000);
        assert!(matches!(
            cpu.run_cooperative(&mut engine, &mut m, 100),
            SliceOutcome::Yield { instructions: 0 }
        ));
        assert_eq!(cpu.x(0), 3);
    }
}

#[test]
fn vector_memory_widths_address_modes_and_guard_edge_preserve_full_state() {
    for scale in 0..=4 {
        for load in [0, 1] {
            let format = if scale == 4 { 1 << 23 } else { scale << 30 } | (load << 22);
            for (rn, rt) in [(0, 0), (12, 18), (31, 31)] {
                for base in [0xab00_0000_0000_2400, 0x2ff8, 0x4000] {
                    let mut s = initial();
                    if rn == 31 {
                        s.sp = base;
                    } else {
                        s.registers[rn as usize] = base;
                    }
                    s.registers[17] = 1;
                    for address in [
                        0x3d000000 | (3 << 10),
                        0x3c200800 | (17 << 16) | (3 << 13) | (1 << 12),
                        0x3c000000 | (511 << 12),
                        0x3c000400 | (16 << 12),
                        0x3c000c00 | (496 << 12),
                    ] {
                        compare_with_data(
                            &[address | format | (rn << 5) | rt, 0xd4000001],
                            &s,
                            100,
                            true,
                        );
                    }
                }
            }
        }
    }
    let mut s = initial();
    s.registers[0] = (1 << 34) - 16;
    // The maximum Q immediate plus its 16-byte operand fits the 64KiB guard span.
    compare_with_data(&[0x3dfffc00, 0xd4000001], &s, 100, true);
    s.registers[0] = 0x2400;
    let engine = compare_with_data(&[0x3d80001f, 0x3dc00000, 0xd4000001], &s, 100, true);
    if NATIVE_COMPILED {
        assert_eq!(engine.stats.fallback_instructions, 0);
    }
}

#[test]
fn conditional_compare_preserves_immediate_rhs_and_both_flag_paths() {
    for flags in 0..16 {
        for condition in 0..16 {
            for (rn, rm) in [(0, 1), (12, 18), (31, 31)] {
                for template in [
                    0x3a400000, 0x7a400000, 0xba400000, 0xfa400000, 0x3a400800, 0x7a400800,
                    0xba400800, 0xfa400800,
                ] {
                    let mut s = initial();
                    s.nzcv = flags << 28;
                    let word = template | (rm << 16) | (condition << 12) | (rn << 5) | 9;
                    let engine = compare(&[word, 0xd4000001], &s, 100);
                    if NATIVE_COMPILED {
                        assert_eq!(engine.stats.fallback_instructions, 0);
                    }
                }
            }
        }
    }
}

#[test]
fn paired_memory_commits_both_registers_and_writeback_only_after_success() {
    for op in [0, 1, 2] {
        for load in [0, 1] {
            for mode in 0..4 {
                if op == 1 && (load == 0 || mode == 0) {
                    continue;
                }
                for (rn, rt, rt2) in [
                    (1, 2, 3),
                    (12, 13, 18),
                    (31, 17, 14),
                    (18, 31, 31),
                    (2, 2, 3),
                ] {
                    for imm in [-64i32, -1, 0, 63] {
                        for base in [0xab00_0000_0000_2400, 0x2ffc, 0x4000] {
                            let mut s = initial();
                            if rn == 31 {
                                s.sp = base;
                            } else {
                                s.registers[rn as usize] = base;
                            }
                            let word = 0x28000000
                                | (op << 30)
                                | (load << 22)
                                | (mode << 23)
                                | (((imm as u32) & 127) << 15)
                                | (rt2 << 10)
                                | (rn << 5)
                                | rt;
                            compare_with_data(&[word, 0xd4000001], &s, 100, true);
                        }
                    }
                }
            }
        }
    }
    let mut s = initial();
    s.registers[0] = 0x2400;
    let engine = compare_with_data(&[0xa9bf340c, 0xa8c1340c, 0xd4000001], &s, 100, true);
    if NATIVE_COMPILED {
        assert_eq!(engine.stats.fallback_instructions, 0);
    }
}

#[test]
fn indexed_scalar_memory_preserves_extensions_aliases_writeback_and_fault_state() {
    let compare =
        |words: &[u32], state: &Aarch64State, budget| compare_with_data(words, state, budget, true);
    for size in 0..4 {
        for op in 0..4 {
            if op == 2 && size == 3 || op == 3 && size >= 2 {
                continue;
            }
            for (rn, rm, rt) in [
                (1, 2, 3),
                (12, 13, 14),
                (18, 18, 18),
                (31, 17, 31),
                (2, 31, 12),
            ] {
                for option in [2, 3, 6, 7] {
                    for shift in [0, 1] {
                        let mut s = initial();
                        if rn != 31 {
                            s.registers[rn as usize] = 0xab00_0000_0000_2400;
                        }
                        s.sp = 0x2400;
                        if rm != 31 && rm != rn {
                            s.registers[rm as usize] = if option >= 6 { u64::MAX - 3 } else { 5 };
                        }
                        let word = 0x38200800
                            | (size << 30)
                            | (op << 22)
                            | (rm << 16)
                            | (option << 13)
                            | (shift << 12)
                            | (rn << 5)
                            | rt;
                        compare(&[word, 0xd4000001], &s, 100);
                    }
                }
            }
            for (rn, rt) in [(1, 2), (12, 18), (31, 13), (17, 31)] {
                for mode in [1, 3] {
                    for offset in [-256i32, -8, 0, 255] {
                        for base in [0xab00_0000_0000_2400, 0x4000] {
                            let mut s = initial();
                            if rn == 31 {
                                s.sp = base;
                            } else {
                                s.registers[rn as usize] = base;
                            }
                            let word = 0x38000000
                                | (size << 30)
                                | (op << 22)
                                | (((offset as u32) & 511) << 12)
                                | (mode << 10)
                                | (rn << 5)
                                | rt;
                            compare(&[word, 0xd4000001], &s, 100);
                        }
                    }
                }
            }
        }
    }
    // Guest index crosses the 16GiB arena bound: never truncate it into a low page.
    let mut s = initial();
    s.registers[0] = 0x2400;
    s.registers[1] = 1 << 34;
    compare(&[0xf8616802, 0xd4000001], &s, 100);
    s.registers[1] = 8;
    let words = [0xf8616802, 0xf8008402, 0xd4000001];
    compare(&words, &s, 100);
    let mut m = memory(&words);
    m.write_array(0x2408, 42u64.to_le_bytes()).unwrap();
    let mut cpu = Cpu::new(0, 0);
    cpu.restore_architectural_state(&s);
    let mut engine = Engine::default();
    engine.set_statistics(true);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut m, 100),
        SliceOutcome::Syscall { instructions: 3 }
    ));
    if NATIVE_COMPILED {
        assert_eq!(engine.stats.fallback_instructions, 0);
    }
}

#[test]
fn fastmem_loads_stores_tags_cold_registers_and_guard_faults() {
    for base in [
        0x2000,
        0x2001,
        0x2ff8,
        0x2ffc,
        0,
        0x4000,
        1u64 << 34,
        0xab00000000002000,
    ] {
        for rn in [0, 12, 17, 18, 27, 30, 31] {
            for rt in [1, 12, 16, 18, 28, 31] {
                for template in [
                    0x39000000, 0x39400000, 0x39800000, 0x39c00000, 0x79000000, 0x79400000,
                    0x79800000, 0x79c00000, 0xb9000000, 0xb9400000, 0xb9800000, 0xf9000000,
                    0xf9400000, 0xf81ff000, 0xf85ff000,
                ] {
                    let mut s = initial();
                    if rn == 31 {
                        s.sp = base;
                    } else {
                        s.registers[rn as usize] = base;
                    }
                    compare(&[template | (rn << 5) | rt, 0xd4000001], &s, 100);
                }
            }
        }
    }
}

#[test]
fn fastmem_really_projects_canonical_ram_without_interpreter_retirement() {
    if !NATIVE_COMPILED {
        return;
    }
    let mut s = initial();
    s.registers[0] = 0x2000;
    // Prepopulate the protected mapping, as a prior checked access would.
    let mut m = memory(&[0xf9000001, 0xf9400002, 0xd4000001]);
    m.write_array(0x2000, 0x1234u64.to_le_bytes()).unwrap();
    let mut cpu = Cpu::new(0, 0);
    cpu.restore_architectural_state(&s);
    let mut engine = Engine::default();
    engine.set_statistics(true);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut m, 100),
        SliceOutcome::Syscall { instructions: 3 }
    ));
    assert_eq!(cpu.x(2), s.registers[1]);
    // A 16KiB host cannot project this partially mapped granule; fallback is
    // intentional. The 4KiB development host must exercise real hardware RAM.
    if trames_memory::host_mapping_granule() == 4096 {
        assert_eq!(engine.stats.fallback_instructions, 0, "{:?}", engine.stats);
        assert!(engine.stats.fastmem_projections > 0, "{:?}", engine.stats);
    }
}

#[test]
fn existing_scalar_encoding_corpus_matches_reference() {
    if !NATIVE_COMPILED {
        return;
    }
    let valid = include_str!("../../../docs/validation/jit-scalars-20261128/execution.words");
    let invalid = include_str!("../../../docs/validation/jit-scalars-20261128/rejected.words");
    let mut engine = Engine::default();
    engine.set_statistics(true);
    let mut a = memory(&[]);
    let mut b = memory(&[]);
    let s = initial();
    for line in valid.lines().chain(invalid.lines()) {
        let word = u32::from_str_radix(line.split_whitespace().next().unwrap(), 16).unwrap();
        for m in [&mut a, &mut b] {
            m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
            m.write_array(0x1000, word.to_le_bytes()).unwrap();
            m.write_array(0x1004, 0xd4000001u32.to_le_bytes()).unwrap();
            m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        }
        let mut cpu = Cpu::new(0, 0);
        cpu.restore_architectural_state(&s);
        let mut reference = trames_interpreter::Cpu::new(0, 0);
        reference.restore_architectural_state(&s);
        let actual = cpu.run_cooperative(&mut engine, &mut a, 100);
        let expected = reference.run_slice(&mut b, 100);
        assert_eq!(format!("{actual:?}"), format!("{expected:?}"), "{line}");
        assert_eq!(
            cpu.architectural_state(),
            reference.architectural_state(),
            "{line}"
        );
        assert_eq!(cpu.fault_retired(), reference.fault_retired(), "{line}");
    }
    assert!(
        engine.stats.native_instructions > 100_000,
        "{:?}",
        engine.stats
    );
}

#[test]
fn materialized_cross_page_stores_and_permission_changes_match_memory_bytes() {
    for permissions in [Permissions::RW, Permissions::RX] {
        let words = [0xf9000001, 0xd4000001];
        let mut a = memory(&words);
        let mut b = memory(&words);
        for m in [&mut a, &mut b] {
            m.write(0x2000, &[0x55; PAGE_SIZE as usize]).unwrap();
            m.protect(0x2000, PAGE_SIZE, permissions).unwrap();
        }
        let mut s = initial();
        s.registers[0] = 0x2ffc;
        let mut cpu = Cpu::new(0, 0);
        cpu.restore_architectural_state(&s);
        let mut reference = trames_interpreter::Cpu::new(0, 0);
        reference.restore_architectural_state(&s);
        let actual = cpu.run_cooperative(&mut Engine::default(), &mut a, 100);
        let expected = reference.run_slice(&mut b, 100);
        assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
        let mut aa = [0; PAGE_SIZE as usize];
        let mut bb = aa;
        a.read(0x2000, &mut aa).unwrap();
        b.read(0x2000, &mut bb).unwrap();
        if let Some(at) = aa.iter().zip(&bb).position(|(a, b)| a != b) {
            panic!(
                "memory difference {words:x?} at {at:x}: {} != {}",
                aa[at], bb[at]
            );
        }
        assert_eq!(cpu.architectural_state(), reference.architectural_state());
    }
}

#[test]
fn packed_successors_recover_and_refetch_changed_guest_code() {
    // B to the load block, then B to the arithmetic/SVC block. All three are
    // discovered before publishing the root, but each dispatch rechecks bytes.
    let mut m = memory(&[
        0x14000002, 0, 0xf9400001, 0x14000002, 0, 0x91000422, 0xd4000001,
    ]);
    m.write_array(0x2000, 41u64.to_le_bytes()).unwrap();
    let mut cpu = Cpu::new(0x1000, 0x2ff0);
    cpu.set_x(0, 0x2000);
    let mut engine = Engine::default();
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut m, 100),
        SliceOutcome::Syscall { instructions: 5 }
    ));
    assert_eq!(cpu.x(2), 42);
    m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write_array(0x1014, 0x91000822u32.to_le_bytes()).unwrap();
    m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    cpu.set_pc(0x1000);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut m, 100),
        SliceOutcome::Syscall { instructions: 5 }
    ));
    assert_eq!(cpu.x(2), 43);
}

#[test]
fn reserved_add_and_multiply_encodings_exit_through_guest_fault_boundary() {
    for word in [
        0x11800000, 0x11ffffff, 0x91800000, 0x91ffffff, 0x1b200000, 0x1be00000, 0x9b600000,
        0x9b800000, 0x9be00000, 0x9b40fc00, 0x9bc0fc00,
    ] {
        compare(&[word, 0xd4000001], &initial(), 100);
    }
}

#[test]
fn linked_backedge_runs_without_rust_dispatch() {
    let mut m = memory(&[0xd2807d00, 0x91000421, 0xf1000400, 0x54ffffc1, 0xd4000001]);
    let mut cpu = Cpu::new(0x1000, 0x2ff0);
    let mut engine = Engine::default();
    engine.set_statistics(true);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut m, 10_000),
        SliceOutcome::Syscall { instructions: 3002 }
    ));
    assert_eq!(cpu.x(1), 1000);
    if NATIVE_COMPILED {
        assert_eq!(engine.stats.native_entries, 1);
    }
}

#[test]
fn linked_nested_calls_preserve_stack_lr_across_cold_registers_and_fp() {
    let words = [
        0x94000002, 0xd4000001, 0xaa1e03f4, 0x94000004, 0xaa1403fe, 0xd65f03c0, 0xd503201f,
        0x9100058c, 0x1e622820, 0xd65f03c0,
    ];
    let engine = compare(&words, &initial(), 100);
    if NATIVE_COMPILED {
        assert_eq!(engine.stats.native_entries, 1);
    }
}

#[test]
fn linked_memory_loop_retains_multiple_projections_until_slice_exit() {
    // LDR; STR; ADD source; ADD dest; SUBS count; B.NE; SVC.
    let words = [
        0xf9400002, 0xf9000022, 0x91002000, 0x91002021, 0xf1000463, 0x54ffff61, 0xd4000001,
    ];
    let mut m = memory(&words);
    m.map(0x3000, PAGE_SIZE, Permissions::RW).unwrap();
    let bytes: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
    m.write(0x2000, &bytes).unwrap();
    m.write(0x3000, &[0; 4096]).unwrap();
    let mut cpu = Cpu::new(0x1000, 0x2ff0);
    cpu.set_x(0, 0x2000);
    cpu.set_x(1, 0x3000);
    cpu.set_x(3, 512);
    let mut engine = Engine::default();
    engine.set_statistics(true);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut m, 10_000),
        SliceOutcome::Syscall { instructions: 3073 }
    ));
    assert_eq!(m.read_array::<4096>(0x3000).unwrap().as_slice(), bytes);
    if NATIVE_COMPILED && trames_memory::host_mapping_granule() == 4096 {
        assert_eq!(engine.stats.fastmem_projections, 2);
        assert!(engine.stats.native_entries < 10, "{:?}", engine.stats);
    }
    // Revoked aliases cannot retain old bytes across fork/protection changes.
    m.protect(0x3000, PAGE_SIZE, Permissions::R).unwrap();
    cpu.set_pc(0x1000);
    cpu.set_x(0, 0x2000);
    cpu.set_x(1, 0x3000);
    cpu.set_x(3, 1);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut m, 100),
        SliceOutcome::Fault(_)
    ));
}

#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
#[test]
fn linked_infinite_loop_honors_budget_interrupt_and_deadline() {
    use std::time::{Duration, Instant};
    let mut m = memory(&[0x14000000]);
    let mut cpu = Cpu::new(0x1000, 0x2ff0);
    let mut engine = Engine::default();
    engine.set_statistics(true);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut m, 1000),
        SliceOutcome::Yield { instructions: 1000 }
    ));
    assert_eq!(engine.stats.native_entries, 1);
    let interrupt = Cpu::begin_execution(&mut engine).unwrap().unwrap();
    let worker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(10));
        interrupt.request_exit();
    });
    let start = Instant::now();
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut m, u64::MAX),
        SliceOutcome::Yield { .. }
    ));
    worker.join().unwrap();
    assert!(start.elapsed() < Duration::from_secs(2));
    Cpu::finish_execution(&mut engine);
    Cpu::set_execution_deadline(
        &mut engine,
        Some(Instant::now() + Duration::from_millis(10)),
    );
    let start = Instant::now();
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut m, u64::MAX),
        SliceOutcome::Yield { .. }
    ));
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn linked_indirect_calls_warm_private_ibtc_and_return_through_ras() {
    let words = [
        0xd2807d00, 0xd63f0100, 0xf1000400, 0x54ffffc1, 0xd4000001, 0x91000421, 0xd65f03c0,
    ];
    let mut state = initial();
    state.registers[8] = 0x1014;
    state.registers[1] = 0;
    let engine = compare(&words, &state, 10000);
    if NATIVE_COMPILED {
        assert!(engine.stats.native_entries < 12, "{:?}", engine.stats);
    }
}

#[test]
fn linked_ras_overflow_discards_frames_without_touching_guest_state() {
    // Recursive BL until the counter expires; no guest stack is required.
    let words = [0xd289c400, 0xf1000400, 0x54000040, 0x97fffffe, 0xd4000001];
    let engine = compare(&words, &initial(), 100000);
    if NATIVE_COMPILED {
        assert!(engine.stats.native_entries < 12, "{:?}", engine.stats);
    }
}

#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
#[test]
fn session_stack_keeps_direct_and_indirect_calls_linked_across_workers() {
    use trames_shared::kernel_stack::{current_bounds, TaskStack};
    let task = std::sync::Arc::new(TaskStack::default());
    task.prepare().unwrap();
    for call in [0x94000004, 0xd63f0100] {
        let task = task.clone();
        std::thread::spawn(move || {
            assert!(current_bounds().is_none());
            task.dispatch(&mut (), |_| {
                assert!(current_bounds().is_some());
                // 256 calls, a matching RET, then exit by SVC.
                let words = [
                    0xd2802000, call, 0xf1000400, 0x54ffffc1, 0xd4000001, 0x91000421, 0xd65f03c0,
                ];
                let mut state = initial();
                state.registers[8] = 0x1014;
                let engine = compare(&words, &state, 4096);
                assert!(engine.stats.native_entries < 12, "{:?}", engine.stats);
                let engine = compare_cooperative_data(&words, &state);
                assert!(engine.stats.native_entries < 12, "{:?}", engine.stats);
                linked_ras_overflow_discards_frames_without_touching_guest_state();
                ((), Some(|_: Option<&mut ()>| ()))
            });
            assert!(current_bounds().is_none());
        })
        .join()
        .unwrap();
    }
    task.withdraw(&mut ());
    assert!(current_bounds().is_none());
}

#[test]
fn cold_loop_preserves_all_registers_on_exit_and_yield() {
    let words = [0x9100058c, 0x910005ad, 0xf1000400, 0x54ffffa1, 0xd4000001];
    let mut state = initial();
    state.registers[0] = 100;
    for budget in [40, 1000] {
        compare(&words, &state, budget);
    }
}

#[test]
fn repeated_fault_pc_with_new_operand_keeps_prior_projected_pages() {
    let mut m = memory(&[0xf9400000, 0xf1000421, 0x54ffffc1, 0xd4000001]);
    m.map(0x3000, PAGE_SIZE * 3, Permissions::RW).unwrap();
    for page in 2..6 {
        m.write_array(
            page * PAGE_SIZE,
            ((if page == 5 { 2 } else { page + 1 }) * PAGE_SIZE).to_le_bytes(),
        )
        .unwrap();
    }
    let mut cpu = Cpu::new(0x1000, 0x2ff0);
    cpu.set_x(0, 0x2000);
    cpu.set_x(1, 100);
    let mut engine = Engine::default();
    engine.set_statistics(true);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut m, 1000),
        SliceOutcome::Syscall { instructions: 301 }
    ));
    assert_eq!(cpu.x(0), 0x2000);
    if NATIVE_COMPILED && trames_memory::host_mapping_granule() == 4096 {
        assert_eq!(engine.stats.fastmem_projections, 4);
        assert_eq!(engine.stats.fallback_instructions, 0);
        assert!(engine.stats.native_entries < 10);
    }
}

#[test]
fn cold_loop_preserves_register_fields_and_movk_upper_bits() {
    let words = [
        0x8b0e01ac, 0xca0e018d, 0xf2a2468e, 0xf1000400, 0x54ffff81, 0xd4000001,
    ];
    let mut state = initial();
    state.registers[0] = 20;
    for budget in [25, 1000] {
        compare(&words, &state, budget);
    }
}

#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
#[test]
fn resident_hardware_pages_survive_calls_fallbacks_and_unrelated_host_borrows() {
    use trames_memory::CpuMemory;
    if trames_memory::host_mapping_granule() != 4096 {
        return;
    }
    // Two hot pages, an unsupported NZCV read, then one syscall.
    let words = [0xf9400002, 0xd53b4203, 0xf9400025, 0xd4000001];
    let mut m = memory(&words);
    m.map(0x3000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write_array(0x2000, 7u64.to_le_bytes()).unwrap();
    m.write_array(0x3000, 9u64.to_le_bytes()).unwrap();
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut m).unwrap();
    let mut view = m.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut view);
    let mut cpu = Cpu::new(0x1000, 0x2ff0);
    cpu.set_x(0, 0x2000);
    cpu.set_x(1, 0x3000);
    let mut engine = Engine::default();
    engine.set_statistics(true);
    for _ in 0..3 {
        cpu.set_pc(0x1000);
        assert!(matches!(
            cpu.run_cooperative(&mut engine, &mut view, 100),
            SliceOutcome::Syscall { .. }
        ));
        assert_eq!(cpu.x(2), 7);
        assert_eq!(cpu.x(5), 9);
    }
    assert_eq!(engine.stats.fastmem_projections, 2, "{:?}", engine.stats);
    view.write_array(0x2000, 42u64.to_le_bytes()).unwrap();
    let (storage, _) = view.retained_hardware_page(0x2000).unwrap();
    storage.begin_host_access();
    unsafe {
        std::slice::from_raw_parts_mut(storage.pointer(), 8).copy_from_slice(&42u64.to_le_bytes());
    }
    storage.end_host_access();
    cpu.set_pc(0x1000);
    cpu.run_cooperative(&mut engine, &mut view, 100);
    assert_eq!(cpu.x(2), 42);
    assert_eq!(
        engine.stats.fastmem_projections, 3,
        "one page rearmed, other page retained"
    );
    drop(view);
    m.publish_joined().unwrap();
    m.protect(0x3000, PAGE_SIZE, Permissions::NONE).unwrap();
    let mut view = m.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut view);
    cpu.set_pc(0x1000);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut view, 100),
        SliceOutcome::Fault(_)
    ));
}

#[test]
fn vector_single_structures_preserve_lanes_replication_writeback_and_faults() {
    for q in 0..2 {
        for load in 0..2 {
            for r in 0..2 {
                for opcode in 0..8 {
                    for lane_s in 0..2 {
                        for size in 0..4 {
                            let allocated = match opcode >> 1 {
                                0 => true,
                                1 => size & 1 == 0,
                                2 => size == 0 || size == 1 && lane_s == 0,
                                3 => load == 1 && lane_s == 0,
                                _ => unreachable!(),
                            };
                            if !allocated {
                                continue;
                            }
                            for rn in [0, 12, 17, 31] {
                                for (post, rm) in [(0, 0), (1, 17), (1, 31)] {
                                    let word = 0x0d000000
                                        | (q << 30)
                                        | (post << 23)
                                        | (load << 22)
                                        | (r << 21)
                                        | (rm << 16)
                                        | (opcode << 13)
                                        | (lane_s << 12)
                                        | (size << 10)
                                        | (rn << 5)
                                        | 31;
                                    for base in [0x2400, 0x2fff, 0x4000] {
                                        let mut state = initial();
                                        state.registers[17] = 32;
                                        if rn == 31 {
                                            state.sp = base;
                                        } else {
                                            state.registers[rn as usize] = base;
                                        }
                                        let engine = compare_with_data(
                                            &[word, 0xd4000001],
                                            &state,
                                            100,
                                            true,
                                        );
                                        if NATIVE_COMPILED && base == 0x2400 {
                                            assert_eq!(
                                                engine.stats.fallback_instructions, 0,
                                                "{word:08x}"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn vector_pairs_and_structures_keep_faults_writeback_and_register_wrap_precise() {
    for base in [0x2400, 0x2ff8, 0x4000] {
        for rn in [0, 12, 31] {
            for load in [0, 1] {
                let mut s = initial();
                s.registers[17] = 32;
                if rn == 31 {
                    s.sp = base;
                } else {
                    s.registers[rn as usize] = base;
                }
                for op in [0, 1, 2] {
                    for mode in [0, 1, 2, 3] {
                        for imm in [0, 127] {
                            let word = 0x2c000000
                                | (op << 30)
                                | (load << 22)
                                | (mode << 23)
                                | (imm << 15)
                                | (30 << 10)
                                | (rn << 5)
                                | 31;
                            compare_with_data(&[word, 0xd4000001], &s, 100, true);
                        }
                    }
                }
                for q in [0, 1] {
                    for opcode in [0, 2, 4, 6, 7, 8, 10] {
                        for size in 0..4 {
                            if q == 0 && size == 3 && matches!(opcode, 0 | 4 | 8) {
                                continue;
                            }
                            for (post, rm) in [(0, 0), (1, 17), (1, 31)] {
                                let word = 0x0c000000
                                    | (q << 30)
                                    | (post << 23)
                                    | (load << 22)
                                    | (rm << 16)
                                    | (opcode << 12)
                                    | (size << 10)
                                    | (rn << 5)
                                    | 31;
                                compare_with_data(&[word, 0xd4000001], &s, 100, true);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
#[test]
fn resident_bindings_follow_cow_and_engine_address_space_changes() {
    if trames_memory::host_mapping_granule() != 4096 {
        return;
    }
    let mut parent = memory(&[0xf9000001, 0xf9400002, 0xd4000001]);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut parent).unwrap();
    let mut engine = Engine::default();
    let mut cpu = Cpu::new(0x1000, 0x2ff0);
    let run = |cpu: &mut Cpu,
               engine: &mut Engine,
               m: &mut Memory,
               registry: &mut trames_memory::parallel::Registry,
               value| {
        let mut view = m.parallel_view(registry).unwrap();
        Cpu::bind_access(&mut view);
        cpu.set_pc(0x1000);
        cpu.set_x(0, 0x2000);
        cpu.set_x(1, value);
        assert!(matches!(
            cpu.run_cooperative(engine, &mut view, u64::MAX),
            SliceOutcome::Syscall { instructions: 0 }
        ));
        assert_eq!(cpu.x(2), value);
        drop(view);
        m.publish_joined().unwrap();
    };
    run(&mut cpu, &mut engine, &mut parent, &mut registry, 7);
    let child = parent.clone();
    run(&mut cpu, &mut engine, &mut parent, &mut registry, 9);
    assert_eq!(u64::from_le_bytes(child.read_array(0x2000).unwrap()), 7);
    // The same worker can execute a different mm with the same guest addresses.
    let mut other = memory(&[0xf9400002, 0xd4000001]);
    other.write_array(0x2000, 42u64.to_le_bytes()).unwrap();
    cpu.set_pc(0x1000);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut other, u64::MAX),
        SliceOutcome::Syscall { instructions: 0 }
    ));
    assert_eq!(cpu.x(2), 42);
    run(&mut cpu, &mut engine, &mut parent, &mut registry, 11);
    assert_eq!(u64::from_le_bytes(child.read_array(0x2000).unwrap()), 7);
}

#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
#[test]
fn present_dynamic_code_epoch_keeps_links_and_invalidates_on_rewrite() {
    use trames_memory::CpuMemory;
    let mut m = memory(&[0x91000421, 0xf1000400, 0x54ffffc1, 0xd4000001]);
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
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut m).unwrap();
    let mut view = m.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut view);
    assert!(view
        .instruction_epochs()
        .unwrap()
        .0
        .iter()
        .any(Option::is_some));
    let mut engine = Engine::default();
    engine.set_statistics(true);
    let mut cpu = Cpu::new(0x1000, 0x2ff0);
    for (word, expected) in [(0x91000421u32, 100), (0x91000821, 200)] {
        view.write_array(0x1000, word.to_le_bytes()).unwrap();
        cpu.set_pc(0x1000);
        cpu.set_x(0, 100);
        cpu.set_x(1, 0);
        let before = engine.stats.native_entries;
        assert!(matches!(
            cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
            SliceOutcome::Syscall { instructions: 0 }
        ));
        assert_eq!(cpu.x(1), expected);
        assert!(
            engine.stats.native_entries - before < 4,
            "{:?}",
            engine.stats
        );
    }
}

#[test]
fn zero_blocks_long_multiply_and_vector_initialization_match_reference() {
    for rn in [0, 12, 18, 31] {
        for address in [0x2401, 0x2fff, 0x4000, 0x400000000] {
            let mut state = initial();
            if rn != 31 {
                state.registers[rn] = address;
            }
            compare_with_data(&[0xd50b7420 | rn as u32, 0xd4000001], &state, 100, true);
        }
    }
    for word in [
        0xd53b00e0, 0x4f00041f, 0x0f00040c, 0x4e010c20, 0x4e080d9f, 0x9b217c00, 0x9bab7c04,
        0x9bba7f85, 0x9bce7c41, 0x9b40b5ae,
    ] {
        compare(&[word, 0xd4000001], &initial(), 100);
    }
}

#[test]
fn simd_reversal_scalar_integer_and_gpr_bit_transfers_match_whole_state() {
    let mut state = initial();
    for (i, value) in state.vectors.iter_mut().enumerate() {
        *value = 0xfedcba98765432100123456789abcdefu128.rotate_left(i as u32 * 7);
    }
    for rd in [0, 12, 18, 31] {
        for rn in [0, 12, 18, 31] {
            for template in [0x1e270000, 0x9e670000, 0x1e260000, 0x9e660000] {
                let word = template | (rn << 5) | rd;
                let engine = compare(&[word, 0xd4000001], &state, 100);
                if NATIVE_COMPILED {
                    assert_eq!(engine.stats.fallback_instructions, 0, "{word:08x}");
                }
            }
        }
    }
    for q in 0..2 {
        for size in 0..3 {
            let word = 0x0e200800 | (q << 30) | (size << 22) | (31 << 5) | 18;
            let engine = compare(&[word, 0xd4000001], &state, 100);
            if NATIVE_COMPILED {
                assert_eq!(engine.stats.fallback_instructions, 0);
            }
        }
    }
    for template in [0x5ee08400, 0x7ee08400] {
        let engine = compare(
            &[template | (31 << 16) | (18 << 5) | 12, 0xd4000001],
            &state,
            100,
        );
        if NATIVE_COMPILED {
            assert_eq!(engine.stats.fallback_instructions, 0);
        }
    }
}

#[test]
fn aes_rounds_and_mix_columns_preserve_full_architectural_state() {
    let mut state = initial();
    for (i, value) in state.vectors.iter_mut().enumerate() {
        *value = 0x0123456789abcdeffedcba9876543210u128.rotate_left(i as u32 * 11);
    }
    for template in [0x4e284800, 0x4e285800, 0x4e286800, 0x4e287800] {
        for (rd, rn) in [(0, 31), (18, 12), (31, 31)] {
            let word = template | (rn << 5) | rd;
            let engine = compare(&[word, 0xd4000001], &state, 100);
            #[cfg(target_arch = "aarch64")]
            if NATIVE_COMPILED && std::arch::is_aarch64_feature_detected!("aes") {
                assert_eq!(engine.stats.fallback_instructions, 0, "{word:08x}");
            }
            let _ = engine;
        }
    }
}

#[test]
fn every_guest_hint_and_prefetch_keeps_full_state_without_fallback() {
    let hints = (0..128)
        .map(|i| 0xd503201f | (i << 5))
        .chain((0..64).map(|i| 0xd5031000 | i));
    let prefetch = (0..32).flat_map(|op| {
        [
            0xf9800000 | (12 << 5) | op,
            0xf8800000 | (18 << 5) | op,
            0xd8ffffe0 | op,
            0xf8a00800 | (31 << 16) | (7 << 13) | (31 << 5) | op,
        ]
    });
    for word in hints.chain(prefetch) {
        let engine = compare(&[word, 0xd4000001], &initial(), 100);
        if NATIVE_COMPILED {
            assert_eq!(engine.stats.fallback_instructions, 0, "{word:08x}");
        }
    }
    // PRFUM has no pre/post-index/unprivileged variants.
    for mode in 1..4 {
        compare(&[0xf8800000 | (mode << 10), 0xd4000001], &initial(), 100);
    }
}

#[test]
fn fp_control_status_and_flags_transfers_keep_masked_guest_state() {
    for guest in [0, 12, 18, 31] {
        for value in [0, 0xffffffff, 0x07c80000, 0x0800009f] {
            let mut state = initial();
            if guest != 31 {
                state.registers[guest as usize] = value;
            }
            let words = [
                0xd51b4400 | guest,
                0xd53b441f,
                0xd51b4420 | guest,
                0xd53b442d,
                0xd51b4200 | guest,
                0xd53b4212,
                0xd4000001,
            ];
            let engine = compare(&words, &state, 100);
            if NATIVE_COMPILED {
                assert_eq!(engine.stats.fallback_instructions, 0);
            }
        }
    }
}

#[test]
fn crc_widths_polynomials_and_gpr_aliases_match_reference() {
    for size in 0..4 {
        for castagnoli in 0..2 {
            for (rd, rn, rm) in [(0, 12, 18), (12, 12, 12), (18, 31, 18), (31, 18, 31)] {
                let word = 0x1ac04000
                    | (u32::from(size == 3) << 31)
                    | (size << 10)
                    | (castagnoli << 12)
                    | (rm << 16)
                    | (rn << 5)
                    | rd;
                let engine = compare(&[word, 0xd4000001], &initial(), 100);
                #[cfg(all(
                    feature = "native-aarch64",
                    target_arch = "aarch64",
                    any(target_os = "linux", target_os = "android")
                ))]
                if unsafe { libc::getauxval(libc::AT_HWCAP) } & (1 << 7) != 0 {
                    assert_eq!(engine.stats.fallback_instructions, 0, "{word:08x}");
                }
                let _ = engine;
                compare(&[word ^ (1 << 31), 0xd4000001], &initial(), 100);
            }
        }
    }
}

#[test]
fn frozen_complete_fp_simd_corpus_and_operand_aliases_match_reference() {
    let mut a = memory(&[0, 0xd4000001]);
    let mut b = memory(&[0, 0xd4000001]);
    let mut cpu = Cpu::default();
    let mut reference = trames_interpreter::Cpu::default();
    let mut engine = Engine::default();
    engine.set_statistics(true);
    let mut state = initial();
    state.vectors = std::array::from_fn(|r| (u128::MAX / 33).wrapping_mul(r as u128 + 1));
    for row in include_str!("data/arithmetic-encodings.txt")
        .lines()
        .chain(include_str!("data/arithmetic-aliases.txt").lines())
        .filter(|row| !row.starts_with('#') && !row.is_empty())
    {
        let mut fields = row.split_whitespace();
        let word = u32::from_str_radix(fields.next().unwrap(), 16).unwrap();
        let required = [
            u64::from_str_radix(fields.next().unwrap(), 16).unwrap(),
            u64::from_str_radix(fields.next().unwrap(), 16).unwrap(),
        ];
        for memory in [&mut a, &mut b] {
            memory.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
            memory.write_array(0x1000, word.to_le_bytes()).unwrap();
            memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        }
        cpu.restore_architectural_state(&state);
        reference.restore_architectural_state(&state);
        engine.stats = Default::default();
        let actual = cpu.run_cooperative(&mut engine, &mut a, 100);
        let expected = reference.run_slice(&mut b, 100);
        assert_eq!(format!("{actual:?}"), format!("{expected:?}"), "{word:08x}");
        assert_eq!(
            cpu.architectural_state(),
            reference.architectural_state(),
            "{word:08x}"
        );
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        {
            let host = unsafe {
                [
                    libc::getauxval(libc::AT_HWCAP) as u64,
                    libc::getauxval(libc::AT_HWCAP2) as u64,
                ]
            };
            if (0..2).all(|i| host[i] & required[i] == required[i]) {
                assert_eq!(engine.stats.fallback_instructions, 0, "{word:08x}");
            }
        }
        let _ = required;
    }
}

#[test]
fn unsupported_first_instruction_skips_only_the_empty_native_entry() {
    // Cache maintenance remains checked. Preserve a preceding native ADD.
    for prefix in [false, true] {
        let mut words = Vec::new();
        if prefix {
            words.push(0x91000400);
        }
        words.extend([0xd50b7b20, 0xd4000001]);
        let mut state = initial();
        state.registers[0] = 0x2000;
        let engine = compare(&words, &state, 100);
        if NATIVE_COMPILED {
            assert_eq!(engine.stats.fallback_instructions, 1);
            assert_eq!(engine.stats.native_entries, if prefix { 2 } else { 1 });
        }
    }
}

#[test]
fn fallback_reentry_reuses_private_ibtc_without_shared_cache_lookup() {
    let mut state = initial();
    state.registers[0] = 0x2000;
    state.registers[1] = 10;
    // Checked cache operation; native ADD/SUBS/backedge; SVC.
    let words = [0xd50b7b20, 0x9100058c, 0xf1000421, 0x54ffffa1, 0xd4000001];
    let engine = compare(&words, &state, 1000);
    if NATIVE_COMPILED {
        assert_eq!(engine.stats.fallback_instructions, 10);
        assert!(engine.stats.ibtc_hits >= 9, "{:?}", engine.stats);
        assert!(engine.stats.cache_lookups <= 3, "{:?}", engine.stats);
    }
}

#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
#[test]
fn cooperative_direct_edges_and_carried_memory_base_preserve_full_state() {
    let cases = [
        vec![
            0xf9400022, 0x91000442, 0xf9000022, 0xf1000400, 0x54ffff81, 0xd4000001,
        ],
        vec![0xf100058c, 0xb5ffffec, 0xd4000001],
        vec![0xf100058c, 0x3707ffec, 0xd4000001],
        // Unresolved AL/NV must not be inverted into a fallthrough edge.
        vec![0x5404000e, 0xd4000001],
        vec![0x5404000f, 0xd4000001],
    ];
    for words in cases {
        let mut a = memory(&words);
        let mut b = memory(&words);
        a.write_array(0x2000, 7u64.to_le_bytes()).unwrap();
        b.write_array(0x2000, 7u64.to_le_bytes()).unwrap();
        let mut state = initial();
        state.registers[0] = 8;
        state.registers[1] = 0x2000;
        state.registers[12] = 4;
        let mut cpu = Cpu::default();
        cpu.restore_architectural_state(&state);
        let mut reference = trames_interpreter::Cpu::default();
        reference.restore_architectural_state(&state);
        let actual = cpu.run_cooperative(&mut Engine::default(), &mut a, u64::MAX);
        let expected = reference.run_slice(&mut b, 1000);
        assert_eq!(
            std::mem::discriminant(&actual),
            std::mem::discriminant(&expected),
            "{words:x?}"
        );
        assert_eq!(
            cpu.architectural_state(),
            reference.architectural_state(),
            "{words:x?}"
        );
        assert_eq!(a.read_array::<8>(0x2000), b.read_array::<8>(0x2000));
    }
}

#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
#[test]
fn hardware_view_retains_ordinary_code_proofs_and_rejects_actual_hardware_bytes() {
    use trames_memory::{Access, CpuMemory, FastmemAllocator};
    let mut memory = memory(&[0x91000400, 0xd4000001]);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut view);
    view.fetch_u32(0x1000).unwrap();
    assert!(view.instruction_sharing_identity(0x1000).is_some());
    let mut words = [0; 2];
    assert_eq!(view.fetch_instruction_words(0x1000, &mut words).unwrap(), 2);
    let mut cpu = Cpu::new(0x1000, 0x2ff0);
    let mut engine = Engine::default();
    cpu.run_cooperative(&mut engine, &mut view, u64::MAX);
    assert_eq!(cpu.x(0), 1);
    let allocation = FastmemAllocator::default().allocate(0).unwrap();
    let (storage, _) = unsafe {
        view.export_hardware_page(0x1000, Access::Read, |bytes| Ok(allocation.page(0, bytes)))
    }
    .unwrap();
    assert!(view.instruction_sharing_identity(0x1000).is_none());
    assert_eq!(view.fetch_instruction_words(0x1000, &mut words).unwrap(), 1);
    assert!(view
        .instruction_words_equal(0x1000, &[0x91000400, 0xd4000001])
        .unwrap());
    assert!(view.instruction_sharing_identity(0x1000).is_none());
    storage.begin_host_access();
    unsafe {
        storage.pointer().cast::<u32>().write(0x91000800);
    }
    storage.end_host_access();
    assert!(!view
        .instruction_words_equal(0x1000, &[0x91000400, 0xd4000001])
        .unwrap());
    cpu.set_pc(0x1000);
    cpu.run_cooperative(&mut engine, &mut view, u64::MAX);
    assert_eq!(cpu.x(0), 3);
    storage.begin_host_access();
    unsafe {
        storage.pointer().cast::<u32>().write(0x91000c00);
    }
    storage.end_host_access();
    cpu.set_pc(0x1000);
    cpu.run_cooperative(&mut engine, &mut view, u64::MAX);
    assert_eq!(
        cpu.x(0),
        6,
        "unobserved hardware code remains checked after proof withdrawal"
    );
}

#[test]
fn acquire_release_and_lse_preserve_cold_operands_and_aliases() {
    for size in 0..4 {
        for rn in [0, 12, 18, 31] {
            for rt in [1, 13, 18, 31] {
                let mut s = initial();
                if rn == 31 {
                    s.sp = 0x2000;
                } else {
                    s.registers[rn] = 0x2000;
                }
                let words = [
                    0x089ffc00 | (size << 30) | ((rn as u32) << 5) | rt,
                    0x08dffc00 | (size << 30) | ((rn as u32) << 5) | rt,
                    0xd4000001,
                ];
                compare(&words, &s, 100);
                for rs in [2, 14, 18, 31] {
                    for op in [0x08a07c00, 0x08e0fc00, 0x38200000, 0x38e08000] {
                        let words = [
                            op | (size << 30) | (rs << 16) | ((rn as u32) << 5) | rt,
                            0xd4000001,
                        ];
                        compare(&words, &s, 100);
                    }
                }
            }
        }
    }
}

#[test]
fn literal_integer_and_simd_constants_preserve_state_and_faults() {
    for template in [
        0x18000000, 0x58000000, 0x98000000, 0x1c000000, 0x5c000000, 0x9c000000,
    ] {
        for rt in [0, 12, 18, 27, 31] {
            for target in [0x1008u64, 0x2000, 0x2ffc, 0x4000] {
                let displacement = target.wrapping_sub(0x1000) / 4;
                let word = template | (((displacement & 0x7ffff) as u32) << 5) | rt;
                let engine = compare_with_data(
                    &[
                        word, 0xd4000001, 0x8badbeef, 0x76543210, 0x87654321, 0xfedcba98,
                    ],
                    &initial(),
                    100,
                    true,
                );
                if NATIVE_COMPILED && target <= 0x2000 {
                    assert_eq!(engine.stats.fallback_instructions, 0, "{word:08x}");
                }
            }
        }
    }
}

fn compare_cooperative_data(words: &[u32], state: &Aarch64State) -> Engine {
    let mut a = memory(words);
    let mut b = memory(words);
    let data: Vec<u8> = (0..PAGE_SIZE).map(|i| 0x80 | i as u8).collect();
    a.write(0x2000, &data).unwrap();
    b.write(0x2000, &data).unwrap();
    let mut cpu = Cpu::default();
    let mut reference = trames_interpreter::Cpu::default();
    cpu.restore_architectural_state(state);
    reference.restore_architectural_state(state);
    let mut engine = Engine::default();
    engine.set_statistics(true);
    let actual = cpu.run_cooperative(&mut engine, &mut a, u64::MAX);
    let expected = reference.run_slice(&mut b, 4096);
    assert_eq!(
        std::mem::discriminant(&actual),
        std::mem::discriminant(&expected),
        "{words:x?}: {actual:?}/{expected:?}"
    );
    if matches!(actual, SliceOutcome::Fault(_)) {
        assert_eq!(format!("{actual:?}"), format!("{expected:?}"), "{words:x?}");
    }
    assert_eq!(
        cpu.architectural_state(),
        reference.architectural_state(),
        "{words:x?}"
    );
    assert_eq!(
        a.read_array::<4096>(0x2000),
        b.read_array::<4096>(0x2000),
        "{words:x?}"
    );
    engine
}

#[test]
fn paired_exclusives_and_casp_preserve_aliases_and_fault_recovery() {
    for wide in 0..2 {
        for acquire in 0..2 {
            for release in 0..2 {
                for (rt, rt2, rn, status) in [
                    (0, 1, 4, 3),
                    (12, 17, 16, 15),
                    (18, 27, 31, 14),
                    (26, 30, 12, 31),
                    (31, 13, 18, 2),
                ] {
                    for base in [0x2400u64, 0x2401, 0x4000] {
                        let mut state = initial();
                        if rn == 31 {
                            state.sp = base;
                        } else {
                            state.registers[rn as usize] = base;
                        }
                        let load = 0x887f0000
                            | (wide << 30)
                            | (acquire << 15)
                            | (rt2 << 10)
                            | (rn << 5)
                            | rt;
                        let store = 0x88200000
                            | (wide << 30)
                            | (release << 15)
                            | (status << 16)
                            | (rt2 << 10)
                            | (rn << 5)
                            | rt;
                        let engine = compare_cooperative_data(
                            &[load, store, 0x35ffffc0 | status, 0xd4000001],
                            &state,
                        );
                        if NATIVE_COMPILED && base == 0x2400 {
                            assert_eq!(
                                engine.stats.fallback_instructions, 0,
                                "{load:08x}/{store:08x}"
                            );
                        }
                    }
                }
                for rs in [0, 12, 14, 16, 18, 26, 30] {
                    for rt in [0, 2, 12, 16, 18, 26, 30] {
                        for rn in [4, 12, 26, 31] {
                            let mut state = initial();
                            if rn == 31 {
                                state.sp = 0x2400;
                            } else {
                                state.registers[rn as usize] = 0x2400;
                            }
                            let word = 0x08207c00
                                | (wide << 30)
                                | (acquire << 22)
                                | (release << 15)
                                | (rs << 16)
                                | (rn << 5)
                                | rt;
                            let engine = compare_cooperative_data(&[word, 0xd4000001], &state);
                            if NATIVE_COMPILED && Cpu::features().hwcap & (1 << 8) != 0 {
                                assert_eq!(engine.stats.fallback_instructions, 0, "{word:08x}");
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn short_exclusive_windows_allow_conditional_exits_and_stack_spills() {
    // LDAXR x1,[x0]; CMP x1,#0; B.NE exit; stack STR/LDR;
    // ADD x1,#1; STLXR w2,x1,[x0]; CBNZ w2,retry; SVC.
    for condition in [0x540000c1, 0xb50000c1, 0x370000c1] {
        for base in [0x2400u64, 0x4000] {
            let mut state = initial();
            state.registers[0] = base;
            state.sp = 0x2800;
            let words = [
                0xc85ffc01, 0xf100003f, condition, 0xf90003e3, 0xf94003e3, 0x91000421, 0xc802fc01,
                0x35ffff22, 0xd4000001,
            ];
            let engine = compare_cooperative_data(&words, &state);
            if NATIVE_COMPILED && base == 0x2400 {
                assert_eq!(engine.stats.fallback_instructions, 0, "{condition:08x}");
            }
        }
    }
}

#[test]
fn paired_cas_fault_restores_borrowed_host_registers() {
    for base in [0x4000, 0x2401] {
        let mut state = initial();
        state.registers[4] = base;
        compare_cooperative_data(&[0x482c7c90, 0xd4000001], &state); // CASP x12,x13,x16,x17,[x4]
    }
}

#[test]
fn host_supported_rcpc_flagm_and_cssc_preserve_registers_and_flags() {
    for rn in [0, 12, 18, 31] {
        for rt in [1, 13, 18, 31] {
            let mut state = initial();
            if rn == 31 {
                state.sp = 0x2400;
            } else {
                state.registers[rn as usize] = 0x2400;
            }
            for size in 0..4 {
                let word = 0x38bfc000 | (size << 30) | (rn << 5) | rt;
                let engine = compare_with_data(&[word, 0xd4000001], &state, 100, true);
                if NATIVE_COMPILED && Cpu::features().hwcap & (1 << 15) != 0 {
                    assert_eq!(engine.stats.fallback_instructions, 0);
                }
                for opc in 0..4 {
                    if opc == 2 && size == 3 || opc == 3 && size >= 2 {
                        continue;
                    }
                    let word = 0x19000000 | (size << 30) | (opc << 22) | (rn << 5) | rt;
                    let engine = compare_with_data(&[word, 0xd4000001], &state, 100, true);
                    if NATIVE_COMPILED && Cpu::features().hwcap & (1 << 26) != 0 {
                        assert_eq!(engine.stats.fallback_instructions, 0);
                    }
                }
            }
        }
    }
    let mut cases = vec![
        (0xd500401f, false, 27),
        (0xd500403f, true, 7),
        (0xd500405f, true, 7),
    ];
    for rn in [0, 12, 18, 31] {
        for imm in [0, 1, 31, 63] {
            for mask in [0, 1, 7, 15] {
                cases.push((0xba000400 | (imm << 15) | (rn << 5) | mask, false, 27));
            }
        }
        for width in [0, 0x4000] {
            cases.push((0x3a00080d | width | (rn << 5), false, 27));
        }
        for rd in [0, 12, 18, 31] {
            for sf in 0..2 {
                for unary in [0x5ac01800, 0x5ac01c00, 0x5ac02000] {
                    cases.push((unary | (sf << 31) | (rn << 5) | rd, true, 34));
                }
                for kind in 0..4 {
                    for rm in [0, 13, 18, 31] {
                        cases.push((
                            0x1ac06000 | (sf << 31) | (rm << 16) | (kind << 10) | (rn << 5) | rd,
                            true,
                            34,
                        ));
                    }
                    for imm in [0, 127, 128, 255] {
                        cases.push((
                            0x11c00000 | (sf << 31) | (kind << 18) | (imm << 10) | (rn << 5) | rd,
                            true,
                            34,
                        ));
                    }
                }
            }
        }
    }
    for (word, second, bit) in cases {
        let engine = compare(&[word, 0xd4000001], &initial(), 100);
        let features = Cpu::features();
        if NATIVE_COMPILED
            && (if second {
                features.hwcap2
            } else {
                features.hwcap
            }) & (1 << bit)
                != 0
        {
            assert_eq!(engine.stats.fallback_instructions, 0, "{word:08x}");
        }
    }
}

#[test]
fn ras_sentinel_reenters_warm_ibtc_after_syscall_without_register_exit() {
    let words = [
        0x94000003, 0x1e622820, 0xd4000001, 0x1e622820, 0xd4000001, 0xd65f03c0,
    ];
    let mut m = memory(&words);
    let mut reference_memory = memory(&words);
    let mut cpu = Cpu::default();
    let mut reference = trames_interpreter::Cpu::default();
    cpu.restore_architectural_state(&initial());
    reference.restore_architectural_state(&initial());
    let mut engine = Engine::default();
    engine.set_statistics(true);
    for pc in [0x1004, 0x1000, 0x1014] {
        cpu.set_pc(pc);
        reference.pc = pc;
        let before = engine.stats.native_entries;
        assert!(matches!(
            cpu.run_cooperative(&mut engine, &mut m, u64::MAX),
            SliceOutcome::Syscall { .. }
        ));
        assert!(matches!(
            reference.run_slice(&mut reference_memory, 100),
            SliceOutcome::Syscall { .. }
        ));
        assert_eq!(cpu.architectural_state(), reference.architectural_state());
        if NATIVE_COMPILED && pc == 0x1014 {
            assert_eq!(
                engine.stats.native_entries - before,
                1,
                "RAS miss hits warm IBTC inside assembly"
            );
        }
    }
}

#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
#[test]
fn exclusive_backward_side_exit_honors_stop_without_hot_counter() {
    use std::time::{Duration, Instant};
    let mut memory = memory(&[0x52800029, 0x885ffc08, 0x35ffffc8, 0x880afc09, 0xd4000001]);
    memory.write_array(0x2000, 1u32.to_le_bytes()).unwrap();
    let mut cpu = Cpu::new(0x1000, 0x2ff0);
    cpu.set_x(0, 0x2000);
    let mut engine = Engine::default();
    engine.set_statistics(true);
    let interrupt = Cpu::begin_execution(&mut engine).unwrap().unwrap();
    let thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(10));
        interrupt.request_exit();
    });
    let start = Instant::now();
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut memory, u64::MAX),
        SliceOutcome::Yield { instructions: 0 }
    ));
    thread.join().unwrap();
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(engine.stats.fallback_instructions, 0);
    assert_eq!(cpu.pc(), 0x1000);
}

#[test]
fn consecutive_stack_pairs_and_loaded_base_aliases_preserve_full_state() {
    // Several pairs share SP. A load overwriting its own address
    // register must invalidate the carried proof.
    compare_with_data(
        &[
            0xa90007e0, 0xa90137ec, 0xad0207e0, 0xad030fe2, 0xa94007e0, 0xa94137ec, 0xad4207e0,
            0xad430fe2, 0xd4000001,
        ],
        &Aarch64State {
            sp: 0x2400,
            ..initial()
        },
        100,
        true,
    );
    for base in [0x2400u64, 0x2ff0, 0x4000] {
        let mut state = initial();
        state.registers[0] = base;
        compare_with_data(&[0xa9400400, 0xf9400002, 0xd4000001], &state, 100, true);
    }
}

#[test]
fn switching_address_spaces_rechecks_both_pages_of_the_same_entry() {
    // Keep the old compiler's cross-page regression as a behavioral test.
    // Both address spaces use the same PC, but only one is modified.
    fn program(add: u32) -> Memory {
        let mut m = Memory::default();
        m.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        m.write_array(0x1ffc, 0x91000400u32.to_le_bytes()).unwrap();
        m.write_array(0x2000, add.to_le_bytes()).unwrap();
        m.write_array(0x2004, 0xd4000001u32.to_le_bytes()).unwrap();
        m.protect(0x1000, 2 * PAGE_SIZE, Permissions::RX).unwrap();
        m
    }
    let mut a = program(0x91000800);
    let mut b = program(0x91001000);
    let mut engine = Engine::default();
    engine.set_statistics(true);
    let mut run = |memory: &mut Memory, expected| {
        let mut cpu = Cpu::new(0x1ffc, 0x2ff0);
        assert!(matches!(
            cpu.run_cooperative(&mut engine, memory, 100),
            SliceOutcome::Syscall { .. }
        ));
        assert_eq!(cpu.x(0), expected);
    };
    run(&mut a, 3);
    run(&mut b, 5);
    run(&mut a, 3);
    for (pc, expected) in [(0x2000, 9), (0x1ffc, 16)] {
        let page = pc & !(PAGE_SIZE - 1);
        a.protect(page, PAGE_SIZE, Permissions::RW).unwrap();
        a.write_array(pc, 0x91002000u32.to_le_bytes()).unwrap();
        a.protect(page, PAGE_SIZE, Permissions::RX).unwrap();
        run(&mut b, 5);
        run(&mut a, expected);
    }
    if NATIVE_COMPILED {
        assert!(engine.stats.native_entries > 0);
    }
}
#[test]
fn address_cache_tracks_real_writes_and_cold_sources_between_accesses() {
    let mut s = initial();
    s.sp = 0x2100;
    s.registers[12] = 0xab00_0000_0000_2400;
    s.registers[13] = 0x2500;
    s.tpidr_el0 = 0x2600;
    for change in [
        0x8b0e01b0, // two cold sources and a distinct cold destination
        0x9b0e3db0, // MADD takes all scratch registers
        0xfa4d118c, // CCMP has no write even when NZCV encodes 12
        0xaa0d03ec, // MOV x12,x13
        0xd53bd04c, // MRS x12,TPIDR_EL0
        0xd51bd04c, // MSR TPIDR_EL0,x12
    ] {
        compare_cooperative_data(
            &[0xf9400185, change, 0xf900018f, 0xf9400183, 0xd4000001],
            &s,
        );
    }
    compare_cooperative_data(
        &[0x9e6701a1, 0xf9400185, 0x9e66002c, 0xf900018f, 0xd4000001],
        &s,
    );
    compare_cooperative_data(
        &[0xf94003e3, 0xf10023ff, 0x910043ff, 0xf94003e3, 0xd4000001],
        &s,
    );
}

#[test]
fn tagged_base_cache_rechecks_skipped_or_replaced_registers() {
    let mut s = initial();
    s.registers[1] = 0xfe00_0000_0000_2201;
    for high in [0, 1u64 << 34, 1u64 << 55] {
        let tagged = 0xab00_0000_0000_2340 | high;
        for skip in [0, 1] {
            s.registers[0] = skip;
            s.registers[12] = tagged;
            // Both edges carry x1 in the host base, but CBZ skips checking
            // x12. Its later use must reject high bits even on the side edge.
            let words = [
                0xf9400023, 0xb4000060, 0xf9400184, 0xf9400025, 0xf9400186, 0xf9000426, 0xd4000001,
            ];
            compare_cooperative_data(&words, &s);
            compare_with_data(&words, &s, 100, true);
        }
        // Validate x12, switch to x1, then overwrite the cold guest register
        // while x1 remains cached. MOV must kill the old range proof.
        s.registers[12] = 0xff00_0000_0000_2400;
        s.registers[13] = tagged;
        let words = [0xf9400184, 0xf9400025, 0xaa0d03ec, 0xf9400186, 0xd4000001];
        compare_cooperative_data(&words, &s);
        compare_with_data(&words, &s, 100, true);
    }
}

#[test]
fn pre_index_pairs_keep_tagged_bases_and_commit_only_after_a_complete_access() {
    let mut s = initial();
    s.sp = 0x2400;
    let frame = [0xa9bc7bfd, 0xa90153f3, 0xa9415bf5, 0xa8c473fb, 0xd4000001];
    compare_cooperative_data(&frame, &s);
    compare_with_data(&frame, &s, 100, true);
    for start in [0x2200, 0x2fd0, 0x2fe8, 0x2ff0, 0x3008, 0x4000] {
        let tag = 0xab00_0000_0000_0000;
        s.registers[1] = tag | start;
        s.registers[12] = tag | start;
        s.registers[0] = 7;
        for words in [
            // STP x2,x3,[x1,#16]!; LDP x4,x5,[x1]
            &[0xa9810c22, 0xa9401424, 0xd4000001][..],
            // LDP q2,q3,[x12,#-16]!; LDR q4,[x12,#16]
            &[0xadff8d82, 0x3dc00584, 0xd4000001],
            // LDP x4,x5,[x1,#16]!; LDR x6,[x1,#8]; SUBS; B.NE
            &[0xa9c11424, 0xf9400426, 0xf1000400, 0x54ffffa1, 0xd4000001],
        ] {
            compare_cooperative_data(words, &s);
            compare_with_data(words, &s, 100, true);
        }
    }
}

#[test]
fn previously_checked_bases_cannot_survive_writes_or_bypassed_checks() {
    let mut s = initial();
    s.sp = 0x2480;
    s.registers[1] = 0xab00_0000_0000_2100;
    s.registers[3] = 0x2300;
    s.registers[6] = 1 << 34;
    s.registers[12] = 0x2200;
    for words in [
        // Accesses with changed bases must check the new high bits, including
        // structure post-index, cold registers and writes to guest SP.
        &[0x4cc67020, 0xf9400064, 0xf9000022, 0xd4000001][..],
        &[0x0dc68422, 0xf9400064, 0xf9000022, 0xd4000001],
        &[0x4cc673e0, 0xf9400064, 0xf90003e2, 0xd4000001],
        &[0xf9400022, 0xf9400064, 0xf87f6861, 0xf9000022, 0xd4000001],
        &[
            0xf9400022, 0xf9400064, 0xf9400425, 0xf9400464, 0xf9000022, 0xd4000001,
        ],
        &[0xf9400022, 0xf9400064, 0x8b060021, 0xf9000022, 0xd4000001],
        &[0xf94003e2, 0xf9400064, 0x8b2663ff, 0xf90003e2, 0xd4000001],
        &[0xf9400182, 0xf9400064, 0xaa0603ec, 0xf9000182, 0xd4000001],
        &[0xf9400022, 0xf9400064, 0xf9400061, 0xf9000022, 0xd4000001],
        &[0xf9400022, 0xf9400064, 0xa9400464, 0xf9000022, 0xd4000001],
    ] {
        compare_cooperative_data(words, &s);
        compare_with_data(words, &s, 100, true);
    }
    // Both incoming edges have x3 in x30. The taken edge skips the x1
    // check. Its low bits alias writable memory, but bits 34..55 are invalid.
    s.registers[1] |= 1 << 34;
    s.registers[4] = 1;
    compare_cooperative_data(
        &[
            0xf9400062, 0x35000064, 0xf9400022, 0xf9400062, 0xf9000022, 0xd4000001,
        ],
        &s,
    );
}

#[test]
fn cached_post_index_preserves_tags_and_old_base_on_cross_page_abort() {
    let mut s = initial();
    for base in [0x2400, 0x2ff4, 0x2ffc] {
        s.registers[12] = 0xab00_0000_0000_0000 | base;
        s.registers[13] = 2;
        for post in [0xf800858e, 0xf840858e] {
            let words = [0x39400182, post, 0xf9400183, 0xd4000001];
            compare_cooperative_data(&words, &s);
            compare_with_data(&words, &s, 100, true);
        }
        compare_cooperative_data(
            &[0xf8408d8e, 0xf800858e, 0xf86d798e, 0xf9400183, 0xd4000001],
            &s,
        );
    }
}

#[test]
fn cooperative_pair_and_simd_loops_preserve_state_across_faults_and_backedges() {
    let mut s = initial();
    s.registers[0] = 32;
    s.registers[1] = 0xab00_0000_0000_2300;
    for [load, add, store] in [
        [0xad400420, 0x4e21d402, 0xad010422],
        [0xa9400c22, 0x91000442, 0xa9000c22],
    ] {
        let engine =
            compare_cooperative_data(&[load, add, store, 0xf1000400, 0x54ffff81, 0xd4000001], &s);
        if NATIVE_COMPILED && trames_memory::host_mapping_granule() == 4096 {
            assert_eq!(engine.stats.fallback_instructions, 0, "{:?}", engine.stats);
        }
    }
}

#[test]
fn stitched_conditional_exits_preserve_address_and_fp_proofs() {
    let mut s = initial();
    s.registers[0] = 29;
    s.registers[1] = 0x2340;
    for condition in 0..4 {
        s.registers[12] = condition & 1;
        s.registers[13] = condition >> 1;
        for words in [
            // Two short forward diamonds and a backward B.NE to the trace head.
            &[
                0xf9400022, 0xb400004c, 0x91000442, 0x3600004d, 0x91000842, 0xf9000022, 0xf1000400,
                0x54ffff21, 0xd4000001,
            ][..],
            // Taken path bypasses a base change or the first FP helper.
            &[0xb500004c, 0x91002021, 0xf9000022, 0xd4000001],
            &[0x3600004c, 0x4e21d400, 0x4e21d402, 0xd4000001],
            // Interior loop label. X1 must not be incremented by the prologue twice.
            &[
                0x91002021, 0x91000421, 0xb400004d, 0x91000442, 0xf1000400, 0x54ffff81, 0xd4000001,
            ],
        ] {
            compare_cooperative_data(words, &s);
            compare_with_data(words, &s, 4096, true);
        }
    }
}

#[test]
fn stitched_short_jump_skips_padding_and_recovers_exact_middle_fault_pc() {
    let mut s = initial();
    for base in [0x2210, 0x2ffc, 0x4000, 0x4_0000_2210] {
        for skip in [0, 1] {
            s.registers[1] = base;
            s.registers[12] = skip;
            // B +12 skips BRK and LDXR. ADR and post-index LDR must refer to
            // their real source PCs, even when the LDR takes a bounds exit.
            let words = [
                0x14000003, 0xd4200060, 0xc85f7d84, 0x10000006, 0xb500004c, 0xf8408422, 0xd4000001,
            ];
            compare_cooperative_data(&words, &s);
            compare_with_data(&words, &s, 100, true);
        }
    }
}

#[test]
fn stitched_side_target_and_next_page_are_revalidated_after_rewrite_and_protect() {
    // The first conditional can skip the first ADD. Its join is the last
    // instruction on the source page, followed by a separate linked block.
    let mut m = Memory::default();
    m.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
    m.write_array(0x1ff4, 0xb400004cu32.to_le_bytes()).unwrap();
    m.write_array(0x1ff8, 0x91000400u32.to_le_bytes()).unwrap();
    m.write_array(0x1ffc, 0x91000800u32.to_le_bytes()).unwrap();
    m.write_array(0x2000, 0x91001000u32.to_le_bytes()).unwrap();
    m.write_array(0x2004, 0xd4000001u32.to_le_bytes()).unwrap();
    m.protect(0x1000, 2 * PAGE_SIZE, Permissions::RX).unwrap();
    let mut engine = Engine::default();
    let mut run = |m: &mut Memory, base, executable| {
        for take in [true, false] {
            let mut cpu = Cpu::new(0x1ff4, 0x3000);
            cpu.set_x(12, u64::from(!take));
            let outcome = cpu.run_cooperative(&mut engine, m, u64::MAX);
            if executable {
                assert!(matches!(outcome, SliceOutcome::Syscall { .. }));
            } else {
                assert!(matches!(outcome, SliceOutcome::Fault(_)));
                assert_eq!(cpu.architectural_state().pc, 0x2000);
            }
            assert_eq!(cpu.x(0), base + u64::from(!take));
        }
    };
    run(&mut m, 6, true);
    m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write_array(0x1ffc, 0x91002000u32.to_le_bytes()).unwrap();
    m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    run(&mut m, 12, true);
    m.protect(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
    run(&mut m, 8, false);
    m.write_array(0x2000, 0x91004000u32.to_le_bytes()).unwrap();
    m.protect(0x2000, PAGE_SIZE, Permissions::RX).unwrap();
    run(&mut m, 24, true);
}

#[test]
fn compact_loop_tail_preserves_the_skipped_arm_and_all_branch_operands() {
    for branch in [0xb400018c, 0x3600018c, 0x54000180] {
        let mut words = [0xd503201fu32; 15];
        words[0] = branch;
        words[1] = 0x91000442;
        words[2] = 0xd4000001;
        words[6] = 0xc85f7d84; // Skipped padding must not begin an exclusive window.
        words[12] = 0xf1000400;
        words[13] = 0x54fffe61;
        words[14] = 0xd4000001;
        for take in [false, true] {
            let mut state = initial();
            state.registers[0] = 7;
            state.registers[12] = u64::from(!take);
            state.nzcv = if take { 0x40000000 } else { 0 };
            compare_cooperative_data(&words, &state);
            compare_with_data(&words, &state, 100, true);
        }
    }
}

#[test]
fn guarded_indices_and_adjacent_cold_consumers_match_the_reference() {
    for base in [
        0x2000,
        0xab00_0000_0000_2000,
        0x2ffe,
        0x3_ffff_ffff,
        0x4_0000_2000,
    ] {
        let mut s = initial();
        s.registers[8] = base;
        s.registers[12] = base;
        s.registers[13] = 7;
        for index in [0, 1, 0x7fff, 0x1_0000, 0xab00_0000_0000_0001] {
            s.registers[1] = index;
            s.registers[18] = index;
            for words in [
                &[0xd37f3821, 0x78616901, 0xd4000001][..],
                &[0x53083c21, 0x3ce17901, 0xd4000001],
                &[0xd37f2e4f, 0x782f698e, 0xd4000001],
                &[0xd37f2e4f, 0x786f698f, 0x9b0d49ee, 0xd4000001],
                &[0x3940010f, 0x3861690f, 0x8b0d01e7, 0x9b0d49ee, 0xd4000001],
                &[0x3940010f, 0x38616908, 0x3940010f, 0xd4000001],
            ] {
                compare_cooperative_data(words, &s);
            }
        }
    }
    for skip in [0, 1] {
        let mut s = initial();
        s.registers[12] = skip;
        s.registers[1] = 0x1_0000;
        s.registers[8] = 0x2000;
        // A taken join must not use either the skipped UBFM's range
        // or the skipped MOV's transient x16.
        compare_cooperative_data(&[0xb400004c, 0xd37f3821, 0x78616901, 0xd4000001], &s);
        compare_cooperative_data(&[0xb400004c, 0x5280054f, 0x8b0f01ec, 0xd4000001], &s);
    }
}

#[test]
fn loop_address_created_inside_the_trace_does_not_check_an_incoming_scalar() {
    for first in [0x91004028, 0x9100402f] {
        // ADD x8/x15, x1, #16
        let rn = first & 31;
        let words = [
            first,
            0xf9400002 | (rn << 5), // LDR x2, [Rn]
            0xf1000400,             // SUBS x0, x0, #1
            0x54ffffa1,             // B.NE -12
            0xd4000001,
        ];
        let mut s = initial();
        s.registers[0] = 9;
        s.registers[1] = 0x2000;
        s.registers[rn as usize] = u64::MAX;
        let engine = compare_cooperative_data(&words, &s);
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        assert_eq!(engine.stats.fallback_instructions, 0);
        let _ = engine;
    }
}

#[test]
fn alternating_colliding_indirect_calls_stay_linked_after_warmup() {
    // Both targets have the same primary 12-bit IBTC hash. Each updates a
    // different register, so a tag mismatch cannot hide behind equal results.
    let mut original = memory(&[
        0x52808001, 0xd63f0100, 0xd63f0120, 0x71000421, 0x54ffffa1, 0xd4000001, 0x91000442,
        0xd65f03c0,
    ]);
    colliding_targets(&mut original, &[0x91000463, 0xd65f03c0]);
}
#[test]
fn alternating_colliding_returns_stay_in_the_ras_sentinel() {
    // No BL/BLR frame. RET x8 and RET x9 always encounter the sentinel.
    // B.EQ observes the final iteration, and the syscall observes NZCV.
    let mut original = memory(&[0x52808001, 0xd65f0100, 0, 0, 0, 0, 0x91000442, 0xd65f0120]);
    colliding_targets(
        &mut original,
        &[0x71000421, 0x54000040, 0xd65f0100, 0xd4000001],
    );
}
fn colliding_targets(original: &mut Memory, second: &[u32]) {
    original.map(0x5000, PAGE_SIZE, Permissions::RW).unwrap();
    for (i, word) in second.iter().enumerate() {
        original
            .write_array(0x501c + 4 * i as u64, word.to_le_bytes())
            .unwrap();
    }
    original
        .protect(0x5000, PAGE_SIZE, Permissions::RX)
        .unwrap();
    let mut state = initial();
    state.registers[8] = 0x1018;
    state.registers[9] = 0x501c;
    for budget in [20000, u64::MAX] {
        let mut a = original.clone();
        let mut b = original.clone();
        let mut cpu = Cpu::default();
        let mut reference = trames_interpreter::Cpu::default();
        let mut engine = Engine::default();
        engine.set_statistics(true);
        cpu.restore_architectural_state(&state);
        reference.restore_architectural_state(&state);
        assert!(matches!(
            cpu.run_cooperative(&mut engine, &mut a, budget),
            SliceOutcome::Syscall { .. }
        ));
        assert!(matches!(
            reference.run_slice(&mut b, 20000),
            SliceOutcome::Syscall { .. }
        ));
        assert_eq!(cpu.architectural_state(), reference.architectural_state());
        if NATIVE_COMPILED {
            assert!(engine.stats.native_entries < 16, "{:?}", engine.stats);
        }
    }
}
