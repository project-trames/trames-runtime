// SPDX-License-Identifier: GPL-3.0-or-later
//! Inline NVIDIA 610.88 records used by the WSL CUDA driver. Recognize the
//! observed layouts on both sides of a pin. All CPU pointers remain in the
//! outer KMT ABI. The queue allocation is a capability, never a raw handle.

#[cfg(any(windows, test))]
#[path = "dxg_nvidia_management.rs"]
pub(crate) mod management;

fn word(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}
fn wide(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}
fn header(data: &[u8], version: u32) -> bool {
    data.len() >= 16
        && word(data, 0) == 0x4e564441
        && word(data, 4) == version
        && word(data, 8) as usize == data.len()
        && word(data, 12) == 0x4e562a2a
}

#[cfg(any(windows, test))]
pub(super) fn escape(data: &mut [u8], context: bool) -> bool {
    if !header(data, 0x10002) || data.len() < 48 {
        return false;
    }
    // The common header has an uninitialized DWORD even for the same
    // request. Only the inline body and command selector are significant.
    data[32..36].fill(0);
    if data[20..48].iter().any(|v| *v != 0) {
        return false;
    }
    let zero = |at| data[at..].iter().all(|v| *v == 0);
    match (word(data, 16), data.len(), context) {
        // Adapter VA limits.
        (0x01000113, 69, false) => zero(48),
        // GR_GET_GLOBAL_SM_ORDER with an inline 9,240-byte response.
        (0x0500002b, 9308, false) => {
            word(data, 48) == 0
                && word(data, 52) == 0xff030000
                && word(data, 56) == 0x2080121b
                && word(data, 60) == 9240
                && zero(64)
        }
        (0x0500002b, 69, false) => {
            word(data, 48) == 0xff028010
                && word(data, 52) == 0xff020010
                && word(data, 56) == 0x801909
                && word(data, 60) == 1
                && word(data, 64) == 0
                && data[68] <= 1
        }
        (0x0200001e, 56, true) => word(data, 48) == 0x32 && word(data, 52) == 5,
        (0x01000140, 54, true) => word(data, 48) == 1 && zero(52),
        _ => false,
    }
}

/// CreateResource with the driver's optional AllowNotZeroed hint. The
/// application may require zeroing for selected allocations in one context.
pub fn allocation_flags(flags: u32) -> bool {
    matches!(flags, 1 | 0x40001)
}

/// The packed 1.4 buffer descriptor repeats its byte length at offsets
/// 206 and 278. Validate the entire input before sizing a sysmem pin.
/// The physical allocation and all output fields are supplied by KMT.
pub fn allocation_size(data: &[u8], sysmem: bool) -> Option<u64> {
    if data.len() != 586 || !header(data, 0x10004) {
        return None;
    }
    let size = wide(data, 206);
    let first = wide(data, 154);
    let last = wide(data, 162);
    let alignment = wide(data, 262);
    if size == 0
        || !size.is_multiple_of(4096)
        || size != wide(data, 278)
        || first != 0
            && (sysmem || !first.is_multiple_of(65536) || first.checked_add(size - 1) != Some(last))
        || first == 0 && last != 0
        || alignment != wide(data, 286)
        || !matches!(alignment, 0 | 0x400000000)
    {
        return None;
    }
    let domain = word(data, 112);
    let mode = word(data, 32);
    let attr = word(data, 20);
    let kind = word(data, 16);
    if sysmem {
        if kind != 0x1000000
            || domain != 0x400000
            || !matches!((attr, mode), (0x40000, 0 | 0x10000) | (0x40100, 0x20000))
        {
            return None;
        }
    } else if kind != 0x800
        || attr != 0x40000
        || !matches!(domain, 0x10000 | 0x30000)
        || !matches!(mode, 0 | 0x800000)
    {
        return None;
    }
    // Build the pointer-free input from its defined fields. Padding,
    // output-only slots, alternate backing forms and extensions stay zero.
    let mut shape = [0u8; 586];
    shape[..16].copy_from_slice(&data[..16]);
    for (at, v) in [
        (16, kind),
        (20, attr),
        (32, mode),
        (40, 0x42),
        (108, 0x10000),
        (112, domain),
        (116, domain),
        (120, if sysmem { 0x400000 } else { 0x10000 }),
        (144, 0x10000),
        (184, 0x20000),
        (192, 0x200),
        (204, 0x20),
        (236, 0x10000),
        (272, 0x20),
        (304, 0x10000),
        (308, 0x10000),
        (312, 0x10000),
        (460, 0x20),
    ] {
        shape[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    for (at, v) in [
        (154, first),
        (162, last),
        (206, size),
        (262, alignment),
        (278, size),
        (286, alignment),
    ] {
        shape[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }
    (data == shape).then_some(size)
}

/// A GPFIFO queue embeds one allocation handle and its GPU VA.
pub fn queue_ring(data: &[u8]) -> Option<(u32, u64, u32)> {
    if data.len() != 180
        || !header(data, 0x10000)
        || word(data, 16) != 0xa00
        || word(data, 20) != 0
        || word(data, 32) != 0x2000
        || word(data, 36) == 0
        || data[40..].iter().any(|v| *v != 0)
    {
        return None;
    }
    Some((word(data, 36), wide(data, 24), word(data, 32)))
}

#[cfg(any(windows, test))]
pub(super) fn submission(data: &mut [u8], fence: u64) -> bool {
    // The caller allocates 536 bytes but declares exactly 280 in the
    // packet. Never pass the unused stack tail, including CPU addresses.
    // The inline slot wraps every 1024 submissions. Only this field wraps.
    // SubmitCommandToHwQueue still receives the entire progress fence.
    let slot = fence & 0x3ff;
    if data.len() != 536 || wide(data, 120) != slot {
        return false;
    }
    let mut record = [0u8; 280];
    for (at, v) in [
        (0, 0x4e564441u32),
        (4, 0x10000),
        (12, 280),
        (16, 0x20),
        (20, 1),
        (272, 16),
    ] {
        record[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    record[120..128].copy_from_slice(&slot.to_le_bytes());
    if record != data[..280] {
        return false;
    }
    data[280..].fill(0);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    fn inline(length: u32, version: u32, fields: &[(usize, u32)]) -> Vec<u8> {
        let mut bytes = vec![0; length as usize];
        for &(offset, value) in [(0, 0x4e564441), (4, version), (8, length), (12, 0x4e562a2a)]
            .iter()
            .chain(fields)
        {
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn escape_distinguishes_device_context_and_inline_outputs() {
        let mut va = inline(69, 0x10002, &[(16, 0x01000113), (32, u32::MAX)]);
        assert!(!escape(&mut va, true));
        assert!(escape(&mut va, false));
        assert_eq!(word(&va, 32), 0);
        va[68] = 1;
        assert!(!escape(&mut va, false));
        let mut limits = inline(56, 0x10002, &[(16, 0x0200001e), (48, 0x32), (52, 5)]);
        assert!(escape(&mut limits, true));
        assert!(!escape(&mut limits, false));
        let mut order = inline(
            9308,
            0x10002,
            &[
                (16, 0x0500002b),
                (52, 0xff030000),
                (56, 0x2080121b),
                (60, 9240),
            ],
        );
        assert!(escape(&mut order, false));
        order[60] ^= 4;
        assert!(!escape(&mut order, false));
        assert!(!escape(&mut [], false));
    }
    #[test]
    fn packed_allocation_requires_matching_byte_extents_and_cpu_backing() {
        assert!(allocation_flags(1));
        assert!(allocation_flags(0x40001));
        for flags in [0, 3, 0x21, 0x40000, 0x40021, 0x80001] {
            assert!(!allocation_flags(flags));
        }
        let mut info = inline(
            586,
            0x10004,
            &[
                (16, 0x1000000),
                (20, 0x40100),
                (32, 0x20000),
                (40, 0x42),
                (108, 0x10000),
                (112, 0x400000),
                (116, 0x400000),
                (120, 0x400000),
                (144, 0x10000),
                (184, 0x20000),
                (192, 0x200),
                (204, 0x20),
                (208, 0x20),
                (236, 0x10000),
                (272, 0x20),
                (280, 0x20),
                (304, 0x10000),
                (308, 0x10000),
                (312, 0x10000),
                (460, 0x20),
            ],
        );
        assert_eq!(allocation_size(&info, true), Some(2 * 1024 * 1024));
        assert_eq!(allocation_size(&info, false), None);
        for i in [4, 8, 16, 32, 57, 200, 206, 208, 280, 521, 585] {
            info[i] ^= 1;
            assert_eq!(allocation_size(&info, true), None, "offset {i}");
            info[i] ^= 1;
        }
        assert_eq!(allocation_size(&info[..585], true), None);
    }
    #[test]
    fn ring_kick_carries_only_the_declared_record_and_wrapping_slot() {
        let mut ring = inline(
            180,
            0x10000,
            &[
                (16, 0xa00),
                (24, 0x600000),
                (28, 2),
                (32, 0x2000),
                (36, 0x41),
            ],
        );
        assert_eq!(queue_ring(&ring), Some((0x41, 0x200600000, 8192)));
        ring[47] = 1;
        assert!(queue_ring(&ring).is_none());
        let mut bytes = [0u8; 536];
        for (at, value) in [
            (0, 0x4e564441u32),
            (4, 0x10000),
            (12, 280),
            (16, 32),
            (20, 1),
            (120, 17),
            (272, 16),
        ] {
            bytes[at..at + 4].copy_from_slice(&value.to_le_bytes())
        }
        bytes[280..].fill(0xab);
        assert!(!submission(&mut bytes, 18));
        assert!(submission(&mut bytes, 17));
        assert_eq!(bytes[280..], [0u8; 256]);
        for fence in [0x3ffu64, 0x400, 0x401, 0x3800, u64::MAX] {
            bytes[120..128].copy_from_slice(&(fence & 1023).to_le_bytes());
            assert!(submission(&mut bytes, fence));
            assert!(!submission(&mut bytes, fence.wrapping_add(1)));
            bytes[121] |= 4;
            assert!(!submission(&mut bytes, fence));
        }
        bytes[120..128].copy_from_slice(&17u64.to_le_bytes());
        bytes[279] = 1;
        assert!(!submission(&mut bytes, 17));
    }
}
