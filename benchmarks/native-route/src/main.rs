// SPDX-License-Identifier: GPL-3.0-or-later
//! CPU/Registry route components. Each CPU/provider loan ends before effects.
use std::{hint::black_box, time::Instant};
use trames_engine::{Cpu, ExecutionOptions, SliceOutcome};
use trames_memory::{Memory, Permissions, PAGE_SIZE};
fn sample<C: Cpu>(kind: &str, enabled: bool, calls: u64) -> u128 {
    let gpu = kind == "gpu-query";
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    memory.map(0x2000, PAGE_SIZE * 2, Permissions::RW).unwrap();
    let mut words = [
        0xd2800030u32,
        0xf2a00030,
        0xd2800071,
        0xd44a8a40,
        0xd65f03c0,
        0x17fffffb,
    ];
    if gpu {
        words[0] = 0xd28000d0;
        words[2] = 0xd2800031;
    }
    for (i, word) in words.iter().enumerate() {
        memory
            .write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
            .unwrap();
    }
    if gpu {
        for (i, word) in [0xd28009e0u32, 0xd2840001, 0x97fffff6, 0x17fffffd]
            .iter()
            .enumerate()
        {
            memory
                .write_array(0x1020 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        memory.write_array(0x2000, 0x3000u64.to_le_bytes()).unwrap();
        memory.write(0x3000, &[0xa5; 32]).unwrap();
    }
    memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    let mut view = memory.parallel_view(&mut Default::default()).unwrap();
    let entry = if gpu { 0x1020 } else { 0x1000 };
    let mut cpu = C::new(entry, 0x4ff0);
    cpu.set_native_calls(true);
    cpu.set_vulkan_calls(gpu);
    cpu.set_execution_options(ExecutionOptions {
        native_stub_fusion: enabled,
        statistics: false,
        ..Default::default()
    });
    cpu.set_x(0, if gpu { 79 } else { 0x2000 });
    cpu.set_x(1, if gpu { 0x2000 } else { 0 });
    cpu.set_x(2, if gpu { 128 } else { 8 });
    cpu.set_x(19, 0x1234);
    cpu.set_x(30, 0x1014);
    let mut engine = C::Engine::default();
    let mut registry = trames_accel::native::Registry::default();
    let mut backend = trames_vulkan::Backend::new();
    let budget = calls * if gpu { 9 } else { 6 };
    let (mut retired, mut invoked) = (0u64, 0u64);
    let began = Instant::now();
    while retired < budget {
        match cpu.run_scheduled(&mut engine, &mut view, budget - retired, true) {
            SliceOutcome::NativeCall {
                instructions,
                pc,
                module,
                function,
            } => {
                retired += instructions;
                cpu.clear_exclusive();
                let args = [cpu.x(0), cpu.x(1), cpu.x(2)];
                let (value, fallback) = if gpu {
                    registry
                        .authorize_stateful(&view, pc, module, function)
                        .unwrap();
                    let trames_vulkan::Invocation::Complete(value) = backend
                        .invoke(&mut view, args[0], args[1], args[2])
                        .unwrap()
                    else {
                        panic!("metadata query parked");
                    };
                    (value, false)
                } else {
                    let result = registry
                        .invoke(&mut view, pc, module, function, args)
                        .unwrap();
                    (result.value, result.fallback)
                };
                assert!(!fallback);
                cpu.set_x(0, value);
                cpu.set_x(1, 0);
                cpu.set_pc(pc + 4);
                retired += 1;
                if cpu.native_return(&mut view, budget - retired) {
                    retired += 1;
                }
                invoked += 1;
            }
            SliceOutcome::Yield { instructions } => {
                assert!(instructions != 0);
                retired += instructions;
            }
            other => panic!("unexpected native route: {other:?}"),
        }
    }
    let nanos = began.elapsed().as_nanos();
    assert_eq!(
        (retired, invoked, cpu.pc(), cpu.x(19)),
        (budget, calls, entry, 0x1234)
    );
    assert_eq!(cpu.sp(), 0x4ff0);
    drop(view);
    memory.commit_parallel().unwrap();
    if gpu {
        assert_eq!(memory.read_array::<24>(0x3000).unwrap(), [0; 24]);
        assert_eq!(memory.read_array::<8>(0x3018).unwrap(), [0xa5; 8]);
    } else {
        assert_eq!(memory.read_array::<8>(0x2000).unwrap(), [0; 8]);
    }
    black_box(cpu);
    nanos
}
fn bench<C: Cpu>(name: &str) {
    for kind in ["native-memset", "gpu-query"] {
        for enabled in [false, true] {
            sample::<C>(kind, enabled, 1000);
            let samples: Vec<_> = (0..5)
                .map(|_| sample::<C>(kind, enabled, 100_000))
                .collect();
            let mut sorted = samples.clone();
            sorted.sort_unstable();
            println!("{{\"backend\":\"{name}\",\"kind\":\"{kind}\",\"fusion\":{enabled},\"calls\":100000,\"ns_per_call\":{},\"samples_ns\":{samples:?},\"cpu_bytes\":{},\"engine_bytes\":{}}}", sorted[2] as f64/100000., std::mem::size_of::<C>(), std::mem::size_of::<C::Engine>());
        }
    }
}
fn main() {
    bench::<trames_interpreter::Cpu>("interpreter");
    if trames_jit::NATIVE_COMPILED {
        bench::<trames_jit::Cpu>("jit");
    }
}
