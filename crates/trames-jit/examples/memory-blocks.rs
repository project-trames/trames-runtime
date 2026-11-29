// SPDX-License-Identifier: GPL-3.0-or-later
//! Warm multi-block RAM loops, not Android/end-to-end application timings.
use std::{hint::black_box, time::Instant};
use trames_engine::{Cpu as _, SliceOutcome};
use trames_execution::Registers;
use trames_memory::{CpuMemory, Memory, Permissions, PAGE_SIZE};

fn run(memory: &mut impl CpuMemory, mode: &str) {
    let mut cpu = trames_jit::Cpu::new(0x1000, 0);
    let mut engine = trames_jit::Engine::default();
    let iterations = 65536;
    let mut samples = Vec::new();
    for sample in 0..6 {
        memory.write(0x40000, &0u64.to_le_bytes()).unwrap();
        memory.write(0x40100, &0u64.to_le_bytes()).unwrap();
        cpu.set_pc(0x1000);
        cpu.set_x(1, 0x40000);
        cpu.set_x(2, iterations);
        cpu.set_x(3, 0x40100);
        let start = Instant::now();
        assert!(matches!(
            cpu.run_slice(&mut engine, memory, 1_048_576),
            SliceOutcome::Syscall { instructions } if instructions == iterations * 9 + 1
        ));
        let elapsed = start.elapsed().as_nanos();
        assert_eq!(cpu.pc(), 0x1038);
        assert_eq!(cpu.x(2), 0);
        assert_eq!(
            memory.read_array::<8>(0x40000).unwrap(),
            iterations.to_le_bytes()
        );
        assert_eq!(
            memory.read_array::<8>(0x40100).unwrap(),
            (iterations * 3).to_le_bytes()
        );
        if sample != 0 {
            samples.push(elapsed);
        }
    }
    samples.sort_unstable();
    let memory = engine.memory_stats();
    let links = engine.link_stats();
    assert_eq!(engine.stats.fallback_instructions, 0);
    assert_eq!(memory.instructions, iterations * 4 * 6);
    println!(
        "{{\"workload\":\"two-memory-blocks\",\"mode\":\"{mode}\",\"median_ns\":{},\"memory\":{},\"hardware\":{},\"direct\":{},\"entries\":{},\"linked_blocks\":{},\"fallback\":0}}",
        black_box(samples[2]), memory.instructions, memory.hardware, memory.direct,
        links.entries, links.linked_blocks
    );
}

fn main() {
    if !trames_jit::NATIVE_COMPILED {
        eprintln!("Requires native-aarch64 on AArch64 Linux/Android");
        std::process::exit(2);
    }
    for mode in 0..4 {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let words = [
            0xf9400020u32,
            0x91000400,
            0xf9000020,
            0x14000005,
            0xd503201f,
            0xd503201f,
            0xd503201f,
            0xd503201f,
            0xf9400060,
            0x91000c00,
            0xf9000060,
            0xf1000442,
            0x54fffe81,
            0xd4000001,
        ];
        for (i, word) in words.iter().enumerate() {
            memory
                .write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        memory.map(0x40000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x40000, &[0; 512]).unwrap();
        if mode == 0 {
            run(&mut memory, "serial");
        } else {
            let mut registry = Default::default();
            let mut view = memory.parallel_view(&mut registry).unwrap();
            let mut peer = (mode == 3).then(|| memory.parallel_view(&mut registry).unwrap());
            if mode == 2 {
                // SAFETY: this harness owns every mm root and its sole View;
                // no coordinate access or other actor exists until it drops.
                assert!(unsafe {
                    trames_memory::parallel::View::try_private_epoch(&mut [&mut view])
                });
            }
            if let Some(peer) = &mut peer {
                // SAFETY: both Views and all roots belong to this harness;
                // the peer stays parked, with no other coordinate/byte actor.
                assert!(unsafe {
                    trames_memory::parallel::View::try_private_epoch(&mut [&mut view, peer])
                });
                assert!(view.readonly_private_enabled());
            }
            run(
                &mut view,
                match mode {
                    2 => "private",
                    3 => "readonly",
                    _ => "guarded",
                },
            );
        }
    }
}
