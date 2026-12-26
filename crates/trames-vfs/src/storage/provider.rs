// SPDX-License-Identifier: GPL-3.0-or-later
//! Physical access to an exclusively owned private store. No guest path,
//! address or Linux descriptor crosses this interface. The store lease
//! remains live until the last open inode and its submitted work are gone.
use crate::Errno;
mod manifest;
use alloc::{boxed::Box, format, string::String, sync::Arc, vec::Vec};
pub use manifest::Publication;
use trames_shared::io::{self, Read, Seek, Write};
type Result<T> = core::result::Result<T, Errno>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stage {
    New,
    Old,
    Publish,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Key {
    Manifest,
    PendingManifest,
    Journal,
    Data(u64),
    Grant(u64),
    PendingGrant(u64),
    Staged(u64, u64, Stage),
}

impl Key {
    /// Only canonical lower-case names are admissible. Check bytes before
    /// splitting strings so malformed native names cannot split a code point.
    pub fn parse_object(name: &[u8]) -> Result<Self> {
        fn number(bytes: &[u8]) -> Result<u64> {
            if bytes.len() != 16
                || !bytes
                    .iter()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return Err(Errno(22));
            }
            let digits = core::str::from_utf8(bytes).map_err(|_| Errno(22))?;
            u64::from_str_radix(digits, 16).map_err(|_| Errno(22))
        }
        if !matches!(name.len(), 20 | 37) || name[16] != b'.' {
            return Err(Errno(22));
        }
        let inode = number(&name[..16])?;
        match &name[17..] {
            b"dat" => Ok(Self::Data(inode)),
            b"cap" => Ok(Self::Grant(inode)),
            b"new" => Ok(Self::PendingGrant(inode)),
            rest if rest.len() == 20 => {
                let id = number(&rest[..16])?;
                let stage = match &rest[16..] {
                    b".new" => Stage::New,
                    b".old" => Stage::Old,
                    b".pub" => Stage::Publish,
                    _ => return Err(Errno(22)),
                };
                Ok(Self::Staged(inode, id, stage))
            }
            _ => Err(Errno(22)),
        }
    }
    pub fn object_name(self) -> Option<String> {
        Some(match self {
            Self::Data(ino) => format!("{ino:016x}.dat"),
            Self::Grant(ino) => format!("{ino:016x}.cap"),
            Self::PendingGrant(ino) => format!("{ino:016x}.new"),
            Self::Staged(ino, id, stage) => {
                let suffix = match stage {
                    Stage::New => "new",
                    Stage::Old => "old",
                    Stage::Publish => "pub",
                };
                format!("{ino:016x}.{id:016x}.{suffix}")
            }
            _ => return None,
        })
    }
}

#[derive(Clone, Copy)]
pub enum Directory {
    Root,
    Objects,
}
#[derive(Clone, Copy)]
pub struct Info {
    pub length: u64,
    /// None when file metadata cannot supply an allocation count.
    pub blocks: Option<u64>,
    /// Exact physical end prepaid beyond visible EOF, independent of st_blocks.
    pub reserved: Option<u64>,
}

/// A single operation on a private inode with no retained provider handle.
pub enum Single<'a> {
    Read(u64, &'a mut [u8]),
    Write(u64, &'a [u8]),
    Sync(bool),
}

/// A sync failure after a successful resize leaves a usable cursor. A
/// failed resize or seek does not. The common VFS owns retry and rollback.
pub enum Position {
    Ready(u64),
    Unsynced(u64, Errno),
    Unknown(Errno),
}

pub trait RecordIo: Write + Seek + Send + Sync {
    /// A leased sequential journal. The caller retains this file, its exact
    /// cursor and the complete frame until the device has replied.
    #[cfg(any(target_os = "none", test))]
    fn journal_queue(&self) -> Option<device::RecordQueue<'_>> {
        None
    }
    fn resize_at(&mut self, end: u64, sync: bool) -> Position {
        resize_at(self, end, sync)
    }
    fn set_len(&self, length: u64) -> io::Result<()>;
    fn sync_all(&self) -> io::Result<()>;
}

fn resize_at(file: &mut (impl RecordIo + ?Sized), end: u64, sync: bool) -> Position {
    use super::host_errno;
    use trames_shared::io::SeekFrom;
    match file
        .set_len(end)
        .and_then(|()| file.seek(SeekFrom::Start(end)))
    {
        Ok(n) if n == end => {}
        Ok(_) => return Position::Unknown(Errno(5)),
        Err(e) => return Position::Unknown(host_errno(e)),
    }
    if sync {
        if let Err(e) = file.sync_all() {
            return Position::Unsynced(end, host_errno(e));
        }
    }
    Position::Ready(end)
}

fn open_journal(
    store: &(impl Store + ?Sized),
    clear: bool,
) -> Result<(Box<dyn RecordIo>, Position)> {
    let mut file = store.record(Key::Journal)?;
    let position = if clear {
        file.resize_at(0, true)
    } else {
        Position::Ready(
            file.seek(trames_shared::io::SeekFrom::End(0))
                .map_err(super::host_errno)?,
        )
    };
    Ok((file, position))
}

/// All methods refer to the same retained store. Commit, rollback, I/O
/// admission and replay live in the VFS. An operation that must suspend
/// must retain its progress at the executor boundary, never replay a
/// successful rename or short write.
pub trait Store: Send + Sync {
    /// This provider keeps the private data key valid until the VFS retires
    /// the inode, and all allocation changes pass through the mounted VFS.
    /// Open descriptions can then pin the inode alone until real I/O, and
    /// reuse the last allocation report. Never opt in for shared host paths.
    fn exclusive_data(&self) -> bool {
        false
    }
    /// The mount lease excludes external manifest writers, including while
    /// there are no open data files. Independent of data handle retention.
    fn can_reuse_manifest(&self, _length: usize) -> bool {
        self.exclusive_data()
    }
    /// Physical space is a reporting snapshot, independent of the logical
    /// byte quota. Sparse files need not occupy their entire logical size.
    fn space(&self) -> Option<crate::VolumeSpace> {
        None
    }
    /// Missing names return None. Reject all non-regular objects.
    fn info(&self, key: Key) -> Result<Option<Info>>;
    /// Read one complete manifest or journal, verifying its declared length.
    fn metadata(&self, key: Key) -> Result<Option<Vec<u8>>> {
        read_metadata(self, key)
    }
    /// Physical allocation, if the provider can supply it without a lease.
    fn data_blocks(&self, inode: u64) -> Result<Option<u64>> {
        Ok(self.info(Key::Data(inode))?.ok_or(Errno(2))?.blocks)
    }
    /// Preferred number of file records per metadata request.
    fn info_window(&self) -> usize {
        1
    }
    /// In-order metadata walk over the unpublished volume. No provider
    /// lock may be held while calling the visitor.
    fn data_info(
        &self,
        inodes: &mut dyn Iterator<Item = u64>,
        visit: &mut dyn FnMut(u64, Option<Info>) -> Result<()>,
    ) -> Result<()> {
        for ino in inodes {
            visit(ino, self.info(Key::Data(ino))?)?;
        }
        Ok(())
    }
    /// Zero means a retained open is always required.
    fn single_limit(&self) -> usize {
        0
    }
    #[cfg(any(target_os = "none", test))]
    fn page_channel(&self) -> Option<&Arc<dyn device::Channel>> {
        None
    }
    #[cfg(any(target_os = "none", test))]
    fn object_channel(&self) -> Option<&dyn device::Channel> {
        None
    }
    #[cfg(any(target_os = "none", test))]
    fn upload(&self, _objects: bool) -> Option<device::Upload> {
        None
    }
    #[cfg(any(target_os = "none", test))]
    fn begin_journal(&self, _clear: bool) -> Result<Option<device::Opening>> {
        Ok(None)
    }
    fn single(&self, _inode: u64, _op: Single<'_>) -> Result<usize> {
        Err(Errno(95))
    }
    /// Stream validated, regular object names. Do not hold a gate over
    /// the callback, which can read other objects in this store.
    fn visit(&self, visit: &mut dyn FnMut(Key) -> Result<()>) -> Result<()>;
    fn create_object(&self, inode: u64) -> Result<Arc<dyn ObjectIo>>;
    fn open_object(&self, inode: u64, write: bool) -> Result<Arc<dyn ObjectIo>>;
    fn read(&self, key: Key) -> Result<Box<dyn Read + Send>>;
    /// Journal opens preserve existing bytes. All temporary names require
    /// exclusive creation. Reject all other keys.
    fn record(&self, key: Key) -> Result<Box<dyn RecordIo>>;
    /// One admitted record. The caller chooses whether object names need
    /// a barrier before the rename. The report distinguishes a committed
    /// rename from a successful parent-directory sync.
    fn replace_manifest(&self, bytes: &[u8], objects: bool) -> Publication {
        manifest::replace(self, bytes, objects)
    }
    /// Append at EOF or truncate, rewind and sync after a durable checkpoint.
    fn open_journal(&self, clear: bool) -> Result<(Box<dyn RecordIo>, Position)> {
        open_journal(self, clear)
    }
    fn remove(&self, key: Key) -> Result<()>;
    fn link(&self, from: Key, to: Key) -> Result<()>;
    fn rename(&self, from: Key, to: Key) -> Result<()>;
    fn sync_file(&self, key: Key) -> Result<()>;
    fn sync_directory(&self, directory: Directory) -> Result<()>;
    /// Ordered physical operations on an unpublished, exclusive store.
    /// The VFS has already validated the namespace and decided to discard
    /// the temporary manifest. A failure can leave a completed prefix.
    fn sync_without_pending_manifest(&self) -> Result<()> {
        sync_without_pending_manifest(self)
    }
    fn sync_needs_write(&self) -> bool;
}

fn sync_without_pending_manifest(store: &(impl Store + ?Sized)) -> Result<()> {
    store.sync_directory(Directory::Objects)?;
    if store.info(Key::PendingManifest)?.is_some() {
        store.remove(Key::PendingManifest)?;
    }
    store.sync_directory(Directory::Root)
}

/// An already authorized object handle. The original backing chooses how
/// to open it. Cache entries keep read and write authority distinct.
pub trait ObjectIo: Send + Sync {
    #[cfg(any(target_os = "none", test))]
    fn device_handle(&self) -> Option<u64> {
        None
    }
    fn read_at(&self, bytes: &mut [u8], offset: u64) -> io::Result<usize>;
    fn write_at(&self, bytes: &[u8], offset: u64) -> io::Result<usize>;
    fn blocks(&self) -> Result<u64>;
    fn set_len(&self, length: u64) -> io::Result<()>;
    fn reserve(&self, offset: u64, end: u64) -> Result<()>;
    fn sync_range(&self, offset: u64, length: u64, flags: u32) -> Result<()>;
    fn sync(&self, data_only: bool) -> Result<()>;
}

fn read_metadata(store: &(impl Store + ?Sized), key: Key) -> Result<Option<Vec<u8>>> {
    use super::host_errno;
    let Some(info) = store.info(key)? else {
        return Ok(None);
    };
    // Older batch grants already establish the empty journal under the
    // volume lock. Preserve their no-open path when streams are unavailable.
    if key == Key::Journal && info.length == 0 && store.exclusive_data() {
        return Ok(Some(Vec::new()));
    }
    let size = usize::try_from(info.length).map_err(|_| Errno(75))?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size).map_err(|_| Errno(12))?;
    bytes.resize(size, 0);
    let mut file = store.read(key)?;
    file.read_exact(&mut bytes).map_err(host_errno)?;
    if file.read(&mut [0]).map_err(host_errno)? != 0 {
        return Err(Errno(5));
    }
    Ok(Some(bytes))
}

pub(super) fn error(e: Errno) -> io::Error {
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

pub mod device;
