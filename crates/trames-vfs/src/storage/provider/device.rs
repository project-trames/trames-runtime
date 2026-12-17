// SPDX-License-Identifier: GPL-3.0-or-later
//! Physical store transport. No Linux syscall, path, fd or pointer is on
//! the wire. Each successful open is owned until CLOSE or device detach.
use super::*;
use trames_shared::io::SeekFrom;

#[cfg(not(target_os = "none"))]
mod host;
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
#[derive(Clone, Copy, Default)]
pub struct Request {
    op: u64,
    handle: u64,
    args: [u64; 3],
    key: Encoded,
    target: Encoded,
}
impl Request {
    #[cfg(test)]
    pub(crate) fn reopens_object(&self) -> bool {
        self.op == OPEN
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
}
pub trait Channel: Send + Sync {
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
}
struct Lease {
    channel: Arc<dyn Channel>,
    id: u64,
}
impl Remote {
    pub fn attach(channel: Arc<dyn Channel>, initialize: bool) -> Result<Self> {
        if channel.max_payload() < 24 {
            return Err(Errno(22));
        }
        let [version, write_sync, staging] =
            channel.exchange(Request::new(FEATURES), Payload::None)?;
        if version != VERSION || write_sync > 1 || staging != u64::from(initialize) {
            return Err(Errno(71));
        }
        Ok(Self {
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
    fn lease(&self, r: Request) -> Result<Lease> {
        let [id, _, _] = self.call(r)?;
        if id == 0 {
            return Err(Errno(5));
        }
        Ok(Lease {
            channel: self.channel.clone(),
            id,
        })
    }
}
impl Store for Remote {
    fn space(&self) -> Option<crate::VolumeSpace> {
        let [total_bytes, available_bytes, _] = self.call(Request::new(SPACE)).ok()?;
        (total_bytes > 0 && available_bytes <= total_bytes).then_some(crate::VolumeSpace {
            total_bytes,
            available_bytes,
        })
    }
    fn info(&self, key: Key) -> Result<Option<Info>> {
        let [kind, length, blocks] = self.call(Request::key(INFO, key))?;
        match kind {
            0 => Ok(None),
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
    fn visit(&self, visit: &mut dyn FnMut(Key) -> Result<()>) -> Result<()> {
        let scan = self.lease(Request::new(VISIT))?;
        let mut bytes = [0u8; 24 * 64];
        loop {
            let n = scan.transfer(NEXT, 0, Payload::Read(&mut bytes))?;
            if n == 0 {
                return Ok(());
            }
            if n % 24 != 0 {
                return Err(Errno(5));
            }
            for key in bytes[..n].chunks_exact(24) {
                let word = |at| u64::from_le_bytes(key[at..at + 8].try_into().unwrap());
                visit(decode([word(0), word(8), word(16)])?)?;
            }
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
    fn sync_needs_write(&self) -> bool {
        self.write_sync
    }
}

fn error(e: Errno) -> io::Error {
    use io::ErrorKind::*;
    io::Error::new(
        match e.0 {
            2 => NotFound,
            4 => Interrupted,
            12 => OutOfMemory,
            13 => PermissionDenied,
            17 => AlreadyExists,
            22 => InvalidInput,
            27 => FileTooLarge,
            28 => StorageFull,
            _ => Other,
        },
        e,
    )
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
                Payload::None => unreachable!(),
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
        let _ = self.call(CLOSE, [0; 3]);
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
impl RecordIo for Lease {
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.call(SET_LEN, [len, 0, 0]).map(drop).map_err(error)
    }
    fn sync_all(&self) -> io::Result<()> {
        self.call(SYNC, [0; 3]).map(drop).map_err(error)
    }
}
impl ObjectIo for Lease {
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
                channel: channel.clone(),
                id: 1,
            };
            let expected = if short { 35 } else { 32 };
            assert_eq!(lease.write_at(&data, 8192).unwrap(), expected);
            assert_eq!(channel.completed.load(Ordering::Relaxed), expected);
        }
    }
}
