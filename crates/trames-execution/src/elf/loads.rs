// SPDX-License-Identifier: GPL-3.0-or-later
//! Owned ELF mapping plan shared by the Hosted and in-kernel loaders.
//! Ordered PT_LOADs replace whole pages. Resolve the final backing before
//! reading data so neither loader stages hidden pages or charges them twice.
use super::{Error, GuestAbi, Header, Layout, Permissions, Segment};
use alloc::vec::Vec;

pub struct LoadPlan {
    pub layout: Layout,
    pub loads: Vec<Load>,
}

/// A non-overlapping range of file pages followed by anonymous BSS. The
/// file payload may stop partway through its final zero-filled page.
#[derive(Clone, Copy, Debug)]
pub struct Load {
    pub base: u64,
    pub size: u64,
    pub offset: usize,
    pub bytes: usize,
    pub file_pages: u64,
    pub file: Permissions,
    pub anonymous: Permissions,
    /// Hardware permits data reads that were not requested in p_flags.
    pub implicit_read: bool,
}

impl Load {
    fn new<A: GuestAbi>(s: Segment, length: usize) -> Self {
        let (offset, end, file_pages) = s.file_range(length);
        let (file, anonymous) = s.protections::<A>();
        Self {
            base: s.base,
            size: s.size,
            offset,
            bytes: end - offset,
            file_pages,
            file,
            anonymous,
            implicit_read: file.read && !s.permissions.read,
        }
    }
    pub fn end(&self) -> u64 {
        self.base + self.size
    }
    fn slice(self, base: u64, end: u64) -> Self {
        let skip = base - self.base;
        let size = end - base;
        let file_pages = self.file_pages.saturating_sub(skip).min(size);
        let bytes = self.bytes.saturating_sub(skip as usize).min(size as usize);
        Self {
            base,
            size,
            bytes,
            file_pages,
            offset: if file_pages == 0 {
                0
            } else {
                self.offset + skip as usize
            },
            ..self
        }
    }
    pub fn file_end(&self) -> usize {
        self.offset + self.bytes
    }
    pub fn permissions(&self, offset: u64) -> Permissions {
        if offset < self.file_pages {
            self.file
        } else {
            self.anonymous
        }
    }
}

fn insert(loads: &mut Vec<Load>, load: Load) -> Result<(), Error> {
    // Normal toolchain output is already sorted and disjoint.
    if loads.last().is_none_or(|s| s.end() <= load.base) {
        loads.try_reserve(1).map_err(|_| Error::Allocation)?;
        loads.push(load);
        return Ok(());
    }
    let first = loads.partition_point(|s| s.end() <= load.base);
    let last = loads.partition_point(|s| s.base < load.end());
    let left = loads[first];
    let right = if last > first {
        Some(loads[last - 1])
    } else {
        None
    };
    let prefix = (left.base < load.base).then(|| left.slice(left.base, load.base));
    let suffix = right
        .filter(|s| s.end() > load.end())
        .map(|s| s.slice(load.end(), s.end()));
    let count = 1 + usize::from(prefix.is_some()) + usize::from(suffix.is_some());
    loads
        .try_reserve(count.saturating_sub(last - first))
        .map_err(|_| Error::Allocation)?;
    // One in-place replacement, including the case where both fragments
    // belong to a single prior segment. Never allocate per virtual page.
    let mut parts = [load; 3];
    parts[0] = prefix.unwrap_or(load);
    parts[count - 1] = suffix.unwrap_or(load);
    loads.splice(first..last, parts.into_iter().take(count));
    Ok(())
}

impl<A: GuestAbi> Header<'_, A> {
    pub fn loads(self) -> Result<LoadPlan, Error> {
        let length = self.length;
        let mut loads = Vec::new();
        let mut result = Ok(());
        let layout = self.plan(|s| {
            if result.is_ok() {
                result = insert(&mut loads, Load::new::<A>(s, length));
            }
        })?;
        result?;
        Ok(LoadPlan { layout, loads })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::elf::PAGE_SIZE as P;
    use crate::Aarch64Abi;

    #[test]
    fn overlapping_loads_match_page_replacement_in_program_header_order() {
        // File bytes, zero tails, full BSS pages and holes must survive
        // repeated prefix, interior, suffix, and whole-range replacements.
        let mut loads = Vec::new();
        let mut pages = [None; 64];
        let mut seed = 11u32;
        let mut sample = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 16) as u64
        };
        for i in 0..1024 {
            let base = sample() % 64;
            let size = 1 + sample() % (64 - base);
            let offset = i * 64 * P;
            let bytes = sample() % (size * P);
            let flags = sample();
            let seg = Segment {
                base: base * P,
                size: size * P,
                offset: offset as usize,
                filesz: bytes as usize,
                memsz: size * P,
                permissions: Permissions {
                    read: flags & 1 != 0,
                    write: flags & 2 != 0,
                    execute: flags & 4 != 0,
                },
            };
            let (file, anon) = seg.protections::<Aarch64Abi>();
            for n in 0..size {
                let pos = n * P;
                let source = (pos < bytes).then(|| (offset + pos, (bytes - pos).min(P)));
                pages[(base + n) as usize] = Some((source, if pos < bytes { file } else { anon }));
            }
            insert(
                &mut loads,
                Load::new::<Aarch64Abi>(seg, (offset + size * P) as usize),
            )
            .unwrap();
            let mut actual = [None; 64];
            let mut end = 0;
            for s in &loads {
                assert!(end <= s.base && s.size > 0);
                end = s.end();
                for pos in (0..s.size).step_by(P as usize) {
                    let source = (pos < s.file_pages)
                        .then(|| (s.offset as u64 + pos, (s.bytes as u64 - pos).min(P)));
                    actual[((s.base + pos) / P) as usize] = Some((source, s.permissions(pos)));
                }
            }
            assert_eq!(actual, pages, "after segment {i}");
        }
    }
}
