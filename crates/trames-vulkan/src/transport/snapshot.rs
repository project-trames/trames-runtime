// SPDX-License-Identifier: GPL-3.0-or-later
use super::{append, word, Vec};
use crate::Buffers;
use trames_memory::MemoryError;

/// Snapshot arrays before following any nested pointer. In particular the
/// submission header cannot be changed between validation and marshalling.
pub(super) struct Snapshot<'a> {
    pub(super) data: Vec<u8>,
    pub(super) limit: usize,
    pub(super) memory: &'a dyn Buffers,
}
#[derive(Clone, Copy)]
pub(super) struct Mapping {
    pub address: u64,
    pub offset: u64,
    pub len: u64,
}
impl Snapshot<'_> {
    pub(super) fn uses_mappings(op: u64) -> bool {
        // Both the original poll ABI (118/119) and subscribed waits (201/202)
        // merge native writes with unsent application bytes. Even a download
        // needs the CPU image, or it could overwrite newer CPU writes.
        matches!(op,17..=20|33|51|52|56|118..=120|201|202|216|222|223|250|259..=261|271)
    }
    /// Plans contain allocation-relative ranges, never pointers. For
    /// vkCopyMemoryToImage the source is a region in the frozen command.
    pub(super) fn planned(
        &mut self,
        op: u64,
        args: &[u64; 16],
        plan: &[u8],
        lookup: impl Fn(u64) -> Option<Mapping>,
    ) -> Result<(), MemoryError> {
        use MemoryError::InvalidRange as Bad;
        if !plan.len().is_multiple_of(32) {
            return Err(Bad);
        }
        if plan.is_empty() {
            return Ok(());
        }
        // Build in wire order. Keep the frozen command graph intact even
        // if a plan is invalid or a staging read faults.
        let total = plan
            .chunks_exact(32)
            .try_fold(self.data.len(), |n, item| {
                let len = usize::try_from(word(item, 24)?).ok()?;
                if len == 0 {
                    Some(n)
                } else {
                    n.checked_add(16)?.checked_add(len)
                }
            })
            .filter(|&n| n <= self.limit)
            .ok_or(Bad)?;
        let mut staged = Snapshot {
            data: Vec::new(),
            limit: self.limit,
            memory: self.memory,
        };
        staged.data.try_reserve_exact(total).map_err(|_| Bad)?;
        for item in plan.chunks_exact(32) {
            let id = word(item, 0).ok_or(Bad)?;
            let region = word(item, 8).ok_or(Bad)?;
            let start = word(item, 16).ok_or(Bad)?;
            let len = word(item, 24).ok_or(Bad)?;
            let (base, offset) = if id == 0 {
                if op != 259 || region >= args[6] {
                    return Err(Bad);
                }
                let index = region
                    .checked_mul(104)
                    .and_then(|n| n.checked_add(16))
                    .ok_or(Bad)?;
                let addr = word(&self.data, usize::try_from(index).map_err(|_| Bad)?).ok_or(Bad)?;
                (addr, start)
            } else {
                let map = lookup(id).ok_or(Bad)?;
                let at = start.checked_sub(map.offset).ok_or(Bad)?;
                if region != 0 || at.checked_add(len).is_none_or(|end| end > map.len) {
                    return Err(Bad);
                }
                (map.address, at)
            };
            let addr = base.checked_add(offset).ok_or(Bad)?;
            addr.checked_add(len).ok_or(Bad)?;
            staged.array(addr, len, 1)?;
        }
        // Image overlays records in order. An alias into an argument array
        // must not change the command graph between query and dispatch.
        staged.data.extend_from_slice(&self.data);
        self.data = staged.data;
        Ok(())
    }
    pub(super) fn mapped_range(
        &mut self,
        map: Mapping,
        op: u64,
        a: &[u64; 16],
    ) -> Result<(), MemoryError> {
        if !matches!(op, 19 | 20) {
            return self.array(map.address, map.len, 1);
        }
        // Flush/invalidate use allocation offsets, not offsets into the view.
        // Let the original backend reject invalid ranges without touching them.
        let Some(start) = a[2].checked_sub(map.offset) else {
            return Ok(());
        };
        let Some(left) = map.len.checked_sub(start) else {
            return Ok(());
        };
        let len = if a[3] == u64::MAX { left } else { a[3] };
        if len > left {
            return Ok(());
        }
        self.array(
            map.address
                .checked_add(start)
                .ok_or(MemoryError::InvalidRange)?,
            len,
            1,
        )
    }

    pub(super) fn array(&mut self, addr: u64, count: u64, stride: u64) -> Result<(), MemoryError> {
        if count == 0 {
            return Ok(());
        }
        let len = count.checked_mul(stride).ok_or(MemoryError::InvalidRange)?;
        let bytes = append(
            &mut self.data,
            self.limit,
            addr,
            usize::try_from(len).map_err(|_| MemoryError::InvalidRange)?,
        )
        .ok_or(MemoryError::InvalidRange)?;
        self.memory.read(addr, bytes)
    }
    fn name(&mut self, address: u64) -> Result<(), MemoryError> {
        let start = address & 0x00ff_ffff_ffff_ffff;
        let mut n = 0;
        while n < 256 {
            let at = start.checked_add(n).ok_or(MemoryError::InvalidRange)?;
            let len = (256 - n).min(trames_memory::PAGE_SIZE - at % trames_memory::PAGE_SIZE);
            self.array(at, len, 1)?;
            if self.data[self.data.len() - len as usize..].contains(&0) {
                break;
            }
            n += len;
        }
        Ok(())
    }
    // The header and each set of child records are copied exactly once.
    // Offsets into data remain valid even when appending a child reallocates it.
    fn rows<const N: usize>(
        &mut self,
        at: u64,
        count: u64,
        mut f: impl FnMut(&mut Self, [u64; N]) -> Result<(), MemoryError>,
    ) -> Result<(), MemoryError> {
        let base = self.data.len() + 16;
        self.array(at, count, 8 * N as u64)?;
        for i in 0..count as usize {
            let mut row = [0; N];
            for (k, v) in row.iter_mut().enumerate() {
                *v = word(&self.data, base + 8 * (i * N + k)).ok_or(MemoryError::InvalidRange)?;
            }
            f(self, row)?;
        }
        Ok(())
    }
    fn optional(&mut self, at: u64, count: u64, stride: u64) -> Result<(), MemoryError> {
        if at != 0 {
            self.array(at, count, stride)?;
        }
        Ok(())
    }
    pub(super) fn capture(&mut self, op: u64, a: &[u64; 16]) -> Result<(), MemoryError> {
        match op {
            6 if a[2] != 0 => self.array(a[1], 1, 4)?,
            8 => self.rows::<3>(a[9], a[10], |s, q| s.array(q[2], q[1], 4))?,
            11 if a[4] == 1 => self.array(a[5], a[6], 4)?,
            21 => self.array(a[1], a[2], 1)?,
            23 | 212 if a[5] == 0 => self.array(a[1], a[2], 32)?,
            23 | 212 => self.rows::<6>(a[1], a[2], |s, b| s.optional(b[5], b[2], 8))?,
            25 => {
                self.array(a[1], a[2], 8)?;
                self.array(a[3], a[4], 24)?;
            }
            27 => {
                self.name(a[3])?;
                self.array(a[5], a[6], 24)?;
                self.array(a[7], a[8], 1)?;
            }
            29 => self.array(a[1], a[2], 16)?,
            31 | 32 => {
                self.array(a[2], a[3], 8)?;
                if op == 31 && a[5] != 0 {
                    self.array(a[5], a[3], 4)?
                }
            }
            33 => self.array(a[6], a[4], 24)?,
            42 => {
                self.array(a[4], a[5], 8)?;
                self.array(a[7], a[8], 4)?
            }
            45 => self.array(a[4], a[5], 24)?,
            44 => {
                self.array(
                    a[6],
                    a[7],
                    match a[8] {
                        0 => 40,
                        6 => 48,
                        10 => 80,
                        12 => 96,
                        _ => return Err(MemoryError::InvalidRange),
                    },
                )?;
                self.array(a[10], a[11], 56)?;
            }
            47 | 213 => self.array(a[5], a[4], 1)?,
            250 => self.rows::<9>(a[1], a[2], |s, r| {
                if r[0] == 33 {
                    s.array(r[7], r[5], 24)?;
                }
                Ok(())
            })?,
            38 if a[3] != 0 => self.rows::<6>(a[3], 1, |s, h| {
                if a[2] & 2 != 0 && h[0] == 0 && a[4] != 0 {
                    s.rows::<6>(a[4], 1, |s, v| s.array(v[2], v[1], 4))?;
                }
                Ok(())
            })?,
            85 | 86 | 89 if a[3] != 0 => self.array(a[2], 1, 4)?,
            59 | 60 => self.image_formats(op, a)?,
            64 => self.optional(a[7], 5, 8)?,
            66 | 122 => self.render_pass(a)?,
            68 if a[7] != 0 || a[10] != 0 => self.array(a[7], a[8], 8)?,
            70 => self.graphics_pipeline(a)?,
            71 | 123 => {
                self.array(a[8], a[9], 16)?;
                self.array(a[10], a[11], 8)?;
            }
            74 | 94 => self.array(a[5], a[6], 104)?,
            75 => self.array(a[2], 6, 4)?,
            92 => self.array(a[8], 3, 4)?,
            95 => {
                self.array(a[4], a[3], 8)?;
                self.array(a[5], a[3], 8)?;
            }
            114 | 136 => {
                self.array(a[4], 1, if op == 114 { 16 } else { 8 })?;
                self.array(a[5], a[6], 40)?;
            }
            119 => {
                self.array(a[1], a[3], 8)?;
                self.array(a[2], a[3], 8)?;
            }
            125 => self.rows::<7>(a[5], a[4], |s, x| s.array(x[5], x[6], 4))?,
            130 if a[3] != 0 => self.array(a[2], 1, 8)?,
            131 => self.array(a[3], a[2], 8)?,
            132 => self.array(a[3], a[4], 4)?,
            134 | 215 => self.array(a[6], a[7], 136)?,
            135 => self.array(a[6], a[7], 160)?,
            141 => self.array(a[5], a[4], 1)?,
            146..=148 => {
                self.optional(a[4], a[3], 8)?;
                self.optional(a[5], a[3], 8)?;
                if op == 146 {
                    self.optional(a[6], a[3], 8)?;
                }
            }
            151 => {
                self.array(a[2], a[3], 48)?;
                self.array(a[4], a[5], 48)?;
            }
            217 => self.render_graph(a)?,
            227 => self.rows::<10>(a[2], 1, |s, h| {
                s.array(h[1], h[0], 8)?;
                s.array(h[5], h[4], 16)?;
                s.array(h[7], h[6], 56)?;
                s.array(h[9], h[8], 80)
            })?,
            230 => self.array(a[1], 11, 8)?,
            253 => self.rows::<11>(a[2], 1, |s, h| {
                s.array(h[8], h[7], 72)?;
                s.optional(h[9], 9, 8)?;
                s.optional(h[10], 9, 8)?;
                if a[5] != 0 {
                    s.array(a[4], 4, 8)?;
                }
                Ok(())
            })?,
            257 => self.array(a[1], 6, 8)?,
            258 => self.array(a[7], a[8], 4)?,
            259 | 260 => self.array(a[5], a[6], 104)?,
            261 => self.array(a[7], a[8], 136)?,
            262 => self.array(a[1], a[2], 64)?,
            266 => self.rows(a[2], 1, Self::dependency)?,
            267 => self.rows(a[3], 1, Self::dependency)?,
            269 => {
                self.array(a[2], a[4], 8)?;
                self.rows(a[3], a[4], Self::dependency)?;
            }
            91 => self.array(a[4], a[5], 8)?,
            112 => self.array(a[2], a[3], 1)?,
            219 => self.array(a[2], a[3], 8)?,
            50 | 201 => self.array(a[1], a[2], 8)?,
            52 => self.array(a[2], a[3], 8)?,
            56 => self.rows::<7>(a[2], a[3], |s, r| s.submit(&r))?,
            120 => self.rows::<9>(a[2], a[3], |s, r| {
                s.submit(&r)?;
                s.array(r[7], r[1], 8)?;
                s.array(r[8], r[6], 8)
            })?,
            271 => self.rows::<7>(a[2], a[3], |s, r| {
                s.array(r[1], r[2], 32)?;
                s.array(r[3], r[4], 16)?;
                s.array(r[5], r[6], 32)
            })?,
            202 => {
                self.array(a[1], a[3], 8)?;
                self.array(a[2], a[3], 8)?;
            }
            276 => {
                self.array(a[2], a[3], 136)?;
                self.array(a[4], a[5], 1)?;
            }
            277 => self.array(a[2], a[3], 8)?,
            _ => (),
        }
        Ok(())
    }
}

impl Snapshot<'_> {
    fn submit(&mut self, r: &[u64]) -> Result<(), MemoryError> {
        self.array(r[0], r[1], 8)?;
        self.array(r[2], r[1], 4)?;
        self.array(r[3], r[4], 8)?;
        self.array(r[5], r[6], 8)
    }
    fn dependency(&mut self, h: [u64; 7]) -> Result<(), MemoryError> {
        self.array(h[2], h[1], 32)?;
        self.array(h[4], h[3], 72)?;
        self.array(h[6], h[5], 112)
    }
    fn image_formats(&mut self, op: u64, a: &[u64; 16]) -> Result<(), MemoryError> {
        // The discriminator is part of the ICD ABI. Old calls pass a flat
        // format list. Newer calls can add stencil, external and queue data.
        match u64::MAX - a[8] {
            0 => self.rows::<3>(a[7], 1, |s, h| s.array(h[0], h[1], 4)),
            1 => self.rows::<8>(a[7], 1, |s, h| s.array(h[0], h[1], 4)),
            2 => self.rows::<10>(a[7], 1, |s, h| {
                s.array(h[0], h[1], 4)?;
                if op == 60 {
                    s.array(h[8], h[9], 4)?;
                }
                Ok(())
            }),
            _ => self.array(a[7], a[8], 4),
        }
    }
    fn render_graph(&mut self, a: &[u64; 16]) -> Result<(), MemoryError> {
        self.rows::<8>(a[1], 1, |s, h| {
            s.array(h[1], h[0], 88)?;
            s.rows::<14>(h[3], h[2], |s, r| {
                s.array(r[4], r[3], 32)?;
                s.optional(r[5], r[3], 32)?;
                s.array(r[7], r[6], 32)?;
                s.optional(r[8], 1, 32)?;
                s.array(r[10], r[9], 4)?;
                s.optional(r[13], 1, 32)
            })?;
            s.array(h[5], h[4], if a[4] == 9 { 72 } else { 64 })?;
            s.array(h[7], h[6], 4)
        })
    }
    fn render_pass(&mut self, a: &[u64; 16]) -> Result<(), MemoryError> {
        if a[15] != 0 {
            self.rows::<16>(a[15], 1, |s, h| {
                s.array(h[2], h[1], 4)?;
                s.optional(h[3], a[7], 4)
            })?;
        }
        if a[14] != 0 {
            self.rows::<7>(a[14], 1, |s, h| {
                s.array(h[1], h[0], 72)?;
                s.array(h[3], h[2], 16)?;
                s.optional(h[4], h[2], 16)
            })?;
        } else {
            self.optional(a[13], 9, 8)?;
            self.optional(a[10], a[11], 40)?;
            self.optional(a[9], if a[12] == 1 { 7 } else { 5 }, 8)?;
        }
        self.array(a[6], a[7], 56)
    }
    fn graphics_pipeline(&mut self, a: &[u64; 16]) -> Result<(), MemoryError> {
        self.name(a[4])?;
        if a[3] != 0 {
            self.name(a[5])?;
        }
        let mut flags = 3;
        let base = a[15];
        if base != 0 {
            self.rows::<22>(base, 1, |_, config| {
                flags = config[0];
                Ok(())
            })?;
        }
        let at = |index: u64| base.checked_add(index * 8).ok_or(MemoryError::InvalidRange);
        self.rows::<5>(a[6], 1, |s, state| {
            if state[0] == 0 && flags & (1 << 18) != 0 {
                s.rows::<5>(at(111)?, 1, |s, h| s.array(h[2], h[1], 4))?;
            } else if state[0] != 0 && flags & (1 << 15) != 0 {
                s.array(a[6].checked_add(40).ok_or(MemoryError::InvalidRange)?, 1, 8)?;
            }
            Ok(())
        })?;
        // Capture only enabled tails. Older ICDs end after the fixed prefix.
        if flags & (1 << 9) != 0 && a[14] & 65536 == 0 {
            self.rows::<1>(at(22)?, 1, |s, h| s.array(at(23)?, h[0], 64))?;
        }
        if flags & (1 << 10) != 0 {
            self.array(at(87)?, 15, 8)?;
        }
        if flags & (1 << 16) != 0 {
            self.array(at(102)?, 1, 8)?;
        }
        if flags & (1 << 17) != 0 {
            self.rows::<4>(at(103)?, 2, |s, h| {
                s.array(h[0], h[1], 24)?;
                s.array(h[2], h[3], 1)
            })?;
        }
        if flags & (1 << 19) != 0 {
            self.rows::<2>(at(116)?, 1, |s, h| s.array(h[1], h[0], 4))?;
        }
        if flags & (1 << 20) != 0 {
            self.rows::<10>(at(118)?, 1, |s, h| s.array(h[9], h[8], 8))?;
        }
        if flags & (1 << 21) != 0 {
            self.array(at(128)?, 4, 8)?;
        }
        if flags & (1 << 22) != 0 {
            self.array(at(132)?, 1, 8)?;
        }
        self.array(a[8], a[9], if flags & (1 << 11) != 0 { 32 } else { 24 })?;
        self.array(a[10], a[11], 32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::record;
    use trames_memory::Access;

    // Regions not listed here are inaccessible, including output-only arrays.
    #[derive(Default)]
    struct Source(Vec<(u64, Vec<u8>)>);
    impl Source {
        fn words(&mut self, addr: u64, data: &[u64]) {
            self.0
                .push((addr, data.iter().flat_map(|x| x.to_le_bytes()).collect()));
        }
        fn capture(&self, op: u64, params: &[u64]) -> Result<Vec<(u64, usize)>, MemoryError> {
            let mut a = [0; 16];
            a[..params.len()].copy_from_slice(params);
            let mut s = Snapshot {
                memory: self,
                limit: 4096,
                data: Vec::new(),
            };
            s.capture(op, &a)?;
            let mut data = s.data.as_slice();
            let mut ranges = Vec::new();
            while !data.is_empty() {
                let (p, bytes, tail) = record(data).unwrap();
                ranges.push((p, bytes.len()));
                data = tail;
            }
            Ok(ranges)
        }
    }
    impl Buffers for Source {
        fn read(&self, addr: u64, out: &mut [u8]) -> Result<(), MemoryError> {
            for (base, data) in &self.0 {
                if let Some(offset) = addr.checked_sub(*base) {
                    if let Some(bytes) =
                        data.get(offset as usize..).and_then(|d| d.get(..out.len()))
                    {
                        out.copy_from_slice(bytes);
                        return Ok(());
                    }
                }
            }
            Err(MemoryError::InvalidRange)
        }
        fn write(&mut self, _: u64, _: &[u8]) -> Result<(), MemoryError> {
            panic!()
        }
        fn check(&self, _: u64, _: usize, _: Access) -> Result<(), MemoryError> {
            panic!()
        }
    }
    fn plan(words: &[u64]) -> Vec<u8> {
        words.iter().flat_map(|v| v.to_le_bytes()).collect()
    }
    #[test]
    fn staging_clips_to_current_mapping_and_rejects_stale_or_malformed_plans() {
        let mut m = Source::default();
        // Only the requested subrange is readable. A whole map read fails.
        m.words(408, &[12, 13]);
        let map = Mapping {
            address: 400,
            offset: 64,
            len: 32,
        };
        let make = || Snapshot {
            memory: &m,
            data: Vec::new(),
            limit: 64,
        };
        let mut s = make();
        let active = |id| (id == 3).then_some(map);
        s.planned(51, &[0; 16], &plan(&[3, 0, 72, 16]), active)
            .unwrap();
        let (address, bytes, rest) = record(&s.data).unwrap();
        assert_eq!((address, bytes.len(), rest.len()), (408, 16, 0));
        for words in [
            &[3, 0, 72][..],
            &[4, 0, 72, 8],
            &[3, 0, 63, 8],
            &[3, 0, 80, 17],
            &[3, 0, 72, u64::MAX],
            &[3, 1, 72, 8],
            &[0, 0, 72, 8],
        ] {
            assert_eq!(
                make().planned(56, &[0; 16], &plan(words), active),
                Err(MemoryError::InvalidRange)
            );
        }
        let mut empty = make();
        empty.planned(120, &[0; 16], &[], |_| panic!()).unwrap();
        assert!(empty.data.is_empty());
    }
    #[test]
    fn image_input_rows_use_frozen_regions_and_exclude_padding() {
        let mut m = Source::default();
        let mut region = [0; 13];
        region[0] = 4096;
        m.words(64, &region);
        m.words(4104, &[22]);
        m.words(4120, &[33]);
        let mut s = Snapshot {
            memory: &m,
            data: Vec::new(),
            limit: 256,
        };
        let mut a = [0; 16];
        a[5] = 64;
        a[6] = 1;
        s.capture(259, &a).unwrap();
        let frozen = s.data.clone();
        assert!(s
            .planned(259, &a, &plan(&[0, 0, 8, 8, 0, 1, 0, 8]), |_| None)
            .is_err());
        assert_eq!(s.data, frozen);
        s.limit = frozen.len() + 47;
        assert!(s
            .planned(259, &a, &plan(&[0, 0, 8, 8, 0, 0, 24, 8]), |_| None)
            .is_err());
        assert_eq!(s.data, frozen);
        s.limit += 1;
        s.planned(259, &a, &plan(&[0, 0, 8, 8, 0, 0, 24, 8]), |_| None)
            .unwrap();
        let (first, _, tail) = record(&s.data).unwrap();
        let (second, _, tail) = record(tail).unwrap();
        let (command, header, tail) = record(tail).unwrap();
        assert_eq!(
            (first, second, command, word(header, 0), tail.len()),
            (4104, 4120, 64, Some(4096), 0)
        );
    }
    #[test]
    fn timeline_poll_and_notifications_preserve_the_cpu_side_of_coherent_mappings() {
        let mut m = Source::default();
        m.words(400, &[2, 3, 4, 5]);
        let map = Mapping {
            address: 400,
            offset: 64,
            len: 32,
        };
        for (op, offset, len, expected) in [
            (118, 0, 0, (400, 32)),
            (119, 0, 0, (400, 32)),
            (202, 0, 0, (400, 32)),
            (19, 72, 8, (408, 8)),
            (20, 80, u64::MAX, (416, 16)),
        ] {
            assert!(Snapshot::uses_mappings(op));
            let mut s = Snapshot {
                memory: &m,
                limit: 64,
                data: Vec::new(),
            };
            let mut a = [0; 16];
            a[2] = offset;
            a[3] = len;
            s.mapped_range(map, op, &a).unwrap();
            let (base, bytes, rest) = record(&s.data).unwrap();
            assert_eq!((base, bytes.len()), expected);
            assert!(rest.is_empty());
        }
        assert!(!Snapshot::uses_mappings(117));
    }
    #[test]
    fn device_discovery_copies_inputs_and_never_reads_layout_outputs() {
        let mut m = Source::default();
        m.words(100, &[4, 500, 8, 600, 700, 800]);
        assert_eq!(m.capture(257, &[1, 100]).unwrap(), [(100, 48)]);
        for (op, args) in [
            (6, &[1, 999, 0][..]),
            (85, &[1, 2, 999, 0]),
            (86, &[1, 2, 999, 0]),
            (89, &[1, 2, 999, 0]),
            (130, &[1, 2, 999, 0]),
        ] {
            assert!(m.capture(op, args).unwrap().is_empty());
        }
        m.words(300, &[2, 2, 400, 0, 1, 408]);
        m.words(400, &[0x3f800000, 0x3f000000]);
        assert_eq!(
            m.capture(8, &[0, 0, 0, 0, 0, 0, 0, 0, 0, 300, 2]).unwrap(),
            [(300, 48), (400, 8), (408, 4)]
        );
    }
    #[test]
    fn image_format_versions_follow_only_the_requested_lists() {
        let mut m = Source::default();
        m.words(100, &[200, 2, 0, 0, 0, 0, 0, 0, 300, 1]);
        m.words(200, &[0]);
        m.words(300, &[0]);
        for (index, n) in [24, 64, 80].into_iter().enumerate() {
            let args = [0, 0, 0, 0, 0, 0, 0, 100, u64::MAX - index as u64];
            assert_eq!(m.capture(59, &args).unwrap(), [(100, n), (200, 8)]);
            let mut expected = vec![(100, n), (200, 8)];
            if index == 2 {
                expected.push((300, 4));
            }
            assert_eq!(m.capture(60, &args).unwrap(), expected);
        }
        assert_eq!(
            m.capture(60, &[0, 0, 0, 0, 0, 0, 0, 200, 1]).unwrap(),
            [(200, 4)]
        );
    }
    #[test]
    fn nested_capture_rejects_missing_children_overflow_and_excess_input() {
        let mut m = Source::default();
        m.words(16, &[0, 1, 100]);
        for n in [1, u64::MAX, 512] {
            assert!(m.capture(8, &[0, 0, 0, 0, 0, 0, 0, 0, 0, 16, n]).is_err());
        }
        assert!(m.capture(257, &[0, u64::MAX - 16]).is_err());
        assert!(m.capture(8, &[]).unwrap().is_empty());
    }
    #[test]
    fn pipeline_specialization_and_legacy_prefix_can_end_at_unmapped_memory() {
        let mut m = Source::default();
        m.words(4088, &[0x6e69616d]);
        m.words(100, &[1, 0, 0, 0, 0]);
        let mut a = [0; 16];
        a[4] = 4088;
        a[6] = 100;
        assert_eq!(m.capture(70, &a).unwrap(), [(4088, 8), (100, 40)]);
        a[15] = 1000;
        let mut prefix = [0; 22];
        prefix[0] = 1 << 17;
        m.words(1000, &prefix);
        m.words(1824, &[2200, 1, 2300, 3, 0, 0, 0, 0]);
        m.words(2200, &[1, 0, 3]);
        m.words(2300, &[7]);
        assert_eq!(
            m.capture(70, &a).unwrap(),
            [
                (4088, 8),
                (1000, 176),
                (100, 40),
                (1824, 64),
                (2200, 24),
                (2300, 3)
            ]
        );
    }
    #[test]
    fn nested_render_graph_and_wait_events_keep_their_own_strides() {
        let mut m = Source::default();
        m.words(100, &[1, 200, 1, 300, 0, 0, 0, 0]);
        m.words(200, &[0; 11]);
        m.words(300, &[0, 0, 0, 1, 500, 0, 0, 0, 0, 1, 600, 0, 0, 0]);
        m.words(500, &[0; 4]);
        m.words(600, &[1]);
        assert_eq!(
            m.capture(217, &[0, 100]).unwrap(),
            [(100, 64), (200, 88), (300, 112), (500, 32), (600, 4)]
        );
        m.words(700, &[0, 1, 500, 0, 0, 0, 0]);
        assert_eq!(
            m.capture(269, &[0, 0, 600, 700, 1]).unwrap(),
            [(600, 8), (700, 56), (500, 32)]
        );
    }
}
