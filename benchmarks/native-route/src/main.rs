// SPDX-License-Identifier: GPL-3.0-or-later
//! CPU/Registry routes. Only audited read-only effects retain cached loans.
use std::{hint::black_box, time::Instant};
use trames_engine::{Aarch64Cpu as Cpu, ExecutionOptions, SliceOutcome};
use trames_memory::{Memory, Permissions, PAGE_SIZE};
struct Handler<'a> { registry: &'a mut trames_accel::native::Registry, backend: &'a mut trames_vulkan::Backend, gpu: bool, invoked: u64 }
// SAFETY: read_only delegates the audited pure catalog; GPU is always mutable.
unsafe impl trames_engine::NativeHandler<trames_memory::parallel::View> for Handler<'_> {
    fn read_only(&self, call: trames_engine::NativeCall) -> bool { trames_accel::native::Registry::read_only(call.module, call.function) }
    fn invoke(&mut self, memory: &mut trames_memory::parallel::View, call: trames_engine::NativeCall) -> Option<trames_engine::NativeReturn> {
        let value = if self.gpu {
            self.registry.authorize_stateful(memory, call.pc, call.module, call.function).unwrap();
            let trames_vulkan::Invocation::Complete(value) = self.backend.invoke(memory, call.args[0], call.args[1], call.args[2]).unwrap() else { panic!("metadata query parked"); };
            trames_engine::NativeReturn { value, fallback: false, review: false }
        } else {
            let value = self.registry.invoke(memory, call.pc, call.module, call.function, call.args).unwrap();
            trames_engine::NativeReturn { value: value.value, fallback: value.fallback, review: false }
        };
        assert!(!value.fallback); self.invoked += 1; Some(value)
    }
}
fn sample<C: Cpu<Options = ExecutionOptions>>(kind: &str, enabled: bool, continuation: bool, calls: u64) -> u128 {
    let gpu = kind == "gpu-query";
    let read = kind == "native-strlen";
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
    if read { words[2] = 0xd28000b1; }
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
    if read {
        for (i, word) in [0xd2840000u32, 0x97fffff7, 0x17fffffe].into_iter().enumerate() {
            memory.write_array(0x1020 + i as u64 * 4, word.to_le_bytes()).unwrap();
        }
        memory.write(0x2000,b"abcdefg\0").unwrap();
    }
    if !gpu && !read { memory.write_array(0x2000, [0u8;8]).unwrap(); }
    memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    let mut view = memory.parallel_view(&mut Default::default()).unwrap();
    let mut peer = view.clone();
    // SAFETY: all roots and both idle Views belong to this harness. Peer stays
    // parked; only the known typed/native catalog executes until both drop.
    assert!(unsafe { trames_memory::parallel::View::try_shared_raw_epoch(&mut [&mut view, &mut peer]) });
    let entry = if gpu || read { 0x1020 } else { 0x1000 };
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
    let budget = calls * if gpu { 9 } else if read { 8 } else { 6 };
    let (mut retired, mut invoked) = (0u64, 0u64);
    let began = Instant::now();
    while retired < budget {
        let outcome = if continuation {
            let mut handler = Handler { registry: &mut registry, backend: &mut backend, gpu, invoked: 0 };
            let result = cpu.run_scheduled_native(&mut engine, &mut view, budget - retired, true, &mut handler);
            invoked += handler.invoked; result
        } else { cpu.run_scheduled(&mut engine, &mut view, Some(budget - retired), true) };
        match outcome {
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
    drop((view,peer));
    memory.commit_parallel().unwrap();
    if gpu {
        assert_eq!(memory.read_array::<24>(0x3000).unwrap(), [0; 24]);
        assert_eq!(memory.read_array::<8>(0x3018).unwrap(), [0xa5; 8]);
    } else if read { assert_eq!(memory.read_array::<8>(0x2000).unwrap(), *b"abcdefg\0"); }
    else {
        assert_eq!(memory.read_array::<8>(0x2000).unwrap(), [0; 8]);
    }
    black_box(cpu);
    nanos
}
fn bench<C: Cpu<Options = ExecutionOptions>>(name: &str) {
    for kind in ["native-memset", "native-strlen", "gpu-query"] {
        for (enabled, continuation) in [(false, false), (true, false), (true, true)] {
            sample::<C>(kind, enabled, continuation, 1000);
            let samples: Vec<_> = (0..5)
                .map(|_| sample::<C>(kind, enabled, continuation, 100_000))
                .collect();
            let mut sorted = samples.clone();
            sorted.sort_unstable();
            println!("{{\"backend\":\"{name}\",\"kind\":\"{kind}\",\"fusion\":{enabled},\"continuation\":{continuation},\"calls\":100000,\"ns_per_call\":{},\"samples_ns\":{samples:?},\"cpu_bytes\":{},\"engine_bytes\":{}}}", sorted[2] as f64/100000., std::mem::size_of::<C>(), std::mem::size_of::<C::Engine>());
        }
    }
}
fn main() {
    println!("layout shared_page={} page_writer={} interpreter_page={} view={}",
        std::mem::size_of::<trames_memory::SharedPage>(), std::mem::size_of::<trames_memory::PageWriter>(),
        std::mem::size_of::<trames_memory::InterpreterPage>(), std::mem::size_of::<trames_memory::parallel::View>());
    #[cfg(feature = "native-jit")]
    println!("native_layout native_page={} direct_page={} shared_native_page={}",
        std::mem::size_of::<trames_memory::NativePage>(), std::mem::size_of::<trames_memory::DirectPage>(),
        std::mem::size_of::<trames_memory::SharedNativePage>());
    bench::<trames_interpreter::Cpu>("interpreter");
    if trames_jit_v2::NATIVE_COMPILED {
        bench::<trames_jit_v2::Cpu>("jit-v2-precise");
    }
}
