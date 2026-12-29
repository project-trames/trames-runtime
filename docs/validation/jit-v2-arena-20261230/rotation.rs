// SPDX-License-Identifier: GPL-3.0-or-later
//! One worker rotates through several live mms,
//! reading and updating several scattered counters in each. Warm the code
//! first, then time whole assignments, including finalization.
#![recursion_limit = "512"]
use std::time::Instant;
use trames_engine::{Cpu as Backend, SliceOutcome};
use trames_execution::Registers;
use trames_jit_v2::{Cpu, Engine, Stats};
use trames_memory::{Memory, Permissions};

const CODE: u64 = 0x10000;
const ADDRESSES: [u64; 3] = [0x10000000, 0x200000000, 0x3fffc0000];
fn main() {
    let mut args = std::env::args()
        .skip(1)
        .map(|s| s.parse::<usize>().unwrap());
    let spaces = args.next().unwrap_or(20);
    let passes = args.next().unwrap_or(50);
    let per_base = args.next().unwrap_or(6);
    assert!((1..=64).contains(&spaces) && (1..=16).contains(&per_base));
    assert!(passes > 0);
    let mut words = Vec::<u32>::new();
    let mut counters = Vec::new();
    for i in 0..per_base {
        for (r, base) in ADDRESSES.iter().enumerate() {
            let off = (i as u32 * 8192) >> 12;
            // add x3,xR,#off,lsl #12 / ldr x4,[x3] / add x4,x4,#1 / str x4,[x3]
            words.extend([
                0x91400003 | (off << 10) | ((r as u32) << 5),
                0xf9400064,
                0x91000484,
                0xf9000064,
            ]);
            counters.push(base + i as u64 * 8192);
        }
    }
    words.push(0xd4000001);
    let mut registry = Cpu::memory_context();
    let mut engine = Engine::default();
    engine.set_statistics(true);
    let mut mms: Vec<_> = (0..spaces)
        .map(|k| {
            let mut mm = Memory::default();
            mm.map(CODE, 16384, Permissions::RW).unwrap();
            for (i, word) in words.iter().enumerate() {
                mm.write_array(CODE + 4 * i as u64, word.to_le_bytes())
                    .unwrap();
            }
            mm.protect(CODE, 16384, Permissions::RX).unwrap();
            for base in ADDRESSES {
                mm.map(base, 0x20000, Permissions::RW).unwrap();
            }
            for (i, &p) in counters.iter().enumerate() {
                mm.write_array(p, (((k as u64) << 40) | ((i as u64) << 24)).to_le_bytes())
                    .unwrap();
            }
            Cpu::initialize_mm(&mut mm).unwrap();
            mm
        })
        .collect();
    for count in [1, passes] {
        engine.stats = Stats::default();
        let start = Instant::now();
        for _ in 0..count {
            for mm in &mut mms {
                let mut view = mm.parallel_view(&mut registry).unwrap();
                Cpu::bind_access(&mut view);
                let mut cpu = Cpu::new(CODE, 0x13ff0);
                for (i, p) in ADDRESSES.iter().enumerate() {
                    cpu.set_x(i, *p);
                }
                loop {
                    match cpu.run_cooperative(&mut engine, &mut view, u64::MAX) {
                        SliceOutcome::Syscall { .. } => break,
                        SliceOutcome::Yield { .. } => (),
                        other => panic!("{other:?}"),
                    }
                }
                Cpu::finish_execution(&mut engine);
                drop(view);
                mm.publish_joined().unwrap();
            }
        }
        let t = start.elapsed().as_nanos();
        let st = engine.stats;
        assert!(st.native_entries > 0);
        assert_eq!(st.fallback_instructions, 0);
        println!("mms={spaces} passes={count} pages={} ns={} ns/lease={} faults={} new={} failed={} entries={}",counters.len(),t,t/(spaces*count) as u128,st.fastmem_faults,st.fastmem_projections,st.fastmem_projection_failures,st.native_entries);
    }
    for (k, mm) in mms.iter_mut().enumerate() {
        for (i, &p) in counters.iter().enumerate() {
            let expect = ((k as u64) << 40) + ((i as u64) << 24) + passes as u64 + 1;
            assert_eq!(mm.read_array(p), Ok(expect.to_le_bytes()));
        }
    }
}
