// SPDX-License-Identifier: GPL-3.0-or-later
//! Handle-relative directory exports shared by Hosted and the Guest monitor.
//! Only native handles, never caller-supplied host paths, reach FUSE operations.
use crate::{fuse::NativeFilesystem, Errno};
use alloc::sync::Arc;
use core::time::Duration;
use std::{
    fs::{File, FileTimes},
    path::Path,
};
use trames_shared::{
    collections::HashMap,
    io,
    prelude::*,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};
type Result<T> = core::result::Result<T, Errno>;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::root;
#[cfg(windows)]
use windows::*;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix::*;

fn dirent(ino: u64, off: u64, kind: u32, name: &[u8]) -> Vec<u8> {
    let mut out = vec![0; (24 + name.len()).next_multiple_of(8)];
    put(&mut out, 0, ino);
    put(&mut out, 8, off);
    put32(&mut out, 16, name.len() as u32);
    put32(&mut out, 20, kind);
    out[24..24 + name.len()].copy_from_slice(name);
    out
}

fn put(b: &mut [u8], i: usize, n: impl Into<u64>) {
    b[i..i + 8].copy_from_slice(&n.into().to_le_bytes())
}
fn put32(b: &mut [u8], i: usize, n: u32) {
    b[i..i + 4].copy_from_slice(&n.to_le_bytes())
}
fn word(b: &[u8], i: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        b.get(i..i + 4).ok_or(Errno(22))?.try_into().unwrap(),
    ))
}
fn long(b: &[u8], i: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(
        b.get(i..i + 8).ok_or(Errno(22))?.try_into().unwrap(),
    ))
}
fn name(b: &[u8], offset: usize) -> Result<&[u8]> {
    b.get(offset..)
        .and_then(|v| v.strip_suffix(&[0]))
        .ok_or(Errno(22))
}
struct Open {
    file: File,
    entries: Option<Vec<Vec<u8>>>,
}
struct Node {
    file: Arc<File>,
    lookups: u64,
}
#[derive(Default)]
struct Table {
    nodes: HashMap<u64, Node>,
    opens: HashMap<u64, Arc<Open>>,
    next: u64,
}
pub struct Share {
    table: Mutex<Table>,
    readonly: bool,
}
impl Share {
    pub fn open_root(path: &Path, readonly: bool) -> io::Result<Self> {
        Ok(Self::new(root(path)?, readonly))
    }
    fn new(root: File, readonly: bool) -> Self {
        let mut table = Table::default();
        table.nodes.insert(
            1,
            Node {
                file: Arc::new(root),
                lookups: 1,
            },
        );
        Self {
            readonly,
            table: Mutex::new(table),
        }
    }
    fn file(&self, id: u64) -> Result<Arc<File>> {
        self.table
            .lock()
            .unwrap()
            .nodes
            .get(&id)
            .map(|n| n.file.clone())
            .ok_or(Errno(116))
    }
    fn opened(&self, b: &[u8]) -> Result<Arc<Open>> {
        self.table
            .lock()
            .unwrap()
            .opens
            .get(&long(b, 0)?)
            .cloned()
            .ok_or(Errno(9))
    }
    fn entry(&self, file: File) -> Result<Vec<u8>> {
        let i = info(&file)?;
        let id = identity(&i);
        if id <= 1 {
            return Err(Errno(75));
        }
        let mut out = vec![0; 128];
        put(&mut out, 0, id);
        out[40..].copy_from_slice(&attrs(&i, self.readonly));
        let mut t = self.table.lock().unwrap();
        let node = t.nodes.entry(id).or_insert_with(|| Node {
            file: Arc::new(file),
            lookups: 0,
        });
        node.lookups += 1;
        Ok(out)
    }
    fn open(&self, file: File, dir: bool) -> Result<Vec<u8>> {
        let entries = if dir { Some(directory(&file)?) } else { None };
        let mut t = self.table.lock().unwrap();
        t.next += 1;
        let fh = t.next;
        t.opens.insert(fh, Arc::new(Open { file, entries }));
        let mut out = vec![0; 16];
        put(&mut out, 0, fh);
        if !dir {
            put32(&mut out, 8, 1)
        } // FOPEN_DIRECT_IO: host writes visible without a cache timeout
        Ok(out)
    }
    fn access(&self, flags: u32) -> Result<u32> {
        if self.readonly && flags & (3 | 0x200) != 0 {
            return Err(Errno(30));
        }
        Ok(match flags & 3 {
            0 => FILE_GENERIC_READ,
            1 => FILE_GENERIC_WRITE,
            2 => FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            _ => return Err(Errno(22)),
        })
    }
}
impl NativeFilesystem for Share {
    fn request(&self, op: u32, id: u64, b: &[u8]) -> Result<Vec<u8>> {
        if self.readonly && matches!(op, 4 | 6 | 8..=13 | 16 | 21 | 24 | 35 | 43 | 45 | 47) {
            return Err(Errno(30));
        }
        match op {
            2 => {
                let mut t = self.table.lock().unwrap();
                if let Some(node) = t.nodes.get_mut(&id) {
                    node.lookups = node.lookups.saturating_sub(long(b, 0)?);
                    if id != 1 && node.lookups == 0 {
                        t.nodes.remove(&id);
                    }
                }
                return Ok(vec![]);
            }
            18 | 29 => {
                self.table.lock().unwrap().opens.remove(&long(b, 0)?);
                return Ok(vec![]);
            }
            25 | 30 => return Ok(vec![]),
            20 => {
                let opened = self.opened(b)?;
                if !self.readonly {
                    match opened.file.sync_all() {
                        Err(e) if !cfg!(windows) || e.raw_os_error() != Some(5) => {
                            return Err(errno(e))
                        }
                        _ => (),
                    }
                }
                return Ok(vec![]);
            }
            15 | 16 | 28 => {
                let opened = self.opened(b)?;
                let offset = long(b, 8)?;
                let size = word(b, 16)? as usize;
                if op == 28 {
                    let mut out = Vec::new();
                    for item in opened
                        .entries
                        .as_ref()
                        .ok_or(Errno(20))?
                        .iter()
                        .skip(offset as usize)
                    {
                        if out.len() + item.len() > size {
                            break;
                        }
                        out.extend_from_slice(item)
                    }
                    return Ok(out);
                }
                if op == 15 {
                    let mut out = vec![0; size];
                    let n = read_at(&opened.file, &mut out, offset).map_err(errno)?;
                    out.truncate(n);
                    return Ok(out);
                }
                let data = b.get(40..40 + size).ok_or(Errno(22))?;
                let n = write_at(&opened.file, data, offset).map_err(errno)?;
                return Ok((n as u64).to_le_bytes().to_vec());
            }
            _ => (),
        }
        let file = self.file(id)?;
        match op {
            1 => self.entry(child(&file, name(b, 0)?, lookup(self.readonly), None)?),
            3 | 4 => {
                if op == 4 {
                    let valid = word(b, 0)?;
                    if valid & 7 != 0 {
                        return Err(Errno(95));
                    }
                    if valid & 8 != 0 {
                        reopen(&file, FILE_GENERIC_WRITE)?
                            .set_len(long(b, 16)?)
                            .map_err(errno)?;
                    }
                    if valid & 0x1b0 != 0 {
                        let mut times = FileTimes::new();
                        for (bit, at, ns) in [(16, 32, 56), (32, 40, 60)] {
                            if valid & bit == 0 {
                                continue;
                            }
                            let t = if valid & (bit << 3) != 0 {
                                SystemTime::now()
                            } else {
                                let nanos = word(b, ns)?;
                                if nanos >= 1_000_000_000 {
                                    return Err(Errno(22));
                                }
                                UNIX_EPOCH
                                    .checked_add(Duration::new(long(b, at)?, nanos))
                                    .ok_or(Errno(75))?
                            };
                            times = if bit == 16 {
                                times.set_accessed(t)
                            } else {
                                times.set_modified(t)
                            };
                        }
                        reopen(&file, FILE_WRITE_ATTRIBUTES | FILE_READ_ATTRIBUTES)?
                            .set_times(times)
                            .map_err(errno)?;
                    }
                }
                let mut out = vec![0; 104];
                out[16..].copy_from_slice(&attrs(&info(&file)?, self.readonly));
                Ok(out)
            }
            8 | 9 => {
                if op == 8 && word(b, 0)? & 0o170000 != 0o100000 {
                    return Err(Errno(95));
                }
                self.entry(child(
                    &file,
                    name(b, if op == 8 { 16 } else { 8 })?,
                    0,
                    Some(op == 9),
                )?)
            }
            10 | 11 => {
                remove(&file, name(b, 0)?, op == 11)?;
                Ok(vec![])
            }
            12 | 45 => {
                let dest = self.file(long(b, 0)?)?;
                let flags = if op == 45 { word(b, 8)? } else { 0 };
                if flags > 1 {
                    return Err(Errno(95));
                }
                let names = name(b, if op == 45 { 16 } else { 8 })?;
                let split = names.iter().position(|&x| x == 0).ok_or(Errno(22))?;
                rename(
                    &file,
                    &names[..split],
                    &dest,
                    &names[split + 1..],
                    flags == 0,
                )?;
                Ok(vec![])
            }
            14 => {
                let flags = word(b, 0)?;
                let handle = reopen(&file, self.access(flags)?)?;
                if flags & 0x200 != 0 {
                    handle.set_len(0).map_err(errno)?
                }
                self.open(handle, false)
            }
            17 => volume(&file),
            27 => self.open(file.try_clone().map_err(errno)?, true),
            34 => {
                if self.readonly && word(b, 0)? & 2 != 0 {
                    Err(Errno(30))
                } else {
                    Ok(vec![])
                }
            }
            35 => {
                let f = child(&file, name(b, 16)?, self.access(word(b, 0)?)?, Some(false))?;
                let mut out = self.entry(f.try_clone().map_err(errno)?)?;
                out.extend(self.open(f, false)?);
                Ok(out)
            }
            _ => Err(Errno(38)),
        }
    }
}
