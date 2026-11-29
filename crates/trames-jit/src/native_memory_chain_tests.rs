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
    let mode = 8 | if memory.cpu_native_available() { 16 } else { 0 };
    let from = cache.lookup(memory, from, 64, mode, checked).unwrap();
    let to = cache.lookup(memory, to, 64, mode, checked).unwrap();
    // These tests exercise the original block/link ABI. Affine trace execution
    // and its state/fault boundaries are covered in affine_loop::tests.
    cache.nodes[from.slot].as_mut().unwrap().affine_loop = None;
    cache.nodes[to.slot].as_mut().unwrap().affine_loop = None;
    cache.connect(from, to, checked);
    (from, to)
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
fn compatible_memory_edges_retain_page_loans_without_rust_block_entries() {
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
fn incoming_memory_edge_clears_another_blocks_invariant_address_proof() {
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
    // The third access hits the source's newly prepared alias, leaving a live
    // x22/x23 proof for x3. Without the incoming reset, B would reuse it for x1.
    assert_eq!(run(&mut cache, &mut cpu, &mut view, 100), 20);
    assert_eq!(view.read_array::<8>(0x40000).unwrap(), 14u64.to_le_bytes());
    assert_eq!(view.read_array::<8>(0x41000).unwrap(), 77u64.to_le_bytes());
    assert!(cache.links_stats.linked_blocks >= 3);
}

#[test]
fn incompatible_memory_frames_and_scalar_entries_keep_metadata_edges() {
    for target in [
        vec![0xf9400020, 0xd4000001],             // read-only affine region
        vec![0xb9400020, 0xb9000020, 0xd4000001], // different width
        vec![0x3dc00020, 0x3d800020, 0xd4000001], // FP/SIMD frame
        vec![0x91000400, 0xd4000001],             // smaller scalar frame
    ] {
        let mut words = vec![0xf9400020, 0xf9000020, 0x14000006];
        words.resize(8, 0xd503201f);
        words.extend(target);
        let memory = memory(&words);
        let mut cache = Cache::default();
        let (from, to) = link(&mut cache, &memory, 0x1000, 0x1020);
        assert_eq!(cache.node(from).unwrap().next, Some(to));
        assert_eq!(cache.links[from.slot], 0);
        cache.connect(to, from, memory.instruction_identity());
        assert_eq!(cache.links[to.slot], 0);
        assert!(cache.tails.iter().all(|&entry| entry == 0));
    }
}

#[test]
fn evicting_memory_targets_revokes_native_edges_before_rx_storage_reuse() {
    let mut words = vec![0xf9400020, 0xf9000020, 0x14000006];
    words.resize(8, 0xd503201f);
    words.extend([0xf9400020, 0xf9000020, 0xd4000001]);
    let memory = memory(&words);
    let mut cache = Cache::default();
    let (from, to) = link(&mut cache, &memory, 0x1000, 0x1020);
    assert_ne!(cache.links[from.slot], 0);
    cache.remove(to.slot);
    assert_eq!(cache.links[from.slot], 0);
    assert!(cache.node(to).is_none());
    cache.cold.victim = to.slot;
    let replacement = cache
        .lookup(&memory, 0x1024, 64, 24, memory.instruction_identity())
        .unwrap();
    assert_eq!(replacement.slot, to.slot);
    assert_ne!(replacement.generation, to.generation);
    assert_eq!(cache.links[from.slot], 0);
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
    for (hardware, path) in [false, true]
        .into_iter()
        .flat_map(|h| (0..3).map(move |p| (h, p)))
    {
        let mut memory = memory(&[
            0xf9400060, 0xf9000060, 0x14000006, 0xd503201f, 0xd503201f, 0xd503201f, 0xd503201f,
            0xd503201f, 0xf9400020, 0xf9000020, 0xd4000001,
        ]);
        let mut registry = Default::default();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        // SAFETY: this test owns every mm root and its sole View.
        if hardware {
            assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
        }
        let mut cache = Cache::default();
        let (from, _) = link(&mut cache, &view, 0x1000, 0x1020);
        assert_ne!(cache.links[from.slot], 0);
        let code = cache
            .node(from)
            .unwrap()
            .block
            .as_ref()
            .unwrap()
            .code
            .pointer;
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(1, if path == 2 { 0xdead0000 } else { 0x40000 });
        cpu.set_x(3, 0x41000);
        let frame = Frame {
            remaining: if path == 1 { 4 } else { 64 },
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
        let mut fused = cache.memory_frame::<_, false>(&mut cpu, &mut view, from, frame);
        let mut observed = [19u64, 20, 21, 22, 23];
        // SAFETY: exact typed entry/frame, all code/data owners remain live,
        // and no Rust CPU access occurs during the balanced assembly call.
        unsafe {
            std::arch::asm!(
                "stp x19,x30,[sp,#-16]!", "mov x19,#19", "blr x9",
                "str x19,[x24]", "ldp x19,x30,[sp],#16",
                in("x9") code, in("x0") fused.registers, in("x1") &mut fused,
                in("x24") observed.as_mut_ptr(), inlateout("x20") observed[1],
                inlateout("x21") observed[2], inlateout("x22") observed[3],
                inlateout("x23") observed[4], clobber_abi("C"));
        }
        assert_eq!(observed, [19, 20, 21, 22, 23]);
        assert_eq!(fused.frame.blocks, if path == 0 { 2 } else { 1 });
        assert_eq!(fused.frame.pc, if path == 0 { 0x102c } else { 0x1020 });
        assert_eq!(fused.fault.is_some(), path == 2);
        assert_eq!(fused.frame.syscall, u64::from(path == 0));
    }
}

#[test]
fn guarded_memory_chains_keep_original_helpers_and_allow_different_operand_widths() {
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
    assert_eq!(cache.cold.memory.hardware, 0);
    assert!(cache.links_stats.entries < 10);
    assert!(cache.links_stats.linked_blocks > 1990);
}
