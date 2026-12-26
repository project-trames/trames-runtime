// SPDX-License-Identifier: GPL-3.0-or-later
//! Physical store transport. No Linux syscall, path, fd or pointer is on
//! the wire. Each successful open is owned until CLOSE or device detach.
use super::*;
use trames_shared::io::SeekFrom;
mod cursor;
#[cfg(any(target_os = "none", test))]
pub use cursor::{Opening, Upload};

#[cfg(not(target_os = "none"))]
mod host;
#[cfg(test)]
mod manifest_tests;
#[cfg(test)]
mod mutation_tests;
#[cfg(not(target_os = "none"))]
pub use host::Device;

pub const VERSION: u64 = 0x54524d5344534b32;
const INFO: u64 = 1;
const VISIT: u64 = 2;
const NEXT: u64 = 3;
const CREATE: u64 = 4;
const OPEN: u64 = 5;
const READER: u64 = 6;
const RECORD: u64 = 7;
const REMOVE: u64 = 8;
const LINK: u64 = 9;
const RENAME: u64 = 10;
const SYNC_FILE: u64 = 11;
const SYNC_DIR: u64 = 12;
const READ: u64 = 13;
const WRITE: u64 = 14;
const SEEK: u64 = 15;
const SET_LEN: u64 = 16;
const SYNC: u64 = 17;
const READ_AT: u64 = 18;
const WRITE_AT: u64 = 19;
const BLOCKS: u64 = 20;
const RESERVE: u64 = 21;
const RANGE: u64 = 22;
const CLOSE: u64 = 23;
const FEATURES: u64 = 24;
const SPACE: u64 = 25;
const PUBLISH_INSTALL: u64 = 26;
// Optional extension to the existing board ABI. Old monitors reject the
// discovery request before any mutation. Never retry a submitted operation.
const EXTENSIONS: u64 = 27;
const DATA_INFO: u64 = 28;
const READ_ONCE: u64 = 29;
const WRITE_ONCE: u64 = 30;
// First positioned write may return the opened object in reply[1].
const RETAIN_WRITER: u64 = 1;
const SYNC_ONCE: u64 = 31;
const BATCH_IO: u64 = 1;
// Opt in through an unused FEATURES argument. Old monitors ignore it and
// return the original boolean. Old guests never receive extended replies.
const STREAM_IO: u64 = 1 << 32;
const ORDERED_SYNC: u64 = 1 << 33;
const JOURNAL_IO: u64 = 1 << 34;
const MANIFEST_IO: u64 = 1 << 35;
const OBJECT_IO: u64 = 1 << 36;
const OPTIONAL: u64 = STREAM_IO | ORDERED_SYNC | JOURNAL_IO | MANIFEST_IO | OBJECT_IO;
const REPLACE_MANIFEST: u64 = 32;
const CREATE_ONCE: u64 = 33;
const MORE: u64 = MANIFEST_IO;
const NOT_STARTED: u64 = MANIFEST_IO | 1;
const REJECTED: u64 = MANIFEST_IO | 2;
const RENAMED: u64 = MANIFEST_IO | 3;
const DURABLE: u64 = MANIFEST_IO | 4;
// Journal replies carry a handle (zero for resize), an explicit completion
// stage and either the resulting cursor or a nonzero errno.
const POSITIONED: u64 = JOURNAL_IO;
const UNSYNCED: u64 = JOURNAL_IO | 1;
const UNCERTAIN: u64 = JOURNAL_IO | 2;

fn position(tag: u64, value: u64, expected: Option<u64>, sync: bool) -> Position {
    match (tag, value) {
        (POSITIONED, end) if end <= i64::MAX as u64 && expected.is_none_or(|n| n == end) => {
            Position::Ready(end)
        }
        (UNSYNCED, 1..=0xffff_ffff) if sync => {
            Position::Unsynced(expected.unwrap_or(0), Errno(value as u32))
        }
        (UNCERTAIN, 1..=0xffff_ffff) => Position::Unknown(Errno(value as u32)),
        _ => Position::Unknown(Errno(5)),
    }
}
const SYNC_BOTH_DISCARD_TEMP: u64 = 2;

fn decode_info(key: Key, [kind, length, blocks]: [u64; 3]) -> Result<Option<Info>> {
    match kind {
        0 if length == 0 && blocks == 0 => Ok(None),
        1 | 2 => Ok(Some(Info {
            length,
            blocks: (kind == 2).then_some(blocks),
            reserved: None,
        })),
        3 if matches!(key, Key::Data(_)) && length <= blocks && blocks <= i64::MAX as u64 => {
            Ok(Some(Info {
                length,
                blocks: None,
                reserved: Some(blocks),
            }))
        }
        _ => Err(Errno(5)),
    }
}

type Encoded = [u64; 3];
fn encode(key: Key) -> Encoded {
    match key {
        Key::Manifest => [1, 0, 0],
        Key::PendingManifest => [2, 0, 0],
        Key::Journal => [3, 0, 0],
        Key::Data(n) => [4, n, 0],
        Key::Grant(n) => [5, n, 0],
        Key::PendingGrant(n) => [6, n, 0],
        Key::Staged(n, id, stage) => [
            match stage {
                Stage::New => 7,
                Stage::Old => 8,
                Stage::Publish => 9,
            },
            n,
            id,
        ],
    }
}
fn decode(key: Encoded) -> Result<Key> {
    Ok(match key {
        [1, 0, 0] => Key::Manifest,
        [2, 0, 0] => Key::PendingManifest,
        [3, 0, 0] => Key::Journal,
        [4, n, 0] => Key::Data(n),
        [5, n, 0] => Key::Grant(n),
        [6, n, 0] => Key::PendingGrant(n),
        [7, n, id] => Key::Staged(n, id, Stage::New),
        [8, n, id] => Key::Staged(n, id, Stage::Old),
        [9, n, id] => Key::Staged(n, id, Stage::Publish),
        _ => return Err(Errno(22)),
    })
}

/// Little-endian 64-bit board ABI. Every bit pattern is representable.
/// Following the header are exactly `length` bytes in the selected direction.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Request {
    op: u64,
    handle: u64,
    args: [u64; 3],
    key: Encoded,
    target: Encoded,
}
// A separate device class shares only the synchronous transfer window.
// Handles are indices into the monitor's immutable per-launch export list.
const EXPORT: u64 = 0x54524d5346533031;
impl Request {
    pub fn export(index: u64, opcode: u32, node: u64, length: usize) -> Self {
        Self {
            handle: index,
            args: [opcode.into(), node, length as u64],
            ..Self::new(EXPORT)
        }
    }
    pub fn export_args(&self) -> Option<(u64, [u64; 3])> {
        (self.op == EXPORT).then_some((self.handle, self.args))
    }
    #[cfg(test)]
    pub(crate) fn reopens_object(&self) -> bool {
        matches!(self.op, OPEN | READ_ONCE | WRITE_ONCE | SYNC_ONCE)
    }
    #[cfg(test)]
    pub(crate) fn sync_target(&self) -> Option<Option<Key>> {
        match self.op {
            SYNC_FILE => Some(Some(decode(self.key).unwrap())),
            SYNC_DIR if self.args[0] == SYNC_BOTH_DISCARD_TEMP => Some(None),
            _ => None,
        }
    }
    pub fn is_install_publication(&self) -> bool {
        self.op == PUBLISH_INSTALL
    }
    fn new(op: u64) -> Self {
        Self {
            op,
            ..Self::default()
        }
    }
    fn key(op: u64, key: Key) -> Self {
        Self {
            key: encode(key),
            ..Self::new(op)
        }
    }
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Packet {
    pub request: Request,
    pub length: u64,
    pub error: u64,
    pub reply: [u64; 3],
}
pub enum Payload<'a> {
    None,
    Read(&'a mut [u8]),
    Write(&'a [u8]),
    /// Initialized request slots are overwritten by an equal-size response.
    Exchange(&'a mut [u8]),
}
#[cfg(any(target_os = "none", test))]
mod lanes;
#[cfg(any(target_os = "none", test))]
pub use lanes::{LaneQueue, MAX_WRITE, PAGE_LANE};
#[cfg(any(target_os = "none", test))]
mod submission;
#[cfg(any(target_os = "none", test))]
pub use submission::Submission;
#[cfg(any(target_os = "none", test))]
pub(crate) use submission::PAYLOAD;
pub trait Channel: Send + Sync {
    /// A rejected submission has no physical effect. A busy lane returns
    /// the operation that must finish before it is available again.
    #[cfg(any(target_os = "none", test))]
    fn async_pages(&self) -> bool {
        false
    }
    /// Mutation support is negotiated independently. A legacy monitor must
    /// never be sent a new operation and retried on the old window.
    #[cfg(any(target_os = "none", test))]
    fn async_writes(&self) -> bool {
        false
    }
    #[cfg(any(target_os = "none", test))]
    fn max_write_payload(&self) -> usize {
        self.max_payload().min(PAYLOAD)
    }
    /// The last reference can disappear in a completion or during teardown.
    /// Only a live queue can take responsibility for the close without a waiter.
    #[cfg(any(target_os = "none", test))]
    fn retire_writer(&self, _id: u64) -> bool {
        false
    }
    #[cfg(any(target_os = "none", test))]
    fn submit(
        &self,
        _request: Request,
        _input: &[u8],
        _operation: Arc<Submission>,
    ) -> core::result::Result<(), Arc<Submission>> {
        unreachable!("no page channel")
    }
    /// Publish a contiguous read prefix. Only the demand page can wait for
    /// capacity. Unaccepted speculative requests are dropped by the caller.
    #[cfg(any(target_os = "none", test))]
    fn submit_reads(
        &self,
        reads: &[Arc<Submission>],
    ) -> core::result::Result<usize, Arc<Submission>> {
        self.submit(reads[0].request(), &[], reads[0].clone())?;
        Ok(1)
    }
    /// Negotiated transfer granularity, independent of the size of an I/O.
    fn max_payload(&self) -> usize;
    /// A successful transfer returns exactly one completion. Never retry a
    /// submitted mutation on loss of the device. Short I/O is observable.
    fn exchange(&self, request: Request, payload: Payload<'_>) -> Result<[u64; 3]>;
}

#[derive(Clone)]
pub struct Remote {
    channel: Arc<dyn Channel>,
    write_sync: bool,
    batch: bool,
    streams: bool,
    ordered_sync: bool,
    manifest_io: bool,
    journal_io: bool,
    #[cfg(any(target_os = "none", test))]
    object_io: bool,
}
#[derive(PartialEq, Eq)]
enum LeaseKind {
    Direct,
    Journal,
    #[cfg(any(target_os = "none", test))]
    Writer,
}
struct Lease {
    channel: Arc<dyn Channel>,
    id: u64,
    kind: LeaseKind,
}
impl Remote {
    pub fn attach(channel: Arc<dyn Channel>, initialize: bool) -> Result<Self> {
        if channel.max_payload() < 24 {
            return Err(Errno(22));
        }
        let mut hello = Request::new(FEATURES);
        hello.args[0] = OPTIONAL;
        let [version, flags, staging] = channel.exchange(hello, Payload::None)?;
        let streams = flags & STREAM_IO != 0;
        let write_sync = flags & !OPTIONAL;
        if version != VERSION || write_sync > 1 || staging != u64::from(initialize) {
            return Err(Errno(71));
        }
        let batch = streams
            || match channel.exchange(Request::new(EXTENSIONS), Payload::None) {
                Ok([features, _, _]) => features & BATCH_IO != 0,
                Err(Errno(22)) => false,
                Err(e) => return Err(e),
            };
        Ok(Self {
            batch,
            streams,
            journal_io: flags & JOURNAL_IO != 0,
            #[cfg(any(target_os = "none", test))]
            object_io: flags & OBJECT_IO != 0,
            manifest_io: flags & MANIFEST_IO != 0,
            ordered_sync: !initialize && flags & ORDERED_SYNC != 0,
            channel,
            write_sync: write_sync != 0,
        })
    }
    /// Publish a fully synchronized first boot. A lost acknowledgement
    /// must be resolved by reopening the volume, never by replaying install.
    pub fn publish_install(self) -> Result<()> {
        self.call(Request::new(PUBLISH_INSTALL)).map(|_| ())
    }
    fn call(&self, r: Request) -> Result<[u64; 3]> {
        self.channel.exchange(r, Payload::None)
    }
    fn window(&self, unit: usize) -> Result<Vec<u8>> {
        let size = self.channel.max_payload() / unit * unit;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(|_| Errno(12))?;
        bytes.resize(size, 0);
        Ok(bytes)
    }
    // A full window either ends the stream or supplies a continuation.
    // EOF retires the cursor on the provider. Local cancellation, including
    // callback and allocation failures, closes the outstanding cursor here.
    fn windows(
        &self,
        mut request: Request,
        bytes: &mut [u8],
        mut consume: impl FnMut(&[u8], u64) -> Result<()>,
    ) -> Result<()> {
        let mut cursor = Lease {
            kind: LeaseKind::Direct,
            channel: self.channel.clone(),
            id: 0,
        };
        loop {
            request.handle = cursor.id;
            let [n, next, tag] = self.channel.exchange(request, Payload::Read(bytes))?;
            if next != 0 && cursor.id != 0 && cursor.id != next {
                return Err(Errno(5));
            }
            cursor.id = next;
            if n > bytes.len() as u64 || next != 0 && n != bytes.len() as u64 {
                return Err(Errno(5));
            }
            consume(&bytes[..n as usize], tag)?;
            if next == 0 {
                return Ok(());
            }
        }
    }
    fn lease(&self, r: Request) -> Result<Lease> {
        let [id, _, _] = self.call(r)?;
        if id == 0 {
            return Err(Errno(5));
        }
        Ok(Lease {
            kind: LeaseKind::Direct,
            channel: self.channel.clone(),
            id,
        })
    }
}
impl Store for Remote {
    fn exclusive_data(&self) -> bool {
        // The same grant holds the private volume lock from mount through
        // final close. Legacy boards still require a retained open.
        self.batch
    }
    fn space(&self) -> Option<crate::VolumeSpace> {
        let [total_bytes, available_bytes, _] = self.call(Request::new(SPACE)).ok()?;
        (total_bytes > 0 && available_bytes <= total_bytes).then_some(crate::VolumeSpace {
            total_bytes,
            available_bytes,
        })
    }
    fn info(&self, key: Key) -> Result<Option<Info>> {
        decode_info(key, self.call(Request::key(INFO, key))?)
    }
    fn metadata(&self, key: Key) -> Result<Option<Vec<u8>>> {
        if !self.streams {
            return read_metadata(self, key);
        }
        if !matches!(key, Key::Manifest | Key::Journal) {
            return Err(Errno(22));
        }
        let mut window = self.window(1)?;
        let mut bytes = Vec::new();
        let mut expected = None;
        self.windows(Request::key(READER, key), &mut window, |chunk, tag| {
            // Zero means absent. An existing file reports length + 1.
            if tag == 0 {
                return if expected.is_none() && chunk.is_empty() {
                    Ok(())
                } else {
                    Err(Errno(5))
                };
            }
            let len = usize::try_from(tag - 1).map_err(|_| Errno(75))?;
            if *expected.get_or_insert(len) != len || chunk.len() > len - bytes.len() {
                return Err(Errno(5));
            }
            if bytes.is_empty() {
                bytes.try_reserve_exact(len).map_err(|_| Errno(12))?;
            }
            bytes.extend_from_slice(chunk);
            Ok(())
        })?;
        match expected {
            None => Ok(None),
            Some(n) if n == bytes.len() => Ok(Some(bytes)),
            _ => Err(Errno(5)),
        }
    }
    fn data_blocks(&self, inode: u64) -> Result<Option<u64>> {
        if !self.streams {
            return Ok(self.info(Key::Data(inode))?.ok_or(Errno(2))?.blocks);
        }
        match self.call(Request::key(BLOCKS, Key::Data(inode)))? {
            [n, 0, 0] => Ok(Some(n)),
            _ => Err(Errno(5)),
        }
    }
    fn info_window(&self) -> usize {
        if self.batch {
            self.channel.max_payload() / 24
        } else {
            1
        }
    }
    fn data_info(
        &self,
        inodes: &mut dyn Iterator<Item = u64>,
        visit: &mut dyn FnMut(u64, Option<Info>) -> Result<()>,
    ) -> Result<()> {
        let slots = self.info_window();
        let mut ids = alloc::vec::Vec::new();
        let mut bytes = alloc::vec::Vec::new();
        while let Some(ino) = inodes.next() {
            if slots == 1 {
                visit(ino, self.info(Key::Data(ino))?)?;
                continue;
            }
            ids.clear();
            for id in core::iter::once(ino).chain((&mut *inodes).take(slots - 1)) {
                ids.try_reserve(1).map_err(|_| Errno(12))?;
                ids.push(id);
            }
            let size = ids.len() * 24;
            bytes.clear();
            bytes.try_reserve_exact(size).map_err(|_| Errno(12))?;
            bytes.resize(size, 0);
            for (slot, id) in bytes.chunks_exact_mut(24).zip(&ids) {
                slot[..8].copy_from_slice(&id.to_le_bytes());
            }
            let reply = self
                .channel
                .exchange(Request::new(DATA_INFO), Payload::Exchange(&mut bytes))?;
            if reply != [size as u64, 0, 0] {
                return Err(Errno(5));
            }
            for (&id, slot) in ids.iter().zip(bytes.chunks_exact(24)) {
                let words = core::array::from_fn(|i| {
                    u64::from_le_bytes(slot[i * 8..i * 8 + 8].try_into().unwrap())
                });
                visit(id, decode_info(Key::Data(id), words)?)?;
            }
        }
        Ok(())
    }
    fn single_limit(&self) -> usize {
        if self.batch {
            self.channel.max_payload()
        } else {
            0
        }
    }
    #[cfg(any(target_os = "none", test))]
    fn page_channel(&self) -> Option<&Arc<dyn Channel>> {
        (self.batch && self.channel.async_pages()).then_some(&self.channel)
    }
    #[cfg(any(target_os = "none", test))]
    fn object_channel(&self) -> Option<&dyn Channel> {
        (self.batch && self.object_io && self.channel.async_writes())
            .then_some(self.channel.as_ref())
    }
    fn single(&self, inode: u64, op: Single<'_>) -> Result<usize> {
        let (code, arg, len, payload) = match op {
            Single::Read(offset, buf) => (READ_ONCE, offset, buf.len(), Payload::Read(buf)),
            Single::Write(offset, buf) => (WRITE_ONCE, offset, buf.len(), Payload::Write(buf)),
            Single::Sync(data_only) => (SYNC_ONCE, data_only as u64, 0, Payload::None),
        };
        if !self.batch || len > self.single_limit() {
            return Err(Errno(22));
        }
        let mut request = Request::key(code, Key::Data(inode));
        request.args[0] = arg;
        match self.channel.exchange(request, payload)? {
            [n, 0, 0] if n <= len as u64 => Ok(n as usize),
            _ => Err(Errno(5)),
        }
    }
    fn visit(&self, visit: &mut dyn FnMut(Key) -> Result<()>) -> Result<()> {
        let mut bytes = self.window(24)?;
        let mut consume = |chunk: &[u8], tag| {
            if tag != 0 || chunk.len() % 24 != 0 {
                return Err(Errno(5));
            }
            for key in chunk.chunks_exact(24) {
                let word = |at| u64::from_le_bytes(key[at..at + 8].try_into().unwrap());
                visit(decode([word(0), word(8), word(16)])?)?;
            }
            Ok(())
        };
        if self.streams {
            return self.windows(Request::new(VISIT), &mut bytes, consume);
        }
        let scan = self.lease(Request::new(VISIT))?;
        loop {
            let n = scan.transfer(NEXT, 0, Payload::Read(&mut bytes))?;
            if n == 0 {
                return Ok(());
            }
            consume(&bytes[..n], 0)?;
        }
    }
    fn create_object(&self, inode: u64) -> Result<Arc<dyn ObjectIo>> {
        Ok(Arc::new(
            self.lease(Request::key(CREATE, Key::Data(inode)))?,
        ))
    }
    fn open_object(&self, inode: u64, write: bool) -> Result<Arc<dyn ObjectIo>> {
        let mut r = Request::key(OPEN, Key::Data(inode));
        r.args[0] = write as u64;
        Ok(Arc::new(self.lease(r)?))
    }
    fn read(&self, key: Key) -> Result<Box<dyn Read + Send>> {
        Ok(Box::new(self.lease(Request::key(READER, key))?))
    }
    fn record(&self, key: Key) -> Result<Box<dyn RecordIo>> {
        Ok(Box::new(self.lease(Request::key(RECORD, key))?))
    }
    fn replace_manifest(&self, bytes: &[u8], objects: bool) -> Publication {
        if !self.manifest_io {
            return manifest::replace(self, bytes, objects);
        }
        cursor::Upload::new(self.channel.clone(), objects)
            .progress(bytes, false)
            .expect("direct cursor reports physical outcomes inline")
    }
    #[cfg(any(target_os = "none", test))]
    fn upload(&self, objects: bool) -> Option<Upload> {
        (self.manifest_io && self.channel.async_writes())
            .then(|| Upload::new(self.channel.clone(), objects))
    }
    #[cfg(any(target_os = "none", test))]
    fn begin_journal(&self, clear: bool) -> Result<Option<Opening>> {
        (self.journal_io && self.channel.async_writes())
            .then(|| Opening::begin(self.channel.clone(), clear))
            .transpose()
    }
    fn open_journal(&self, clear: bool) -> Result<(Box<dyn RecordIo>, Position)> {
        if !self.journal_io {
            return super::open_journal(self, clear);
        }
        self.record_journal(clear)
    }
    fn remove(&self, key: Key) -> Result<()> {
        self.call(Request::key(REMOVE, key)).map(drop)
    }
    fn link(&self, from: Key, to: Key) -> Result<()> {
        self.call(Request {
            target: encode(to),
            ..Request::key(LINK, from)
        })
        .map(drop)
    }
    fn rename(&self, from: Key, to: Key) -> Result<()> {
        self.call(Request {
            target: encode(to),
            ..Request::key(RENAME, from)
        })
        .map(drop)
    }
    fn sync_file(&self, key: Key) -> Result<()> {
        self.call(Request::key(SYNC_FILE, key)).map(drop)
    }
    fn sync_directory(&self, dir: Directory) -> Result<()> {
        let mut r = Request::new(SYNC_DIR);
        r.args[0] = matches!(dir, Directory::Objects) as u64;
        self.call(r).map(drop)
    }
    fn sync_without_pending_manifest(&self) -> Result<()> {
        if !self.ordered_sync {
            return super::sync_without_pending_manifest(self);
        }
        let mut r = Request::key(SYNC_DIR, Key::PendingManifest);
        r.args[0] = SYNC_BOTH_DISCARD_TEMP;
        // A missing or partial acknowledgement must fail the mount. Never
        // replay an operation after it could have removed the temporary file.
        match self.call(r)? {
            [ORDERED_SYNC, 0, 0] => Ok(()),
            _ => Err(Errno(5)),
        }
    }
    fn sync_needs_write(&self) -> bool {
        self.write_sync
    }
}

impl Lease {
    fn call(&self, op: u64, args: [u64; 3]) -> Result<u64> {
        self.channel
            .exchange(
                Request {
                    handle: self.id,
                    args,
                    ..Request::new(op)
                },
                Payload::None,
            )
            .map(|r| r[0])
    }
    fn transfer(&self, op: u64, offset: u64, mut p: Payload<'_>) -> Result<usize> {
        let limit = match &p {
            Payload::Exchange(_) => return Err(Errno(22)),
            Payload::None => 0,
            Payload::Read(b) => b.len(),
            Payload::Write(b) => b.len(),
        };
        let mut done = 0;
        let capacity = self.channel.max_payload();
        while done < limit {
            let n = (limit - done).min(capacity);
            let bytes = match &mut p {
                Payload::Read(dst) => Payload::Read(&mut dst[done..done + n]),
                Payload::Write(src) => Payload::Write(&src[done..done + n]),
                Payload::None | Payload::Exchange(_) => unreachable!(),
            };
            let Some(at) = offset.checked_add(done as u64) else {
                break;
            };
            let request = Request {
                op,
                handle: self.id,
                args: [at, 0, 0],
                ..Request::default()
            };
            // Only a full device window permits another transfer. A short
            // native result, EOF, or failure after a committed prefix ends
            // this call. Never repeat an accepted byte or a directory entry.
            let count = match self.channel.exchange(request, bytes) {
                Ok([count, _, _]) if count <= n as u64 => count as usize,
                Ok(_) => return Err(Errno(5)),
                Err(_) if done > 0 => break,
                Err(e) => return Err(e),
            };
            done += count;
            if count < n || op == NEXT {
                break;
            }
        }
        Ok(done)
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        if self.id != 0 {
            #[cfg(any(target_os = "none", test))]
            if self.kind == LeaseKind::Writer && self.channel.retire_writer(self.id) {
                return;
            }
            let _ = self.call(CLOSE, [0; 3]);
        }
    }
}
impl Read for Lease {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.transfer(READ, 0, Payload::Read(b)).map_err(error)
    }
}
impl Write for Lease {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.transfer(WRITE, 0, Payload::Write(b)).map_err(error)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.call(SYNC, [2, 0, 0]).map(drop).map_err(error)
    }
}
impl Seek for Lease {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.call(
            SEEK,
            match pos {
                SeekFrom::Start(n) => [0, n, 0],
                SeekFrom::Current(n) => [1, n as u64, 0],
                SeekFrom::End(n) => [2, n as u64, 0],
            },
        )
        .map_err(error)
    }
}
#[cfg(any(target_os = "none", test))]
pub struct RecordQueue<'a>(&'a Lease);
#[cfg(any(target_os = "none", test))]
impl RecordQueue<'_> {
    pub(crate) fn append(&self, bytes: &[u8], join: bool) -> Result<Option<Arc<Submission>>> {
        Submission::append(self.0.channel.as_ref(), self.0.id, bytes, join)
    }
    pub(crate) fn clear(&self) -> Result<Arc<Submission>> {
        let request = Request {
            handle: self.0.id,
            args: [0, JOURNAL_IO, 1],
            ..Request::new(SET_LEN)
        };
        Submission::metadata(self.0.channel.as_ref(), request, &[])
    }
    pub(crate) fn sync(&self) -> Result<Arc<Submission>> {
        let mut request = Request::new(SYNC);
        request.handle = self.0.id;
        Submission::metadata(self.0.channel.as_ref(), request, &[])
    }
}
#[cfg(any(target_os = "none", test))]
impl Submission {
    pub(crate) fn cleared(&self) -> Position {
        match self.reply() {
            Ok([0, tag, n]) => position(tag, n, Some(0), true),
            Ok(_) => Position::Unknown(Errno(5)),
            Err(e) => Position::Unknown(e),
        }
    }
}
impl RecordIo for Lease {
    #[cfg(any(target_os = "none", test))]
    fn journal_queue(&self) -> Option<RecordQueue<'_>> {
        (self.kind == LeaseKind::Journal && self.channel.async_writes())
            .then_some(RecordQueue(self))
    }
    fn resize_at(&mut self, end: u64, sync: bool) -> Position {
        if self.kind != LeaseKind::Journal {
            return super::resize_at(self, end, sync);
        }
        let r = Request {
            handle: self.id,
            args: [end, JOURNAL_IO, sync as u64],
            ..Request::new(SET_LEN)
        };
        match self.channel.exchange(r, Payload::None) {
            Ok([0, tag, n]) => position(tag, n, Some(end), sync),
            Ok(_) => Position::Unknown(Errno(5)),
            Err(e) => Position::Unknown(e),
        }
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.call(SET_LEN, [len, 0, 0]).map(drop).map_err(error)
    }
    fn sync_all(&self) -> io::Result<()> {
        self.call(SYNC, [0; 3]).map(drop).map_err(error)
    }
}
impl ObjectIo for Lease {
    #[cfg(any(target_os = "none", test))]
    fn device_handle(&self) -> Option<u64> {
        Some(self.id)
    }
    fn read_at(&self, b: &mut [u8], off: u64) -> io::Result<usize> {
        self.transfer(READ_AT, off, Payload::Read(b)).map_err(error)
    }
    fn write_at(&self, b: &[u8], off: u64) -> io::Result<usize> {
        self.transfer(WRITE_AT, off, Payload::Write(b))
            .map_err(error)
    }
    fn blocks(&self) -> Result<u64> {
        self.call(BLOCKS, [0; 3])
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        RecordIo::set_len(self, len)
    }
    fn reserve(&self, offset: u64, end: u64) -> Result<()> {
        self.call(RESERVE, [offset, end, 0]).map(drop)
    }
    fn sync_range(&self, offset: u64, len: u64, flags: u32) -> Result<()> {
        self.call(RANGE, [offset, len, flags.into()]).map(drop)
    }
    fn sync(&self, data_only: bool) -> Result<()> {
        self.call(SYNC, [data_only as u64, 0, 0]).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};

    struct Limited {
        completed: AtomicUsize,
        short: bool,
    }
    impl Channel for Limited {
        fn max_payload(&self) -> usize {
            32
        }
        fn exchange(&self, r: Request, p: Payload<'_>) -> Result<[u64; 3]> {
            if r.op == CLOSE {
                return Ok([0; 3]);
            }
            assert_eq!(r.op, WRITE_AT);
            let Payload::Write(bytes) = p else { panic!() };
            let n = self.completed.load(Ordering::Relaxed);
            assert_eq!(r.args[0], 8192 + n as u64);
            assert_eq!(bytes[0], n as u8);
            let count = match n {
                0 => bytes.len(),
                32 if self.short => 3,
                32 => return Err(Errno(28)),
                _ => panic!("replayed a partial transfer"),
            };
            self.completed.fetch_add(count, Ordering::Relaxed);
            Ok([count as u64, 0, 0])
        }
    }
    #[test]
    fn error_after_prefix_and_short_result_stop_at_the_first_unwritten_byte() {
        let data = core::array::from_fn::<_, 128, _>(|i| i as u8);
        for short in [false, true] {
            let channel = Arc::new(Limited {
                completed: AtomicUsize::new(0),
                short,
            });
            let lease = Lease {
                kind: LeaseKind::Direct,
                channel: channel.clone(),
                id: 1,
            };
            let expected = if short { 35 } else { 32 };
            assert_eq!(lease.write_at(&data, 8192).unwrap(), expected);
            assert_eq!(channel.completed.load(Ordering::Relaxed), expected);
        }
    }

    use core::sync::atomic::Ordering::Relaxed;

    struct Probe {
        legacy: bool,
        calls: AtomicUsize,
    }
    impl Channel for Probe {
        fn max_payload(&self) -> usize {
            127
        }
        fn exchange(&self, r: Request, payload: Payload<'_>) -> Result<[u64; 3]> {
            match (r.op, payload) {
                (FEATURES, Payload::None) => Ok([VERSION, 0, 0]),
                (EXTENSIONS, Payload::None) if self.legacy => Err(Errno(22)),
                (EXTENSIONS, Payload::None) => Ok([BATCH_IO, 0, 0]),
                (INFO, Payload::None) if self.legacy => {
                    self.calls.fetch_add(1, Relaxed);
                    Ok([2, r.key[1], 1])
                }
                (DATA_INFO, Payload::Exchange(buf)) if !self.legacy => {
                    assert!(buf.len() <= self.max_payload());
                    self.calls.fetch_add(1, Relaxed);
                    for slot in buf.chunks_exact_mut(24) {
                        let id = u64::from_le_bytes(slot[..8].try_into().unwrap());
                        if id == 99 {
                            return Ok([0; 3]);
                        }
                        slot[..8].copy_from_slice(&2u64.to_le_bytes());
                        slot[8..16].copy_from_slice(&id.to_le_bytes());
                        slot[16..].copy_from_slice(&1u64.to_le_bytes());
                    }
                    Ok([buf.len() as u64, 0, 0])
                }
                (WRITE_ONCE, Payload::Write(bytes)) => {
                    self.calls.fetch_add(1, Relaxed);
                    match r.args[0] {
                        0 => Ok([bytes.len() as u64 - 1, 0, 0]),
                        1 => Err(Errno(28)),
                        _ => Ok([bytes.len() as u64 + 1, 0, 0]),
                    }
                }
                (SYNC_ONCE, Payload::None) => {
                    self.calls.fetch_add(1, Relaxed);
                    Err(Errno(5))
                }
                _ => panic!("unexpected device request {}", r.op),
            }
        }
    }
    fn probe(legacy: bool) -> (Arc<Probe>, Remote) {
        let channel = Arc::new(Probe {
            legacy,
            calls: AtomicUsize::new(0),
        });
        let disk = Remote::attach(channel.clone(), false).unwrap();
        (channel, disk)
    }
    #[test]
    fn metadata_batches_preserve_order_and_reject_incomplete_replies() {
        for legacy in [true, false] {
            let (channel, disk) = probe(legacy);
            let mut seen = 0;
            disk.data_info(&mut (1..=13).rev(), &mut |ino, info| {
                assert_eq!(ino, 13 - seen);
                assert_eq!(info.unwrap().length, ino);
                seen += 1;
                Ok(())
            })
            .unwrap();
            assert_eq!(seen, 13);
            assert_eq!(channel.calls.load(Relaxed), if legacy { 13 } else { 3 });
            if legacy {
                assert_eq!(disk.single_limit(), 0);
            } else {
                assert_eq!(
                    disk.data_info(&mut (98..=99), &mut |_, _| panic!("partial reply")),
                    Err(Errno(5))
                );
            }
        }
    }
    #[test]
    fn one_shot_completion_never_replays_a_mutation() {
        let (channel, disk) = probe(false);
        let write = |offset| disk.single(41, Single::Write(offset, b"abc"));
        assert_eq!(write(0), Ok(2));
        assert_eq!(write(1), Err(Errno(28)));
        assert_eq!(write(2), Err(Errno(5)));
        assert_eq!(disk.single(41, Single::Sync(true)), Err(Errno(5)));
        assert_eq!(disk.single(41, Single::Write(0, &[0; 128])), Err(Errno(22)));
        assert_eq!(channel.calls.load(Relaxed), 4);
    }

    struct Barrier {
        ordered: bool,
        stop: usize,
        calls: AtomicUsize,
    }
    impl Channel for Barrier {
        fn max_payload(&self) -> usize {
            127
        }
        fn exchange(&self, r: Request, p: Payload<'_>) -> Result<[u64; 3]> {
            assert!(matches!(p, Payload::None));
            if r.op == FEATURES {
                assert_eq!(r.args[0], OPTIONAL);
                return Ok([VERSION, if self.ordered { OPTIONAL } else { STREAM_IO }, 0]);
            }
            let step = self.calls.fetch_add(1, Relaxed);
            if self.ordered {
                assert_eq!(step, 0, "replayed a submitted barrier");
                assert_eq!((r.op, r.args[0]), (SYNC_DIR, SYNC_BOTH_DISCARD_TEMP));
                assert_eq!(decode(r.key)?, Key::PendingManifest);
                return match self.stop {
                    0 => Err(Errno(28)),
                    1 => Ok([0; 3]),
                    2 => Ok([ORDERED_SYNC, 1, 0]),
                    _ => Ok([ORDERED_SYNC, 0, 0]),
                };
            }
            let (op, arg) = [(SYNC_DIR, 1), (INFO, 0), (REMOVE, 0), (SYNC_DIR, 0)][step];
            assert_eq!((r.op, r.args[0]), (op, arg));
            if op != SYNC_DIR {
                assert_eq!(decode(r.key)?, Key::PendingManifest);
            }
            if step == self.stop {
                return Err(Errno(28));
            }
            Ok(if op == INFO { [1, 4, 0] } else { [0; 3] })
        }
    }
    #[test]
    fn ordered_sync_checks_ack_and_stops_at_the_first_failed_operation() {
        for ordered in [true, false] {
            for stop in 0..=4 {
                let channel = Arc::new(Barrier {
                    ordered,
                    stop,
                    calls: AtomicUsize::new(0),
                });
                let disk = Remote::attach(channel.clone(), false).unwrap();
                let expected = match (ordered, stop) {
                    (true, 1 | 2) => Err(Errno(5)),
                    (true, 0) | (false, 0..=3) => Err(Errno(28)),
                    _ => Ok(()),
                };
                assert_eq!(disk.sync_without_pending_manifest(), expected);
                assert_eq!(
                    channel.calls.load(Relaxed),
                    if ordered { 1 } else { (stop + 1).min(4) }
                );
            }
        }
    }

    struct JournalProbe {
        calls: AtomicUsize,
        uncertain: bool,
    }
    impl Channel for JournalProbe {
        fn max_payload(&self) -> usize {
            127
        }
        fn exchange(&self, r: Request, _: Payload<'_>) -> Result<[u64; 3]> {
            let step = self.calls.fetch_add(1, Relaxed);
            match step {
                0 => {
                    assert_eq!(r.op, FEATURES);
                    Ok([VERSION, OPTIONAL, 0])
                }
                1 => {
                    assert_eq!(
                        (r.op, r.args, decode(r.key)?),
                        (RECORD, [JOURNAL_IO, 0, 0], Key::Journal)
                    );
                    Ok([6, POSITIONED, 17])
                }
                2 => {
                    assert_eq!((r.op, r.args, r.handle), (SET_LEN, [17, JOURNAL_IO, 0], 6));
                    // The rollback must restore the original cursor, not just
                    // the length. An acknowledgement for a different byte is unsafe.
                    Ok([0, POSITIONED, if self.uncertain { 16 } else { 17 }])
                }
                3 if !self.uncertain => {
                    assert_eq!((r.op, r.args, r.handle), (SET_LEN, [0, JOURNAL_IO, 1], 6));
                    Ok([0, UNSYNCED, 28])
                }
                4 if !self.uncertain => {
                    assert_eq!((r.op, r.handle), (SYNC, 6));
                    Ok([0; 3])
                }
                _ => {
                    assert_eq!((r.op, r.handle), (CLOSE, 6));
                    Ok([0; 3])
                }
            }
        }
    }
    #[test]
    fn failed_journal_durability_retries_only_sync_and_unknown_cursor_stops_publication() {
        use crate::storage::LogFile;
        for uncertain in [true, false] {
            let channel = Arc::new(JournalProbe {
                calls: AtomicUsize::new(0),
                uncertain,
            });
            let disk = Remote::attach(channel.clone(), false).unwrap();
            let (file, outcome) = disk.open_journal(false).unwrap();
            let mut log = LogFile::new(file);
            log.positioned(outcome, true).unwrap();
            let fail = AtomicUsize::new(0);
            assert_eq!(log.append(4, |_| Err(Errno(28)), &fail), Err(Errno(28)));
            if uncertain {
                assert!(log.failed());
                assert_eq!(log.clear(), Err(Errno(5)));
                assert_eq!(log.flush(), Err(Errno(5)));
                assert_eq!(
                    log.append(1, |_| panic!("write after bad cursor"), &fail),
                    Err(Errno(5))
                );
            } else {
                assert_eq!(log.clear(), Err(Errno(28)));
                assert!(!log.failed());
                log.clear().unwrap();
                log.clear().unwrap();
                assert!(!log.flush().unwrap());
            }
            drop(log);
            assert_eq!(channel.calls.load(Relaxed), if uncertain { 4 } else { 6 });
        }
    }
}
