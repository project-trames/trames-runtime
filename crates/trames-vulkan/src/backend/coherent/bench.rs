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
