// SPDX-License-Identifier: GPL-3.0-or-later
//! Privileged endpoint of a private-volume grant. The table holds only
//! device handles. Lookup retains the object before any blocking operation.
use super::*;
use crate::storage::{host_errno, native_store::Native};
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicU64, Ordering};
use parking_lot::{Mutex, RwLock};
use std::path::Path;

type Keys = core::iter::Peekable<Box<dyn Iterator<Item = Result<Key>> + Send>>;
fn keys_window(iter: &mut Keys, data: &mut [u8]) -> Result<usize> {
    let mut n = 0;
    for chunk in data.chunks_exact_mut(24) {
        let Some(key) = iter.next() else { break };
        for (word, number) in chunk.chunks_exact_mut(8).zip(encode(key?)) {
            word.copy_from_slice(&number.to_le_bytes());
        }
        n += 24;
    }
    Ok(n)
}

struct Metadata {
    file: Box<dyn Read + Send>,
    length: u64,
    remaining: u64,
}
impl Metadata {
    fn fill(&mut self, data: &mut [u8]) -> Result<(usize, bool, u64)> {
        let n = self.remaining.min(data.len() as u64) as usize;
        self.file.read_exact(&mut data[..n]).map_err(host_errno)?;
        self.remaining -= n as u64;
        if self.remaining == 0 && self.file.read(&mut [0]).map_err(host_errno)? != 0 {
            return Err(Errno(5));
        }
        Ok((
            n,
            self.remaining != 0,
            self.length.checked_add(1).ok_or(Errno(75))?,
        ))
    }
}
fn positioned(id: u64, result: Position) -> [u64; 3] {
    match result {
        Position::Ready(end) => [id, POSITIONED, end],
        Position::Unsynced(_, e) => [id, UNSYNCED, e.0.into()],
        Position::Unknown(e) => [id, UNCERTAIN, e.0.into()],
    }
}

enum Handle {
    Manifest(Mutex<Option<manifest::Pending>>),
    Reader(Mutex<Box<dyn Read + Send>>),
    Record(Mutex<Box<dyn RecordIo>>),
    Object(Arc<dyn ObjectIo>, bool),
    Scan(Mutex<Keys>),
    Metadata(Mutex<Metadata>),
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
    #[cfg(test)]
    pub(crate) fn open_handles(&self) -> usize {
        self.handles.read().len()
    }
    fn next_id(&self) -> Result<u64> {
        self.next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| Errno(75))
    }
    fn insert(&self, h: Handle) -> Result<[u64; 3]> {
        let id = self.next_id()?;
        let h = Arc::new(h);
        self.handles.write().insert(id, h);
        Ok([id, 0, 0])
    }
    fn scan(&self) -> Result<Handle> {
        let keys: Box<dyn Iterator<Item = Result<Key>> + Send> = Box::new(self.store.keys()?);
        Ok(Handle::Scan(Mutex::new(keys.peekable())))
    }
    // Never keep a device-table lock across native I/O. A single-window
    // result needs neither a table entry nor a separate end/close request.
    fn window(&self, r: Request, data: &mut [u8]) -> Result<[u64; 3]> {
        let mut first = None;
        let pinned;
        let handle = if r.handle != 0 {
            pinned = self
                .handles
                .read()
                .get(&r.handle)
                .cloned()
                .ok_or(Errno(9))?;
            pinned.as_ref()
        } else {
            first.insert(match r.op {
                VISIT => self.scan()?,
                READER => {
                    let key = decode(r.key)?;
                    if !matches!(key, Key::Manifest | Key::Journal) {
                        return Err(Errno(22));
                    }
                    let Some(info) = self.store.info(key)? else {
                        return Ok([0; 3]);
                    };
                    if info.length == 0 {
                        return Ok([0, 0, 1]);
                    }
                    Handle::Metadata(Mutex::new(Metadata {
                        file: self.store.read(key)?,
                        length: info.length,
                        remaining: info.length,
                    }))
                }
                _ => return Err(Errno(22)),
            })
        };
        let (n, more, tag) = match (r.op, handle) {
            (VISIT, Handle::Scan(scan)) if data.len().is_multiple_of(24) => {
                let mut iter = scan.lock();
                let n = keys_window(&mut iter, data)?;
                (n, iter.peek().is_some(), 0)
            }
            (READER, Handle::Metadata(file)) => file.lock().fill(data)?,
            _ => return Err(Errno(9)),
        };
        let next = if more {
            if r.handle == 0 {
                self.insert(first.expect("new cursor"))?[0]
            } else {
                r.handle
            }
        } else {
            if r.handle != 0 {
                self.handles.write().remove(&r.handle);
            }
            0
        };
        Ok([n as u64, next, tag])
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
    // A cursor owns only the temporary file, never a caller pointer or an
    // entire image. Detach it before physical I/O, including on the last chunk.
    fn replace_manifest(&self, r: Request, bytes: &[u8]) -> Result<[u64; 3]> {
        let [total, offset, objects] = r.args;
        let end = offset.checked_add(bytes.len() as u64).ok_or(Errno(22))?;
        if bytes.is_empty()
            || total > i64::MAX as u64
            || end > total
            || objects > 1
            || (offset == 0) != (r.handle == 0)
            || r.key != [0; 3]
            || r.target != [0; 3]
        {
            return Err(Errno(22));
        }
        let mut id = r.handle;
        let mut pending = if id == 0 {
            if end != total {
                id = self.next_id()?;
            }
            match manifest::Pending::begin(&self.store, total as usize, objects == 1) {
                Ok(file) => file,
                Err(e) => return Ok([NOT_STARTED, 0, e.0.into()]),
            }
        } else {
            let mut handles = self.handles.write();
            let Handle::Manifest(slot) = handles.get(&id).ok_or(Errno(9))?.as_ref() else {
                return Err(Errno(9));
            };
            let file = slot.lock().take().ok_or(Errno(9))?;
            handles.remove(&id);
            drop(handles);
            if file.written as u64 != offset
                || file.total as u64 != total
                || file.objects != (objects == 1)
            {
                file.abort(&self.store);
                return Err(Errno(22));
            }
            file
        };
        if let Err(e) = pending.append(bytes) {
            let n = pending.written as u64;
            pending.abort(&self.store);
            return Ok([REJECTED, n, e.0.into()]);
        }
        if end != total {
            let handle = Arc::new(Handle::Manifest(Mutex::new(Some(pending))));
            self.handles.write().insert(id, handle);
            return Ok([MORE, end, id]);
        }
        if let Err(e) = pending.finish(&self.store) {
            return Ok([REJECTED, end, e.0.into()]);
        }
        Ok(match self.store.sync_directory(Directory::Root) {
            Ok(()) => [DURABLE, end, 0],
            Err(e) => [RENAMED, end, e.0.into()],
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
                READ | WRITE
                    | READ_AT
                    | WRITE_AT
                    | NEXT
                    | REPLACE_MANIFEST
                    | DATA_INFO
                    | READ_ONCE
                    | WRITE_ONCE
                    | VISIT
                    | READER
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
                    self.store.sync_needs_write() as u64 | (a & OPTIONAL),
                    self.store.installing() as u64,
                ])
            }
            REPLACE_MANIFEST => return self.replace_manifest(r, data),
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
            READ_ONCE | WRITE_ONCE | SYNC_ONCE if r.handle == 0 && c == 0 => {
                let write = match r.op {
                    READ_ONCE if b == 0 => false,
                    WRITE_ONCE if b == 0 || b == RETAIN_WRITER => true,
                    SYNC_ONCE if a <= 1 && b == 0 => self.store.sync_needs_write(),
                    _ => return Err(Errno(22)),
                };
                let file = self.store.open_object(inode()?, write)?;
                // Allocate the ID before committing any bytes. Do not publish
                // a handle on failure or keep the table locked over the write.
                let id = if b == RETAIN_WRITER {
                    self.next_id()?
                } else {
                    0
                };
                let n = match r.op {
                    READ_ONCE => file.read_at(data, a).map_err(host_errno)?,
                    WRITE_ONCE => file.write_at(data, a).map_err(host_errno)?,
                    _ => {
                        file.sync(a == 1)?;
                        0
                    }
                };
                if id != 0 {
                    let h = Arc::new(Handle::Object(file, true));
                    self.handles.write().insert(id, h);
                }
                return Ok([n as u64, id, 0]);
            }
            VISIT | READER if !data.is_empty() => return self.window(r, data),
            BLOCKS if r.handle == 0 => {
                let ino = inode()?;
                let blocks = match self.store.data_blocks(ino)? {
                    Some(n) => n,
                    None => self.store.open_object(ino, false)?.blocks()?,
                };
                return Ok([blocks, 0, 0]);
            }
            VISIT => return self.insert(self.scan()?),
            CREATE_ONCE if r.handle == 0 && r.args == [0; 3] && data.is_empty() => {
                // The exclusive store grant already pins the object. Do not
                // install an open handle just to transfer it back for CLOSE.
                drop(self.store.create_object(inode()?)?);
                return Ok([0; 3]);
            }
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
            RECORD if a == JOURNAL_IO => {
                if b > 1 || c != 0 || r.handle != 0 || r.target != [0; 3] || key()? != Key::Journal
                {
                    return Err(Errno(22));
                }
                let (file, result) = self.store.open_journal(b != 0)?;
                let [id, _, _] = self.insert(Handle::Record(Mutex::new(file)))?;
                return Ok(positioned(id, result));
            }
            RECORD if r.args == [0; 3] => {
                return self.insert(Handle::Record(Mutex::new(self.store.record(key()?)?)))
            }
            REMOVE => self.store.remove(key()?)?,
            LINK => self.store.link(key()?, decode(r.target)?)?,
            RENAME => self.store.rename(key()?, decode(r.target)?)?,
            SYNC_FILE => self.store.sync_file(key()?)?,
            SYNC_DIR if a == SYNC_BOTH_DISCARD_TEMP => {
                if r.handle != 0
                    || b != 0
                    || c != 0
                    || r.target != [0; 3]
                    || key()? != Key::PendingManifest
                    || self.store.installing()
                {
                    return Err(Errno(22));
                }
                self.store.sync_without_pending_manifest()?;
                return Ok([ORDERED_SYNC, 0, 0]);
            }
            SYNC_DIR if a <= 1 => self.store.sync_directory(if a == 0 {
                Directory::Root
            } else {
                Directory::Objects
            })?,
            CLOSE => {
                let old = self.handles.write().remove(&r.handle);
                if let Handle::Manifest(slot) = old.ok_or(Errno(9))?.as_ref() {
                    if let Some(file) = slot.lock().take() {
                        file.abort(&self.store);
                    }
                }
            }
            NEXT | READ | WRITE | SEEK | SET_LEN | SYNC | READ_AT | WRITE_AT | BLOCKS | RESERVE
            | RANGE => {
                let h = self
                    .handles
                    .read()
                    .get(&r.handle)
                    .cloned()
                    .ok_or(Errno(9))?;
                if r.op == SET_LEN && (b != 0 || c != 0) {
                    if b != JOURNAL_IO
                        || c > 1
                        || a > i64::MAX as u64
                        || r.key != [0; 3]
                        || r.target != [0; 3]
                    {
                        return Err(Errno(22));
                    }
                    let Handle::Record(file) = h.as_ref() else {
                        return Err(Errno(9));
                    };
                    return Ok(positioned(0, file.lock().resize_at(a, c == 1)));
                }
                let n = match (r.op, h.as_ref()) {
                    (NEXT, Handle::Scan(scan)) if data.len() >= 24 => {
                        keys_window(&mut scan.lock(), data)?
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
