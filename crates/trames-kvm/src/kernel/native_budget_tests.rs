// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::time::{Duration, Instant};
use trames_engine::Cpu as _;
use trames_memory::{CpuMemory, Permissions};

#[test]
#[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
fn native_handoffs_keep_one_budget_and_faults_release_it() {
    let mut memory = Memory::default();
    memory.map(0x10000, 4096, Permissions::RW).unwrap();
    // Exact original Vulkan stub, then SVC and an unallocated instruction.
    let words = [
        0xd28000d0u32,
        0xf2a00030,
        0xd2800031,
        trames_accel::native::INSTRUCTION,
        0xd65f03c0,
        0xd4000001,
        0,
    ];
    for (i, word) in words.into_iter().enumerate() {
        memory
            .write_array(0x10000 + i as u64 * 4, word.to_le_bytes())
            .unwrap();
    }
    memory.protect(0x10000, 4096, Permissions::RX).unwrap();
    let mut registry = Registry::default();
    Cpu::prepare_hardware_memory(&mut memory, &mut registry).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::prepare_hardware_view(&mut view);
    let mut cpu = Cpu::new(0x10000, 0);
    cpu.set_vulkan_calls(true);
    let mut engine = Engine::default();
    let mut authorization = trames_accel::native::Registry::default();
    Cpu::begin_execution(&mut engine).unwrap();
    let quantum = Duration::from_secs(1);
    let mut end = None;
    for i in 0..32 {
        cpu.set_pc(if i % 2 == 0 { 0x10000 } else { 0x10014 });
        let result = cpu.parallel(&mut engine, &mut view, quantum);
        if i % 2 == 0 {
            let SliceOutcome::NativeCall {
                pc,
                module,
                function,
                ..
            } = result
            else {
                panic!("{result:?}")
            };
            authorization
                .authorize_stateful(&view, pc, module, function)
                .unwrap();
        } else {
            assert!(matches!(result, SliceOutcome::Syscall { .. }));
        }
        let current = engine.executor.as_ref().unwrap().budget_end().unwrap();
        assert_eq!(
            *end.get_or_insert(current),
            current,
            "handoff renewed quantum"
        );
    }
    // A requested shorter budget must replace the retained timer.
    cpu.set_pc(0x10000);
    assert!(matches!(
        cpu.parallel(&mut engine, &mut view, Duration::from_millis(20)),
        SliceOutcome::NativeCall { .. }
    ));
    let short = engine.executor.as_ref().unwrap().budget_end().unwrap();
    assert!(short < end.unwrap());
    // Host work consumes the same budget; expiry yields without running guest.
    std::thread::sleep(Duration::from_millis(30));
    assert!(Instant::now() >= short);
    let saved = cpu.state.clone();
    assert!(matches!(
        cpu.parallel(&mut engine, &mut view, quantum),
        SliceOutcome::Yield { .. }
    ));
    assert_eq!(saved, cpu.state);
    assert!(engine.executor.as_ref().unwrap().budget_end().is_none());
    // The same assignment can start a fresh slice after Yield.
    assert!(matches!(
        cpu.parallel(&mut engine, &mut view, quantum),
        SliceOutcome::NativeCall { .. }
    ));
    assert!(engine.executor.as_ref().unwrap().budget_end().is_some());
    Cpu::finish_execution(&mut engine);
    assert!(engine.executor.as_ref().unwrap().budget_end().is_none());
    // EC=0 also includes invalid instructions; classification must disarm them.
    for (pc, enabled) in [(0x10000, false), (0x10018, true)] {
        Cpu::begin_execution(&mut engine).unwrap();
        cpu.set_pc(pc);
        cpu.set_vulkan_calls(enabled);
        assert!(matches!(
            cpu.parallel(&mut engine, &mut view, quantum),
            SliceOutcome::Fault(_)
        ));
        assert!(engine.executor.as_ref().unwrap().budget_end().is_none());
        Cpu::finish_execution(&mut engine);
    }
    assert_eq!(
        view.fetch_u32(0x1000c).unwrap(),
        trames_accel::native::INSTRUCTION
    );
}
