// SPDX-License-Identifier: GPL-3.0-or-later
//! A sparse NTFS object must extend physically for allocated ranges to survive
//! last close. Publish the original EOF before touching the hidden tail. All
//! platforms recognize this optional private-store extension. Old readers
//! reject the extra root directory rather than exposing bytes beyond EOF.
use super::*;
use alloc::collections::BTreeMap;
use core::sync::atomic::AtomicU64;
use provider::ObjectIo;
use std::sync::RwLock;
use trames_platform::fs::FileExt;

pub(super) const DIR: &str = "reservations-v1";
const NONE: u64 = u64::MAX;

pub(super) struct DirectoryState {
    path: PathBuf,
    present: AtomicBool,
    // Only files with hidden tails have entries. Index ownership matches the
    // exclusive native store. No directory lookup per normal open or unlink.
    active: [RwLock<BTreeMap<u64, u64>>; 32],
}

impl DirectoryState {
    pub(super) fn open(root: &Path, reset: bool) -> Result<Arc<Self>> {
        let path = root.join(DIR);
        let present = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => true,
            Ok(_) => return Err(Errno(22)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(host_errno(e)),
        };
        let state = Arc::new(Self {
            path,
            present: AtomicBool::new(present),
            active: Default::default(),
        });
        if present {
            for entry in fs::read_dir(&state.path).map_err(host_errno)? {
                let entry = entry.map_err(host_errno)?;
                regular(&entry.path())?;
                let name = entry.file_name();
                let name = name.to_str().ok_or(Errno(22))?;
                let inode = match Key::parse_object(name.as_bytes())? {
                    Key::Data(inode) => inode,
                    Key::PendingGrant(_) => {
                        fs::remove_file(entry.path()).map_err(host_errno)?;
                        continue;
                    }
                    _ => return Err(Errno(22)),
                };
                // Explicit reset must remain usable after a torn record.
                // Still validate all directory entries as private objects.
                if reset {
                    continue;
                }
                // A crash after unlink, a failed reserve or an interrupted
                // shrink can leave a marker with no hidden tail. Retire it
                // before a subsequent write can grow into the stale limit.
                let data = root.join("objects").join(name);
                let physical = match fs::symlink_metadata(data) {
                    Ok(m) if m.is_file() => m.len(),
                    Ok(_) => return Err(Errno(22)),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
                    Err(e) => return Err(host_errno(e)),
                };
                let length = Self::load(&entry.path())?;
                if length >= physical {
                    fs::remove_file(entry.path()).map_err(host_errno)?;
                } else {
                    state.record(inode, length);
                }
            }
        }
        Ok(state)
    }
    pub(super) fn close(&self) {
        // Called under the store lease. Only an empty extension can be
        // discarded. If removal fails, older runtimes still fail closed.
        if self.present.load(Ordering::Relaxed) {
            let _ = fs::remove_dir(&self.path);
        }
    }
    fn path(&self, inode: u64) -> PathBuf {
        self.path.join(Key::Data(inode).object_name().unwrap())
    }
    fn shard(&self, inode: u64) -> &RwLock<BTreeMap<u64, u64>> {
        &self.active[inode as usize % self.active.len()]
    }
    fn record(&self, inode: u64, length: u64) {
        self.shard(inode).write().unwrap().insert(inode, length);
    }
    pub(super) fn length(&self, inode: u64) -> Option<u64> {
        if !self.present.load(Ordering::Acquire) {
            return None;
        }
        self.shard(inode).read().unwrap().get(&inode).copied()
    }
    fn load(path: &Path) -> Result<u64> {
        let meta = fs::symlink_metadata(path).map_err(host_errno)?;
        if !meta.is_file() || meta.len() != 24 {
            return Err(Errno(22));
        }
        let mut buf = [0; 24];
        File::open(path)
            .and_then(|mut f| f.read_exact(&mut buf))
            .map_err(host_errno)?;
        let length = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        if &buf[..8] != b"TRMEOF01"
            || length > i64::MAX as u64
            || buf[16..] != (!length).to_le_bytes()
        {
            return Err(Errno(22));
        }
        Ok(length)
    }
    pub(super) fn remove(&self, inode: u64) -> Result<()> {
        if self.length(inode).is_some() {
            fs::remove_file(self.path(inode)).map_err(host_errno)?;
            self.shard(inode).write().unwrap().remove(&inode);
        }
        Ok(())
    }
    pub(super) fn wrap(self: &Arc<Self>, inode: u64, file: File, write: bool) -> DiskLease {
        let length = self.length(inode);
        if !write || (!cfg!(windows) && length.is_none()) {
            // PlainFile bounds reads by the shared logical length, including
            // read handles that predate an allocation on a different lease.
            return Arc::new(file);
        }
        Arc::new(Object {
            file,
            inode,
            index: self.clone(),
            length: AtomicU64::new(length.unwrap_or(NONE)),
        })
    }
}

// DiskBacking reuses the original writable lease. PlainFile's byte guard
// serializes resize and write publication; no store-wide lock in this path.
struct Object {
    file: File,
    inode: u64,
    index: Arc<DirectoryState>,
    length: AtomicU64,
}

impl Object {
    fn publish(&self, length: u64) -> Result<()> {
        if !self.index.present.load(Ordering::Acquire) {
            fs::create_dir_all(&self.index.path).map_err(host_errno)?;
            sync_host_directory(self.index.path.parent().unwrap())?;
            self.index.present.store(true, Ordering::Release);
        }
        let path = self.index.path(self.inode);
        let mut bytes = [0; 24];
        bytes[..8].copy_from_slice(b"TRMEOF01");
        bytes[8..16].copy_from_slice(&length.to_le_bytes());
        bytes[16..].copy_from_slice(&(!length).to_le_bytes());
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let temp = path.with_extension("new");
        let mut f = options.open(&temp).map_err(host_errno)?;
        let result = (|| {
            f.write_all(&bytes)?;
            f.sync_all()?;
            drop(f);
            fs::rename(&temp, &path)
        })();
        if let Err(e) = result {
            let _ = fs::remove_file(temp);
            return Err(host_errno(e));
        }
        self.index.record(self.inode, length);
        self.length.store(length, Ordering::Relaxed);
        sync_host_directory(&self.index.path)
    }

    fn resize(&self, length: u64) -> Result<()> {
        let old = self.length.load(Ordering::Relaxed);
        if old == NONE {
            return self.file.set_len(length).map_err(host_errno);
        }
        let physical = self.file.metadata().map_err(host_errno)?.len();
        if length > old && length < physical {
            return self.publish(length);
        }
        // A shrink (including truncate to the current EOF) frees the tail.
        // Recovery always clips a surviving marker to physical EOF.
        if physical != length {
            self.file.set_len(length).map_err(host_errno)?;
        }
        self.retire()
    }

    fn retire(&self) -> Result<()> {
        self.file.sync_data().map_err(host_errno)?;
        self.index.remove(self.inode)?;
        self.length.store(NONE, Ordering::Relaxed);
        sync_host_directory(&self.index.path)
    }

    fn extend(&self, end: u64) -> Result<()> {
        if end <= self.length.load(Ordering::Relaxed) {
            return Ok(());
        }
        if end >= self.file.metadata().map_err(host_errno)?.len() {
            self.retire()
        } else {
            self.publish(end)
        }
    }
}

impl ObjectIo for Object {
    fn read_at(&self, bytes: &mut [u8], offset: u64) -> io::Result<usize> {
        FileExt::read_at(&self.file, bytes, offset)
    }
    fn write_at(&self, bytes: &[u8], offset: u64) -> io::Result<usize> {
        let n = FileExt::write_at(&self.file, bytes, offset)?;
        if n > 0 {
            self.extend(offset + n as u64).map_err(io::Error::other)?;
        }
        Ok(n)
    }
    fn blocks(&self) -> Result<u64> {
        self.file.blocks()
    }
    fn set_len(&self, length: u64) -> io::Result<()> {
        self.resize(length).map_err(io::Error::other)
    }
    fn reserve(&self, offset: u64, end: u64) -> Result<()> {
        if offset >= end || end > i64::MAX as u64 {
            return Err(Errno(22));
        }
        let physical = self.file.metadata().map_err(host_errno)?.len();
        if end > physical && self.length.load(Ordering::Relaxed) == NONE {
            self.publish(physical)?;
        }
        #[cfg(windows)]
        let result =
            trames_platform::materialize_range(&self.file, offset, end).map_err(host_errno);
        #[cfg(not(windows))]
        let result = self.file.reserve(offset, end).and_then(|()| {
            if end > physical {
                self.file.set_len(end).map_err(host_errno)?;
            }
            Ok(())
        });
        if result.is_err() && end > physical {
            self.file.set_len(physical).map_err(host_errno)?;
        }
        result
    }
    fn sync_range(&self, offset: u64, length: u64, flags: u32) -> Result<()> {
        self.file.sync_range(offset, length, flags)
    }
    fn sync(&self, data_only: bool) -> Result<()> {
        self.file.sync(data_only)
    }
}
