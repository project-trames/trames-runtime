// SPDX-License-Identifier: GPL-3.0-or-later
//! Owned ELF metadata for a file that can suspend or evict completed reads.
//! A provider keeps any partial request until the same range is resumed.
use super::{GuestAbi, Header, MAX_ELF_SIZE, PAGE_SIZE};
use alloc::vec::Vec;
use core::ops::Range;

#[derive(Default)]
pub struct Metadata {
    parts: Vec<(usize, Vec<u8>)>,
}

impl Metadata {
    pub fn get(&self, range: Range<usize>) -> Option<&[u8]> {
        self.parts.iter().find_map(|(start, data)| {
            data.get(range.start.checked_sub(*start)?..range.end.checked_sub(*start)?)
        })
    }

    pub fn next_start(&self, offset: usize) -> Option<usize> {
        self.parts
            .iter()
            .find(|(start, _)| *start > offset)
            .map(|(start, _)| *start)
    }

    /// Fetch a prefix for script detection and let the original parser
    /// request the program table and interpreter. The caller owns format
    /// error ordering, including credentials and interpreter selection.
    pub fn prepare<A: GuestAbi, E>(
        &mut self,
        length: usize,
        mut read: impl FnMut(Range<usize>) -> Result<Vec<u8>, E>,
        errno: impl Fn(u32) -> E,
    ) -> Result<(), E> {
        if length > MAX_ELF_SIZE {
            return Err(errno(75));
        }
        let page = PAGE_SIZE as usize;
        let mut range = 0..length.min(page);
        loop {
            // Metadata can overlap, even across page boundaries. Only request
            // missing pages and join adjacent slices before lending them.
            let mut at = range.start / page * page;
            let end = range.end.next_multiple_of(page).min(length);
            while at < end {
                let i = self
                    .parts
                    .partition_point(|(start, data)| start + data.len() <= at);
                if let Some((start, data)) = self.parts.get(i).filter(|(start, _)| *start <= at) {
                    at = start + data.len();
                    continue;
                }
                let stop = self.parts.get(i).map_or(end, |(start, _)| end.min(*start));
                self.parts.try_reserve(1).map_err(|_| errno(12))?;
                let bytes = read(at..stop)?;
                if bytes.len() != stop - at {
                    return Err(errno(5));
                }
                self.parts.insert(i, (at, bytes));
                at = stop;
            }
            let mut i = 1;
            while i < self.parts.len() {
                let (left, right) = self.parts.split_at_mut(i);
                let (start, bytes) = &mut left[i - 1];
                if *start + bytes.len() == right[0].0 {
                    bytes.try_reserve(right[0].1.len()).map_err(|_| errno(12))?;
                    bytes.append(&mut right[0].1);
                    self.parts.remove(i);
                } else {
                    i += 1;
                }
            }
            let mut missing = None;
            let _ = Header::<A>::parse_with(length, 0, |r| {
                let bytes = self.get(r.clone());
                if bytes.is_none() {
                    missing = Some(r);
                }
                bytes
            });
            let Some(next) = missing else { return Ok(()) };
            range = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Aarch64Abi;
    use alloc::vec;

    #[test]
    fn partial_table_then_interpreter_reuses_all_accepted_pages() {
        let mut bytes = vec![0u8; 16384];
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        bytes[16..18].copy_from_slice(&2u16.to_le_bytes());
        bytes[18..20].copy_from_slice(&183u16.to_le_bytes());
        bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
        bytes[32..40].copy_from_slice(&4080u64.to_le_bytes());
        bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
        bytes[56..58].copy_from_slice(&1u16.to_le_bytes());
        bytes[4080..4084].copy_from_slice(&3u32.to_le_bytes());
        bytes[4088..4096].copy_from_slice(&12288u64.to_le_bytes());
        bytes[4112..4120].copy_from_slice(&4u64.to_le_bytes());
        bytes[12288..12292].copy_from_slice(b"/ld\0");
        let mut metadata = Metadata::default();
        let mut reads = Vec::new();
        for pass in 0..2 {
            let result = metadata.prepare::<Aarch64Abi, _>(
                bytes.len(),
                |r| {
                    reads.push(r.clone());
                    if pass == 0 && r.start == 4096 {
                        return Err(11);
                    }
                    Ok(bytes[r].to_vec())
                },
                |n| n,
            );
            assert_eq!(result, if pass == 0 { Err(11) } else { Ok(()) });
        }
        assert_eq!(reads, [0..4096, 4096..8192, 4096..8192, 12288..16384]);
        let header = Header::<Aarch64Abi>::parse_with(bytes.len(), 0, |r| metadata.get(r)).unwrap();
        assert_eq!(header.interpreter, Some(b"/ld".as_slice()));
        assert!(metadata.get(8192..12288).is_none());
    }
    #[test]
    fn short_range_is_not_published_to_the_parser() {
        let mut metadata = Metadata::default();
        assert_eq!(
            metadata.prepare::<Aarch64Abi, _>(4096, |_| Ok(vec![0; 63]), |n| n),
            Err(5)
        );
        assert!(metadata.get(0..1).is_none());
    }
}
