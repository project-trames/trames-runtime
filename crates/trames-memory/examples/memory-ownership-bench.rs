// SPDX-License-Identifier: GPL-3.0-or-later
//! Same fixed work with the existing complete quiescent epoch admission.
//! Original memory-hot-bench remains unchanged for historical comparisons.
#![recursion_limit = "512"]
use std::{
    hint::black_box,
    sync::{Arc, Barrier},
    time::Instant,
};
use trames_memory::{
    parallel::{Registry, View},
    CpuMemory, Memory, NativeMemory, Permissions, PAGE_SIZE,
};
const BASE: u64 = 0x100000;
fn mapped(bytes: usize) -> Memory {
    let mut m = Memory::default();
    m.map(BASE, bytes as u64, Permissions::RW).unwrap();
    m
}
fn b1() {
    const BYTES: usize = 16 << 20;
    let mut m = mapped(BYTES);
    let mut v = m.parallel_view(&mut Registry::default()).unwrap();
    // SAFETY: sole View and idle source, with no external/backed aliases.
    assert!(unsafe { v.try_exclusive_private() });
    // Materialize AFTER publication to exercise worker-lazy anonymous pages.
    for i in 0..BYTES / 4096 {
        let p = (i * 1031) & (BYTES / 4096 - 1);
        v.write_array(BASE + (p * 4096) as u64, (p as u64).to_le_bytes())
            .unwrap();
    }
    let (mut native, mut software, mut bounded) = (0, 0, 0);
    {
        let mut s = v.cpu_slice();
        for p in 0..BYTES / 4096 {
            let a = BASE + (p * 4096) as u64;
            // SAFETY: exclusive CPU loan owns all exports; no pointer or byte reference escapes.
            native += usize::from(unsafe { s.cpu_native_page(a, true) }.is_some());
            software += usize::from(unsafe { s.interpreter_page(a, true) }.is_some());
            bounded += usize::from(unsafe { s.cpu_direct_page(a, true) }.is_some());
        }
    }
    let (private_bytes, runs, longest) = v.benchmark_private_runs(BASE, BYTES / 2).unwrap();
    thread_local! {static CHUNKS:std::cell::Cell<(usize,usize)>=const{std::cell::Cell::new((0,0))};}
    unsafe fn copy(d: *mut u8, s: *const u8, n: usize) {
        CHUNKS.with(|v| {
            let (c, b) = v.get();
            v.set((c + 1, b + n));
        });
        // SAFETY: validated nonoverlapping private callback ranges, no escaped pointers.
        unsafe {
            std::ptr::copy_nonoverlapping(s, d, n);
        }
    }
    CHUNKS.with(|v| v.set((0, 0)));
    // Untimed diagnostic callbacks; throughput tests have no tracing counters.
    unsafe { v.copy_raw_with(BASE + (BYTES / 2) as u64, BASE, BYTES / 2, copy) }
        .unwrap()
        .unwrap();
    let (chunks, copied) = CHUNKS.with(std::cell::Cell::get);
    assert_eq!(copied, BYTES / 2);
    for p in 0..BYTES / 8192 {
        assert_eq!(
            v.read_array::<8>(BASE + (BYTES / 2 + p * 4096) as u64)
                .unwrap(),
            (p as u64).to_le_bytes()
        );
    }
    println!(
        "B1 bytes={BYTES} pages={} native_guarded_hits={native} interpreter_direct_hits={software} bounded_native_hits={bounded} copy_bytes={copied} private_run_qualified_bytes={private_bytes} private_runs={runs} longest_run={longest} actual_copy_callbacks={chunks}",
        BYTES / 4096
    );
    drop(v);
    m.commit_parallel().unwrap();
}
fn b2(n: usize) {
    for mode in ["guarded", "exclusive", "readonly"] {
        let mut m = mapped(PAGE_SIZE as usize);
        if mode == "readonly" {
            for i in 0..8 {
                m.write_array(BASE + i * 8, 42u64.to_le_bytes()).unwrap();
            }
            m.protect(BASE, PAGE_SIZE, Permissions::R).unwrap();
        }
        let mut v = m.parallel_view(&mut Registry::default()).unwrap();
        let mut peer = None;
        if mode == "exclusive" {
            // SAFETY: sole View; source remains idle until it drops.
            assert!(unsafe { v.try_exclusive_private() });
        } else if mode == "readonly" {
            peer = Some(v.clone());
            // SAFETY: complete View set, immutable page and idle source.
            assert!(unsafe { View::try_private_epoch(&mut [&mut v, peer.as_mut().unwrap()]) });
            assert!(v.readonly_private_enabled());
        }
        if mode != "readonly" {
            for i in 0..8 {
                v.write_array(BASE + i * 8, 42u64.to_le_bytes()).unwrap();
            }
        }
        let qualification = v.benchmark_private_access(BASE).unwrap();
        assert_eq!(
            qualification,
            match mode {
                "exclusive" => 1,
                "readonly" => 2,
                _ => 0,
            }
        );
        black_box(v.read_array::<8>(BASE).unwrap());
        let original = v.benchmark_disable_cached_alias(BASE).unwrap();
        let mut sum = 0u64;
        let at = Instant::now();
        for i in 0..n {
            let a = black_box(BASE + ((i & 7) * 8) as u64);
            let x = u64::from_le_bytes(v.read_array::<8>(a).unwrap());
            sum = sum.wrapping_add(x);
            if mode != "readonly" {
                v.write_array(a, x.wrapping_add(1).to_le_bytes()).unwrap();
            }
        }
        let elapsed = at.elapsed();
        assert_eq!(v.benchmark_cached_alias(BASE), Some(0));
        for i in 0..8 {
            let adds = if mode == "readonly" {
                0
            } else {
                (n + 7 - i) / 8
            };
            assert_eq!(
                u64::from_le_bytes(v.read_array::<8>(BASE + (i * 8) as u64).unwrap()),
                42 + adds as u64
            );
        }
        if mode == "readonly" {
            assert!(v.write_array(BASE, [0; 8]).is_err());
        }
        let ops = n * if mode == "readonly" { 1 } else { 2 };
        println!(
            "B2 mode={mode} private_qualification={qualification} iterations={n} operations={ops} original_cpu_alias={} forced_cpu_alias=0 seconds={:.9} ops_per_second={:.3} checksum={}",
            usize::from(original != 0),
            elapsed.as_secs_f64(),
            ops as f64 / elapsed.as_secs_f64(),
            black_box(sum)
        );
        drop((v, peer));
        m.commit_parallel().unwrap();
    }
}
fn parallel_case(workers: usize, n: usize, shared: bool, raw: bool) {
    let bytes = if shared { PAGE_SIZE as usize } else { 8 << 20 };
    let mut m = mapped(bytes);
    let mut first = m.parallel_view(&mut Registry::default()).unwrap();
    if shared {
        for r in 0..workers {
            first
                .write_array(BASE + (r * 64) as u64, 42u64.to_le_bytes())
                .unwrap();
        }
    } else {
        for p in 0..2048u64 {
            first.write_array(BASE + p * 4096, p.to_le_bytes()).unwrap();
        }
    }
    let mut views: Vec<_> = (1..workers).map(|_| first.clone()).collect();
    views.insert(0, first);
    // SAFETY: the complete execution set is idle here; source remains idle
    // until every worker joins. Same original ownership API as the scheduler.
    assert!(unsafe {
        if raw {
            View::try_shared_raw_epoch(&mut views.iter_mut().collect::<Vec<_>>())
        } else {
            View::try_private_epoch(&mut views.iter_mut().collect::<Vec<_>>())
        }
    });
    let gate = Arc::new(Barrier::new(workers + 1));
    let joins: Vec<_> = views
        .into_iter()
        .enumerate()
        .map(|(r, mut v)| {
            let gate = gate.clone();
            std::thread::spawn(move || {
                gate.wait();
                let mut sum = 0u64;
                for i in 0..n {
                    let a = if shared {
                        BASE + (r * 64) as u64
                    } else {
                        BASE + (((i.wrapping_mul(1031) + r * 509) & 2047) * 4096) as u64
                    };
                    let x = u64::from_le_bytes(v.read_array::<8>(black_box(a)).unwrap());
                    sum = sum.wrapping_add(x);
                    if shared {
                        v.write_array(a, (x + 1).to_le_bytes()).unwrap();
                    }
                }
                black_box(sum)
            })
        })
        .collect();
    let at = Instant::now();
    gate.wait();
    let sum = joins
        .into_iter()
        .map(|j| j.join().unwrap())
        .fold(0u64, u64::wrapping_add);
    let seconds = at.elapsed().as_secs_f64();
    m.commit_parallel().unwrap();
    if shared {
        for r in 0..workers {
            assert_eq!(m.read_u64(BASE + (r * 64) as u64).unwrap(), 42 + n as u64);
        }
    } else {
        let expected = (0..workers)
            .map(|r| {
                (n / 2048) as u64 * 2048 * 2047 / 2
                    + (0..n % 2048)
                        .map(|i| ((i * 1031 + r * 509) & 2047) as u64)
                        .sum::<u64>()
            })
            .sum::<u64>();
        assert_eq!(sum, expected);
    }
    let ops = workers * n * if shared { 2 } else { 1 };
    println!(
        "{} workers={workers} pages={} operations={ops} seconds={seconds:.9} ops_per_second={:.3} checksum={sum} disjoint_cachelines={shared}",
        if shared { "B4" } else { "B3" },
        bytes / 4096,
        ops as f64 / seconds
    );
}
fn main() {
    let mut args = std::env::args().skip(1);
    let case = args.next().unwrap_or_else(|| "all".into());
    let n = args.next().map(|v| v.parse::<usize>().unwrap());
    println!(
        "host={} os={} host_page_bytes={} case={case}",
        std::env::consts::ARCH,
        std::env::consts::OS,
        trames_memory::host_mapping_granule()
    );
    if case == "all" || case == "b1" {
        b1();
    }
    if case == "all" || case == "b2" {
        b2(n.unwrap_or(10_000_000));
    }
    if case == "all" || case == "b3" || case == "raw-b3" {
        for w in [1, 4] {
            parallel_case(w, n.unwrap_or(2_000_000), false, case == "raw-b3");
        }
    }
    if case == "all" || case == "b4" || case == "raw-b4" {
        for w in [2, 4] {
            parallel_case(w, n.unwrap_or(1_000_000), true, case == "raw-b4");
        }
    }
    if case == "all" || case == "b5" {
        trames_memory::benchmark::signal_costs();
    }
}
