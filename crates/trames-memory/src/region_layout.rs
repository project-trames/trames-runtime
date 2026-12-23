// SPDX-License-Identifier: GPL-3.0-or-later
//! Original mm metadata. No pages or execution views are retained. The same
//! ranges drive preflight, proc rendering, smaps and image accounting.
use alloc::{sync::Arc, vec::Vec};
use trames_execution::memory::{maps::Record, Permissions};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappingFileInfo {
    pub device: u64,
    pub inode: u64,
    pub path: Arc<[u8]>,
    /// Original mount for a filesystem-relative path. Executable image labels
    /// may already have been rendered relative to the executing task.
    pub path_mount: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct MappingRoot {
    pub mount: u64,
    pub path: Arc<[u8]>,
}
impl MappingRoot {
    fn visible<'a>(&self, file: &'a MappingFileInfo) -> &'a [u8] {
        if file.path_mount != Some(self.mount) || self.path.as_ref() == b"/" {
            return &file.path;
        }
        file.path
            .strip_prefix(self.path.as_ref())
            .filter(|relative| relative.starts_with(b"/"))
            .unwrap_or(&file.path)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Origin {
    Private,
    Stack,
    Vdso,
    Vvar,
    // proc inode, plus the immutable byte extent for ordinary shmem.
    // Named/driver providers with unrelated pages resolve their own keys.
    SharedAnon(u64, Option<u64>),
    File(MappingFileInfo),
    Other,
}
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Mapping {
    pub end: u64,
    pub offset: u64,
    pub origin: Origin,
    pub shared: bool,
    pub write_only: bool,
    pub may_write: bool,
    pub may_execute: bool,
    pub name: Option<Arc<[u8]>>,
}
impl Mapping {
    pub(super) fn private(end: u64) -> Self {
        Self {
            end,
            offset: 0,
            origin: Origin::Private,
            shared: false,
            write_only: false,
            may_write: true,
            may_execute: true,
            name: None,
        }
    }
    fn redundant(&self) -> bool {
        matches!(self.origin, Origin::Private) && self.name.is_none() && !self.write_only
    }
    fn joins(&self, base: u64, next: &Self) -> bool {
        self.origin == next.origin
            && !matches!(self.origin, Origin::Other)
            && self.name == next.name
            && self.shared == next.shared
            && self.write_only == next.write_only
            && self.may_write == next.may_write
            && self.may_execute == next.may_execute
            && (matches!(self.origin, Origin::Private)
                || self.offset.checked_add(self.end - base) == Some(next.offset))
    }
    pub(super) fn slice(&self, base: u64, start: u64, end: u64) -> Self {
        Self {
            end,
            offset: self.offset + (start - base),
            ..self.clone()
        }
    }
}

#[derive(Default, Clone)]
pub(super) struct Mappings(trames_shared::intervals::Index<Mapping>);
impl Mappings {
    pub(super) fn vvar_at(&self, address: u64) -> bool {
        self.overlap(address, address.saturating_add(1))
            .next()
            .is_some_and(|(_, mapping)| mapping.origin == Origin::Vvar)
    }
    pub(super) fn spans(&self) -> &trames_shared::intervals::Index<Mapping> {
        &self.0
    }
    pub(super) fn overlap(&self, start: u64, end: u64) -> impl Iterator<Item = (&u64, &Mapping)> {
        let first = self
            .0
            .range(..start)
            .next_back()
            .filter(|(_, m)| m.end > start)
            .map_or(start, |(&base, _)| base);
        self.0.range(first..end)
    }
    pub fn remove(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        // A removal outside all named spans must not copy even one node.
        let Some((&first, _)) = self.overlap(start, end).next() else {
            return;
        };
        let mut cursor = first;
        while let Some((&base, _)) = self.0.range(cursor..end).next() {
            let mapping = self.0.remove(&base).unwrap();
            if base < start {
                self.0.insert(base, mapping.slice(base, base, start));
            }
            if mapping.end > end {
                self.0.insert(end, mapping.slice(base, end, mapping.end));
                break;
            }
            cursor = mapping.end;
        }
    }
    pub fn insert(&mut self, mut start: u64, mut mapping: Mapping) {
        // The tail already answers all overlap and neighbour questions for
        // a sorted load. Avoid searching the tree three more times per span.
        let tail = self.0.last_key_value();
        let append = tail.is_none_or(|(_, prev)| prev.end <= start);
        let predecessor = if append {
            tail
        } else {
            self.remove(start, mapping.end);
            self.0.range(..start).next_back()
        };
        if mapping.redundant() {
            return;
        }
        if let Some((&base, prev)) = predecessor {
            if prev.end == start && prev.joins(base, &mapping) {
                start = base;
                mapping.offset = prev.offset;
            }
        }
        if !append {
            if let Some(next) = self
                .0
                .get(&mapping.end)
                .filter(|next| mapping.joins(start, next))
            {
                let end = next.end;
                self.0.remove(&mapping.end);
                mapping.end = end;
            }
        }
        self.0.insert(start, mapping);
    }
    pub fn moved(&self, old: u64, len: u64, new: u64, new_len: u64) -> Vec<(u64, Mapping)> {
        self.overlap(old, old + len.min(new_len))
            .map(|(base, m)| {
                let start = (*base).max(old);
                let end = m.end.min(old + len.min(new_len));
                let mut part = m.slice(*base, start, end);
                part.end = if end == old + len && new_len > len {
                    new + new_len
                } else {
                    new + (end - old)
                };
                (new + (start - old), part)
            })
            .collect()
    }
    pub fn extend(&mut self, other: Vec<(u64, Mapping)>) {
        for (a, m) in other {
            self.insert(a, m);
        }
    }
    pub(super) fn pieces(
        &self,
        start: u64,
        end: u64,
        mut f: impl FnMut(u64, u64, Option<(u64, &Mapping)>),
    ) {
        let mut cursor = start;
        for (&base, m) in self.overlap(start, end) {
            if base > cursor {
                f(cursor, base, None);
            }
            let stop = m.end.min(end);
            f(cursor.max(base), stop, Some((base, m)));
            cursor = stop;
        }
        if cursor < end {
            f(cursor, end, None);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VmSizes {
    pub executable: u64,
    pub data: u64,
    pub stack: u64,
}

#[derive(Clone, Default)]
pub struct RegionLayout {
    pub(super) image: Option<crate::ImageRanges>,
    pub(super) origins: Mappings,
    pub(super) policy: crate::vma_policy::Policy,
    pub(super) index: trames_shared::intervals::Regions<Permissions>,
    pub(super) revision: u64,
}
pub(super) enum FutexBacking {
    Private,
    Shmem(u64, u64),
    Provider,
}
impl RegionLayout {
    /// Resolve a key at a single VMA publication. Nothing here pins bytes,
    /// allocates an anonymous page or depends on residency. Replacing the VMA
    /// changes its identity, while a split or move preserves the file offset.
    pub(super) fn futex_backing(&self, at: u64) -> Result<FutexBacking, crate::MemoryError> {
        use crate::{Access, MemoryError, PAGE_SIZE};
        let permissions = self.index.at(at).ok_or(MemoryError::Unmapped(at))?;
        if !permissions.read {
            return Err(MemoryError::Permission {
                address: at,
                access: Access::Read,
            });
        }
        let Some((&start, m)) = self
            .origins
            .spans()
            .range(..=at)
            .next_back()
            .filter(|(_, m)| at < m.end)
        else {
            return Ok(FutexBacking::Private);
        };
        match m.origin {
            Origin::SharedAnon(inode, Some(bytes)) if m.shared => {
                let page = at & !(PAGE_SIZE - 1);
                let offset = m
                    .offset
                    .checked_add(page - start)
                    .ok_or(MemoryError::InvalidRange)?;
                if offset >= bytes {
                    return Err(MemoryError::Bus(at));
                }
                Ok(FutexBacking::Shmem(inode, offset))
            }
            Origin::Private | Origin::Stack | Origin::Vdso | Origin::Vvar => {
                Ok(FutexBacking::Private)
            }
            _ => Ok(FutexBacking::Provider),
        }
    }
    pub(super) fn replace(&mut self, start: u64, end: u64, permissions: Option<Permissions>) {
        if permissions.is_none() {
            self.origins.remove(start, end);
            self.policy.remove(start, end);
        }
        self.index.replace(start, end, permissions)
    }
}

impl RegionLayout {
    pub(super) fn vm_sizes(&self) -> VmSizes {
        let mut sizes = VmSizes::default();
        for (a, b, perm) in self.index.iter() {
            self.origins.pieces(a, b, |start, end, entry| {
                let mapping = entry.map(|(_, m)| m);
                if mapping.is_some_and(|m| matches!(m.origin, Origin::Stack)) {
                    sizes.stack += end - start;
                } else if perm.execute && !perm.write {
                    sizes.executable += end - start;
                } else if perm.write && !mapping.is_some_and(|m| m.shared) {
                    sizes.data += end - start;
                }
            });
        }
        sizes
    }
    pub(super) fn maps(&self, stack: Option<u64>) -> Arc<[u8]> {
        self.describe_maps(stack, true, None, |_, _, _, _, _| {})
    }
    pub(super) fn describe_maps(
        &self,
        stack: Option<u64>,
        headers: bool,
        root: Option<&MappingRoot>,
        mut visit: impl FnMut(&mut Vec<u8>, u64, u64, Permissions, Option<&Mapping>),
    ) -> Arc<[u8]> {
        let mut text = Vec::new();
        for (a, b, perm) in self.index.iter() {
            self.origins.pieces(a, b, |start, end, entry| {
                let m = entry.map(|(_, m)| m);
                if headers {
                    let (dev, inode, offset) = match entry {
                        Some((base, m)) => match &m.origin {
                            Origin::File(f) => (f.device, f.inode, m.offset + (start - base)),
                            Origin::SharedAnon(id, _) => (1, *id, m.offset + (start - base)),
                            _ => (0, 0, 0),
                        },
                        None => (0, 0, 0),
                    };
                    let label: &[u8] = match m {
                        Some(Mapping {
                            origin: Origin::File(f),
                            ..
                        }) => root.map_or(f.path.as_ref(), |r| r.visible(f)),
                        Some(Mapping {
                            origin: Origin::Vvar,
                            ..
                        }) => b"[vvar]",
                        Some(Mapping {
                            origin: Origin::Vdso,
                            ..
                        }) => b"[vdso]",
                        Some(Mapping {
                            origin: Origin::SharedAnon(..),
                            name: None,
                            ..
                        }) => b"/dev/zero (deleted)",
                        Some(Mapping {
                            origin: Origin::SharedAnon(..),
                            name: Some(_),
                            ..
                        }) => b"[anon_shmem:",
                        Some(Mapping { name: Some(_), .. }) => b"[anon:",
                        _ if stack.is_some_and(|sp| start <= sp && sp < end) => b"[stack]",
                        _ => b"",
                    };
                    Record {
                        start,
                        end,
                        rights: Permissions {
                            read: perm.read && !m.is_some_and(|m| m.write_only),
                            write: perm.write,
                            execute: perm.execute,
                        },
                        shared: m.is_some_and(|m| m.shared),
                        offset,
                        device: dev,
                        inode,
                        label,
                        anon_name: m.and_then(|m| m.name.as_deref()),
                    }
                    .append(&mut text)
                    .unwrap();
                }
                visit(&mut text, start, end, perm, m);
            });
        }
        text.into()
    }
}

pub(super) type Edit = (u64, u64, Option<Permissions>);
impl RegionLayout {
    // Preflight the complete operation against the current policy. After a
    // limit reduction a non-increasing edit can still release address space.
    pub(super) fn admits(
        &self,
        limit: usize,
        edits: &[Edit],
        extra_origins: usize,
        edit_origins: impl FnOnce(&mut Mappings),
    ) -> bool {
        let index = &self.index;
        // Two boundaries per edit or new origin. Remapping an existing
        // metadata run can duplicate both boundary fragments.
        let upper =
            index.count() + 2 * (self.origins.spans().len() + 2 * edits.len() + extra_origins);
        if upper <= limit {
            return true;
        }
        let mut origins = self.origins.clone();
        edit_origins(&mut origins);
        // Count each origin boundary strictly inside a rights run once.
        // A file/name boundary coincident with a protection change is already
        // counted by the permission index. No walk of guest pages is needed.
        let extra = |origins: &Mappings, changes: &[Edit]| {
            let at = |address| {
                changes
                    .iter()
                    .find(|&&(a, b, _)| a <= address && address < b)
                    .map_or_else(|| index.at(address), |e| e.2)
            };
            let mut previous = None;
            let mut n = 0;
            for (&base, m) in origins.spans() {
                for edge in [base, m.end] {
                    if edge > 0
                        && previous != Some(edge)
                        && at(edge).is_some_and(|p| Some(p) == at(edge - 1))
                    {
                        n += 1;
                    }
                    previous = Some(edge);
                }
            }
            n
        };
        let projected = index.projected_count(edits) + extra(&origins, edits);
        projected <= limit || projected <= index.count() + extra(&self.origins, &[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fragmented_origins_keep_offsets_across_splits_joins_moves_and_fork() {
        const PAGE: u64 = 4096;
        let mut origins = Mappings::default();
        let mut pages = [None; 1024];
        let mut seed = 0x73a58bdffd101c8au64;
        let verify = |mappings: &Mappings, pages: &[Option<(u64, u64)>]| {
            let mut next = 0;
            mappings.pieces(0, pages.len() as u64 * PAGE, |a, b, entry| {
                assert_eq!(a, next);
                next = b;
                for k in a / PAGE..b / PAGE {
                    let actual = entry.map(|(base, m)| {
                        let Origin::SharedAnon(id, _) = m.origin else {
                            panic!("unexpected origin")
                        };
                        (id, m.offset + (k * PAGE - base))
                    });
                    assert_eq!(actual, pages[k as usize]);
                }
            });
            assert_eq!(next, pages.len() as u64 * PAGE);
            let mut last: Option<(u64, &Mapping)> = None;
            for (&base, m) in mappings.spans() {
                if let Some((start, prev)) = last {
                    assert!(prev.end < base || (prev.end == base && !prev.joins(start, m)));
                }
                last = Some((base, m));
            }
        };
        for (i, entry) in pages.iter_mut().enumerate() {
            let base = i as u64 * PAGE;
            let id = i as u64 % 3;
            origins.insert(
                base,
                Mapping {
                    origin: Origin::SharedAnon(id, None),
                    shared: true,
                    offset: base,
                    ..Mapping::private(base + PAGE)
                },
            );
            *entry = Some((id, base));
        }
        let retained = (origins.clone(), pages);
        for i in 0..5000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let start = (seed as usize) % 1000;
            let len = (seed >> 24) as usize % 23 + 1;
            let end = start + len;
            let base = start as u64 * PAGE;
            let stop = end as u64 * PAGE;
            match (seed >> 8) % 5 {
                0 => {
                    origins.remove(base, stop);
                    pages[start..end].fill(None);
                }
                1 => {
                    let target = (start + 500) % 1000;
                    let dest = target as u64 * PAGE;
                    let moved = origins.moved(base, stop - base, dest, stop - base);
                    origins.remove(base, stop);
                    origins.remove(dest, dest + (stop - base));
                    origins.extend(moved);
                    pages.copy_within(start..end, target);
                    pages[start..end].fill(None);
                }
                _ => {
                    let id = (seed >> 16) % 3;
                    origins.insert(
                        base,
                        Mapping {
                            origin: Origin::SharedAnon(id, None),
                            shared: true,
                            offset: base,
                            ..Mapping::private(stop)
                        },
                    );
                    for (at, entry) in pages[start..end].iter_mut().enumerate() {
                        *entry = Some((id, base + at as u64 * PAGE));
                    }
                }
            }
            if i % 13 == 0 {
                verify(&origins, &pages);
            }
        }
        verify(&origins, &pages);
        verify(&retained.0, &retained.1);
    }
}
