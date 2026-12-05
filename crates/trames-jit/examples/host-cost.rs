// SPDX-License-Identifier: GPL-3.0-or-later
//! Same A64 loop words executed directly or through a software CPU. Native
//! returns to Rust instead of executing the guest's one terminal SVC.
use std::{
    hint::black_box,
    time::{Duration, Instant},
};
use trames_engine::{Cpu as Backend, SliceOutcome};
use trames_memory::{CpuMemory, Memory, Permissions, PAGE_SIZE};

const CODE: u64 = 0x10000;
const DATA: u64 = 0x40000;
const HOT: [u32; 5] = [0xf9400020, 0x91000400, 0xf9000020, 0xf1000442, 0x54ffff81];
// Disjoint source/destination: no same-address load/store dependency cycle.
const NEUTRAL: [u32; 5] = [0xf9400020, 0x91000400, 0xf9000060, 0xf1000442, 0x54ffff81];
const TWO: [u32; 13] = [
    0xf9400020, 0x91000400, 0xf9000020, 0x14000005, 0xd503201f, 0xd503201f, 0xd503201f, 0xd503201f,
    0xf9400060, 0x91000c00, 0xf9000060, 0xf1000442, 0x54fffe81,
];
// Two post-increment pointers with an early mismatch exit before the backedge.
const WINDOWS: [u32; 6] = [
    0x38401420, 0x38401464, 0x6b04001f, 0x54000061, 0xf1000442, 0x54ffff61,
];
const COLD_REGISTERS: [u32; 9] = [
    0x91000718, 0x8b180339, 0xca19035a, 0x12001c43, 0x38634824, 0x8b04037b, 0xaa1803e0, 0xf1000442,
    0x54ffff01,
];
const STREAM: [u32; 5] = [0xf9400020, 0x91000400, 0xf8008420, 0xf1000442, 0x54ffff81];

struct Work {
    name: &'static str,
    words: Vec<u32>,
    iterations: u64,
    instructions: u64,
    data_words: usize,
    sum: u64,
}
fn workloads() -> Vec<Work> {
    let mut integer = vec![0x91000400; 31];
    integer.extend([0xf1000442, 0x54fffc01]);
    vec![
        Work {
            name: "integer-33",
            words: integer,
            iterations: 262144,
            instructions: 33,
            data_words: 64,
            sum: 0,
        },
        Work {
            name: "memory-hot",
            words: HOT.to_vec(),
            iterations: 262144,
            instructions: 5,
            data_words: 64,
            sum: 262144,
        },
        Work {
            name: "memory-neutral",
            words: NEUTRAL.to_vec(),
            iterations: 262144,
            instructions: 5,
            data_words: 64,
            sum: 1,
        },
        Work {
            name: "memory-two-blocks",
            words: TWO.to_vec(),
            iterations: 65536,
            instructions: 9,
            data_words: 64,
            sum: 262144,
        },
        Work {
            name: "cold-registers",
            words: COLD_REGISTERS.to_vec(),
            iterations: 65536,
            instructions: 9,
            data_words: 64,
            sum: 0,
        },
        Work {
            name: "pointer-windows",
            words: WINDOWS.to_vec(),
            iterations: 65536,
            instructions: 6,
            data_words: 65536,
            sum: 0,
        },
        Work {
            name: "memory-stream-512k",
            words: STREAM.to_vec(),
            iterations: 65536,
            instructions: 5,
            data_words: 65536,
            sum: 65536,
        },
    ]
}

#[cfg(target_arch = "aarch64")]
#[inline(never)]
fn native_body(work: &Work, data: &mut [u64]) -> u64 {
    let value;
    let pointer = data.as_mut_ptr();
    // SAFETY: words are the same finite, validated benchmark bodies as above.
    // Only x0/x2/NZCV and the supplied data span change. No host SVC, SP/TLS or
    // callee-saved register is touched; memory effects are visible to Rust.
    unsafe {
        match work.name {
            "integer-33" => std::arch::asm!(
                ".rept 31", ".inst 0x91000400", ".endr", ".inst 0xf1000442", ".inst 0x54fffc01",
                inout("x0") 0u64 => value, inout("x2") work.iterations => _, options(nostack)),
            "memory-hot" => std::arch::asm!(
                ".inst {a}, {b}, {c}, {d}, {e}",
                a=const HOT[0],b=const HOT[1],c=const HOT[2],d=const HOT[3],e=const HOT[4],
                in("x1") pointer,inout("x2") work.iterations => _, lateout("x0") value,options(nostack)),
            "memory-neutral" => std::arch::asm!(
                ".inst {a}, {b}, {c}, {d}, {e}",
                a=const NEUTRAL[0],b=const NEUTRAL[1],c=const NEUTRAL[2],d=const NEUTRAL[3],e=const NEUTRAL[4],
                in("x1") pointer,in("x3") pointer.add(32),inout("x2") work.iterations => _,lateout("x0") value,options(nostack)),
            "memory-two-blocks" => std::arch::asm!(
                ".inst {a}, {b}, {c}, {d}, {e}, {f}, {g}, {h}, {i}, {j}, {k}, {l}, {m}",
                a=const TWO[0],b=const TWO[1],c=const TWO[2],d=const TWO[3],e=const TWO[4],f=const TWO[5],g=const TWO[6],
                h=const TWO[7],i=const TWO[8],j=const TWO[9],k=const TWO[10],l=const TWO[11],m=const TWO[12],
                in("x1") pointer,in("x3") pointer.add(32),inout("x2") work.iterations=>_,lateout("x0") value,options(nostack)),
            "cold-registers" => {
                let sum: u64;
                std::arch::asm!(
                    ".inst {a}, {b}, {c}, {d}, {e}, {f}, {g}, {h}, {i}",
                    a=const COLD_REGISTERS[0],b=const COLD_REGISTERS[1],c=const COLD_REGISTERS[2],
                    d=const COLD_REGISTERS[3],e=const COLD_REGISTERS[4],f=const COLD_REGISTERS[5],
                    g=const COLD_REGISTERS[6],h=const COLD_REGISTERS[7],i=const COLD_REGISTERS[8],
                    in("x1") pointer,inout("x2") work.iterations=>_,lateout("x0") value,
                    lateout("x3") _,lateout("x4") _,inout("x24") 0u64=>_,inout("x25") 0u64=>sum,
                    inout("x26") 0u64=>_,inout("x27") 0u64=>_,options(nostack));
                assert_eq!(sum, work.iterations * (work.iterations + 1) / 2);
            }
            "pointer-windows" => std::arch::asm!(
                ".inst {a}, {b}, {c}, {d}, {e}, {f}",
                a=const WINDOWS[0],b=const WINDOWS[1],c=const WINDOWS[2],d=const WINDOWS[3],e=const WINDOWS[4],f=const WINDOWS[5],
                inout("x1") pointer=>_,inout("x3") pointer.add(32)=>_,
                inout("x2") work.iterations=>_,lateout("x0") value,out("x4") _,options(nostack)),
            "memory-stream-512k" => std::arch::asm!(
                ".inst {a}, {b}, {c}, {d}, {e}",
                a=const STREAM[0],b=const STREAM[1],c=const STREAM[2],d=const STREAM[3],e=const STREAM[4],
                inout("x1") pointer=>_,inout("x2") work.iterations=>_,lateout("x0") value,options(nostack)),
            _ => unreachable!(),
        }
    }
    value
}
#[cfg(not(target_arch = "aarch64"))]
fn native_body(_: &Work, _: &mut [u64]) -> u64 {
    unreachable!("native A64 body requires AArch64")
}

fn emit(
    backend: &str,
    mode: &str,
    work: &Work,
    mut samples: Vec<u128>,
    counters: (u64, u64, u64),
    statistics: bool,
) {
    let raw = samples.clone();
    samples.sort_unstable();
    println!("{{\"backend\":\"{backend}\",\"mode\":\"{mode}\",\"workload\":\"{}\",\"iterations\":{},\"body_instructions\":{},\"median_ns\":{},\"samples_ns\":{:?},\"memory\":{},\"hardware\":{},\"direct\":{},\"statistics\":{}}}",
        work.name, work.iterations,work.iterations*work.instructions,samples[2],raw,counters.0,counters.1,counters.2,statistics);
}
fn native(work: &Work) {
    let mut data = vec![0u64; work.data_words];
    let mut samples = Vec::new();
    let warmed = Instant::now() + Duration::from_millis(250);
    while samples.len() < 5 {
        let measured = Instant::now() >= warmed;
        data.fill(0);
        let begin = Instant::now();
        let value = native_body(work, &mut data);
        let time = begin.elapsed().as_nanos();
        assert_eq!(data.iter().copied().sum::<u64>(), work.sum);
        if work.name == "integer-33" {
            assert_eq!(value, 31 * work.iterations);
        }
        if work.name == "cold-registers" {
            assert_eq!(value, work.iterations);
        }
        black_box((&data, value));
        if measured {
            samples.push(time);
        }
    }
    emit("native", "direct", work, samples, (0, 0, 0), false);
}
trait Bench: trames_engine::Aarch64Cpu {
    fn configure(_: &mut Self) {}
    fn execute(
        cpu: &mut Self,
        engine: &mut Self::Engine,
        memory: &mut impl CpuMemory,
        budget: u64,
    ) -> SliceOutcome;
    fn statistics(_: &Self::Engine) -> bool {
        false
    }
    fn counters(engine: &Self::Engine) -> (u64, u64, u64);
}
impl Bench for trames_jit::Cpu {
    fn configure(cpu: &mut Self) {
        let enabled = |name| std::env::var(name).map_or(true, |v| v != "0");
        cpu.set_execution_options(trames_engine::ExecutionOptions {
            regions: enabled("TRAMES_JIT_REGIONS"),
            memory_groups: enabled("TRAMES_JIT_GROUPS"),
            index_spans: enabled("TRAMES_JIT_SPANS"),
            loop_alignment: enabled("TRAMES_JIT_ALIGNMENT"),
            shared_memory: enabled("TRAMES_JIT_SHARED_MEMORY"),
            shared_batches: enabled("TRAMES_JIT_SHARED_BATCHES"),
            ..Default::default()
        });
    }
    fn execute(
        cpu: &mut Self,
        engine: &mut Self::Engine,
        memory: &mut impl CpuMemory,
        budget: u64,
    ) -> SliceOutcome {
        cpu.run_cooperative_slice(engine, memory, budget)
    }
    fn statistics(engine: &Self::Engine) -> bool {
        engine.statistics_enabled()
    }
    fn counters(engine: &Self::Engine) -> (u64, u64, u64) {
        assert_eq!(engine.stats.fallback_instructions, 0);
        let m = engine.memory_stats();
        (m.instructions, m.hardware, m.direct)
    }
}
impl Bench for trames_interpreter::Cpu {
    fn configure(cpu: &mut Self) {
        cpu.set_execution_options(trames_engine::ExecutionOptions {
            interpreter_data_tlb: std::env::var("TRAMES_INTERPRETER_DATA_TLB")
                .map_or(true, |v| v != "0"),
            interpreter_fusion: std::env::var("TRAMES_INTERPRETER_FUSION")
                .map_or(true, |v| v != "0"),
            interpreter_cached_extensions: std::env::var("TRAMES_INTERPRETER_CACHED_EXTENSIONS")
                .map_or(true, |v| !matches!(v.as_str(), "0" | "false" | "off")),
            ..Default::default()
        });
    }
    fn execute(
        cpu: &mut Self,
        engine: &mut Self::Engine,
        memory: &mut impl CpuMemory,
        budget: u64,
    ) -> SliceOutcome {
        cpu.run_with_engine(engine, memory, budget)
    }
    fn counters(_: &Self::Engine) -> (u64, u64, u64) {
        (0, 0, 0)
    }
}
fn software<C: Bench>(work: &Work, mode: &str, backend: &str) {
    let mut memory = Memory::default();
    memory.map(CODE, PAGE_SIZE, Permissions::RW).unwrap();
    let mut words = work.words.clone();
    words.push(0xd4000001);
    for (i, w) in words.iter().enumerate() {
        memory
            .write_array(CODE + i as u64 * 4, w.to_le_bytes())
            .unwrap();
    }
    memory.protect(CODE, PAGE_SIZE, Permissions::RX).unwrap();
    let span = (work.data_words as u64 * 8).max(PAGE_SIZE);
    memory.map(DATA, span, Permissions::RW).unwrap();
    let zero = vec![0; span as usize];
    memory.write(DATA, &zero).unwrap();
    let mut registry = Default::default();
    let mut view = (mode != "serial").then(|| memory.parallel_view(&mut registry).unwrap());
    let mut peer = (mode == "readonly").then(|| memory.parallel_view(&mut registry).unwrap());
    if mode == "private" {
        // SAFETY: harness owns all roots and the sole View, with no coordinate access until it drops.
        assert!(unsafe {
            trames_memory::parallel::View::try_private_epoch(&mut [view.as_mut().unwrap()])
        });
    }
    if let Some(peer) = &mut peer {
        // SAFETY: harness owns both Views/all roots; the peer stays parked and no coordinate byte actor exists.
        assert!(unsafe {
            trames_memory::parallel::View::try_private_epoch(&mut [view.as_mut().unwrap(), peer])
        });
    }
    let mut cpu = C::new(CODE, 0);
    C::configure(&mut cpu);
    let mut engine = C::Engine::default();
    let mut samples = Vec::new();
    let warmed = Instant::now() + Duration::from_millis(250);
    let mut totals = (0, 0, 0);
    while samples.len() < 5 {
        let measured = Instant::now() >= warmed;
        let before = C::counters(&engine);
        if let Some(v) = &mut view {
            v.write(DATA, &zero).unwrap();
        } else {
            memory.write(DATA, &zero).unwrap();
        }
        cpu.set_pc(CODE);
        cpu.set_x(0, 0);
        cpu.set_x(1, DATA);
        cpu.set_x(2, work.iterations);
        cpu.set_x(3, DATA + 256);
        if work.name == "cold-registers" {
            for reg in 24..=27 {
                cpu.set_x(reg, 0);
            }
        }
        let begin = Instant::now();
        let outcome = if let Some(v) = &mut view {
            C::execute(&mut cpu, &mut engine, v, 16_777_216)
        } else {
            C::execute(&mut cpu, &mut engine, &mut memory, 16_777_216)
        };
        let time = begin.elapsed().as_nanos();
        assert!(
            matches!(outcome,SliceOutcome::Syscall {instructions} if instructions==work.iterations*work.instructions+1),
            "{outcome:?}"
        );
        assert_eq!(cpu.pc(), CODE + words.len() as u64 * 4);
        assert_eq!(cpu.x(2), 0);
        if work.name == "integer-33" {
            assert_eq!(cpu.x(0), 31 * work.iterations);
        }
        if work.name == "cold-registers" {
            assert_eq!(cpu.x(0), work.iterations);
            assert_eq!(cpu.x(25), work.iterations * (work.iterations + 1) / 2);
        }
        let mut bytes = vec![0; work.data_words * 8];
        if let Some(v) = &view {
            v.read(DATA, &mut bytes).unwrap();
        } else {
            memory.read(DATA, &mut bytes).unwrap();
        }
        assert_eq!(
            bytes
                .chunks_exact(8)
                .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
                .sum::<u64>(),
            work.sum
        );
        black_box(&bytes);
        if measured {
            samples.push(time);
            let after = C::counters(&engine);
            totals.0 += after.0 - before.0;
            totals.1 += after.1 - before.1;
            totals.2 += after.2 - before.2;
        }
    }
    emit(backend, mode, work, samples, totals, C::statistics(&engine));
}
fn main() {
    let backend = std::env::args().nth(1).unwrap_or_else(|| "native".into());
    if !cfg!(target_arch = "aarch64") {
        eprintln!("requires AArch64");
        std::process::exit(2);
    }
    if backend == "jit" && !trames_jit::NATIVE_COMPILED {
        eprintln!("JIT is not compiled on this platform; refusing interpreter substitution");
        std::process::exit(2);
    }
    for work in workloads() {
        if backend == "native" {
            native(&work);
            continue;
        }
        for mode in ["serial", "guarded", "private", "readonly"] {
            match backend.as_str() {
                "jit" => software::<trames_jit::Cpu>(&work, mode, "jit"),
                "interpreter" => software::<trames_interpreter::Cpu>(&work, mode, "interpreter"),
                _ => panic!("native | jit | interpreter"),
            }
        }
    }
}
