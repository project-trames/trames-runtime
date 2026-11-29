// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_engine::Cpu as _;
use trames_execution::Registers as _;
use trames_memory::{Memory, Permissions};
fn memory(start: u64, words: &[u32]) -> Memory {
    let mut m = Memory::default();
    let base = start & !(PAGE_SIZE - 1);
    let size = ((start - base + words.len() as u64 * 4).div_ceil(PAGE_SIZE)) * PAGE_SIZE;
    m.map(base, size, Permissions::RW).unwrap();
    for (i, w) in words.iter().enumerate() {
        m.write_array(start + i as u64 * 4, w.to_le_bytes())
            .unwrap();
    }
    m.protect(base, size, Permissions::RX).unwrap();
    m
}
fn engine() -> crate::Engine {
    let mut e = crate::Engine::default();
    e.set_statistics(false);
    e.native.region_options.0 = true;
    e
}
fn run(
    m: &mut Memory,
    start: u64,
    x1: u64,
    x2: u64,
) -> (crate::Cpu, crate::Engine, trames_engine::SliceOutcome) {
    let mut cpu = crate::Cpu::new(start, 0);
    cpu.set_x(1, x1);
    cpu.set_x(2, x2);
    let mut e = engine();
    let out = cpu.run_cooperative_slice(&mut e, m, 1_000_000);
    (cpu, e, out)
}
#[test]
fn unequal_diamond_loops_cross_pages_without_per_block_budget_or_prefixes() {
    let start = 0x1ff8;
    let words = [
        0x36000062, 0x91000400, 0x14000002, 0x91000c00, 0xf1000442, 0x54ffff61, 0xd4000001,
    ];
    let mut m = memory(start, &words);
    let (cpu, e, out) = run(&mut m, start, 0, 101);
    assert!(
        matches!(out, trames_engine::SliceOutcome::Syscall { .. }),
        "{out:?}"
    );
    assert_eq!(cpu.x(0), 201);
    assert_eq!(cpu.x(2), 0);
    assert_eq!(cpu.pc(), start + 28);
    assert!(e.compilation_stats().regions > 0);
    assert!(e.native.nodes[PREFIX_SLOT].is_none());
    assert_eq!(e.stats.fallback_instructions, 0);
    for r in e
        .native
        .nodes
        .iter()
        .flatten()
        .filter_map(|n| n.region.as_ref())
    {
        assert!(r.instructions <= MAX_INSNS);
        assert!(r.blocks <= MAX_BLOCKS);
    }
    let mut bytes = vec![0; words.len() * 4];
    m.read(start, &mut bytes).unwrap();
    assert_eq!(
        bytes,
        words
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect::<Vec<_>>()
    );
}
#[test]
fn groups_keep_pairs_vectors_and_precise_late_fault_state() {
    // STP x0,x2,[x1]; STR x3,[x1,#16]; LDP x4,x5,[x1]; LDR x6,[x1,#16]; SVC.
    let words = [0xa9000820, 0xf9000823, 0xa9401424, 0xf9400826, 0xd4000001];
    for address in [0x4000, 0x4ff0] {
        let mut m = memory(0x1000, &words);
        m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut cpu = crate::Cpu::new(0x1000, 0);
        cpu.set_x(0, 11);
        cpu.set_x(1, address);
        cpu.set_x(2, 22);
        cpu.set_x(3, 33);
        let mut e = engine();
        let out = cpu.run_cooperative_slice(&mut e, &mut m, 4096);
        assert!(e.compilation_stats().memory_groups > 0);
        if address == 0x4000 {
            assert!(
                matches!(out, trames_engine::SliceOutcome::Syscall { .. }),
                "{out:?}"
            );
            assert_eq!((cpu.x(4), cpu.x(5), cpu.x(6)), (11, 22, 33));
        } else {
            assert!(
                matches!(out, trames_engine::SliceOutcome::Fault(_)),
                "{out:?}"
            );
            assert_eq!(cpu.pc(), 0x1004);
            assert_eq!(u64::from_le_bytes(m.read_array(address).unwrap()), 11);
            assert_eq!(u64::from_le_bytes(m.read_array(address + 8).unwrap()), 22);
        }
    }
}
#[test]
fn approximate_budget_overrun_is_bounded_and_debug_entry_remains_exact() {
    use trames_engine::Cpu as _;
    let words = [0x91000400, 0x91000610, 0x17fffffe];
    let mut m = memory(0x1000, &words);
    let mut c = crate::Cpu::new(0x1000, 0);
    let mut e = engine();
    let out = c.run_cooperative_slice(&mut e, &mut m, 65_537);
    assert!(
        matches!(out,trames_engine::SliceOutcome::Yield{instructions} if (65_537..=65_537+192).contains(&instructions)),
        "{out:?}"
    );
    c.set_pc(0x1000);
    let before = c.x(0);
    assert!(matches!(
        c.run(&mut e, &mut m, 1),
        trames_engine::SliceOutcome::Yield { instructions: 1 }
    ));
    assert_eq!(c.x(0), before + 1);
    assert_eq!(c.pc(), 0x1004);
}
#[test]
fn changing_only_the_second_code_page_recompiles_the_whole_region() {
    let start = 0x1ffc;
    let mut m = memory(start, &[0x91000400, 0x91000400, 0xd4000001]);
    let (mut cpu, mut e, _) = run(&mut m, start, 0, 0);
    assert_eq!(cpu.x(0), 2);
    m.protect(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write_array(0x2000, 0x91000c00u32.to_le_bytes()).unwrap();
    m.protect(0x2000, PAGE_SIZE, Permissions::RX).unwrap();
    cpu.set_pc(start);
    cpu.set_x(0, 0);
    let out = cpu.run_cooperative_slice(&mut e, &mut m, 4096);
    assert!(matches!(out, trames_engine::SliceOutcome::Syscall { .. }));
    assert_eq!(cpu.x(0), 4);
}
#[test]
fn indexed_span_uses_native_register_addressing_and_restores_guest_base() {
    // AND w3,w2,#255; LDRB w4,[x1,w3,uxtw]; ADD x0,x0,x4; SUBS; B.NE; SVC.
    let words = [
        0x12001c43, 0x38634824, 0x8b040000, 0xf1000442, 0x54ffff81, 0xd4000001,
    ];
    let mut m = memory(0x1000, &words);
    m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write(0x4000, &[1u8; 256]).unwrap();
    let (cpu, e, out) = run(&mut m, 0x1000, 0x4000, 1000);
    assert!(
        matches!(out, trames_engine::SliceOutcome::Syscall { .. }),
        "{out:?}"
    );
    assert_eq!(cpu.x(0), 1000);
    assert_eq!(cpu.x(1), 0x4000);
    assert!(e.compilation_stats().index_spans > 0);
    let region = e
        .native
        .nodes
        .iter()
        .flatten()
        .find_map(|n| n.region.as_ref().filter(|r| r.fast.is_some()))
        .unwrap();
    let fast = region.fast.as_ref().unwrap();
    assert!(fast.code.published_words().contains(&0x38634824));
}

#[test]
fn declined_index_span_continues_the_same_native_cfg() {
    let words = [
        0x12001c43, 0x38634824, 0x8b040000, 0xf1000442, 0x54ffff81, 0xd4000001,
    ];
    let mut m = memory(0x1000, &words);
    m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write(0x4ff0, &[1u8; 16]).unwrap();
    // The actual five indices fit. The statically possible 256-byte span
    // crosses into an unmapped page and must decline before native entry.
    let (cpu, e, out) = run(&mut m, 0x1000, 0x4ff0, 5);
    assert!(
        matches!(out, trames_engine::SliceOutcome::Syscall { .. }),
        "{out:?}"
    );
    assert_eq!(cpu.x(0), 5);
    assert_eq!(cpu.x(1), 0x4ff0);
    assert!(e.compilation_stats().index_spans > 0);
    let r = e
        .native
        .nodes
        .iter()
        .flatten()
        .find_map(|n| n.region.as_ref().filter(|r| r.fast.is_some()))
        .unwrap();
    assert!(r.borrow(&cpu.inner, &mut m).is_none());
    assert_eq!(e.stats.fallback_instructions, 0);
}
#[test]
fn fast_span_fault_restores_all_bases_before_canonical_retry_and_writeback() {
    // The indexed loan succeeds; the following post-index access faults.
    let words = [0x12001c43, 0x38634824, 0xf84084c5, 0xd4000001];
    let mut m = memory(0x1000, &words);
    m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write(0x4000, &[7u8; 256]).unwrap();
    let mut cpu = crate::Cpu::new(0x1000, 0);
    cpu.set_x(1, 0x4000);
    cpu.set_x(2, 5);
    cpu.set_x(6, 0x8000);
    let mut e = engine();
    let out = cpu.run_cooperative_slice(&mut e, &mut m, 4096);
    assert!(
        matches!(out, trames_engine::SliceOutcome::Fault(_)),
        "{out:?}"
    );
    assert!(e.compilation_stats().index_spans > 0);
    assert_eq!(cpu.pc(), 0x1008);
    assert_eq!(cpu.x(1), 0x4000);
    assert_eq!(cpu.x(4), 7);
    assert_eq!(cpu.x(6), 0x8000);
}
#[test]
fn index_bounds_do_not_survive_an_address_writeback() {
    // UXTB w3,w2; LDRB w0,[x3],#1; LDRB w4,[x1,w3,uxtw]; SVC.
    let words = [0x53001c43, 0x38401460, 0x38634824, 0xd4000001];
    let m = memory(0x1000, &words);
    let r = compile(
        &m,
        0x1000,
        0,
        &code_arena::Arena::default(),
        true,
        true,
        true,
    )
    .unwrap()
    .unwrap();
    assert_eq!(r.spans(), 0);
}
#[test]
fn interleaved_cold_register_math_and_vectors_share_one_anchor() {
    let words = [
        0xf9400030, 0x91000610, 0xf9000430, 0x3dc00420, 0x3d800820, 0xd4000001,
    ];
    let mut m = memory(0x1000, &words);
    m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write_array(0x4000, 10u64.to_le_bytes()).unwrap();
    m.write(0x4010, &[9u8; 16]).unwrap();
    let (cpu, e, out) = run(&mut m, 0x1000, 0x4000, 0);
    assert!(
        matches!(out, trames_engine::SliceOutcome::Syscall { .. }),
        "{out:?}"
    );
    assert_eq!(cpu.x(16), 11);
    assert_eq!(u64::from_le_bytes(m.read_array(0x4008).unwrap()), 11);
    assert_eq!(m.read_array::<16>(0x4020).unwrap(), [9; 16]);
    assert_eq!(e.compilation_stats().memory_groups, 1);
}
#[test]
fn biased_region_indirect_return_keeps_the_original_target_pc() {
    let words = [0x12001c43, 0x38634824, 0xd61f00e0];
    let mut m = memory(0x1000, &words);
    m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write(0x4000, &[3u8; 256]).unwrap();
    m.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write_array(0x2000, 0xd4000001u32.to_le_bytes()).unwrap();
    m.protect(0x2000, PAGE_SIZE, Permissions::RX).unwrap();
    let mut cpu = crate::Cpu::new(0x1000, 0);
    cpu.set_x(1, 0x4000);
    cpu.set_x(2, 7);
    cpu.set_x(7, 0x2000);
    let mut e = engine();
    for _ in 0..3 {
        cpu.set_pc(0x1000);
        let out = cpu.run_cooperative_slice(&mut e, &mut m, 4096);
        assert!(
            matches!(out, trames_engine::SliceOutcome::Syscall { .. }),
            "{out:?}"
        );
        assert_eq!(cpu.pc(), 0x2004);
        assert_eq!(cpu.x(1), 0x4000);
        assert_eq!(cpu.x(4), 3);
    }
    assert!(e.compilation_stats().index_spans > 0);
}
#[test]
fn promoting_a_region_updates_owned_incoming_edges_and_eviction_revokes_them() {
    let mut m = memory(0x1000, &[0x14000400]);
    m.map(0x2000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
    for (pc, word) in [
        (0x2000, 0x91000400u32),
        (0x2004, 0x140003ff),
        (0x3000, 0xd4000001),
    ] {
        m.write_array(pc, word.to_le_bytes()).unwrap();
    }
    m.protect(0x2000, 2 * PAGE_SIZE, Permissions::RX).unwrap();
    let checked = m.instruction_identity();
    let mut cache = Cache::default();
    cache.set_statistics(false);
    cache.region_options.0 = true;
    cache.cooperative = true;
    cache.active = Some((checked, 24));
    let a = cache.lookup(&m, 0x1000, 64, 24, checked).unwrap();
    let b = cache.lookup(&m, 0x2000, 64, 24, checked).unwrap();
    cache.connect(a, b, checked);
    assert_eq!(cache.links[a.slot], cache.entry(b));
    let old = cache.entry(b);
    let mut cpu = Cpu::new(0x2000, 0);
    cache.execute_cooperative(&mut cpu, &mut m, 4096).unwrap();
    assert_ne!(cache.entry(b), old);
    assert_eq!(cache.links[a.slot], cache.entry(b));
    let row = ibtc_class_slot(0x2000, 2);
    assert_eq!(cache.links[row + 1], cache.entry(b));
    cache.remove(b.slot);
    assert_eq!(cache.links[a.slot], 0);
    assert_eq!(cache.links[row + 1], 0);
}
#[test]
fn grouped_unscaled_offsets_preserve_every_byte_for_integer_and_vector_widths() {
    // LDUR x0,[x1,#4]; LDUR w2,[x1,#9]; LDUR q3,[x1,#17]; STR q3,[x1,#48]; SVC.
    let words = [0xf8404020, 0xb8409022, 0x3cc11023, 0x3d800c23, 0xd4000001];
    let mut m = memory(0x1000, &words);
    m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    let data: Vec<u8> = (0..128).collect();
    m.write(0x4000, &data).unwrap();
    let (cpu, e, out) = run(&mut m, 0x1000, 0x4000, 0);
    assert!(
        matches!(out, trames_engine::SliceOutcome::Syscall { .. }),
        "{out:?}"
    );
    assert_eq!(
        cpu.x(0),
        u64::from_le_bytes(data[4..12].try_into().unwrap())
    );
    assert_eq!(
        cpu.x(2),
        u32::from_le_bytes(data[9..13].try_into().unwrap()) as u64
    );
    assert_eq!(m.read_array::<16>(0x4030).unwrap(), data[17..33]);
    assert!(e.compilation_stats().memory_groups > 0);
}
#[test]
fn fixed_region_exits_keep_both_colliding_targets_linked() {
    // CBZ x2, second; MOV x0,1; B 0x2000; second: MOV x0,2; B 0x3000.
    let mut m = memory(
        0x1000,
        &[0xb4000062, 0xd2800020, 0x140003fe, 0xd2800040, 0x140007fc],
    );
    m.map(0x2000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
    for pc in [0x2000, 0x3000] {
        m.write_array(pc, 0xd4000001u32.to_le_bytes()).unwrap();
    }
    m.protect(0x2000, 2 * PAGE_SIZE, Permissions::RX).unwrap();
    let mut cpu = crate::Cpu::new(0x1000, 0);
    let mut e = engine();
    for input in [0, 1, 0, 1, 0, 1] {
        cpu.set_pc(0x1000);
        cpu.set_x(2, input);
        let out = cpu.run_cooperative_slice(&mut e, &mut m, 4096);
        assert!(
            matches!(out, trames_engine::SliceOutcome::Syscall { .. }),
            "{out:?}"
        );
        assert_eq!(cpu.x(0), if input == 0 { 2 } else { 1 });
    }
    let source = e
        .native
        .cold
        .index
        .iter()
        .find(|(k, _)| k.0 == 0x1000)
        .map(|(_, s)| *s)
        .unwrap();
    let node = e.native.nodes[source].as_ref().unwrap();
    let r = node.region.as_ref().unwrap();
    assert_eq!(r.exits.len(), 2);
    assert!(node.edges.iter().all(Option::is_some));
    assert_ne!(e.native.links[source], 0);
    assert_ne!(e.native.links[source + CACHE_LIMIT], 0);
    let first = node.edges[0].unwrap();
    let second = e.native.links[source + CACHE_LIMIT];
    e.native.remove(first.slot);
    assert_eq!(e.native.links[source], 0);
    assert_eq!(e.native.links[source + CACHE_LIMIT], second);
}
#[test]
fn default_product_policy_enables_native_regions() {
    let mut m = memory(0x1000, &[0x91000400, 0xf1000442, 0x54ffffc1, 0xd4000001]);
    let mut c = crate::Cpu::new(0x1000, 0);
    c.set_x(2, 100);
    let mut e = crate::Engine::default();
    e.set_statistics(false);
    let out = c.run_cooperative_slice(&mut e, &mut m, 4096);
    assert!(matches!(out, trames_engine::SliceOutcome::Syscall { .. }));
    assert_eq!(c.x(0), 100);
    assert!(e.compilation_stats().regions > 0);
}
#[test]
fn guest_fpcr_writes_survive_a_canonical_memory_helper() {
    let words = [0xd2a00803, 0xd51b4403, 0xf9400024, 0x1e212800, 0xd4000001];
    let mut m = memory(0x1000, &words);
    m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    let mut c = crate::Cpu::new(0x1000, 0);
    let mut state = c.architectural_state();
    state.vectors[0] = 1f32.to_bits() as u128;
    state.vectors[1] = (2f32.powi(-24)).to_bits() as u128;
    state.registers[1] = 0x4000;
    c.restore_architectural_state(&state);
    let mut e = engine();
    let out = c.run_cooperative_slice(&mut e, &mut m, 4096);
    assert!(
        matches!(out, trames_engine::SliceOutcome::Syscall { .. }),
        "{out:?}"
    );
    assert_eq!(
        c.architectural_state().vectors[0] as u32,
        1f32.to_bits() + 1
    );
    assert_eq!(c.architectural_state().fpcr, 0x400000);
}
#[test]
fn untaken_fp_successors_do_not_activate_the_physical_vector_bank() {
    let m = memory(
        0x1000,
        &[0xb4000062, 0x1e212800, 0x14000002, 0x91000400, 0xd4000001],
    );
    let mut cache = Cache::default();
    cache.set_statistics(false);
    let checked = m.instruction_identity();
    let h = cache.lookup(&m, 0x1000, 64, 24, checked).unwrap();
    let r = compile(&m, 0x1000, h.slot, &cache.cold.code_arena, true, true, true)
        .unwrap()
        .unwrap();
    let legacy = crate::native::Frame {
        remaining: 4096,
        blocks: 0,
        pc: 0x1000,
        syscall: 0,
        last_slot: NO_SLOT,
        links: cache.links.as_ptr(),
        epochs: [std::ptr::null(); 3],
        expected: [0; 3],
        link_pcs: cache.link_pcs.as_ptr(),
        sp: 0,
        nzcv: 0,
    };
    let mut m = m;
    for branch in [0, 1] {
        let mut c = Cpu::new(0x1000, 0);
        c.set_x(2, branch);
        let mut frame = prepare(&cache, &mut c, &mut m, 4096, h, &legacy);
        assert_eq!(
            unsafe {
                trames_jit_pinned_canary((&mut frame as *mut Frame<Memory>).cast(), r.entry())
            },
            0
        );
        assert_eq!(frame.fp_active, branch);
        assert_eq!(frame.pc, 0x1010);
    }
}
#[test]
fn active_fp_loop_backedges_skip_the_guard_and_keep_the_body_aligned() {
    let m = memory(0x1000, &[0x1e212800, 0xd1000442, 0xb5ffffc2, 0xd4000001]);
    let r = compile(
        &m,
        0x1000,
        0,
        &code_arena::Arena::default(),
        true,
        true,
        true,
    )
    .unwrap()
    .unwrap();
    let w = r.code.published_words();
    let probe = 0xf9400000 | ((offset!(fp_active) / 8) << 10) | (25 << 5) | 16;
    assert_eq!(w.iter().filter(|&&word| word == probe).count(), 1);
    let body = w.iter().position(|&word| word == 0x1e212800).unwrap();
    assert_eq!(body * 4 % 32, 0);
    assert!(w
        .iter()
        .enumerate()
        .any(|(i, &word)| word & 0xfc000000 == 0x14000000
            && i > body
            && (i as i64 + ((((word & 0x3ffffff) as i32) << 6) >> 6) as i64) == body as i64));
}
