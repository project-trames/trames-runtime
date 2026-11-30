// SPDX-License-Identifier: GPL-3.0-or-later
//! Manual matched merge-kernel measurements; actual driver paths have separate
//! native tests. The same source builds against the pre-phase implementation.
use super::*;
use std::{hint::black_box, time::Instant};
#[test]
#[ignore = "manual four-cycle kernel benchmark; run without other builders/tests"]
fn coherent_merge_costs() {
    for len in [4096, 1024 * 1024] {
        for case in [
            "upload_clean",
            "upload_sparse",
            "upload_dense",
            "download_clean",
            "download_sparse",
            "download_dense",
        ] {
            let rounds = 32 * 1024 * 1024 / len;
            let mut guest = vec![0u8; len];
            let mut baseline = guest.clone();
            let mut output = guest.clone();
            let mut allocation = vec![0u64; len / 8];
            let native = unsafe {
                std::slice::from_raw_parts_mut(allocation.as_mut_ptr().cast::<u8>(), len)
            };
            let mut changed = 0usize;
            let began = Instant::now();
            for _ in 0..rounds {
                match case {
                    "upload_sparse" => {
                        for at in (0..len).step_by(64) {
                            guest[at] ^= 0x55;
                        }
                    }
                    "upload_dense" => {
                        for byte in &mut guest {
                            *byte ^= 0x55;
                        }
                    }
                    "download_sparse" => {
                        for at in (0..len).step_by(64) {
                            native[at] ^= 0xaa;
                        }
                    }
                    "download_dense" => {
                        for byte in &mut *native {
                            *byte ^= 0xaa;
                        }
                    }
                    _ => {}
                }
                for at in (0..len).step_by(4096) {
                    if case.starts_with("upload") {
                        changed += unsafe {
                            upload(
                                black_box(&guest[at..at + 4096]),
                                black_box(&mut baseline[at..at + 4096]),
                                black_box(native.as_mut_ptr().add(at)),
                            )
                        };
                    } else {
                        changed += download_changes(
                            black_box(&mut guest[at..at + 4096]),
                            black_box(&mut baseline[at..at + 4096]),
                            black_box(unsafe { native.as_ptr().add(at) }),
                            |offset, bytes| {
                                output[at + offset..at + offset + bytes.len()]
                                    .copy_from_slice(black_box(bytes));
                                Ok(())
                            },
                        )
                        .unwrap();
                    }
                }
            }
            let nanos = began.elapsed().as_nanos();
            let expected = if case.ends_with("clean") {
                0
            } else if case.ends_with("sparse") {
                rounds * len / 64
            } else {
                rounds * len
            };
            assert_eq!(changed, expected);
            assert_eq!(guest, baseline);
            assert_eq!(guest, native);
            if case.starts_with("download") {
                assert_eq!(output, native);
            }
            black_box(&output);
            println!("{{\"case\":\"{case}\",\"working_bytes\":{len},\"rounds\":{rounds},\"changed\":{changed},\"nanos\":{nanos},\"ns_per_page\":{}}}",nanos as f64/(rounds*len/4096) as f64);
        }
    }
}

// Real software CPU transport and the exact staged upload fragment. Native bytes
// are a disjoint owned stand-in allocation; this is not a GPU/queue benchmark.
#[test]
#[ignore = "manual fixed 4MiB staged upload with serial and shared CPU providers"]
fn coherent_staged_shared_costs() {
    use std::sync::{Arc, Barrier};
    use trames_memory::{Memory, Permissions};
    const BASE: u64 = 0x10000;
    const STACK: u64 = 0x800000;
    const LEN: usize = 4 * 1024 * 1024;
    const ROUNDS: u64 = 16;
    fn run(m: &mut impl CpuMemory, worker: usize, barrier: Option<&Barrier>) -> u128 {
        let mut baseline = vec![0x3cu8; LEN];
        let mut native = vec![0x3c3c3c3c3c3c3c3cu64; LEN / 8];
        // Prime materialization/translations before synchronizing workers.
        m.read(BASE, &mut baseline).unwrap();
        if let Some(barrier) = barrier {
            barrier.wait();
        }
        let began = Instant::now();
        let mut changed = 0;
        for round in 0..ROUNDS {
            // Unrelated CPU writes invalidate the old serial global token;
            // shared Views already decline that token. No producer-byte edit.
            m.write_array(STACK + worker as u64 * 4096, round.to_le_bytes())
                .unwrap();
            for at in (0..LEN).step_by(4096) {
                changed += synchronize_chunk(
                    m,
                    BASE + at as u64,
                    black_box(&mut baseline[at..at + 4096]),
                    black_box(native.as_mut_ptr().cast::<u8>().wrapping_add(at)),
                    true,
                    true,
                )
                .unwrap()
                .0;
            }
        }
        let nanos = began.elapsed().as_nanos();
        assert_eq!(changed, 0);
        assert!(baseline.iter().all(|&byte| byte == 0x3c));
        assert!(native.iter().all(|&word| word == 0x3c3c3c3c3c3c3c3c));
        nanos
    }
    for workers in [0usize, 1, 4] {
        let mut m = Memory::default();
        m.map(BASE, LEN as u64, Permissions::RW).unwrap();
        m.map(STACK, 4 * 4096, Permissions::RW).unwrap();
        m.write(BASE, &vec![0x3c; LEN]).unwrap();
        let samples = if workers == 0 {
            vec![run(&mut m, 0, None)]
        } else {
            let views: Vec<_> = (0..workers)
                .map(|_| m.parallel_view(&mut Default::default()).unwrap())
                .collect();
            let barrier = Arc::new(Barrier::new(workers));
            let threads: Vec<_> = views
                .into_iter()
                .enumerate()
                .map(|(worker, mut view)| {
                    let barrier = barrier.clone();
                    std::thread::spawn(move || run(&mut view, worker, Some(&barrier)))
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect()
        };
        let nanos = *samples.iter().max().unwrap();
        let count = workers.max(1);
        println!("STAGED_METRICS {{\"provider\":\"{}\",\"workers\":{count},\"working_bytes\":{LEN},\"rounds\":{ROUNDS},\"bytes_processed\":{},\"elapsed_ns\":{nanos},\"worker_ns\":{samples:?},\"changed\":0}}", if workers == 0 { "serial" } else { "guarded" },count * LEN * ROUNDS as usize);
    }
}
