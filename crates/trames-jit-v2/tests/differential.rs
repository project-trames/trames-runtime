// SPDX-License-Identifier: GPL-3.0-or-later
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
    let mut a = memory(words);
    let mut b = memory(words);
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
    assert_eq!(aa, bb);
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
        assert_eq!(aa, bb);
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
