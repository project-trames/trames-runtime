// SPDX-License-Identifier: GPL-3.0-or-later
//! The journal mirror must outlive edits to the live VFS. Intern each parent
//! once in this image and store just a basename for each directory entry.
//! Keep raw Linux bytes, including the root's empty basename. WAL frames and
//! manifest checksums still use full, byte-sorted paths.
use super::*;

type Children = BTreeMap<Box<[u8]>, u64>;
#[derive(Default, PartialEq, Eq)]
pub(in crate::storage) struct Names {
    dirs: BTreeMap<Box<[u8]>, Children>,
    len: usize,
}
fn split(path: &[u8]) -> (&[u8], &[u8]) {
    path.split_at(path.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1))
}
impl Names {
    pub(super) fn len(&self) -> usize {
        self.len
    }
    pub(in crate::storage) fn get(&self, path: &[u8]) -> Option<&u64> {
        let (dir, name) = split(path);
        self.dirs.get(dir)?.get(name)
    }
    pub(in crate::storage) fn contains_key(&self, path: &[u8]) -> bool {
        self.get(path).is_some()
    }
    pub(super) fn insert(&mut self, path: &[u8], ino: u64) -> Option<u64> {
        let (dir, name) = split(path);
        let children = match self.dirs.get_mut(dir) {
            Some(entries) => entries,
            None => self.dirs.entry(dir.into()).or_default(),
        };
        let old = children.insert(name.into(), ino);
        self.len += usize::from(old.is_none());
        old
    }
    pub(super) fn remove(&mut self, path: &[u8]) -> Option<u64> {
        let (dir, name) = split(path);
        let children = self.dirs.get_mut(dir)?;
        let ino = children.remove(name)?;
        if children.is_empty() {
            self.dirs.remove(dir);
        }
        self.len -= 1;
        Some(ino)
    }
    pub(super) fn values(&self) -> impl Iterator<Item = &u64> {
        self.dirs.values().flat_map(|d| d.values())
    }
    pub(super) fn visit(&self, mut f: impl FnMut(&[u8], u64)) {
        let mut path = Vec::new();
        for (dir, children) in &self.dirs {
            path.clear();
            path.extend_from_slice(dir);
            for (name, ino) in children {
                path.truncate(dir.len());
                path.extend_from_slice(name);
                f(&path, *ino);
            }
        }
    }
    pub(super) fn descendants<'a>(
        &'a self,
        prefix: &'a [u8],
    ) -> impl Iterator<Item = (Vec<u8>, u64)> + 'a {
        use core::ops::Bound::{Included, Unbounded};
        self.dirs
            .range::<[u8], _>((Included(prefix), Unbounded))
            .take_while(move |(dir, _)| dir.starts_with(prefix))
            .flat_map(|(dir, children)| {
                children
                    .iter()
                    .map(move |(name, ino)| ([dir.as_ref(), name.as_ref()].concat(), *ino))
            })
    }
    pub(super) fn encode(&self, out: &mut Vec<u8>) -> Result<()> {
        // Sort borrowed components, not a second tree of owned paths.
        let mut entries = Vec::new();
        entries.try_reserve_exact(self.len).map_err(|_| Errno(12))?;
        for (dir, children) in &self.dirs {
            for (name, ino) in children {
                entries.push((dir.as_ref(), name.as_ref(), *ino));
            }
        }
        entries.sort_unstable_by(|(a, x, _), (b, y, _)| {
            if core::ptr::eq(*a, *b) {
                return x.cmp(y);
            }
            let common = a.len().min(b.len());
            a[..common].cmp(&b[..common]).then_with(|| {
                a[common..]
                    .iter()
                    .chain(x.iter())
                    .cmp(b[common..].iter().chain(y.iter()))
            })
        });
        for (dir, name, ino) in entries {
            out.extend(((dir.len() + name.len()) as u32).to_le_bytes());
            out.extend(ino.to_le_bytes());
            out.extend(dir);
            out.extend(name);
        }
        Ok(())
    }
}
