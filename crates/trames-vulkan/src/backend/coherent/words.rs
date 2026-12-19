// SPDX-License-Identifier: GPL-3.0-or-later
//! Same byte ownership merge as the original shadow path. Aligned foreign
//! words use volatile accesses; unchanged words perform no byte walk.
use super::*;
#[inline]
fn word(bytes: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(bytes[at..at + 8].try_into().unwrap())
}
#[inline]
fn byte_mask(difference: u64) -> u8 {
    let mut bits = 0;
    for (i, byte) in difference.to_ne_bytes().into_iter().enumerate() {
        bits |= u8::from(byte != 0) << i;
    }
    bits
}
// Native storage is retained, in bounds and disjoint from the owned staging
// buffers. CPU-owned bytes may race GPU writes under the original Vulkan model.
pub(super) unsafe fn upload(guest: &[u8], baseline: &mut [u8], native: *mut u8) -> usize {
    let len = guest.len().min(baseline.len());
    // Upload sees the original bounded owned staging buffer, not unleased
    // guest bytes. Byte equality proves that no CPU input changed, regardless
    // of unrelated global revisions or another page's writers. Keep short
    // fragments on the existing word path and never use this for download.
    if len >= 128 && guest[..len] == baseline[..len] {
        return 0;
    }
    let (mut at, mut changed) = (0, 0);
    while at < len {
        if len - at >= 8 && (unsafe { native.add(at) } as usize).is_multiple_of(8) {
            let g = word(guest, at);
            let b = word(baseline, at);
            let difference = g ^ b;
            if difference == 0 {
                at += 8;
                continue;
            }
            let mask = byte_mask(difference);
            if mask == u8::MAX {
                unsafe {
                    native.add(at).cast::<u64>().write_volatile(g);
                }
                baseline[at..at + 8].copy_from_slice(&guest[at..at + 8]);
                changed += 8;
            } else {
                for i in 0..8 {
                    if mask & (1 << i) != 0 {
                        unsafe {
                            native.add(at + i).write_volatile(guest[at + i]);
                        }
                        baseline[at + i] = guest[at + i];
                        changed += 1;
                    }
                }
            }
            at += 8;
        } else {
            if guest[at] != baseline[at] {
                unsafe {
                    native.add(at).write_volatile(guest[at]);
                }
                baseline[at] = guest[at];
                changed += 1;
            }
            at += 1;
        }
    }
    changed
}
fn commit(
    guest: &[u8],
    baseline: &mut [u8],
    begin: usize,
    end: usize,
    write: &mut impl FnMut(usize, &[u8]) -> std::result::Result<(), MemoryError>,
) -> Result<()> {
    write(begin, &guest[begin..end])?;
    baseline[begin..end].copy_from_slice(&guest[begin..end]);
    Ok(())
}
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn stream_load_wc(src: *const u8, dst: &mut [u8]) {
    use std::arch::x86_64::{__m128i, _mm_storeu_si128, _mm_stream_load_si128};
    let len = dst.len();
    let mut at = 0usize;
    let misalign = (src as usize) & 15;
    let head = if misalign == 0 {
        0
    } else {
        (16 - misalign).min(len)
    };
    while at < head {
        dst[at] = unsafe { src.add(at).read_volatile() };
        at += 1;
    }
    while at + 16 <= len {
        // SAFETY: src.add(at) is 16-byte aligned within the retained native mapping.
        // MOVNTDQA bursts full 64-byte fill-buffer lines from uncached WC VRAM
        // without hurting normal Write-Back (HOST_CACHED) memory bandwidth.
        let v = unsafe { _mm_stream_load_si128(src.add(at).cast::<__m128i>()) };
        unsafe { _mm_storeu_si128(dst.as_mut_ptr().add(at).cast::<__m128i>(), v) };
        at += 16;
    }
    while at < len {
        dst[at] = unsafe { src.add(at).read_volatile() };
        at += 1;
    }
}
/// Copy `dst.len()` bytes from a retained native Vulkan mapping into owned RAM.
/// Uses SSE4.1 `MOVNTDQA` on x86_64 so uncached WC PCIe VRAM reads run at GB/s
/// instead of ~15 MB/s scalar transactions.
pub(in crate::backend) unsafe fn read_native_chunk(src: *const u8, dst: &mut [u8]) {
    let len = dst.len();
    if len == 0 {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if len >= 16 && std::arch::is_x86_feature_detected!("sse4.1") {
        // SAFETY: caller guarantees `src[..len]` is valid retained driver memory.
        unsafe { stream_load_wc(src, dst) };
        return;
    }
    let mut at = 0usize;
    let misalign = (src as usize) & 7;
    let head = if misalign == 0 {
        0
    } else {
        (8 - misalign).min(len)
    };
    while at < head {
        dst[at] = unsafe { src.add(at).read_volatile() };
        at += 1;
    }
    while at + 8 <= len {
        let v = unsafe { src.add(at).cast::<u64>().read_volatile() };
        dst[at..at + 8].copy_from_slice(&v.to_ne_bytes());
        at += 8;
    }
    while at < len {
        dst[at] = unsafe { src.add(at).read_volatile() };
        at += 1;
    }
}
pub(super) fn download_changes(
    guest: &mut [u8],
    baseline: &mut [u8],
    native: *const u8,
    mut write: impl FnMut(usize, &[u8]) -> std::result::Result<(), MemoryError>,
) -> Result<usize> {
    let len = guest.len().min(baseline.len());
    let mut snap_buf = [0u8; trames_memory::PAGE_SIZE as usize];
    let mut changed = 0usize;
    let mut chunk_start = 0usize;
    while chunk_start < len {
        let chunk_len = (len - chunk_start).min(snap_buf.len());
        let snap = &mut snap_buf[..chunk_len];
        // SAFETY: native[chunk_start..chunk_start + chunk_len] is within the
        // retained foreign mapping and disjoint from the stack snapshot buffer.
        unsafe { read_native_chunk(native.add(chunk_start), snap) };
        let g_slice = &mut guest[chunk_start..chunk_start + chunk_len];
        let b_slice = &mut baseline[chunk_start..chunk_start + chunk_len];
        // Fast path: if GPU wrote nothing in this chunk, every native byte still
        // matches baseline, so neither CPU-owned nor GPU-owned bytes change.
        if snap == b_slice {
            chunk_start += chunk_len;
            continue;
        }
        let (mut at, mut run) = (0usize, None);
        while at < chunk_len {
            let wide = chunk_len - at >= 8;
            let n = if wide { 8 } else { 1 };
            let mask = if wide && word(g_slice, at) == word(b_slice, at) {
                let value = word(snap, at);
                let difference = word(b_slice, at) ^ value;
                if difference == 0 {
                    0
                } else {
                    g_slice[at..at + 8].copy_from_slice(&snap[at..at + 8]);
                    byte_mask(difference)
                }
            } else {
                let mut mask = 0;
                for i in 0..n {
                    if g_slice[at + i] == b_slice[at + i] && snap[at + i] != b_slice[at + i] {
                        g_slice[at + i] = snap[at + i];
                        mask |= 1 << i;
                    }
                }
                mask
            };
            if mask == 0 {
                if let Some(begin) = run.take() {
                    commit(g_slice, b_slice, begin, at, &mut |off, bytes| {
                        write(chunk_start + off, bytes)
                    })?;
                }
            } else if mask == u8::MAX {
                changed += 8;
                run.get_or_insert(at);
            } else {
                changed += mask.count_ones() as usize;
                for i in 0..n {
                    if mask & (1 << i) != 0 {
                        run.get_or_insert(at + i);
                    } else if let Some(begin) = run.take() {
                        commit(g_slice, b_slice, begin, at + i, &mut |off, bytes| {
                            write(chunk_start + off, bytes)
                        })?;
                    }
                }
            }
            at += n;
        }
        if let Some(begin) = run {
            commit(g_slice, b_slice, begin, chunk_len, &mut |off, bytes| {
                write(chunk_start + off, bytes)
            })?;
        }
        chunk_start += chunk_len;
    }
    Ok(changed)
}
pub(super) unsafe fn download(guest: &mut [u8], baseline: &mut [u8], native: *const u8) -> usize {
    download_changes(guest, baseline, native, |_, _| Ok(())).expect("infallible borrowed write")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unchanged_page_upload_preserves_gpu_bytes_and_changed_endpoints_merge() {
        for offset in [0usize, 1, 7] {
            for len in [127usize, 128, 129, 4096] {
                let mut guest: Vec<u8> = (0..len).map(|at| at as u8).collect();
                let mut baseline = guest.clone();
                let mut native = vec![0xe7u8; len + 16];
                let untouched = native.clone();
                assert_eq!(
                    unsafe { upload(&guest, &mut baseline, native.as_mut_ptr().add(offset)) },
                    0
                );
                assert_eq!(
                    native, untouched,
                    "GPU-owned bytes must not be restored from unchanged CPU input"
                );
                guest[0] ^= 0x55;
                guest[len - 1] ^= 0xaa;
                let mut expected_native = native.clone();
                let mut expected_base = baseline.clone();
                let expected = unsafe {
                    super::super::upload_bytes(
                        &guest,
                        &mut expected_base,
                        expected_native.as_mut_ptr().add(offset),
                    )
                };
                let actual =
                    unsafe { upload(&guest, &mut baseline, native.as_mut_ptr().add(offset)) };
                assert_eq!(
                    (actual, baseline, native),
                    (expected, expected_base, expected_native)
                );
            }
        }
    }
    #[test]
    fn word_merges_match_original_byte_ownership_for_heads_tails_and_failure_retry() {
        let mut seed = 0x1234_5678_90abu64;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        };
        for offset in 0..8 {
            for len in 0..130 {
                for failure in [None, Some(1), Some(2)] {
                    let baseline: Vec<_> = (0..len).map(|_| random()).collect();
                    let mut guest = baseline.clone();
                    let mut native = vec![0xa5; len + 16];
                    native[offset..offset + len].copy_from_slice(&baseline);
                    for i in 0..len {
                        if random() & 3 == 0 {
                            guest[i] ^= 0x5a;
                        }
                        if random() & 3 == 0 {
                            native[offset + i] ^= 0xa7;
                        }
                    }
                    let (mut reference_native, mut reference_baseline) =
                        (native.clone(), baseline.clone());
                    let (mut actual_native, mut actual_baseline) =
                        (native.clone(), baseline.clone());
                    let expected = unsafe {
                        super::super::upload_bytes(
                            &guest,
                            &mut reference_baseline,
                            reference_native.as_mut_ptr().add(offset),
                        )
                    };
                    let actual = unsafe {
                        upload(
                            &guest,
                            &mut actual_baseline,
                            actual_native.as_mut_ptr().add(offset),
                        )
                    };
                    assert_eq!(
                        (actual, actual_native, actual_baseline),
                        (expected, reference_native, reference_baseline)
                    );
                    let (mut expected_guest, mut expected_base) = (guest.clone(), baseline.clone());
                    let (mut actual_guest, mut actual_base) = (guest.clone(), baseline.clone());
                    let mut expected_runs = Vec::new();
                    let mut actual_runs = Vec::new();
                    let mut expected_calls = 0;
                    let mut actual_calls = 0;
                    let reference = super::super::download_changes_bytes(
                        &mut expected_guest,
                        &mut expected_base,
                        unsafe { native.as_ptr().add(offset) },
                        |at, bytes| {
                            expected_calls += 1;
                            if failure == Some(expected_calls) {
                                return Err(MemoryError::InvalidRange);
                            }
                            expected_runs.push((at, bytes.to_vec()));
                            Ok(())
                        },
                    );
                    let actual = download_changes(
                        &mut actual_guest,
                        &mut actual_base,
                        unsafe { native.as_ptr().add(offset) },
                        |at, bytes| {
                            actual_calls += 1;
                            if failure == Some(actual_calls) {
                                return Err(MemoryError::InvalidRange);
                            }
                            actual_runs.push((at, bytes.to_vec()));
                            Ok(())
                        },
                    );
                    assert_eq!(actual.is_ok(), reference.is_ok());
                    if let (Ok(a), Ok(b)) = (actual, reference) {
                        assert_eq!(a, b);
                    }
                    assert_eq!(
                        actual_base, expected_base,
                        "baseline offset={offset} len={len} failure={failure:?}"
                    );
                    assert_eq!(actual_runs, expected_runs);
                    // A failed stream may leave fewer *staged* bytes read; only committed
                    // baseline/runs matter. Retry begins from the original live guest.
                    if failure.is_some() {
                        actual_guest = guest.clone();
                        expected_guest = guest.clone();
                        let a = download_changes(
                            &mut actual_guest,
                            &mut actual_base,
                            unsafe { native.as_ptr().add(offset) },
                            |_, _| Ok(()),
                        )
                        .unwrap();
                        let b = super::super::download_changes_bytes(
                            &mut expected_guest,
                            &mut expected_base,
                            unsafe { native.as_ptr().add(offset) },
                            |_, _| Ok(()),
                        )
                        .unwrap();
                        assert_eq!(
                            (a, actual_guest, actual_base),
                            (b, expected_guest, expected_base)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn read_native_chunk_preserves_unaligned_spans_and_all_lengths() {
        let src: Vec<u8> = (0..4128)
            .map(|i| (i as u8).wrapping_mul(37).wrapping_add(11))
            .collect();
        for offset in 0..17usize {
            for len in [0usize, 1, 7, 8, 15, 16, 17, 31, 32, 63, 64, 129, 4096] {
                let mut dst = vec![0xaa; len];
                unsafe { read_native_chunk(src.as_ptr().add(offset), &mut dst) };
                assert_eq!(dst, &src[offset..offset + len], "offset={offset} len={len}");
            }
        }
    }
}
