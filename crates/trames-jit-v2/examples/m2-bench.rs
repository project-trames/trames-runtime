// SPDX-License-Identifier: GPL-3.0-or-later
//! Same instruction words for native and JIT; only the final RET/SVC differs.
//! Each invocation is a fresh process; use the companion runner for 32 samples.
#[cfg(not(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    target_os = "linux"
)))]
fn main() {
    eprintln!("requires AArch64 Linux and --features native-aarch64");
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
    use std::time::Instant;
    use trames_engine::{Cpu as Backend, SliceOutcome};
    use trames_execution::Registers;
    use trames_jit_v2::{Cpu, Engine};
    use trames_memory::{Memory, Permissions, PAGE_SIZE};
    const DATA: u64 = 0x20000;
    const NODES: usize = 4096;
    fn program(kind: &str) -> Vec<u32> {
        let mut words = (2..18).map(|r| 0xd2800000 | r).collect::<Vec<_>>();
        let start = words.len();
        match kind {
            "scalar" | "cold" => {
                let registers = if kind == "cold" { 12..18 } else { 2..8 };
                for _ in 0..4 {
                    for r in registers.clone() {
                        words.push(0x91000400 | (r << 5) | r);
                    }
                }
            }
            "memory" => {
                for _ in 0..8 {
                    words.extend([0xf9400022, 0x91000442, 0xf9000022]); // load/inc/store same cell
                }
            }
            "pointer" => {
                for _ in 0..8 {
                    words.extend([0xf9400021, 0xf9400423, 0x8b030042]); // next, value, sum
                }
            }
            _ => panic!("scalar | cold | memory | pointer"),
        }
        words.push(0xf1000400); // SUBS x0,x0,#1
        let delta = start as i32 - words.len() as i32;
        words.push(0x54000001 | (((delta as u32) & 0x7ffff) << 5));
        words.push(if kind == "cold" {
            0xaa0c03e0
        } else {
            0xaa0203e0
        });
        words.push(0xd4000001);
        words
    }
    unsafe fn executable(words: &[u32]) -> (usize, usize) {
        let granule = trames_memory::host_mapping_granule();
        let len = ((words.len() + 1) * 4).next_multiple_of(granule);
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(address, libc::MAP_FAILED);
        let code = address.cast::<u32>();
        unsafe {
            code.write(0xd50324df);
            std::ptr::copy_nonoverlapping(words.as_ptr(), code.add(1), words.len());
            code.add(words.len()).write(0xd65f03c0); // final RET
            let ctr: usize;
            std::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags));
            for at in (address as usize..address as usize + len).step_by(4 << ((ctr >> 16) & 15)) {
                std::arch::asm!("dc cvau, {}", in(reg) at, options(nostack, preserves_flags));
            }
            std::arch::asm!("dsb ish", options(nostack, preserves_flags));
            assert_eq!(
                libc::mprotect(address, len, libc::PROT_READ | libc::PROT_EXEC),
                0
            );
            for at in (address as usize..address as usize + len).step_by(4 << (ctr & 15)) {
                std::arch::asm!("ic ivau, {}", in(reg) at, options(nostack, preserves_flags));
            }
            std::arch::asm!("dsb ish", "isb", options(nostack, preserves_flags));
        }
        (address as usize, len)
    }
    pub fn run() {
        let kind = std::env::args().nth(1).unwrap_or_else(|| "scalar".into());
        let iterations: u64 = std::env::args()
            .nth(2)
            .map_or(2_000_000, |s| s.parse().unwrap());
        let words = program(&kind);
        let mut m = Memory::default();
        m.set_va_limit(trames_jit_v2::VA_LIMIT).unwrap();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        for (i, word) in words.iter().enumerate() {
            m.write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        m.map(DATA, (NODES * 16) as u64, Permissions::RW).unwrap();
        let mut data = vec![0u64; NODES * 2];
        for i in 0..NODES {
            data[2 * i] = data.as_ptr() as u64 + (((i + 1) % NODES) * 16) as u64;
            data[2 * i + 1] = i as u64;
            m.write_array(
                DATA + i as u64 * 16,
                (DATA + (((i + 1) % NODES) * 16) as u64).to_le_bytes(),
            )
            .unwrap();
            m.write_array(DATA + i as u64 * 16 + 8, (i as u64).to_le_bytes())
                .unwrap();
        }
        let mut cpu = Cpu::new(0x1000, DATA + 65536);
        let mut engine = Engine::default();
        let (entry, length) = unsafe { executable(&words) };
        let call: unsafe extern "C" fn(u64, usize) -> u64 = unsafe { std::mem::transmute(entry) };
        let mut native_ns = 0;
        let mut jit_ns = 0;
        let mut cold_ns = 0;
        for sample in 0..7 {
            if kind == "memory" {
                data[0] = 0;
                m.write_array(DATA, 0u64.to_le_bytes()).unwrap();
            }
            let mut native_call = || {
                let now = Instant::now();
                let result = unsafe { call(iterations, data.as_mut_ptr() as usize) };
                (result, now.elapsed().as_nanos())
            };
            let mut jit_call = || {
                cpu.set_pc(0x1000);
                cpu.set_x(0, iterations);
                cpu.set_x(1, DATA);
                let now = Instant::now();
                let outcome = cpu.run_cooperative(&mut engine, &mut m, u64::MAX);
                let elapsed = now.elapsed().as_nanos();
                assert!(
                    matches!(outcome, SliceOutcome::Syscall { .. }),
                    "{outcome:?}"
                );
                (cpu.x(0), elapsed)
            };
            let ((expected, native), (actual, jit)) = if sample % 2 == 0 {
                (native_call(), jit_call())
            } else {
                let jit = jit_call();
                (native_call(), jit)
            };
            assert_eq!(actual, expected);
            if sample == 0 {
                cold_ns = jit;
            } else {
                native_ns += native;
                jit_ns += jit;
            }
        }
        unsafe {
            libc::munmap(entry as *mut _, length);
        }
        println!("{{\"case\":\"{kind}\",\"iterations\":{iterations},\"native_ns\":{native_ns},\"jit_ns\":{jit_ns},\"cold_ns\":{cold_ns},\"ratio\":{}}}", jit_ns as f64 / native_ns as f64);
    }
}
