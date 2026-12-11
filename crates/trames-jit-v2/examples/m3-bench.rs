// SPDX-License-Identifier: GPL-3.0-or-later
#![recursion_limit = "512"]
//! Four workers, identical native/JIT words; one shared hardware View cohort.
#[cfg(not(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    target_os = "linux"
)))]
fn main() {
    eprintln!("requires AArch64 Linux native-aarch64");
}
#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    target_os = "linux"
))]
fn main() {
    native::run();
}
#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    target_os = "linux"
))]
mod native {
    use std::{
        sync::{atomic::AtomicU64, Barrier},
        time::Instant,
    };
    use trames_engine::{Cpu as Backend, SliceOutcome};
    use trames_execution::Registers;
    use trames_jit_v2::{Cpu, Engine};
    use trames_memory::{Memory, Permissions};
    std::arch::global_asm!(
        r#"
        .text
        .p2align 4
        .global trames_m3_guarded
        .global trames_m3_guarded_end
    trames_m3_guarded:
        hint #34
    1:
        .rept 8
        ldr x2,[x1]
        add x2,x2,#1
        str x2,[x1]
        .endr
        subs x0,x0,#1
        b.ne 1b
        mov x0,x2
        ret
    trames_m3_guarded_end:
        .p2align 4
        .global trames_m3_readonly
        .global trames_m3_readonly_end
    trames_m3_readonly:
        hint #34
        mov x2,#0
    2:
        .rept 8
        ldr x3,[x1]
        add x2,x2,x3
        .endr
        subs x0,x0,#1
        b.ne 2b
        mov x0,x2
        ret
    trames_m3_readonly_end:
    "#
    );
    unsafe extern "C" {
        fn trames_m3_guarded(n: u64, p: *mut u64) -> u64;
        fn trames_m3_readonly(n: u64, p: *mut u64) -> u64;
        fn trames_m3_guarded_end();
        fn trames_m3_readonly_end();
    }
    pub fn run() {
        let kind = std::env::args().nth(1).unwrap_or_else(|| "guarded".into());
        let n = std::env::args()
            .nth(2)
            .map_or(2_000_000, |s| s.parse::<u64>().unwrap());
        let (call, end): (unsafe extern "C" fn(u64, *mut u64) -> u64, usize) = match kind.as_str() {
            "guarded" => (
                trames_m3_guarded,
                trames_m3_guarded_end as *const () as usize,
            ),
            "readonly" => (
                trames_m3_readonly,
                trames_m3_readonly_end as *const () as usize,
            ),
            _ => panic!("guarded | readonly"),
        };
        let start = call as *const () as usize;
        let mut words =
            unsafe { std::slice::from_raw_parts(start as *const u32, (end - start) / 4) }.to_vec();
        *words.last_mut().unwrap() = 0xd4000001;
        let mut memory = Memory::default();
        memory.map(0x10000, 16384, Permissions::RW).unwrap();
        memory.map(0x20000, 16384, Permissions::RW).unwrap();
        for (i, w) in words.iter().enumerate() {
            memory
                .write_array(0x10000 + i as u64 * 4, w.to_le_bytes())
                .unwrap();
        }
        memory.protect(0x10000, 16384, Permissions::RX).unwrap();
        for i in 0..4 {
            memory
                .write_array(0x20000 + i * 64, 1u64.to_le_bytes())
                .unwrap();
        }
        if kind == "readonly" {
            memory
                .protect(
                    0x20000,
                    16384,
                    Permissions {
                        read: true,
                        write: false,
                        execute: false,
                    },
                )
                .unwrap();
        }
        let mut registry = trames_memory::parallel::Registry::default();
        Cpu::prepare_hardware_memory(&mut memory, &mut registry).unwrap();
        let views: Vec<_> = (0..4)
            .map(|_| {
                let mut v = memory.parallel_view(&mut registry).unwrap();
                Cpu::prepare_hardware_view(&mut v);
                v
            })
            .collect();
        let data: Vec<_> = (0..32).map(|_| AtomicU64::new(1)).collect();
        let barrier = Barrier::new(4);
        let times = std::thread::scope(|scope| {
            let workers: Vec<_> = views
                .into_iter()
                .enumerate()
                .map(|(i, mut view)| {
                    let data = &data;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        let mut affinity = unsafe { std::mem::zeroed::<libc::cpu_set_t>() };
                        unsafe {
                            libc::CPU_SET(i, &mut affinity);
                            assert_eq!(
                                libc::sched_setaffinity(
                                    0,
                                    std::mem::size_of_val(&affinity),
                                    &affinity
                                ),
                                0
                            );
                        }
                        let mut cpu = Cpu::new(0x10000, 0x23ff0);
                        let mut engine = Engine::default();
                        let mut native = 0;
                        let mut jit = 0;
                        for sample in 0..7 {
                            let mut expected = 0;
                            let mut actual = 0;
                            for phase in 0..2 {
                                barrier.wait();
                                if (phase + sample) % 2 == 0 {
                                    let t = Instant::now();
                                    expected = unsafe { call(n, data[i * 8].as_ptr()) };
                                    if sample != 0 {
                                        native += t.elapsed().as_nanos();
                                    }
                                } else {
                                    cpu.set_pc(0x10000);
                                    cpu.set_x(0, n);
                                    cpu.set_x(1, 0x20000 + i as u64 * 64);
                                    let t = Instant::now();
                                    assert!(matches!(
                                        cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
                                        SliceOutcome::Syscall { .. }
                                    ));
                                    if sample != 0 {
                                        jit += t.elapsed().as_nanos();
                                    }
                                    actual = cpu.x(0);
                                }
                            }
                            assert_eq!(actual, expected);
                        }
                        (native, jit)
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|w| w.join().unwrap())
                .collect::<Vec<_>>()
        });
        let native: u128 = times.iter().map(|t| t.0).sum();
        let jit: u128 = times.iter().map(|t| t.1).sum();
        println!("{{\"case\":\"{kind}\",\"workers\":4,\"iterations\":{n},\"native_ns\":{native},\"jit_ns\":{jit},\"ratio\":{}}}",jit as f64/native as f64);
    }
}
