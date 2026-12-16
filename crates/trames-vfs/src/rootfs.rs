// SPDX-License-Identifier: GPL-3.0-or-later
//! Import into an unpublished VFS. Archive decoding belongs to the deployment.
//! The source must remain immutable from indexing until installation finishes.
use crate::{Vfs, AT_FDCWD, MAX_PATH};
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use trames_shared::{
    io::{Read, Seek, SeekFrom},
    prelude::*,
};

type Result<T> = core::result::Result<T, Box<dyn core::error::Error>>;

pub fn mkdirs(vfs: &mut Vfs, path: &[u8]) -> Result<()> {
    let mut current = Vec::new();
    for part in path.split(|&b| b == b'/').filter(|p| !p.is_empty()) {
        current.push(b'/');
        current.extend_from_slice(part);
        match vfs.stat_at(AT_FDCWD, &current) {
            Ok(stat) if u32::from_le_bytes(stat[16..20].try_into()?) & 0o170000 == 0o40000 => (),
            Ok(_) => return Err("rootfs parent is not a directory".into()),
            Err(e) if e.0 == 2 => vfs.mkdir_at(AT_FDCWD, &current, 0o755)?,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
#[derive(Clone)]
pub enum Kind {
    Directory,
    File { offset: u64, size: u64 },
    Symlink(Vec<u8>),
    Hardlink(Vec<u8>),
    Device(u32, u64),
}
pub struct Entry {
    pub path: Vec<u8>,
    pub kind: Kind,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub mtime: i64,
}
fn archive_path(mut bytes: &[u8]) -> Result<Vec<u8>> {
    while let Some(rest) = bytes.strip_prefix(b"./") {
        bytes = rest;
    }
    while let Some(rest) = bytes.strip_suffix(b"/") {
        bytes = rest;
    }
    if bytes.is_empty() || bytes == b"." {
        return Ok(b"/".to_vec());
    }
    if bytes.starts_with(b"/")
        || bytes.contains(&0)
        || bytes.len() + 1 >= MAX_PATH
        || bytes
            .split(|b| *b == b'/')
            .any(|p| p.is_empty() || p == b".." || p == b"." || p.len() > 255)
    {
        return Err("unsafe rootfs archive path".into());
    }
    Ok([b"/".as_slice(), bytes].concat())
}
fn resolve(path: &[u8], final_link: bool, links: &BTreeMap<Vec<u8>, Vec<u8>>) -> Result<Vec<u8>> {
    let mut pending: VecDeque<Vec<u8>> = path.split(|b| *b == b'/').map(Vec::from).collect();
    let mut result: Vec<Vec<u8>> = vec![];
    let mut hops = 0;
    while let Some(part) = pending.pop_front() {
        if part.is_empty() || part == b"." {
            continue;
        }
        if part == b".." {
            result.pop();
            continue;
        }
        let mut key = vec![b'/'];
        for p in &result {
            key.extend(p);
            key.push(b'/');
        }
        key.extend(&part);
        if key.len() >= MAX_PATH {
            return Err("rootfs link path too long".into());
        }
        if let Some(target) = links
            .get(&key)
            .filter(|_| final_link || !pending.is_empty())
        {
            hops += 1;
            if hops > 40 {
                return Err("rootfs symlink loop".into());
            }
            if target.starts_with(b"/") {
                result.clear();
            }
            for p in target.split(|b| *b == b'/').rev() {
                pending.push_front(p.to_vec());
            }
        } else {
            result.push(part);
        }
    }
    let mut bytes = vec![b'/'];
    for (i, part) in result.iter().enumerate() {
        if i != 0 {
            bytes.push(b'/');
        }
        bytes.extend(part);
    }
    Ok(bytes)
}

/// Paths are archive-relative, including hard link targets. Symbolic link
/// contents are opaque guest bytes. File offsets refer to the original source.
pub struct Index {
    entries: Vec<Entry>,
    links: BTreeMap<Vec<u8>, Vec<u8>>,
    names: BTreeSet<Vec<u8>>,
    total: u64,
    length: u64,
    limit: usize,
}
impl Index {
    pub fn new(vfs: &Vfs, length: u64) -> Self {
        Self {
            entries: Vec::new(),
            links: BTreeMap::new(),
            names: BTreeSet::new(),
            total: 0,
            length,
            limit: vfs.capacity().node_limit,
        }
    }
    pub fn push(&mut self, mut entry: Entry) -> Result<()> {
        entry.path = archive_path(&entry.path)?;
        if self.entries.len() >= self.limit || self.names.contains(&entry.path) {
            return Err("duplicate rootfs path or inode capacity exceeded".into());
        }
        entry.mode &= 0o7777;
        match &mut entry.kind {
            Kind::File { offset, size } => {
                if offset
                    .checked_add(*size)
                    .is_none_or(|end| end > self.length)
                {
                    return Err("truncated rootfs file".into());
                }
                self.total = self
                    .total
                    .checked_add(*size)
                    .ok_or("rootfs size overflow")?;
            }
            Kind::Hardlink(target) => *target = archive_path(target)?,
            Kind::Symlink(target) => {
                if target.is_empty() || target.contains(&0) || target.len() >= MAX_PATH {
                    return Err("invalid rootfs link target".into());
                }
                self.links.insert(entry.path.clone(), target.clone());
            }
            Kind::Device(kind, dev)
                if !matches!(*kind, 0o10000 | 0o20000 | 0o60000) || *dev > u32::MAX as u64 =>
            {
                return Err("invalid rootfs device".into())
            }
            Kind::Device(..) | Kind::Directory => (),
        }
        self.names.insert(entry.path.clone());
        self.entries.push(entry);
        Ok(())
    }
    pub fn install(self, input: &mut (impl Read + Seek), vfs: &mut Vfs) -> Result<()> {
        let Self {
            mut entries,
            links,
            total,
            names,
            ..
        } = self;
        drop(names);
        if total > vfs.capacity().available_bytes {
            return Err("rootfs exceeds available private storage".into());
        }
        let mut canonical = BTreeSet::new();
        for e in &mut entries {
            e.path = resolve(&e.path, false, &links)?;
            if !canonical.insert(e.path.clone()) {
                return Err("rootfs entries alias the same guest path".into());
            }
            if let Kind::Hardlink(target) = &mut e.kind {
                *target = resolve(target, false, &links)?;
            }
        }
        entries.sort_by_key(|e| {
            (
                match e.kind {
                    Kind::Directory => 0,
                    Kind::Hardlink(_) => 2,
                    _ => 1,
                },
                e.path.len(),
            )
        });
        let umask = vfs.set_umask(0);
        let result = (|| {
            let mut hardlinks = vec![];
            for e in &entries {
                if e.path == b"/" {
                    if !matches!(e.kind, Kind::Directory) {
                        return Err("rootfs root must be a directory".into());
                    }
                    continue;
                }
                let parent = &e.path[..e.path.iter().rposition(|b| *b == b'/').unwrap()];
                mkdirs(vfs, parent)?;
                if matches!(e.kind, Kind::Directory) {
                    mkdirs(vfs, &e.path)?;
                    continue;
                }
                // The fresh VFS supplies /dev/null. Replace that placeholder only
                // inside this unpublished guest store, using the image's inode.
                if vfs.stat_at_flags(AT_FDCWD, &e.path, true).is_ok() {
                    vfs.unlink_at(AT_FDCWD, &e.path, false)?;
                }
                match &e.kind {
                    Kind::File { offset, size } => {
                        input.seek(SeekFrom::Start(*offset))?;
                        if vfs.import_reader(
                            &e.path,
                            &mut (&mut *input).take(*size),
                            e.mode & 0o111 != 0,
                        )? != *size
                        {
                            return Err("truncated rootfs file".into());
                        }
                    }
                    Kind::Symlink(target) => vfs.symlink_at(target, AT_FDCWD, &e.path)?,
                    Kind::Device(kind, dev) => {
                        vfs.mknod_at(AT_FDCWD, &e.path, kind | e.mode, *dev)?
                    }
                    Kind::Hardlink(target) => {
                        hardlinks.push((e.path.as_slice(), target.as_slice()))
                    }
                    Kind::Directory => unreachable!(),
                }
            }
            while !hardlinks.is_empty() {
                let before = hardlinks.len();
                let mut next = vec![];
                for (path, target) in hardlinks {
                    match vfs.link_at(AT_FDCWD, target, AT_FDCWD, path) {
                        Ok(()) => (),
                        Err(crate::Errno(2)) => next.push((path, target)),
                        Err(e) => return Err(e.into()),
                    }
                }
                if next.len() == before {
                    return Err("missing or cyclic rootfs hardlink target".into());
                }
                hardlinks = next;
            }
            for e in entries.iter().rev() {
                vfs.chown_at(AT_FDCWD, &e.path, e.uid, e.gid, true)?;
                let symlink = matches!(e.kind, Kind::Symlink(_))
                    || (matches!(e.kind, Kind::Hardlink(_))
                        && u32::from_le_bytes(
                            vfs.stat_at_flags(AT_FDCWD, &e.path, true)?[16..20].try_into()?,
                        ) & 0o170000
                            == 0o120000);
                if !symlink {
                    vfs.chmod_at(AT_FDCWD, &e.path, e.mode)?;
                }
                vfs.set_times_flags(AT_FDCWD, Some(&e.path), Some([[e.mtime, 0]; 2]), 0x100)?;
            }
            vfs.sync()?;
            Ok(())
        })();
        vfs.set_umask(umask);
        result
    }
}
