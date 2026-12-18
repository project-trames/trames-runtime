// SPDX-License-Identifier: GPL-3.0-or-later
//! Privileged endpoint of a private-volume grant. The table holds only
//! device handles. Lookup retains the object before any blocking operation.
use super::*;
use crate::storage::{host_errno, native_store::Native};
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicU64, Ordering};
use parking_lot::{Mutex, RwLock};
use std::path::Path;

type Keys = Box<dyn Iterator<Item = Result<Key>> + Send>;
enum Handle {
    Reader(Mutex<Box<dyn Read + Send>>),
    Record(Mutex<Box<dyn RecordIo>>),
    Object(Arc<dyn ObjectIo>, bool),
    Scan(Mutex<Keys>),
}
pub struct Device {
    handles: RwLock<BTreeMap<u64, Arc<Handle>>>,
    next: AtomicU64,
    installation: RwLock<()>,
    // Drop the exclusive lock after the final handle.
    store: Native,
}
impl Device {
    /// A new grant must be a private staging directory, never an existing
    /// environment. An existing grant must already have its manifest.
    pub fn open(path: &Path, owner_lock: Option<&Path>, initialize: bool) -> Result<Self> {
        if !initialize && !path.try_exists().map_err(host_errno)? {
            return Err(Errno(2));
        }
        let mut store = Native::open(path, owner_lock)?;
        if initialize {
            store.begin_install()?;
        } else if store.info(Key::Manifest)?.is_none() {
            return Err(Errno(2));
        }
        Ok(Self {
            store,
            next: AtomicU64::new(1),
            installation: RwLock::default(),
            handles: RwLock::default(),
        })
    }

    /// Caller owns this request and the exact transferred prefix of an
    /// independently bounded buffer. No references survive this call.
    pub fn submit(&self, packet: &mut Packet, window: &mut [u8]) {
        packet.reply = [0; 3];
        let result = usize::try_from(packet.length)
            .ok()
            .and_then(|n| window.get_mut(..n))
            .ok_or(Errno(22))
            .and_then(|data| self.execute(packet.request, data));
        packet.error = match result {
            Ok(reply) => {
                packet.reply = reply;
                0
            }
            Err(e) => e.0.into(),
        };
    }
    fn insert(&self, h: Handle) -> Result<[u64; 3]> {
        let id = self
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| Errno(75))?;
        let h = Arc::new(h);
        self.handles.write().insert(id, h);
        Ok([id, 0, 0])
    }
    fn info_words(&self, key: Key) -> Result<[u64; 3]> {
        Ok(match self.store.info(key)? {
            None => [0; 3],
            Some(Info {
                length,
                reserved: Some(end),
                ..
            }) => [3, length, end],
            Some(Info { length, blocks, .. }) => [
                1 + blocks.is_some() as u64,
                length,
                blocks.unwrap_or_default(),
            ],
        })
    }
    fn execute(&self, r: Request, data: &mut [u8]) -> Result<[u64; 3]> {
        let [a, b, c] = r.args;
        let key = || decode(r.key);
        let inode = || match key()? {
            Key::Data(i) => Ok(i),
            _ => Err(Errno(22)),
        };
        if !data.is_empty()
            && !matches!(
                r.op,
                READ | WRITE | READ_AT | WRITE_AT | NEXT | DATA_INFO | READ_ONCE | WRITE_ONCE
            )
        {
            return Err(Errno(22));
        }
        let done = Ok([0; 3]);
        if r.is_install_publication() {
            if r.handle != 0 || r.args != [0; 3] || r.key != [0; 3] || r.target != [0; 3] {
                return Err(Errno(22));
            }
            let _exclusive = self.installation.try_write().ok_or(Errno(16))?;
            self.store.publish_install()?;
            return done;
        }
        // Only the unpublished grant needs exclusion against publication.
        // All requests after the rename bypass the installation lock.
        let _install = self.store.installing().then(|| self.installation.read());
        match r.op {
            SPACE => {
                return Ok(self
                    .store
                    .space()
                    .map_or([0; 3], |s| [s.total_bytes, s.available_bytes, 0]))
            }
            FEATURES => {
                return Ok([
                    VERSION,
                    self.store.sync_needs_write() as u64,
                    self.store.installing() as u64,
                ])
            }
            EXTENSIONS => return Ok([BATCH_IO, 0, 0]),
            INFO => return self.info_words(key()?),
            DATA_INFO if !data.is_empty() && data.len().is_multiple_of(24) => {
                for slot in data.chunks_exact_mut(24) {
                    let ino = u64::from_le_bytes(slot[..8].try_into().unwrap());
                    let words = self.info_words(Key::Data(ino))?;
                    for (dst, word) in slot.chunks_exact_mut(8).zip(words) {
                        dst.copy_from_slice(&word.to_le_bytes());
                    }
                }
                return Ok([data.len() as u64, 0, 0]);
            }
            READ_ONCE | WRITE_ONCE | SYNC_ONCE if r.handle == 0 && b == 0 && c == 0 => {
                let write = match r.op {
                    READ_ONCE => false,
                    WRITE_ONCE => true,
                    SYNC_ONCE if a <= 1 => self.store.sync_needs_write(),
                    _ => return Err(Errno(22)),
                };
                let file = self.store.open_object(inode()?, write)?;
                let n = match r.op {
                    READ_ONCE => file.read_at(data, a).map_err(host_errno)?,
                    WRITE_ONCE => file.write_at(data, a).map_err(host_errno)?,
                    _ => {
                        file.sync(a == 1)?;
                        0
                    }
                };
                return Ok([n as u64, 0, 0]);
            }
            VISIT => return self.insert(Handle::Scan(Mutex::new(Box::new(self.store.keys()?)))),
            CREATE => {
                return self.insert(Handle::Object(self.store.create_object(inode()?)?, true))
            }
            OPEN if a <= 1 => {
                return self.insert(Handle::Object(
                    self.store.open_object(inode()?, a == 1)?,
                    a == 1,
                ))
            }
            READER => return self.insert(Handle::Reader(Mutex::new(self.store.read(key()?)?))),
            RECORD => return self.insert(Handle::Record(Mutex::new(self.store.record(key()?)?))),
            REMOVE => self.store.remove(key()?)?,
            LINK => self.store.link(key()?, decode(r.target)?)?,
            RENAME => self.store.rename(key()?, decode(r.target)?)?,
            SYNC_FILE => self.store.sync_file(key()?)?,
            SYNC_DIR if a <= 1 => self.store.sync_directory(if a == 0 {
                Directory::Root
            } else {
                Directory::Objects
            })?,
            CLOSE => {
                let old = self.handles.write().remove(&r.handle);
                drop(old.ok_or(Errno(9))?);
            }
            NEXT | READ | WRITE | SEEK | SET_LEN | SYNC | READ_AT | WRITE_AT | BLOCKS | RESERVE
            | RANGE => {
                let h = self
                    .handles
                    .read()
                    .get(&r.handle)
                    .cloned()
                    .ok_or(Errno(9))?;
                let n = match (r.op, h.as_ref()) {
                    (NEXT, Handle::Scan(scan)) if data.len() >= 24 => {
                        let mut iter = scan.lock();
                        let mut n = 0;
                        for chunk in data.chunks_exact_mut(24) {
                            let Some(key) = iter.next() else { break };
                            for (word, number) in chunk.chunks_exact_mut(8).zip(encode(key?)) {
                                word.copy_from_slice(&number.to_le_bytes());
                            }
                            n += 24;
                        }
                        n
                    }
                    (READ, Handle::Reader(f)) => f.lock().read(data).map_err(host_errno)?,
                    (WRITE, Handle::Record(f)) => f.lock().write(data).map_err(host_errno)?,
                    (SEEK, Handle::Record(f)) => {
                        let position = match a {
                            0 => SeekFrom::Start(b),
                            1 => SeekFrom::Current(b as i64),
                            2 => SeekFrom::End(b as i64),
                            _ => return Err(Errno(22)),
                        };
                        return Ok([f.lock().seek(position).map_err(host_errno)?, 0, 0]);
                    }
                    (SET_LEN, Handle::Record(f)) => {
                        f.lock().set_len(a).map_err(host_errno)?;
                        0
                    }
                    (SYNC, Handle::Record(f)) if a == 2 => {
                        f.lock().flush().map_err(host_errno)?;
                        0
                    }
                    (SYNC, Handle::Record(f)) if a == 0 => {
                        f.lock().sync_all().map_err(host_errno)?;
                        0
                    }
                    (READ_AT, Handle::Object(f, _)) => f.read_at(data, a).map_err(host_errno)?,
                    (WRITE_AT, Handle::Object(f, true)) => {
                        f.write_at(data, a).map_err(host_errno)?
                    }
                    (SET_LEN, Handle::Object(f, true)) => {
                        f.set_len(a).map_err(host_errno)?;
                        0
                    }
                    (BLOCKS, Handle::Object(f, _)) => return Ok([f.blocks()?, 0, 0]),
                    (RESERVE, Handle::Object(f, true)) if a <= b && b <= i64::MAX as u64 => {
                        f.reserve(a, b)?;
                        0
                    }
                    (SYNC, Handle::Object(f, _)) if a <= 1 => {
                        f.sync(a == 1)?;
                        0
                    }
                    (RANGE, Handle::Object(f, _))
                        if c <= 7 && a.checked_add(b).is_some_and(|v| v <= i64::MAX as u64) =>
                    {
                        f.sync_range(a, b, c as u32)?;
                        0
                    }
                    _ => return Err(Errno(9)),
                };
                return Ok([n as u64, 0, 0]);
            }
            _ => return Err(Errno(22)),
        }
        done
    }
}
