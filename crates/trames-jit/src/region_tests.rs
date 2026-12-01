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
fn promote(e: &mut crate::Engine, m: &Memory, pc: u64) {
    let h = e
        .native
        .lookup(
            m,
            pc,
            BLOCK_LIMIT.min((PAGE_SIZE - (pc & (PAGE_SIZE - 1))) / 4),
            24,
            m.instruction_identity(),
        )
        .unwrap();
    e.native.nodes[h.slot].as_mut().unwrap().executions = REGION_HEAT;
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
    promote(&mut e, m, start);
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
        promote(&mut e, &m, 0x1000);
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
        matches!(out,trames_engine::SliceOutcome::Yield{instructions} if (65_537-64..=65_537+192).contains(&instructions)),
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
    promote(&mut e, &m, 0x1000);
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
    let words = [
        0x12001c43, 0x38634824, 0xf84084c5, 0xf1000442, 0x54ffff81, 0xd4000001,
    ];
    let mut m = memory(0x1000, &words);
    m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write(0x4000, &[7u8; 256]).unwrap();
    let mut cpu = crate::Cpu::new(0x1000, 0);
    cpu.set_x(1, 0x4000);
    cpu.set_x(2, 5);
    cpu.set_x(6, 0x8000);
    let mut e = engine();
    promote(&mut e, &m, 0x1000);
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
        true,
    )
    .unwrap()
    .unwrap();
    assert_eq!(r.spans(), 0);
}
#[test]
fn mandatory_mixed_directions_share_a_read_write_probe() {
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
    assert!(e.compilation_stats().memory_groups > 0);
}
#[test]
fn biased_region_indirect_return_keeps_the_original_target_pc() {
    let words = [0x12001c43, 0x38634824, 0xf1000442, 0x54ffffa1, 0xd61f00e0];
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
        cpu.set_x(2, 7);
        promote(&mut e, &m, 0x1000);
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
    cache.nodes[b.slot].as_mut().unwrap().executions = REGION_HEAT;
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
        promote(&mut e, &m, 0x1000);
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
    assert!(node.edges[..2].iter().all(Option::is_some));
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
    c.set_x(2, 1_000_000);
    let mut e = crate::Engine::default();
    e.set_statistics(false);
    c.run_cooperative_slice(&mut e, &mut m, 65_536);
    assert_eq!(e.compilation_stats().regions, 0);
    c.run_cooperative_slice(&mut e, &mut m, 65_536);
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
    let r = compile(
        &m,
        0x1000,
        h.slot,
        &cache.cold.code_arena,
        true,
        true,
        true,
        true,
    )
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

#[test]
fn cold_code_stays_single_block_until_the_sixteenth_observed_entry() {
    let mut m = memory(0x1000, &[0xf9400020, 0x91000400, 0xf9000020, 0xd4000001]);
    m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    let mut c = crate::Cpu::new(0x1000, 0);
    c.set_x(1, 0x4000);
    let mut e = engine();
    for count in 1..=17 {
        c.set_pc(0x1000);
        let out = c.run_cooperative_slice(&mut e, &mut m, 4096);
        assert!(matches!(out, trames_engine::SliceOutcome::Syscall { .. }));
        assert_eq!(c.x(0), count);
        if count < 16 {
            assert_eq!(e.compilation_stats().regions, 0);
        } else {
            assert!(e.compilation_stats().regions > 0);
        }
    }
}

#[test]
fn readonly_region_compilation_keeps_existing_data_tlb_rows() {
    let mut m = memory(0x1000, &[0x91000400, 0x140003ff]);
    m.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write_array(0x2000, 0xd4000001u32.to_le_bytes()).unwrap();
    m.protect(0x2000, PAGE_SIZE, Permissions::RX).unwrap();
    let mut cache = Cache::default();
    cache.set_statistics(false);
    cache.cooperative = true;
    let checked = m.instruction_identity();
    cache.active = Some((checked, 24));
    let h = cache.lookup(&m, 0x1000, 64, 24, checked).unwrap();
    cache.nodes[h.slot].as_mut().unwrap().executions = REGION_HEAT;
    let _borrow = cache.borrowed_session();
    // Metadata-only synthetic row; these scalar guest words never dereference it.
    cache.cold.session.admit(trames_memory::NativePage {
            writer: trames_memory::PageWriter::NONE,
        base: 0x40000,
        read: 0x80000,
        write: 0x80000,
    });
    let mut c = Cpu::new(0x1000, 0);
    cache.execute_cooperative(&mut c, &mut m, 4096).unwrap();
    assert!(cache.node(h).unwrap().region.is_some());
    assert_eq!(
        unsafe { (*cache.cold.session.pages().add(operand_slot(0x40000))).tag },
        0x40000
    );
}

#[test]
fn grouped_hot_stream_falls_through_without_a_skip_branch_or_cold_hole() {
    let m = memory(0x1000, &[0xf9400020, 0xf9400422, 0x91000463, 0xd4000001]);
    let r = compile(
        &m,
        0x1000,
        0,
        &code_arena::Arena::default(),
        true,
        true,
        true,
        true,
    )
    .unwrap()
    .unwrap();
    let words = r.code.published_words();
    let second = words.iter().position(|&w| w == 0xf94007c2).unwrap();
    assert_eq!(words[second + 1], 0x91000463);
    assert_eq!(r.groups, 1);
}

#[test]
fn span_bounds_flow_across_both_branch_predecessors_and_bind_a_cold_base() {
    let words = [
        0x12001c43, 0xb4000047, 0x14000001, 0x38634b04, 0x8b040000, 0xf1000442, 0x54ffff41,
        0xd4000001,
    ];
    let mut m = memory(0x1000, &words);
    m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write(0x4000, &[1u8; 256]).unwrap();
    let mut c = crate::Cpu::new(0x1000, 0);
    c.set_x(24, 0x4000);
    let mut e = engine();
    promote(&mut e, &m, 0x1000);
    for branch in [0, 1] {
        c.set_pc(0x1000);
        c.set_x(0, 0);
        c.set_x(2, 1000);
        c.set_x(7, branch);
        let out = c.run_cooperative_slice(&mut e, &mut m, 1_000_000);
        assert!(
            matches!(out, trames_engine::SliceOutcome::Syscall { .. }),
            "{out:?}"
        );
        assert_eq!(c.x(0), 1000);
        assert_eq!(c.x(24), 0x4000);
    }
    let r = e
        .native
        .nodes
        .iter()
        .flatten()
        .find_map(|n| n.region.as_ref().filter(|r| r.spans() != 0))
        .unwrap();
    assert!(r.plan.admitted.get() >= 2);
    assert!(r
        .fast
        .as_ref()
        .unwrap()
        .code
        .published_words()
        .contains(&0x38634bc4));
}

#[test]
fn dynamic_invariant_mask_sizes_a_64k_halfword_array_once_at_entry() {
    let words = [
        0x0a050043, 0x78635b04, 0x8b040000, 0xf1000442, 0x54ffff81, 0xd4000001,
    ];
    let mut m = memory(0x1000, &words);
    m.map(0x4000, 65536, Permissions::RW).unwrap();
    m.write(0x4000, &[1u8, 0].repeat(32768)).unwrap();
    let mut c = crate::Cpu::new(0x1000, 0);
    c.set_x(24, 0x4000);
    c.set_x(5, 32767);
    c.set_x(2, 1000);
    let mut e = engine();
    promote(&mut e, &m, 0x1000);
    let out = c.run_cooperative_slice(&mut e, &mut m, 1_000_000);
    assert!(
        matches!(out, trames_engine::SliceOutcome::Syscall { .. }),
        "{out:?}"
    );
    assert_eq!(c.x(0), 1000);
    assert_eq!(c.x(24), 0x4000);
    let r = e
        .native
        .nodes
        .iter()
        .flatten()
        .find_map(|n| n.region.as_ref().filter(|r| r.spans() != 0))
        .unwrap();
    assert!(matches!(
        r.plan.spans[0].ranges[0].bound,
        Bound::Register {
            reg: 5,
            wide: false
        }
    ));
    assert!(r.plan.admitted.get() > 0);
    assert_eq!(span_end(1 << 63, 1, 2), None);
}

#[test]
fn a_native_link_admits_the_target_span_without_an_outer_rust_reentry() {
    let words = [
        0x12001c43, 0x38634824, 0x8b040000, 0xf1000442, 0x54ffff81, 0xd4000001,
    ];
    let mut m = memory(0x2000, &words);
    m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write_array(0x1000, 0x14000400u32.to_le_bytes()).unwrap();
    m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write(0x4000, &[1u8; 256]).unwrap();
    let mut e = engine();
    promote(&mut e, &m, 0x2000);
    let mut c = crate::Cpu::new(0x2000, 0);
    c.set_x(1, 0x4000);
    c.set_x(2, 100);
    c.run_cooperative_slice(&mut e, &mut m, 4096);
    let checked = m.instruction_identity();
    let a = e.native.lookup(&m, 0x1000, 64, 24, checked).unwrap();
    let b = e.native.lookup(&m, 0x2000, 64, 24, checked).unwrap();
    e.native.connect(a, b, checked);
    let old = e
        .native
        .node(b)
        .unwrap()
        .region
        .as_ref()
        .unwrap()
        .plan
        .admitted
        .get();
    assert_eq!(e.native.links[a.slot], e.native.entry(b));
    c.set_pc(0x1000);
    c.set_x(0, 0);
    c.set_x(2, 100);
    let out = c.run_cooperative_slice(&mut e, &mut m, 4096);
    assert!(matches!(out, trames_engine::SliceOutcome::Syscall { .. }));
    assert_eq!(c.x(0), 100);
    assert_eq!(
        e.native
            .node(b)
            .unwrap()
            .region
            .as_ref()
            .unwrap()
            .plan
            .admitted
            .get(),
        old + 1
    );
}

#[test]
fn all_four_fixed_exits_keep_dedicated_cells_and_revoke_independently() {
    let b = |from: u64, to: u64| 0x14000000 | (((to as i64 - from as i64) / 4) as u32 & 0x3ffffff);
    let mut m = memory(
        0x1000,
        &[
            0xb4000102,
            0xf100045f,
            0x540000a0,
            0xf100085f,
            0x54000040,
            b(0x1014, 0x5000),
            b(0x1018, 0x4000),
            b(0x101c, 0x3000),
            b(0x1020, 0x2000),
        ],
    );
    m.map(0x2000, 4 * PAGE_SIZE, Permissions::RW).unwrap();
    for pc in [0x2000, 0x3000, 0x4000, 0x5000] {
        m.write_array(pc, 0xd4000001u32.to_le_bytes()).unwrap();
    }
    m.protect(0x2000, 4 * PAGE_SIZE, Permissions::RX).unwrap();
    let mut e = engine();
    promote(&mut e, &m, 0x1000);
    let mut c = crate::Cpu::new(0x1000, 0);
    for input in [0, 1, 2, 3, 0, 1, 2, 3] {
        c.set_pc(0x1000);
        c.set_x(2, input);
        let out = c.run_cooperative_slice(&mut e, &mut m, 4096);
        assert!(matches!(out, trames_engine::SliceOutcome::Syscall { .. }));
        assert_eq!(c.pc(), 0x2004 + input * PAGE_SIZE);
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
    assert_eq!(node.region.as_ref().unwrap().exits.len(), 4);
    assert!(node.edges.iter().all(Option::is_some));
    let cells: Vec<_> = (0..4)
        .map(|arm| e.native.links[source + arm * CACHE_LIMIT])
        .collect();
    assert!(cells.iter().all(|&c| c != 0));
    let removed = node.edges[2].unwrap();
    e.native.remove(removed.slot);
    for (arm, &entry) in cells.iter().enumerate() {
        assert_eq!(
            e.native.links[source + arm * CACHE_LIMIT],
            if arm == 2 { 0 } else { entry }
        );
    }
}

#[test]
fn a_join_without_a_bound_on_every_predecessor_declines_the_span() {
    let m = memory(
        0x1000,
        &[
            0xb4000047, 0x12001c43, 0x38634b04, 0xf1000442, 0x54ffff81, 0xd4000001,
        ],
    );
    let r = compile(
        &m,
        0x1000,
        0,
        &code_arena::Arena::default(),
        true,
        true,
        true,
        true,
    )
    .unwrap()
    .unwrap();
    assert_eq!(r.spans(), 0);
}

#[test]
fn ordinary_memory_miss_readmits_three_spans_and_restores_both_cold_bases() {
    // Three indexed arrays (x24 bound to x26, x28 loaded into x30, x1 hot)
    // followed by an ordinary load whose first TLB probe must miss.
    let words = [
        0x12001c43, 0x38634b04, 0x38634b85, 0x38634826, 0xf9400107, 0x8b040000, 0x8b050000,
        0x8b060000, 0x8b070000, 0xf1000442, 0x54fffec1, 0xd4000001,
    ];
    let mut m = memory(0x1000, &words);
    m.map(0x4000, 4 * PAGE_SIZE, Permissions::RW).unwrap();
    for (base, byte) in [(0x4000, 1), (0x5000, 2), (0x6000, 3)] {
        m.write(base, &[byte; 256]).unwrap();
    }
    m.write_array(0x7000, 7u64.to_le_bytes()).unwrap();
    let mut c = crate::Cpu::new(0x1000, 0);
    for (r, value) in [
        (24, 0x4000),
        (28, 0x5000),
        (1, 0x6000),
        (8, 0x7000),
        (2, 1000),
    ] {
        c.set_x(r, value);
    }
    let mut e = engine();
    promote(&mut e, &m, 0x1000);
    let out = c.run_cooperative_slice(&mut e, &mut m, 1_000_000);
    assert!(
        matches!(out, trames_engine::SliceOutcome::Syscall { .. }),
        "{out:?}"
    );
    assert_eq!(c.x(0), 13000);
    assert_eq!((c.x(24), c.x(28), c.x(1)), (0x4000, 0x5000, 0x6000));
    let r = e
        .native
        .nodes
        .iter()
        .flatten()
        .find_map(|n| n.region.as_ref())
        .unwrap();
    assert_eq!(r.spans(), 3);
    assert!(r.plan.admitted.get() >= 2);
}

#[test]
fn declined_readmission_resumes_after_the_completed_store_and_writeback() {
    use trames_memory::{Access, MemoryError};
    struct Once {
        memory: Memory,
        loans: usize,
        stores: usize,
    }
    impl CpuMemory for Once {
        fn mapped_at_or_after(&self, a: u64) -> bool {
            self.memory.mapped_at_or_after(a)
        }
        fn read(&self, a: u64, o: &mut [u8]) -> Result<(), MemoryError> {
            self.memory.read(a, o)
        }
        fn write(&mut self, a: u64, b: &[u8]) -> Result<(), MemoryError> {
            self.stores += 1;
            self.memory.write(a, b)
        }
        fn check(&self, a: u64, n: usize, k: Access) -> Result<(), MemoryError> {
            self.memory.check(a, n, k)
        }
        fn check_translation(&self, a: u64) -> Result<(), MemoryError> {
            self.memory.check_translation(a)
        }
        fn fetch_u32(&self, a: u64) -> Result<u32, MemoryError> {
            self.memory.fetch_u32(a)
        }
        fn instruction_identity(&self) -> (u64, u64, u64) {
            self.memory.instruction_identity()
        }
        fn instruction_page_identity(&self, a: u64) -> Result<(u64, u64, u64), MemoryError> {
            self.memory.instruction_page_identity(a)
        }
        fn atomic_update<T>(
            &mut self,
            a: u64,
            n: usize,
            f: impl FnOnce(&mut [u8]) -> (T, bool),
        ) -> Result<T, MemoryError> {
            self.memory.atomic_update(a, n, f)
        }
        fn exclusive_read(&mut self, a: u64, o: &mut [u8]) -> Result<u128, MemoryError> {
            self.memory.exclusive_read(a, o)
        }
        fn exclusive_write(
            &mut self,
            a: u64,
            b: &[u8],
            t: Option<u128>,
        ) -> Result<bool, MemoryError> {
            self.memory.exclusive_write(a, b, t)
        }
        fn cpu_hardware_ordering(&self) -> bool {
            true
        }
        fn cpu_native_available(&self) -> bool {
            true
        }
        fn instruction_epochs(&self) -> Option<trames_memory::InstructionEpochs<'_>> {
            self.memory.instruction_epochs()
        }
        unsafe fn cpu_native_span(&mut self, a: u64, n: usize, write: bool) -> Option<usize> {
            self.loans += 1;
            if self.loans != 1 {
                return None;
            }
            unsafe { self.memory.cpu_native_span(a, n, write) }
        }
    }
    // The store has post-index writeback; neither may be repeated on fallback.
    let words = [
        0x12001c43, 0x38634824, 0xf8008504, 0x8b040000, 0xf1000442, 0x54ffff61, 0xd4000001,
    ];
    let mut m = memory(0x1000, &words);
    m.map(0x4000, 3 * PAGE_SIZE, Permissions::RW).unwrap();
    m.write(0x4000, &[3; 256]).unwrap();
    let mut e = engine();
    promote(&mut e, &m, 0x1000);
    let mut m = Once {
        memory: m,
        loans: 0,
        stores: 0,
    };
    let mut c = crate::Cpu::new(0x1000, 0);
    c.set_x(1, 0x4000);
    c.set_x(2, 100);
    c.set_x(8, 0x5000);
    let out = c.run_cooperative_slice(&mut e, &mut m, 4096);
    assert!(
        matches!(out, trames_engine::SliceOutcome::Syscall { .. }),
        "{out:?}"
    );
    assert_eq!((c.x(0), c.x(1), c.x(8)), (300, 0x4000, 0x5320));
    assert_eq!(m.stores, 100);
    assert_eq!(m.loans, 2);
}

#[test]
fn loop_exit_base_write_does_not_reject_a_shifted_and_copied_halfword_bound() {
    // LDRH w3,[x8]; LSL x3,x3,#1; MOV x5,x3; LDRB w4,[x24,x5];
    // ADD sum; SUBS count; B.NE root; ADD x24,x24,#1; SVC.
    let words = [
        0x79400103, 0xd37ff863, 0xaa0303e5, 0x38656b04, 0x8b040000, 0xf1000442, 0x54ffff41,
        0x91000718, 0xd4000001,
    ];
    let mut m = memory(0x1000, &words);
    m.map(0x4000, 131072 + PAGE_SIZE, Permissions::RW).unwrap();
    m.write(0x4000, &[3; 131072]).unwrap();
    m.write_array(0x24000, 255u16.to_le_bytes()).unwrap();
    let mut c = crate::Cpu::new(0x1000, 0);
    c.set_x(24, 0x4000);
    c.set_x(8, 0x24000);
    c.set_x(2, 1000);
    let mut e = engine();
    promote(&mut e, &m, 0x1000);
    let out = c.run_cooperative_slice(&mut e, &mut m, 1_000_000);
    assert!(
        matches!(out, trames_engine::SliceOutcome::Syscall { .. }),
        "{out:?}"
    );
    assert_eq!((c.x(0), c.x(24)), (3000, 0x4001));
    let r = e
        .native
        .nodes
        .iter()
        .flatten()
        .find_map(|n| n.region.as_ref().filter(|r| r.spans() != 0))
        .unwrap();
    assert_eq!(r.instructions, 7);
    assert!(matches!(
        r.plan.spans[0].ranges[0].bound,
        Bound::Constant(131070)
    ));
    assert!(r.plan.admitted.get() > 0);
}

#[test]
fn pointer_arithmetic_and_unbounded_sites_keep_the_original_base_beside_a_span() {
    // The same invariant hot base is used in arithmetic and an unbounded index.
    // Only the proven 256-byte access can use the admitted pointer in x26.
    let words = [
        0x12001c43, 0x38634824, 0x91000c27, 0x38666825, 0x8b040000, 0x8b050000, 0xf1000442,
        0x54ffff21, 0xd4000001,
    ];
    let mut m = memory(0x1000, &words);
    m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write(0x4000, &[1; 256]).unwrap();
    m.write(0x41ff, &[2]).unwrap();
    let mut c = crate::Cpu::new(0x1000, 0);
    c.set_x(1, 0x4000);
    c.set_x(2, 1000);
    c.set_x(6, 511);
    let mut e = engine();
    promote(&mut e, &m, 0x1000);
    let out = c.run_cooperative_slice(&mut e, &mut m, 1_000_000);
    assert!(
        matches!(out, trames_engine::SliceOutcome::Syscall { .. }),
        "{out:?}"
    );
    assert_eq!((c.x(0), c.x(1), c.x(7)), (3000, 0x4000, 0x4003));
    let r = e
        .native
        .nodes
        .iter()
        .flatten()
        .find_map(|n| n.region.as_ref().filter(|r| r.spans() != 0))
        .unwrap();
    assert!(!r.plan.spans[0].bias_base);
    assert_eq!(r.plan.spans[0].sites, [0x1004]);
    assert!(r.plan.admitted.get() >= 2);
}

#[test]
fn hot_acyclic_indexed_regions_do_not_call_a_loop_admission_helper() {
    let m = memory(0x1000, &[0x12001c43, 0x38634824, 0xd4000001]);
    let r = compile(
        &m,
        0x1000,
        0,
        &code_arena::Arena::default(),
        true,
        true,
        true,
        true,
    )
    .unwrap()
    .unwrap();
    assert_eq!(r.spans(), 0);
    assert!(r.fast.is_none());
}

#[test]
fn repeated_span_entries_reuse_exports_only_until_the_original_slice_ends() {
    let mut m = memory(
        0x1000,
        &[0x12001c43, 0x38634824, 0xf1000442, 0x54ffffa1, 0xd4000001],
    );
    m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write(0x4000, &[3; 256]).unwrap();
    let r = compile(
        &m,
        0x1000,
        0,
        &code_arena::Arena::default(),
        true,
        true,
        true,
        true,
    )
    .unwrap()
    .unwrap();
    let mut c = crate::Cpu::new(0x1000, 0);
    c.set_x(1, 0x4000);
    let session = Rc::new(session::Session::default());
    let scope = session::Session::borrow(&session);
    let first = r.plan.cached_borrow(&c.inner, &mut m, &session).unwrap();
    assert_eq!(
        r.plan.cached_borrow(&c.inner, &mut m, &session),
        Some(first)
    );
    assert_eq!(r.plan.admitted.get(), 1);
    // Eviction must not leave a dangling invalidation record in Session.
    let retained = Rc::downgrade(&r.plan.cache);
    drop(r);
    assert!(retained.upgrade().is_some());
    drop(scope);
    assert!(retained.upgrade().is_none());

    let r = compile(
        &m,
        0x1000,
        0,
        &code_arena::Arena::default(),
        true,
        true,
        true,
        true,
    )
    .unwrap()
    .unwrap();
    let scope = session::Session::borrow(&session);
    assert!(r.plan.cached_borrow(&c.inner, &mut m, &session).is_some());
    drop(scope);
    m.protect(0x4000, PAGE_SIZE, Permissions::NONE).unwrap();
    let _scope = session::Session::borrow(&session);
    assert!(r.plan.cached_borrow(&c.inner, &mut m, &session).is_none());
}

#[test]
fn inline_span_hits_preserve_flags_and_recheck_cold_bases_and_dynamic_extents() {
    let words = [
        0x9a1f00c6, 0x0a050043, 0x78635b04, 0x8b040000, 0xf1000442, 0x54ffff61, 0xd4000001,
    ];
    let mut m = memory(0x1000, &words);
    m.map(0x4000, PAGE_SIZE * 4, Permissions::RW).unwrap();
    m.write(0x4000, &[1u8, 0].repeat(8192)).unwrap();
    let mut registry = Default::default();
    let mut view = m.parallel_view(&mut registry).unwrap();
    // SAFETY: sole complete idle execution owner; source stays idle below.
    assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
    let mut cache = Cache::default();
    cache.set_statistics(false);
    let h = cache
        .lookup(&view, 0x1000, 64, 24, view.instruction_identity())
        .unwrap();
    cache.nodes[h.slot].as_mut().unwrap().executions = REGION_HEAT;
    let mut cpu = Cpu::new(0x1000, 0);
    let scope = cache.borrowed_session();
    for (base, mask, carry, bridges) in [
        (0x4000, 127, 0, 1),
        (0x4000, 63, 1, 1),
        (0x4000, 255, 0, 2),
        (0x6000, 255, 1, 3),
        (0x6000, 0x1234_0000_0000_007f, 0, 3),
    ] {
        cpu.pc = 0x1000;
        cpu.set_x(0, 0);
        cpu.set_x(2, 1_000_000);
        cpu.set_x(5, mask);
        cpu.set_x(6, 0);
        cpu.set_x(24, base);
        cpu.set_nzcv(carry << 1);
        let out = cache.execute_cooperative(&mut cpu, &mut view, 96).unwrap();
        assert!(out.exit == Exit::Continue);
        let iterations = 1_000_000 - cpu.x(2);
        assert!(iterations > 0);
        assert_eq!(cpu.x(0), iterations);
        assert_eq!(
            cpu.x(6),
            iterations - 1 + carry as u64,
            "entry NZCV/base={base:x}"
        );
        let r = cache.nodes[h.slot]
            .as_ref()
            .unwrap()
            .region
            .as_ref()
            .unwrap();
        assert_eq!(
            r.plan.bridges.get(),
            bridges,
            "base={base:x}, mask={mask:x}"
        );
        assert_ne!(r.plan.cache.fast_entry.get(), 0);
    }
    drop(scope);
    let r = cache.nodes[h.slot]
        .as_ref()
        .unwrap()
        .region
        .as_ref()
        .unwrap();
    assert_eq!(
        r.plan.cache.fast_entry.get(),
        0,
        "original slice end retires native hit entry"
    );
}

#[test]
fn mixed_group_cannot_manufacture_read_permission_or_preempt_an_earlier_effect() {
    // LDR x0,[x1]; STR x0,[x1,#8]. A write-only page must fault on the load.
    let mut m = memory(0x1000, &[0xf9400020, 0xf9000420, 0xd4000001]);
    m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write_array(0x4008, [73; 8]).unwrap();
    m.protect(
        0x4000,
        PAGE_SIZE,
        Permissions {
            read: false,
            write: true,
            execute: false,
        },
    )
    .unwrap();
    let (_, _, out) = run(&mut m, 0x1000, 0x4000, 0);
    assert!(matches!(out, trames_engine::SliceOutcome::Fault(_)));
    m.protect(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    assert_eq!(m.read_array::<8>(0x4008).unwrap(), [73; 8]);
    // The same mandatory group on RO RAM must keep the completed first load
    // when its speculative write probe declines and the real store faults.
    m.write_array(0x4000, 41u64.to_le_bytes()).unwrap();
    m.protect(0x4000, PAGE_SIZE, Permissions::R).unwrap();
    let (cpu, _, out) = run(&mut m, 0x1000, 0x4000, 0);
    assert!(matches!(out, trames_engine::SliceOutcome::Fault(_)));
    assert_eq!(cpu.pc(), 0x1004);
    assert_eq!(cpu.x(0), 41);
}

#[test]
fn cached_span_entry_can_rejoin_a_group_fault_without_replaying_a_store() {
    // Indexed span plus a separate mandatory mixed direction group.
    let words = [
        0x12001c43, 0x38634b04, 0xf9000026, 0xf9400427, 0x8b040000, 0xf1000442, 0x54ffff41,
        0xd4000001,
    ];
    let mut m = memory(0x1000, &words);
    m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write(0x4000, &[1; 256]).unwrap();
    m.map(0x6000, PAGE_SIZE, Permissions::RW).unwrap();
    let mut registry = Default::default();
    let mut view = m.parallel_view(&mut registry).unwrap();
    // SAFETY: complete sole idle actor, source remains untouched.
    assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
    let mut cache = Cache::default();
    cache.set_statistics(false);
    let h = cache
        .lookup(&view, 0x1000, 64, 24, view.instruction_identity())
        .unwrap();
    cache.nodes[h.slot].as_mut().unwrap().executions = REGION_HEAT;
    let mut cpu = Cpu::new(0x1000, 0);
    cpu.set_x(24, 0x4000);
    cpu.set_x(1, 0x6000);
    cpu.set_x(2, 1_000_000);
    cpu.set_x(6, 73);
    let _scope = cache.borrowed_session();
    assert!(
        cache
            .execute_cooperative(&mut cpu, &mut view, 96)
            .unwrap()
            .exit
            == Exit::Continue
    );
    {
        let r = cache.nodes[h.slot]
            .as_ref()
            .unwrap()
            .region
            .as_ref()
            .unwrap();
        assert!(r.spans() > 0 && r.groups > 0 && r.fast.as_ref().unwrap().groups > 0);
        assert_eq!(r.plan.bridges.get(), 1);
    }
    cpu.pc = 0x1000;
    cpu.set_x(1, 0x6ff8);
    cpu.set_x(2, 1_000_000);
    cpu.set_x(6, 91);
    assert!(cache.execute_cooperative(&mut cpu, &mut view, 96).is_err());
    assert_eq!(cpu.pc, 0x100c);
    assert_eq!(view.read_array::<8>(0x6ff8).unwrap(), 91u64.to_le_bytes());
    let r = cache.nodes[h.slot]
        .as_ref()
        .unwrap()
        .region
        .as_ref()
        .unwrap();
    assert_eq!(
        r.plan.bridges.get(),
        1,
        "second entry must have bypassed the cold bridge"
    );
}

#[test]
fn linked_backedge_defers_native_link_until_the_target_promotion_attempt() {
    let mut m = memory(0x1000, &[0x91000400, 0x140003ff]);
    m.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
    for (i, w) in [0xf1000442u32, 0x54ff7fe1, 0xd4000001].iter().enumerate() {
        m.write_array(0x2000 + i as u64 * 4, w.to_le_bytes())
            .unwrap();
    }
    m.protect(0x2000, PAGE_SIZE, Permissions::RX).unwrap();
    let mut cache = Cache::default();
    cache.set_statistics(false);
    cache.cooperative = true;
    let checked = m.instruction_identity();
    let a = cache.lookup(&m, 0x2000, 64, 24, checked).unwrap();
    let b = cache.lookup(&m, 0x1000, 64, 24, checked).unwrap();
    // Exercise an observed backward connection independently of the decoder's
    // optional direct loop annotation (also covers future indirect backedges).
    cache.nodes[a.slot].as_mut().unwrap().loop_target = None;
    cache.connect(a, b, checked);
    assert!(cache.nodes[b.slot].as_ref().unwrap().loop_head);
    assert_eq!(
        cache.links[a.slot + native_edge(&cache, a, b) * CACHE_LIMIT],
        0
    );
    let mut cpu = Cpu::new(0x1000, 0);
    cpu.set_x(2, 1000);
    cache.execute_cooperative(&mut cpu, &mut m, 96).unwrap();
    assert!(cache.nodes[b.slot].as_ref().unwrap().region_attempted);
    assert!(cache.nodes[b.slot].as_ref().unwrap().executions < REGION_HEAT);
}
fn native_edge(cache: &Cache, a: Handle, b: Handle) -> usize {
    usize::from(cache.node(a).unwrap().block.as_ref().is_some_and(
        |block| matches!(block.flow,Flow::Choice(taken) if taken==cache.node(b).unwrap().key.0),
    ))
}

#[test]
fn region_cold_promotions_preserve_unused_live_slots_and_all_architectural_fields() {
    let words = [
        0x91000718, 0x8b180339, 0xca19035a, 0x12001c43, 0x38634824, 0x8b04037b, 0xaa1803e0,
        0xf1000442, 0x54ffff01, 0xd4000001,
    ];
    let mut a = memory(0x1000, &words);
    let mut b = memory(0x1000, &words);
    for m in [&mut a, &mut b] {
        m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write(0x4000, &[3; 256]).unwrap();
        m.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write_array(0x2000, 0x910004a5u32.to_le_bytes()).unwrap(); // incoming live x5 changes
        m.write_array(0x2004, 0x17fffbffu32.to_le_bytes()).unwrap();
        m.protect(0x2000, PAGE_SIZE, Permissions::RX).unwrap();
    }
    let mut cpu = crate::Cpu::new(0x2000, 0x4ff0);
    for r in 0..31 {
        cpu.set_x(r, 0x1234_5000 + r as u64 * 17);
    }
    cpu.set_x(1, 0x4000);
    cpu.set_x(2, 1000);
    cpu.inner.set_nzcv(13);
    let mut expected = cpu.inner.clone();
    let mut e = engine();
    promote(&mut e, &a, 0x1000);
    let out = cpu.run_cooperative_slice(&mut e, &mut a, 100_000);
    assert!(matches!(out, trames_engine::SliceOutcome::Syscall { .. }));
    let reference = expected.run_slice(&mut b, 100_000);
    assert!(matches!(
        reference,
        trames_engine::SliceOutcome::Syscall { .. }
    ));
    assert_eq!(cpu.architectural_state(), expected.architectural_state());
    let region = e
        .native
        .nodes
        .iter()
        .flatten()
        .find_map(|n| n.region.as_ref().filter(|r| r.spans() > 0))
        .unwrap();
    let assignments: Vec<_> = region.mapping.assignments().collect();
    assert!(assignments.iter().any(|&(guest, _)| guest == 24));
    assert!(assignments.iter().any(|&(guest, _)| guest == 25));
    assert!(assignments
        .iter()
        .all(|&(_, slot)| (5..=12).contains(&slot)));
    // Every original caller/region exit sees the live incoming value, not the
    // stale canonical bank value present before the prefix updated x5.
    assert_eq!(cpu.x(5), 0x1234_5000 + 5 * 17 + 1);
}

#[test]
fn promoted_cold_data_and_base_are_canonical_at_late_fault_and_indirect_exit() {
    for failing in [false, true] {
        // cold x24 indexed base; cold x25 data accumulator, x26 indirect target.
        let words = [
            0x12001c43, 0x38634b04, 0x8b040339, 0xf9000039, 0xf940043b, 0xf1000442, 0x54ffff41,
            0xd61f0340,
        ];
        let mut a = memory(0x1000, &words);
        let mut b = memory(0x1000, &words);
        for m in [&mut a, &mut b] {
            m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
            m.write(0x4000, &[3; 256]).unwrap();
            m.map(0x6000, PAGE_SIZE, Permissions::RW).unwrap();
            m.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
            m.write_array(0x2000, 0xd4000001u32.to_le_bytes()).unwrap();
            m.protect(0x2000, PAGE_SIZE, Permissions::RX).unwrap();
        }
        let mut cpu = crate::Cpu::new(0x1000, 0x6ff0);
        for reg in 0..31 {
            cpu.set_x(reg, 0xaabb_0000 + reg as u64);
        }
        cpu.set_x(1, if failing { 0x6ff8 } else { 0x6000 });
        cpu.set_x(2, 1000);
        cpu.set_x(24, 0x4000);
        cpu.set_x(25, 41);
        cpu.set_x(26, 0x2000);
        let mut expected = cpu.inner.clone();
        let mut e = engine();
        promote(&mut e, &a, 0x1000);
        let out = cpu.run_cooperative_slice(&mut e, &mut a, 100_000);
        let reference = expected.run_slice(&mut b, 100_000);
        assert_eq!(
            matches!(out, trames_engine::SliceOutcome::Fault(_)),
            failing
        );
        assert_eq!(
            matches!(reference, trames_engine::SliceOutcome::Fault(_)),
            failing
        );
        assert_eq!(cpu.architectural_state(), expected.architectural_state());
        assert_eq!(
            a.read_array::<4096>(0x6000).unwrap(),
            b.read_array::<4096>(0x6000).unwrap()
        );
        assert!(e
            .native
            .nodes
            .iter()
            .flatten()
            .filter_map(|n| n.region.as_ref())
            .any(|r| r.mapping.assignments().any(|(guest, _)| guest == 25)));
    }
}

#[test]
fn promoted_shared_rows_keep_cold_operands_across_native_hits_and_checked_faults() {
    for failing in [false, true] {
        let words = [
            0x12001c43, 0x38634b04, 0x8b040339, 0xf9000039, 0xf940043b, 0xf1000442, 0x54ffff41,
            0xd4000001,
        ];
        let mut a = memory(0x1000, &words);
        let mut b = memory(0x1000, &words);
        for m in [&mut a, &mut b] {
            m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
            m.write(0x4000, &[3; 256]).unwrap();
            m.map(0x6000, PAGE_SIZE, Permissions::RW).unwrap();
        }
        let mut registry = Default::default();
        let mut view = a.parallel_view(&mut registry).unwrap();
        let mut cpu = crate::Cpu::new(0x1000, 0x6ff0);
        for reg in 0..31 {
            cpu.set_x(reg, 0x5566_0000 + reg as u64);
        }
        cpu.set_x(1, if failing { 0x6ff8 } else { 0x6000 });
        cpu.set_x(2, 1000);
        cpu.set_x(24, 0x4000);
        cpu.set_x(25, 41);
        let mut expected = cpu.inner.clone();
        let mut e = engine();
        let h = e
            .native
            .lookup(
                &view,
                0x1000,
                64,
                24 | SHARED_PRIMARY,
                view.instruction_identity(),
            )
            .unwrap();
        e.native.nodes[h.slot].as_mut().unwrap().executions = REGION_HEAT;
        let out = cpu.run_cooperative_slice(&mut e, &mut view, 100_000);
        let reference = expected.run_slice(&mut b, 100_000);
        assert_eq!(
            matches!(out, trames_engine::SliceOutcome::Fault(_)),
            failing
        );
        assert_eq!(
            matches!(reference, trames_engine::SliceOutcome::Fault(_)),
            failing
        );
        assert_eq!(cpu.architectural_state(), expected.architectural_state());
        assert_eq!(
            view.read_array::<4096>(0x6000).unwrap(),
            b.read_array::<4096>(0x6000).unwrap()
        );
        assert!(e
            .native
            .node(h)
            .unwrap()
            .region
            .as_ref()
            .unwrap()
            .mapping
            .assignments()
            .any(|(guest, _)| guest == 25));
    }
}

#[test]
fn all_actual_cold_guests_can_be_promoted_without_touching_host_x18() {
    let words = [
        0x91000610, 0x8b100231, 0xca110252, 0x8b120318, 0x8b180339, 0x8b19035a, 0xca1a037b,
        0x8b1b039c, 0x12001c43, 0x38634824, 0x8b040000, 0xf1000442, 0x54fffe81, 0xd4000001,
    ];
    let mut a = memory(0x1000, &words);
    let mut b = memory(0x1000, &words);
    for m in [&mut a, &mut b] {
        m.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write(0x4000, &[3; 256]).unwrap();
    }
    let mut cpu = crate::Cpu::new(0x1000, 0x4ff0);
    for r in 0..31 {
        cpu.set_x(r, 0x1234_0000 + r as u64 * 17);
    }
    cpu.set_x(1, 0x4000);
    cpu.set_x(2, 1000);
    let mut expected = cpu.inner.clone();
    let mut e = engine();
    promote(&mut e, &a, 0x1000);
    assert!(matches!(
        cpu.run_cooperative_slice(&mut e, &mut a, 100_000),
        trames_engine::SliceOutcome::Syscall { .. }
    ));
    expected.run_slice(&mut b, 100_000);
    assert_eq!(cpu.architectural_state(), expected.architectural_state());
    let r = e
        .native
        .nodes
        .iter()
        .flatten()
        .find_map(|n| n.region.as_ref().filter(|r| r.spans() > 0))
        .unwrap();
    assert_eq!(r.mapping.assignments().count(), 8);
    // The ordinary pinned execution entry runs its real callee-save/x18 ABI
    // canary too; guest x18 lives in an unused ordinary slot, never host x18.
}
