// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_engine::Cpu as _;
use trames_engine::SliceOutcome;
use trames_memory::{Memory, MemoryError, Permissions};

fn memory(words: &[u32]) -> Memory {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    for (i, word) in words.iter().enumerate() {
        memory
            .write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
            .unwrap();
    }
    memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    memory.map(0x40000, PAGE_SIZE * 2, Permissions::RW).unwrap();
    memory.write(0x40000, &[0; 16]).unwrap();
    memory.write(0x41000, &[0; 16]).unwrap();
    memory
}
fn link(cache: &mut Cache, memory: &impl CpuMemory, from: u64, to: u64) -> (Handle, Handle) {
    let checked = memory.instruction_identity();
    let mode = 8 | if memory.cpu_native_available() || memory.cpu_native_shared_available() {
        16
    } else {
        0
    };
    let mode = mode
        | if !memory.cpu_native_available()
            && memory.cpu_native_shared_available()
            && cache.shared_options.0
        {
            SHARED_PRIMARY
        } else {
            0
        };
    let from = cache.lookup(memory, from, 64, mode, checked).unwrap();
    let to = cache.lookup(memory, to, 64, mode, checked).unwrap();
    // These tests exercise the original block/link ABI. Affine trace execution
    // and its state/fault boundaries are covered in affine_loop::tests.
    cache.nodes[from.slot].as_mut().unwrap().affine_loop = None;
    cache.nodes[to.slot].as_mut().unwrap().affine_loop = None;
    cache.connect(from, to, checked);
    (from, to)
}

#[test]
fn alternating_address_spaces_keep_independent_code_at_the_same_guest_pc() {
    let mut memories = [
        memory(&[0x91000400, 0xd4000001]),
        memory(&[0x91001c00, 0xd4000001]),
    ];
    assert_ne!(
        memories[0].instruction_identity().0,
        memories[1].instruction_identity().0
    );
    let mut cache = Cache::default();
    for _ in 0..16 {
        for (index, memory) in memories.iter_mut().enumerate() {
            let mut cpu = Cpu::new(0x1000, 0);
            let result = cache.execute(&mut cpu, memory, 64).unwrap();
            assert!(result.exit == Exit::Syscall);
            assert_eq!(result.instructions, 2);
            assert_eq!(cpu.x(0), [1, 7][index]);
        }
    }
    assert_eq!(cache.compilation_stats().blocks, 2);
    // A real code change still replaces the owning mm's translation only.
    memories[0]
        .protect(0x1000, PAGE_SIZE, Permissions::RW)
        .unwrap();
    memories[0]
        .write_array(0x1000, 0x91002400u32.to_le_bytes())
        .unwrap();
    memories[0]
        .protect(0x1000, PAGE_SIZE, Permissions::RX)
        .unwrap();
    for (index, memory) in memories.iter_mut().enumerate() {
        let mut cpu = Cpu::new(0x1000, 0);
        let result = cache.execute(&mut cpu, memory, 64).unwrap();
        assert!(result.exit == Exit::Syscall);
        assert_eq!(cpu.x(0), [9, 7][index]);
    }
    assert_eq!(cache.compilation_stats().blocks, 3);
}

#[test]
fn unlinking_visits_only_linked_slots_and_includes_an_evicted_slots_replacement() {
    let words: Vec<_> = (0..192).flat_map(|_| [0x91000400, 0xd4000001]).collect();
    let memory = memory(&words);
    let checked = memory.instruction_identity();
    let mut cache = Cache::default();
    for index in 0..128 {
        cache
            .lookup(&memory, 0x1000 + index * 8, 64, 24, checked)
            .unwrap();
    }
    let (source, _) = link(&mut cache, &memory, 0x1000, 0x1008);
    assert_eq!(cache.linked_nodes.len(), 2);
    cache.remove(source.slot);
    cache.cold.victim = source.slot;
    let (replacement, _) = link(&mut cache, &memory, 0x1400, 0x1408);
    assert_eq!(replacement.slot, source.slot);
    assert_eq!(cache.linked_nodes.len(), 3);
    cache.unlink_all();
    assert!(cache.linked_nodes.is_empty());
    assert!(cache.linked_slots.iter().all(|linked| !linked));
    assert!(cache.nodes.iter().flatten().all(|node| node.next.is_none()
        && node.edges.iter().all(Option::is_none)
        && node.incoming.is_empty()));
    assert!(cache.links[..IBTC_BASE].iter().all(|entry| *entry == 0));
    assert!(cache.tails.iter().all(|entry| *entry == 0));
}
fn run(cache: &mut Cache, cpu: &mut Cpu, memory: &mut impl CpuMemory, budget: u64) -> u64 {
    let mut retired = 0;
    loop {
        let exit = cache.execute(cpu, memory, budget).unwrap();
        retired += exit.instructions;
        assert!(exit.instructions != 0);
        if exit.exit == Exit::Syscall {
            return retired;
        }
    }
}

#[test]
fn compatible_memory_entrys_retain_page_loans_without_rust_block_entries() {
    let mut memory = memory(&[
        0xf9400020, 0x91000400, 0xf9000020, 0x14000005, 0xd503201f, 0xd503201f, 0xd503201f,
        0xd503201f, 0xf9400060, 0x91000c00, 0xf9000060, 0xf1000442, 0x54fffe81, 0xd4000001,
    ]);
    let mut registry = Default::default();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    // SAFETY: this test owns every mm root and its sole View.
    assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
    let mut cache = Cache::default();
    link(&mut cache, &view, 0x1000, 0x1020);
    cache.active = Some((view.instruction_identity(), 24));
    let mut cpu = Cpu::new(0x1000, 0);
    for repetition in 1..=3 {
        cpu.pc = 0x1000;
        cpu.set_x(1, 0x40000);
        cpu.set_x(2, 1000);
        cpu.set_x(3, 0x41000);
        let entries = cache.links_stats.entries;
        let linked = cache.links_stats.linked_blocks;
        assert_eq!(run(&mut cache, &mut cpu, &mut view, 10000), 9001);
        assert_eq!(
            view.read_array::<8>(0x40000).unwrap(),
            (repetition * 1000u64).to_le_bytes()
        );
        assert_eq!(
            view.read_array::<8>(0x41000).unwrap(),
            (repetition * 3000u64).to_le_bytes()
        );
        assert!(cache.links_stats.entries - entries <= 8);
        assert!(cache.links_stats.linked_blocks - linked >= 1990);
    }
    assert!(cache.cold.memory.hardware > 11900);
}

#[test]
fn incoming_memory_entry_keeps_its_own_checked_effective_address() {
    let mut memory = memory(&[
        0xf9400060, 0xf9000060, 0xf9400060, 0x14000005, 0xd503201f, 0xd503201f, 0xd503201f,
        0xd503201f, 0xf9400020, 0x91000400, 0xf9000020, 0xf1000442, 0x54ffff81, 0xd4000001,
    ]);
    memory.write_array(0x40000, 11u64.to_le_bytes()).unwrap();
    memory.write_array(0x41000, 77u64.to_le_bytes()).unwrap();
    let mut registry = Default::default();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    // SAFETY: this test owns every mm root and its sole View.
    assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
    assert!(view.cpu_native_available());
    let mut cache = Cache::default();
    let (from, _) = link(&mut cache, &view, 0x1000, 0x1020);
    assert_ne!(cache.links[from.slot], 0);
    // Match the same live mode, so execute does not discard the prepared links.
    cache.active = Some((view.instruction_identity(), 8 | 16));
    let mut cpu = Cpu::new(0x1000, 0);
    cpu.set_x(1, 0x40000);
    cpu.set_x(2, 3);
    cpu.set_x(3, 0x41000);
    // The third access warms x3. The incoming block must use its own x1,
    // without carrying a register-held address proof across this edge.
    assert_eq!(run(&mut cache, &mut cpu, &mut view, 100), 20);
    assert_eq!(view.read_array::<8>(0x40000).unwrap(), 14u64.to_le_bytes());
    assert_eq!(view.read_array::<8>(0x41000).unwrap(), 77u64.to_le_bytes());
    assert!(cache.links_stats.linked_blocks >= 3);
}

#[test]
fn fp_memory_frames_keep_direct_native_edges() {
    let mut words = vec![0xf9400020, 0xf9000020, 0x14000006];
    words.resize(8, 0xd503201f);
    words.extend([0x3dc00020, 0x3d800020, 0xd4000001]);
    let memory = memory(&words);
    let mut cache = Cache::default();
    let (from, to) = link(&mut cache, &memory, 0x1000, 0x1020);
    assert_eq!(cache.node(from).unwrap().next, Some(to));
    assert_ne!(cache.links[from.slot], 0);
    cache.connect(to, from, memory.instruction_identity());
    // The target is terminal SVC, so it has no accepted outgoing edge.
    assert_eq!(cache.links[to.slot], 0);
    assert!(cache.tails.iter().all(|&entry| entry == 0));
}

#[test]
fn guarded_scalar_and_memory_entries_share_the_native_frame() {
    let mut memory = memory(&[
        0xf9400020, 0xf9000020, 0x14000006, 0xd503201f, 0xd503201f, 0xd503201f, 0xd503201f,
        0xd503201f, 0x91000400, 0xd4000001,
    ]);
    let mut registry = Default::default();
    let view = memory.parallel_view(&mut registry).unwrap();
    assert!(!view.cpu_native_available());
    let mut cache = Cache::default();
    let (from, to) = link(&mut cache, &view, 0x1000, 0x1020);
    assert_eq!(cache.node(from).unwrap().next, Some(to));
    assert_ne!(cache.links[from.slot], 0);
}

#[test]
fn evicting_memory_targets_revokes_native_edges_before_rx_storage_reuse() {
    for target in [
        [0xf9400020, 0xf9000020, 0xd4000001],
        [0xb9400020, 0xb9000020, 0xd4000001],
        [0xf9400020, 0xf9400020, 0xd4000001],
    ] {
        let mut words = vec![0xf9400020, 0xf9000020, 0x14000006];
        words.resize(8, 0xd503201f);
        words.extend(target);
        let memory = memory(&words);
        let mut cache = Cache::default();
        let (from, to) = link(&mut cache, &memory, 0x1000, 0x1020);
        assert_ne!(cache.links[from.slot], 0);
        cache.remove(to.slot);
        assert_eq!(cache.links[from.slot], 0);
        assert!(cache.node(from).unwrap().next.is_none());
        assert!(cache.node(to).is_none());
        cache.cold.victim = to.slot;
        let replacement = cache
            .lookup(&memory, 0x1024, 64, 24, memory.instruction_identity())
            .unwrap();
        assert_eq!(replacement.slot, to.slot);
        assert_ne!(replacement.generation, to.generation);
        assert_eq!(cache.links[from.slot], 0);
    }
}

fn mixed_width_words() -> Vec<u32> {
    let mut words = vec![0xd503201f; 22];
    words[..4].copy_from_slice(&[0xf9400020, 0x91000400, 0xf9000020, 0x14000005]);
    words[8..11].copy_from_slice(&[0x39400064, 0x8b0400a5, 0x14000006]);
    words[16..22].copy_from_slice(&[
        0x79400066, 0x110004c6, 0x79000066, 0xf1000442, 0x54fffd81, 0xd4000001,
    ]);
    words
}

#[test]
fn alternating_memory_edges_reuse_direct_target_entries_without_publishing_shims() {
    let mut words = vec![0xd503201f; 20];
    words[..3].copy_from_slice(&[0xf9400020, 0xf9000020, 0xd61f0100]);
    words[8..10].copy_from_slice(&[0x39400064, 0x17fffff7]);
    words[16..19].copy_from_slice(&[0xb9400066, 0xb9000066, 0x17ffffee]);
    let memory = memory(&words);
    let mut cache = Cache::default();
    let (source, a) = link(&mut cache, &memory, 0x1000, 0x1020);
    let a_entry = cache.links[source.slot];
    let (_, b) = link(&mut cache, &memory, 0x1000, 0x1040);
    let b_entry = cache.links[source.slot];
    assert_ne!(a_entry, b_entry);
    let published_words = cache.compilation_stats().host_words;
    for _ in 0..100 {
        cache.connect(source, a, memory.instruction_identity());
        assert_eq!(cache.links[source.slot], a_entry);
        cache.connect(source, b, memory.instruction_identity());
        assert_eq!(cache.links[source.slot], b_entry);
    }
    assert_eq!(cache.compilation_stats().host_words, published_words);
    cache.remove(a.slot);
    // B is still selected; retiring another cached shape must not revoke it.
    assert_eq!(cache.links[source.slot], b_entry);
    cache.remove(b.slot);
    assert_eq!(cache.links[source.slot], 0);
}

#[test]
fn native_memory_edges_cross_code_pages_under_the_same_global_identity() {
    let first = [0xf9400020, 0x91000400, 0xf9000020, 0x140003fd];
    let second: [u32; 6] = [
        0xb9400060, 0x11000c00, 0xb9000060, 0xf1000442, 0x54ff7f81, 0xd4000001,
    ];
    let make = || {
        let mut m = memory(&first);
        m.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        for (i, word) in second.iter().enumerate() {
            m.write_array(0x2000 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        m.protect(0x2000, PAGE_SIZE, Permissions::RX).unwrap();
        m
    };
    for budget in [1, 7, 64, 20000] {
        let mut actual = make();
        let mut expected = make();
        let mut registry = Default::default();
        let mut view = actual.parallel_view(&mut registry).unwrap();
        // SAFETY: this test owns every mm root and its sole View.
        assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
        let mut cache = Cache::default();
        let (a, b) = link(&mut cache, &view, 0x1000, 0x2000);
        assert_ne!(cache.node(a).unwrap().page, cache.node(b).unwrap().page);
        link(&mut cache, &view, 0x2000, 0x1000);
        assert_ne!(cache.links[a.slot], 0);
        assert_ne!(cache.links[b.slot + CACHE_LIMIT], 0);
        cache.active = Some((view.instruction_identity(), 24));
        let mut cpu = Cpu::new(0x1000, 0x40010);
        cpu.set_x(1, 0x40000);
        cpu.set_x(3, 0x41000);
        cpu.set_x(2, 1000);
        cpu.set_nzcv(0xb);
        let mut reference = cpu.clone();
        let mut retired = 0;
        loop {
            let run = cache.execute(&mut cpu, &mut view, budget).unwrap();
            assert!(run.instructions > 0 && run.instructions <= budget);
            reference.run_slice(&mut expected, run.instructions);
            retired += run.instructions;
            assert_eq!(cpu.architectural_state(), reference.architectural_state());
            for address in [0x40000, 0x41000] {
                assert_eq!(
                    view.read_array::<16>(address).unwrap(),
                    expected.read_array::<16>(address).unwrap()
                );
            }
            if run.exit == Exit::Syscall {
                break;
            }
        }
        assert_eq!(retired, 9001);
        if budget == 20000 {
            assert!(cache.links_stats.entries <= 3);
        }
    }
}

#[test]
fn a_code_store_revokes_cross_page_links_before_running_a_changed_target() {
    let mut memory = memory(&[0xb94000a6, 0xb90000a4, 0x140003fe]); // read code, write code, B 0x2000
    memory
        .map(
            0x2000,
            PAGE_SIZE,
            Permissions {
                read: true,
                write: true,
                execute: true,
            },
        )
        .unwrap();
    memory
        .write_array(0x2000, 0x91000400u32.to_le_bytes())
        .unwrap(); // old ADD #1
    memory
        .write_array(0x2004, 0xd4000001u32.to_le_bytes())
        .unwrap();
    let mut cpu = Cpu::new(0x1000, 0);
    cpu.set_x(0, 10);
    cpu.set_x(4, 0x91001c00);
    cpu.set_x(5, 0x2000); // new ADD #7
    let mut cache = Cache::default();
    let (from, to) = link(&mut cache, &memory, 0x1000, 0x2000);
    assert_ne!(cache.links[from.slot], 0);
    let checked = memory.instruction_identity();
    cache.active = Some((checked, 24));
    assert_eq!(run(&mut cache, &mut cpu, &mut memory, 64), 5);
    assert_ne!(memory.instruction_identity(), checked);
    assert_eq!((cpu.x(0), cpu.pc), (17, 0x2008));
    assert_eq!(cpu.x(6), 0x91000400);
    assert!(cache.node(to).is_none());
    assert_eq!(
        cache.nodes[to.slot].as_ref().unwrap().checked,
        memory.instruction_identity()
    );
    assert_eq!(
        memory.read_array::<4>(0x2000).unwrap(),
        0x91001c00u32.to_le_bytes()
    );
}

#[test]
fn executable_constant_tables_use_hardware_reads_without_code_write_admission() {
    let mut memory = memory(&[0xb9400020, 0x8b0000a5, 0xf1000442, 0x54ffffa1, 0xd4000001]);
    memory.write_array(0x40000, 17u32.to_le_bytes()).unwrap();
    memory.protect(0x40000, PAGE_SIZE, Permissions::RX).unwrap();
    let mut registry = Default::default();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    // SAFETY: this test owns every mm root and its sole View.
    assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
    let mut cache = Cache::default();
    link(&mut cache, &view, 0x1000, 0x1000);
    let checked = view.instruction_identity();
    cache.active = Some((checked, 24));
    let mut cpu = Cpu::new(0x1000, 0);
    cpu.set_x(1, 0x40000);
    cpu.set_x(2, 1000);
    assert_eq!(run(&mut cache, &mut cpu, &mut view, 10000), 4001);
    assert_eq!(cpu.x(5), 17000);
    assert_eq!(view.instruction_identity(), checked);
    assert_eq!(cache.memory_stats().instructions, 1000);
    assert!(cache.memory_stats().hardware >= 999);
    assert!(cache.memory_stats().direct >= 999);
    assert_eq!(view.read_array::<4>(0x40000).unwrap(), 17u32.to_le_bytes());
    assert!(view.write_array(0x40000, [0; 4]).is_err());
}

#[test]
fn unstable_helpers_drop_the_sole_prior_export_without_scanning_the_page_cache() {
    let mut memory = memory(&[0xf9400020, 0xf9000020, 0xd4000001]);
    assert!(!memory.cpu_native_stable());
    let load = crate::memory_ops::Operation::compile(&memory, 0x1000)
        .unwrap()
        .unwrap();
    let store = crate::memory_ops::Operation::compile(&memory, 0x1004)
        .unwrap()
        .unwrap();
    let mut cache = Cache::default();
    let checked = memory.instruction_identity();
    let from = cache.lookup(&memory, 0x1000, 64, 24, checked).unwrap();
    let mut cpu = Cpu::new(0x1000, 0);
    let frame = Frame {
        remaining: 64,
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
    let mut fused = cache.memory_frame::<_, false>(&mut cpu, &mut memory, from, frame);
    for address in [0x40000, 0x41000, 0x40000, 0x41000] {
        for op in [&load, &store] {
            // SAFETY: the test owns the exact typed frame, CPU and Memory.
            // No native code or old register-bank loan is accessed while the
            // helper reborrows them and refreshes its register pointer.
            unsafe {
                (*fused.cpu).set_x(1, address);
                assert_eq!(
                    memory_access::<_, true, false>(&mut fused, op, 64, 0, 0, 0),
                    1
                );
            }
            let rows = unsafe { std::slice::from_raw_parts(fused.pages, OPERAND_PAGES) };
            assert_eq!(
                rows.iter()
                    .filter(|p| p.tag != OperandPage::EMPTY.tag)
                    .count(),
                1
            );
            assert_eq!(rows[operand_slot(address)].tag, address);
        }
    }
}

#[test]
fn hardware_edges_change_width_and_direction_inside_one_native_frame() {
    let mut actual = memory(&mixed_width_words());
    let mut registry = Default::default();
    let mut view = actual.parallel_view(&mut registry).unwrap();
    // SAFETY: this test owns every mm root and its sole View.
    assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
    let mut expected = memory(&mixed_width_words());
    let mut reference = Cpu::new(0x1000, 0x40010);
    reference.set_x(1, 0x40000);
    reference.set_x(2, 1000);
    reference.set_x(3, 0x41000);
    reference.set_nzcv(0xb);
    let mut cpu = reference.clone();
    let mut cache = Cache::default();
    for (from, to) in [(0x1000, 0x1020), (0x1020, 0x1040), (0x1040, 0x1000)] {
        let (from, to) = link(&mut cache, &view, from, to);
        let node = cache.node(to).unwrap();
        assert!(
            [cache.links[from.slot], cache.links[from.slot + CACHE_LIMIT]]
                .contains(&node.block.as_ref().unwrap().entry())
        );
    }
    cache.active = Some((view.instruction_identity(), 24));
    assert_eq!(run(&mut cache, &mut cpu, &mut view, 20000), 12001);
    assert!(matches!(
        reference.run_slice(&mut expected, 20000),
        SliceOutcome::Syscall {
            instructions: 12001
        }
    ));
    assert_eq!(cpu.architectural_state(), reference.architectural_state());
    for address in [0x40000, 0x41000] {
        assert_eq!(
            view.read_array::<16>(address).unwrap(),
            expected.read_array::<16>(address).unwrap()
        );
    }
    // All three unlike descriptors chain natively; only the final conditional
    // fallthrough/SVC may return to the runner. No per-block C entry survives.
    assert!(cache.links_stats.entries <= 3);
    assert!(cache.links_stats.linked_blocks >= 2998);
    assert!(cache.cold.memory.hardware > 4900);
    cache.unlink_all();
    assert!(cache.links[..IBTC_BASE].iter().all(|&entry| entry == 0));
}

#[test]
fn mixed_hardware_edges_keep_exact_state_at_every_short_slice_boundary() {
    for budget in (1..=25).chain([64]) {
        let mut actual = memory(&mixed_width_words());
        let mut expected = memory(&mixed_width_words());
        let mut registry = Default::default();
        let mut view = actual.parallel_view(&mut registry).unwrap();
        // SAFETY: this test owns every mm root and its sole View.
        assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
        let mut engine = crate::Engine::default();
        let mut reference = Cpu::new(0x1000, 0x40010);
        reference.set_x(1, 0x40000);
        reference.set_x(2, 3);
        reference.set_x(3, 0x41000);
        reference.set_nzcv(0xb);
        let mut cpu = crate::Cpu::new(0, 0);
        cpu.restore_architectural_state(&reference.architectural_state());
        loop {
            let a = cpu.run_slice(&mut engine, &mut view, budget);
            let b = reference.run_slice(&mut expected, budget);
            assert_eq!(format!("{a:?}"), format!("{b:?}"), "budget={budget}");
            assert_eq!(
                cpu.architectural_state(),
                reference.architectural_state(),
                "budget={budget}"
            );
            for address in [0x40000, 0x41000] {
                assert_eq!(
                    view.read_array::<16>(address).unwrap(),
                    expected.read_array::<16>(address).unwrap()
                );
            }
            if matches!(a, SliceOutcome::Syscall { .. }) {
                break;
            }
            assert!(matches!(a, SliceOutcome::Yield { .. }));
        }
        assert_eq!(engine.stats.fallback_instructions, 0);
    }
}

#[test]
fn variable_length_native_memory_chains_report_the_actual_faulting_prefix() {
    for (first, second) in [(3, 8), (8, 3)] {
        for prefix in [0, 1, 3] {
            let mut words = vec![0xd503201f; 40];
            for (start, count, next) in [(0, first, 16), (16, second, 32)] {
                words[start] = 0xf9400020;
                words[start + 1..start + count - 2].fill(0x91000529);
                words[start + count - 2] = 0xf9000020;
                words[start + count - 1] = 0x14000000 | (next - (start + count - 1)) as u32;
            }
            words[32..32 + prefix].fill(0x91000529);
            words[32 + prefix] = 0xf94000a4; // faulting LDR x4,[x5]
            words[33 + prefix] = 0xf90000a4;
            words[34 + prefix] = 0xd4000001;
            let mut actual = memory(&words);
            let mut expected = memory(&words);
            let mut registry = Default::default();
            let mut view = actual.parallel_view(&mut registry).unwrap();
            // SAFETY: this test owns every mm root and its sole View.
            assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
            assert!(view.cpu_native_available());
            let mut cpu = Cpu::new(0x1000, 0);
            cpu.set_x(1, 0x40000);
            cpu.set_x(5, 0xdead0000);
            cpu.set_x(9, 12);
            let mut reference = cpu.clone();
            let mut cache = Cache::default();
            link(&mut cache, &view, 0x1000, 0x1040);
            link(&mut cache, &view, 0x1040, 0x1080);
            cache.active = Some((view.instruction_identity(), 24));
            assert!(matches!(
                cache.execute(&mut cpu, &mut view, 64),
                Err(CpuFault::Memory { pc, error: MemoryError::Unmapped(0xdead0000) }) if pc == 0x1080 + prefix as u64 * 4
            ));
            assert!(matches!(
                reference.run_slice(&mut expected, 64),
                SliceOutcome::Fault(_)
            ));
            assert_eq!(cpu.architectural_state(), reference.architectural_state());
            assert_eq!(
                cache.take_fault_progress(),
                ((first + second + prefix) as u64, 2 + u64::from(prefix != 0))
            );
            assert_eq!(reference.fault_retired(), (first + second + prefix) as u64);
            assert_eq!(
                view.read_array::<16>(0x40000).unwrap(),
                expected.read_array::<16>(0x40000).unwrap()
            );
        }
    }
}

#[test]
fn warm_memory_links_keep_exact_state_at_every_short_slice_boundary() {
    let words = [
        0xf9400020, 0x91000400, 0xf9000020, 0x14000005, 0xd503201f, 0xd503201f, 0xd503201f,
        0xd503201f, 0xf9400060, 0x91000c00, 0xf9000060, 0xf1000442, 0x54fffe81, 0xd4000001,
    ];
    let mut actual = memory(&words);
    let mut registry = Default::default();
    let mut view = actual.parallel_view(&mut registry).unwrap();
    // SAFETY: this test owns every mm root and its sole View.
    assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
    let mut engine = crate::Engine::default();
    for budget in (1..=20).chain([64]) {
        let mut expected = memory(&words);
        view.write(0x40000, &[0; 16]).unwrap();
        view.write(0x41000, &[0; 16]).unwrap();
        let mut reference = Cpu::new(0x1000, 0x40010);
        reference.set_x(1, 0x40000);
        reference.set_x(2, 3);
        reference.set_x(3, 0x41000);
        reference.set_nzcv(0xb);
        let mut cpu = crate::Cpu::new(0, 0);
        cpu.restore_architectural_state(&reference.architectural_state());
        let mut retired = 0;
        loop {
            let a = cpu.run_slice(&mut engine, &mut view, budget);
            let b = reference.run_slice(&mut expected, budget);
            match (&a, &b) {
                (
                    SliceOutcome::Yield { instructions: a },
                    SliceOutcome::Yield { instructions: b },
                )
                | (
                    SliceOutcome::Syscall { instructions: a },
                    SliceOutcome::Syscall { instructions: b },
                ) => {
                    assert_eq!(a, b, "budget={budget}");
                    retired += a;
                }
                _ => panic!("budget={budget}: {a:?} / {b:?}"),
            }
            assert_eq!(
                cpu.architectural_state(),
                reference.architectural_state(),
                "budget={budget}"
            );
            for address in [0x40000, 0x41000] {
                assert_eq!(
                    view.read_array::<16>(address).unwrap(),
                    expected.read_array::<16>(address).unwrap()
                );
            }
            if matches!(a, SliceOutcome::Syscall { .. }) {
                break;
            }
        }
        assert_eq!(retired, 28);
    }
    assert_eq!(engine.stats.fallback_instructions, 0);
}

#[test]
fn chained_memory_returns_balance_the_host_frame_on_success_budget_and_fault() {
    for (hardware, path, variant, scalar_source) in [false, true].into_iter().flat_map(|h| {
        (0..3).flat_map(move |p| (0..4).flat_map(move |v| [false, true].map(move |s| (h, p, v, s))))
    }) {
        if ((scalar_source || variant == 3) && !hardware) || (path == 2 && variant == 3) {
            continue;
        }
        let mut words = vec![
            0xf9400060, 0xf9000060, 0x14000006, 0xd503201f, 0xd503201f, 0xd503201f, 0xd503201f,
            0xd503201f,
        ];
        if scalar_source {
            words[..2].copy_from_slice(&[0x91000400, 0x91000063]);
        }
        words.extend(match variant {
            0 => [0xf9400020, 0xf9000020, 0xd4000001],
            1 => [0xb9400020, 0xb9000020, 0xd4000001],
            2 => [0x39400020, 0x39400020, 0xd4000001],
            _ => [0x91000400, 0x910004a5, 0xd4000001],
        });
        let mut memory = memory(&words);
        let mut registry = Default::default();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        // SAFETY: this test owns every mm root and its sole View.
        if hardware {
            assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
        }
        let mut cache = Cache::default();
        let (from, _) = link(&mut cache, &view, 0x1000, 0x1020);
        assert_ne!(cache.links[from.slot], 0);
        assert!(cache.node(from).unwrap().block.as_ref().unwrap().pinned);
        cache.active = Some((view.instruction_identity(), cache.node(from).unwrap().key.2));
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(1, if path == 2 { 0xdead0000 } else { 0x40000 });
        cpu.set_x(3, 0x41000);
        // Unit execution wraps the actual pinned trampoline with canaries for
        // every host callee-saved GPR/vector and the untouched platform x18.
        let result = cache.execute(&mut cpu, &mut view, if path == 1 { 4 } else { 64 });
        assert_eq!(result.is_err(), path == 2);
        let blocks = match result {
            Ok(executed) => {
                assert_eq!(executed.exit == Exit::Syscall, path == 0);
                executed.blocks
            }
            Err(_) => cache.cold.fault_progress.1,
        };
        assert_eq!(blocks, if path == 0 { 2 } else { 1 });
        assert_eq!(cpu.pc, if path == 0 { 0x102c } else { 0x1020 });
    }
}

#[test]
fn guarded_memory_chains_admit_lse_rows_after_canonical_misses_across_operand_widths() {
    let mut memory = memory(&[
        0xf9400020, 0x91000400, 0xf9000020, 0x14000005, 0xd503201f, 0xd503201f, 0xd503201f,
        0xd503201f, 0xb9400060, 0x11000c00, 0xb9000060, 0xf1000442, 0x54fffe81, 0xd4000001,
    ]);
    let mut registry = Default::default();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    assert!(!view.cpu_native_available());
    let mut cpu = Cpu::new(0x1000, 0);
    cpu.set_x(1, 0x40000);
    cpu.set_x(2, 1000);
    cpu.set_x(3, 0x41000);
    let mut cache = Cache::default();
    assert_eq!(run(&mut cache, &mut cpu, &mut view, 10000), 9001);
    assert_eq!(
        view.read_array::<8>(0x40000).unwrap(),
        1000u64.to_le_bytes()
    );
    assert_eq!(
        view.read_array::<8>(0x41000).unwrap(),
        3000u64.to_le_bytes()
    );
    if !trames_memory::NATIVE_THREAD_SANITIZER
        && crate::features::profile().allowed.hwcap & (1 << 8) != 0
    {
        assert!(cache.cold.memory.hardware >= 3900);
    } else {
        assert_eq!(cache.cold.memory.hardware, 0);
    }
    assert!(cache.links_stats.entries < 10);
    assert!(cache.links_stats.linked_blocks > 1990);
}

#[test]
fn one_slice_keeps_warm_aliases_across_native_returns_and_svc_retires_them() {
    let mut memory = memory(&[
        0xf9400020, 0x14000007, 0xd503201f, 0xd503201f, 0xd503201f, 0xd503201f, 0xd503201f,
        0xd503201f, 0xf9400024, 0xd4000001,
    ]);
    let mut registry = Default::default();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    // SAFETY: this test owns every mm root and its sole View.
    assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
    let mut cache = Cache::default();
    link(&mut cache, &view, 0x1000, 0x1020);
    cache.active = Some((view.instruction_identity(), 24));
    let _slice = cache.borrowed_session();
    let mut cpu = Cpu::new(0x1000, 0);
    cpu.set_x(1, 0x40000);
    let first = cache.execute(&mut cpu, &mut view, 2).unwrap();
    assert_eq!((first.instructions, cpu.pc), (2, 0x1020));
    let rows = cache.cold.session.pages();
    assert_eq!(unsafe { (*rows.add(operand_slot(0x40000))).tag }, 0x40000);
    let hardware = cache.memory_stats().hardware;
    let second = cache.execute(&mut cpu, &mut view, 2).unwrap();
    assert!(second.exit == Exit::Syscall);
    assert_eq!(cache.memory_stats().hardware - hardware, 1);
    assert_eq!(
        unsafe { (*rows.add(operand_slot(0x40000))).tag },
        OperandPage::EMPTY.tag
    );
}

#[test]
fn bias_hits_preserve_all_guest_flags_and_exact_memory_retirement() {
    // Cover the short byte probe and the new in-place mask on a wide probe.
    // ADC reads C; neither the stores nor SUB (not SUBS) may change NZCV.
    for (load, store) in [(0x39400020, 0x39000020), (0xf9400020, 0xf9000020)] {
        let words = [load, 0x9a000063, store, 0xd1000442, 0xb5ffff82, 0xd4000001];
        for flags in 0..16 {
            for budget in (1..=25).chain([64]) {
                let mut actual = memory(&words);
                let mut expected = memory(&words);
                actual.write_array(0x40000, [7u8]).unwrap();
                expected.write_array(0x40000, [7u8]).unwrap();
                let mut registry = Default::default();
                let mut view = actual.parallel_view(&mut registry).unwrap();
                // SAFETY: sole view and mm root are exclusively owned by this test.
                assert!(unsafe {
                    trames_memory::parallel::View::try_private_epoch(&mut [&mut view])
                });
                let mut reference = Cpu::new(0x1000, 0);
                reference.set_x(1, 0x40000);
                reference.set_x(2, 7);
                reference.set_nzcv(flags);
                let mut cpu = crate::Cpu::new(0, 0);
                cpu.restore_architectural_state(&reference.architectural_state());
                let mut engine = crate::Engine::default();
                loop {
                    let a = cpu.run_slice(&mut engine, &mut view, budget);
                    let b = reference.run_slice(&mut expected, budget);
                    assert_eq!(
                        format!("{a:?}"),
                        format!("{b:?}"),
                        "flags={flags},budget={budget}"
                    );
                    assert_eq!(
                        cpu.architectural_state(),
                        reference.architectural_state(),
                        "flags={flags},budget={budget}"
                    );
                    if matches!(a, SliceOutcome::Syscall { .. }) {
                        break;
                    }
                    assert!(matches!(a, SliceOutcome::Yield { .. }));
                }
                assert_eq!(engine.memory_stats().instructions, 14);
                assert_eq!(engine.stats.fallback_instructions, 0);
            }
        }
    }
}

#[test]
fn adjacent_colliding_tag_cannot_admit_an_unmapped_page_tail() {
    for word in [0x79400020, 0xb9400020, 0xf9400020, 0x3dc00020] {
        for tag in [0, 0xab00_0000_0000_0000] {
            let mut memory = memory(&[word, 0xd4000001]);
            let mut registry = Default::default();
            let mut view = memory.parallel_view(&mut registry).unwrap();
            // SAFETY: the test owns the sole view and its mm root.
            assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
            let checked = view.instruction_identity();
            let mut cache = Cache::default();
            cache.lookup(&view, 0x1000, 64, 24, checked).unwrap();
            cache.active = Some((checked, 24));
            let _slice = cache.borrowed_session();
            // A controlled fake row tests the inline range proof independently
            // of host mmap layout. Even an erroneous hit stays in this owned
            // allocation, where it would silently return bytes instead of the
            // required guest fault. No Rust byte reference spans native entry.
            let mut bytes = vec![0x5au8; 8192];
            let alias = unsafe { bytes.as_mut_ptr().add(4096) } as usize;
            cache.cold.session.admit(trames_memory::NativePage {
                writer: trames_memory::PageWriter::NONE,
                base: 0x20000000,
                read: alias,
                write: 0,
            });
            let mut cpu = Cpu::new(0x1000, 0);
            cpu.set_x(0, 0x12345678);
            cpu.set_x(1, tag | 0x1fffffff);
            let before = cpu.architectural_state();
            assert!(matches!(
                cache.execute(&mut cpu, &mut view, 64),
                Err(CpuFault::Memory { pc: 0x1000, .. })
            ));
            assert_eq!(cpu.architectural_state(), before);
            assert_eq!(cache.memory_stats().instructions, 0);
            assert_eq!(cache.memory_stats().hardware, 0);
            std::hint::black_box(bytes);
        }
    }
}

#[test]
fn range_probe_masks_multi_byte_deltas_in_place_and_keeps_bytes_short() {
    for (word, size) in [
        (0x39400020, 1),
        (0x79400020, 2),
        (0xb9400020, 4),
        (0xf9400020, 8),
        (0x3dc00020, 16),
    ] {
        let memory = memory(&[word, 0xd4000001]);
        let compiled = compile(&memory, 0x1000, 64, 0, 24).unwrap().unwrap();
        let words = unsafe {
            std::slice::from_raw_parts(
                compiled.block.code.pointer.cast::<u32>(),
                compiled.block.code.word_count() as usize,
            )
        };
        let start = words.iter().position(|&word| word == 0xcb0a022a).unwrap();
        let shift = if size == 1 {
            assert!(!words.contains(&0x9240f94a));
            start + 1
        } else {
            // Exactly two flag-preserving instructions, both writing x10;
            // the old second live delta in x11 is no longer required.
            assert_eq!(words[start + 1], 0x9240f94a);
            assert_eq!(words[start + 2], 0x9100014a | ((size - 1) << 10));
            start + 3
        };
        assert_eq!(words[shift], 0xd34cfd4a); // lsr x10,x10,#12
        assert_eq!(words[shift + 1] & 0xff00001f, 0xb500000a); // cbnz x10
    }
}

#[test]
fn both_conditional_edges_stay_warm_and_eviction_revokes_only_its_owned_arm() {
    // CBZ x0,0x1020; fall ADD x2; B SVC; taken ADD x3; B SVC.
    let mut words = vec![0xd503201f; 17];
    words[..3].copy_from_slice(&[0xb4000100, 0x91000442, 0x1400000e]);
    words[8..10].copy_from_slice(&[0x91000463, 0x14000007]);
    words[16] = 0xd4000001;
    let mut memory = memory(&words);
    let checked = memory.instruction_identity();
    let mut cache = Cache::default();
    let (source, fall) = link(&mut cache, &memory, 0x1000, 0x1004);
    let (_, taken) = link(&mut cache, &memory, 0x1000, 0x1020);
    link(&mut cache, &memory, 0x1004, 0x1040);
    link(&mut cache, &memory, 0x1020, 0x1040);
    cache.active = Some((checked, 24));
    assert_eq!(
        cache.node(source).unwrap().edges,
        [Some(fall), Some(taken), None, None]
    );
    assert_ne!(cache.links[source.slot], 0);
    let taken_entry = cache.links[source.slot + CACHE_LIMIT];
    assert_ne!(taken_entry, 0);
    for x in [0, 1, 0, 1, 1, 0] {
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(0, x);
        let before = cache.links_stats.entries;
        let outcome = cache.execute(&mut cpu, &mut memory, 64).unwrap();
        assert!(outcome.exit == Exit::Syscall);
        assert_eq!(outcome.instructions, 4);
        assert_eq!((cpu.x(2), cpu.x(3)), if x == 0 { (0, 1) } else { (1, 0) });
        assert_eq!(cache.links_stats.entries - before, 1);
    }
    cache.remove(fall.slot);
    assert_eq!(cache.links[source.slot], 0);
    assert_eq!(cache.links[source.slot + CACHE_LIMIT], taken_entry);
    assert_eq!(
        cache.node(source).unwrap().edges,
        [None, Some(taken), None, None]
    );
    cache.remove(taken.slot);
    assert_eq!(cache.links[source.slot + CACHE_LIMIT], 0);
    assert!(cache.node(source).unwrap().incoming.is_empty());
}

#[test]
fn indirect_targets_survive_alternation_and_revoke_before_rx_retirement() {
    let mut words = vec![0xd503201f; 19];
    words[0] = 0xd61f0100; // BR x8
    words[8..10].copy_from_slice(&[0x91000400, 0xd4000001]);
    words[16..18].copy_from_slice(&[0x91000800, 0xd4000001]);
    let mut memory = memory(&words);
    let checked = memory.instruction_identity();
    let mut cache = Cache::default();
    let (source, a) = link(&mut cache, &memory, 0x1000, 0x1020);
    let b = cache.lookup(&memory, 0x1040, 64, 24, checked).unwrap();
    cache.active = Some((checked, 24));
    for pc in [0x1020, 0x1040, 0x1020, 0x1040, 0x1040, 0x1020] {
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(8, pc);
        let before = cache.links_stats.entries;
        let outcome = cache.execute(&mut cpu, &mut memory, 64).unwrap();
        assert!(outcome.exit == Exit::Syscall);
        assert_eq!(
            (outcome.instructions, cpu.x(0)),
            (3, if pc == 0x1020 { 1 } else { 2 })
        );
        assert_eq!(cache.links_stats.entries - before, 1);
    }
    let row_a = ibtc_class_slot(0x1020, 2);
    let row_b = ibtc_class_slot(0x1040, 2);
    let b_entry = cache.links[row_b + 1];
    assert_ne!(b_entry, 0);
    cache.remove(a.slot);
    assert_eq!(
        (cache.links[row_a], cache.links[row_a + 1]),
        (usize::MAX, 0)
    );
    assert_eq!(cache.links[row_b + 1], b_entry);
    cache.connect(source, b, checked);
    for pc in [0x1020, u64::MAX] {
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(8, pc);
        let outcome = cache.execute(&mut cpu, &mut memory, 64).unwrap();
        assert!(outcome.exit == Exit::Continue);
        assert_eq!((outcome.instructions, cpu.pc), (1, pc));
    }
    cache.unlink_all();
    assert!((IBTC_BASE..LINK_WORDS)
        .step_by(2)
        .all(|i| cache.links[i] == usize::MAX && cache.links[i + 1] == 0));
}

#[test]
fn lazy_fp_scope_crosses_integer_helpers_and_restores_host_on_every_short_return() {
    let mut words = vec![0xd503201f; 20];
    words[..2].copy_from_slice(&[0x4e29d508, 0x14000007]); // FADD v8.4s,v8.4s,v9.4s; B integer
    words[8..11].copy_from_slice(&[0xf9400065, 0x9a0500c6, 0x14000006]); // LDR x5,[x3]; ADC; B vector
    words[16..20].copy_from_slice(&[0x3d800028, 0xf1000442, 0x54fffdc1, 0xd4000001]);
    let host_environment = || {
        let (control, status): (u64, u64);
        unsafe {
            std::arch::asm!("mrs {c},fpcr","mrs {s},fpsr",c=out(reg)control,s=out(reg)status,options(nostack,preserves_flags));
        }
        (control, status)
    };
    for budget in (1..=25).chain([64]) {
        let _host = trames_host_compute::Scope::new(1 << 22, 0x10);
        let mut actual = memory(&words);
        let mut expected = memory(&words);
        let mut registry = Default::default();
        let mut view = actual.parallel_view(&mut registry).unwrap();
        // SAFETY: sole view and source mm are private to this acceptance case.
        assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
        let mut cache = Cache::default();
        for (a, b) in [(0x1000, 0x1020), (0x1020, 0x1040), (0x1040, 0x1000)] {
            link(&mut cache, &view, a, b);
        }
        cache.active = Some((view.instruction_identity(), 24));
        let mut cpu = Cpu::new(0x1000, 0);
        let mut state = cpu.architectural_state();
        state.registers[1] = 0x40000;
        state.registers[2] = 3;
        state.registers[3] = 0x40fff; // every integer LDR crosses a page: helper
        state.vectors[8] = u128::from_le_bytes(
            [1f32, 2f32, 3f32, 4f32]
                .map(f32::to_bits)
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>()
                .try_into()
                .unwrap(),
        );
        state.vectors[9] = u128::from_le_bytes(
            [2f32, 3f32, 4f32, 5f32]
                .map(f32::to_bits)
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>()
                .try_into()
                .unwrap(),
        );
        state.fpcr = 2 << 22;
        state.fpsr = 4;
        state.nzcv = 0xb0000000;
        cpu.restore_architectural_state(&state);
        let mut reference = cpu.clone();
        let mut retired = 0;
        loop {
            let outcome = cache.execute(&mut cpu, &mut view, budget).unwrap();
            assert_eq!(host_environment(), (1 << 22, 0x10));
            reference.run_slice(&mut expected, outcome.instructions);
            retired += outcome.instructions;
            assert_eq!(
                cpu.architectural_state(),
                reference.architectural_state(),
                "budget={budget}"
            );
            assert_eq!(
                view.read_array::<16>(0x40000).unwrap(),
                expected.read_array::<16>(0x40000).unwrap()
            );
            if outcome.exit == Exit::Syscall {
                break;
            }
        }
        assert_eq!(retired, 25);
        assert_eq!(cache.memory_stats().instructions, 6);
    }
}
