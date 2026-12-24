// SPDX-License-Identifier: GPL-3.0-or-later
//! Native private-store adapter. Only generated keys can address the
//! exclusively locked directory. Guest names never enter the host filesystem.
use super::*;
use core::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::{
    fs,
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
};
mod reservation;
const INSTALL: &str = "manifest.install";

pub(super) struct Native {
    installing: AtomicBool,
    root: PathBuf,
    reservations: Arc<reservation::DirectoryState>,
    _lock: File,
}
impl Drop for Native {
    fn drop(&mut self) {
        self.reservations.close();
    }
}
impl provider::RecordIo for File {
    fn sync_all(&self) -> io::Result<()> {
        File::sync_all(self)
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        File::set_len(self, len)
    }
}
fn regular(path: &Path) -> Result<()> {
    if !fs::symlink_metadata(path)
        .map_err(host_errno)?
        .file_type()
        .is_file()
    {
        return Err(Errno(22));
    }
    Ok(())
}
fn sync_host_directory(path: &Path) -> Result<()> {
    #[cfg(windows)]
    return trames_platform::fs::sync_directory(path).map_err(host_errno);
    #[cfg(unix)]
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(host_errno)
}
impl Native {
    pub(super) fn open(path: &Path, owner_lock: Option<&Path>) -> Result<Self> {
        Self::open_inner(path, owner_lock, false)
    }
    fn open_inner(path: &Path, owner_lock: Option<&Path>, reset: bool) -> Result<Self> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(path).map_err(host_errno)?;
        let root = path.canonicalize().map_err(host_errno)?;
        // Refuse an ordinary host folder accidentally selected as a private store.
        for entry in fs::read_dir(&root).map_err(host_errno)? {
            let entry = entry.map_err(host_errno)?;
            if ![
                "objects",
                reservation::DIR,
                "manifest",
                INSTALL,
                "manifest.new",
                "manifest.wal",
                ".lock",
            ]
            .iter()
            .any(|n| entry.file_name() == *n)
            {
                return Err(Errno(22));
            }
        }
        let lock_path = owner_lock
            .map(Path::to_path_buf)
            .unwrap_or_else(|| root.join(".lock"));
        if !lock_path.is_absolute() {
            return Err(Errno(22));
        }
        match fs::symlink_metadata(&lock_path) {
            Ok(_) => regular(&lock_path)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(host_errno(e)),
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        options.mode(0o600);
        let lock = options.open(&lock_path).map_err(host_errno)?;
        lock.try_lock().map_err(|_| Errno(16))?;
        // Inspect under the same lease used to publish. Never recover an
        // interrupted import as a missing manifest and an empty namespace.
        match fs::symlink_metadata(root.join(INSTALL)) {
            Ok(m) if reset && m.is_file() => {}
            Ok(_) => return Err(Errno(22)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(host_errno(e)),
        }
        let objects = root.join("objects");
        if !objects.try_exists().map_err(host_errno)? {
            builder.create(&objects).map_err(host_errno)?;
        }
        if !fs::symlink_metadata(&objects)
            .map_err(host_errno)?
            .file_type()
            .is_dir()
        {
            return Err(Errno(22));
        }

        Ok(Self {
            reservations: reservation::DirectoryState::open(&root, reset)?,
            root,
            _lock: lock,
            installing: AtomicBool::new(false),
        })
    }
    pub(super) fn begin_install(&mut self) -> Result<()> {
        for key in [Key::Manifest, Key::PendingManifest, Key::Journal] {
            if self.info(key)?.is_some() {
                return Err(Errno(17));
            }
        }
        if self.keys()?.next().transpose()?.is_some() {
            return Err(Errno(17));
        }
        // Reserve the name before the first write. Until the first normal
        // checkpoint replaces it, the empty marker means "no manifest".
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        options
            .open(self.root.join(INSTALL))
            .map_err(host_errno)?
            .sync_all()
            .map_err(host_errno)?;
        self.sync_directory(Directory::Root)?;
        if let Some(parent) = self.root.parent() {
            sync_host_directory(parent)?;
        }
        *self.installing.get_mut() = true;
        Ok(())
    }
    pub(super) fn installing(&self) -> bool {
        self.installing.load(Ordering::Acquire)
    }
    // The device excludes other submissions until the rename completes.
    pub(super) fn publish_install(&self) -> Result<()> {
        if !self.installing() {
            return Err(Errno(17));
        }
        if self.info(Key::Manifest)?.is_none() || self.info(Key::PendingManifest)?.is_some() {
            return Err(Errno(22));
        }
        self.sync_file(Key::Manifest)?;
        self.sync_directory(Directory::Objects)?;
        self.sync_directory(Directory::Root)?;
        let live = self.root.join("manifest");
        match fs::symlink_metadata(&live) {
            Ok(_) => return Err(Errno(17)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(host_errno(e)),
        }
        fs::rename(self.root.join(INSTALL), live).map_err(host_errno)?;
        // After rename the regular namespace is authoritative, even if
        // the final directory flush or the acknowledgement fails.
        self.installing.store(false, Ordering::Release);
        self.sync_directory(Directory::Root)
    }
    pub(super) fn keys(&self) -> Result<impl Iterator<Item = Result<Key>> + Send + 'static> {
        Ok(fs::read_dir(self.root.join("objects"))
            .map_err(host_errno)?
            .map(|entry| {
                let entry = entry.map_err(host_errno)?;
                let name = entry.file_name();
                let key = Key::parse_object(name.to_str().ok_or(Errno(22))?.as_bytes())?;
                regular(&entry.path())?;
                Ok(key)
            }))
    }
    // Physical staging is for capability records. Linux names and hard
    // links share a single inode, so they never alias hidden bytes this way.
    fn check_alias(&self, from: Key, to: Key) -> Result<()> {
        if [from, to]
            .into_iter()
            .any(|k| matches!(k, Key::Data(i) if self.reservations.length(i).is_some()))
        {
            return Err(Errno(22));
        }
        Ok(())
    }
    fn path(&self, key: Key) -> PathBuf {
        match key {
            Key::Manifest => self.root.join(if self.installing() {
                INSTALL
            } else {
                "manifest"
            }),
            Key::PendingManifest => self.root.join("manifest.new"),
            Key::Journal => self.root.join("manifest.wal"),
            _ => self
                .root
                .join("objects")
                .join(key.object_name().expect("object key")),
        }
    }
    fn open_regular(&self, key: Key, write: bool) -> Result<File> {
        let path = self.path(key);
        regular(&path)?;
        let mut options = OpenOptions::new();
        options.read(true).write(write);
        #[cfg(unix)]
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
        }
        let file = options.open(path).map_err(host_errno)?;
        if !file.metadata().map_err(host_errno)?.is_file() {
            return Err(Errno(22));
        }
        Ok(file)
    }
}

impl StoreIo for Native {
    fn can_reuse_manifest(&self, length: usize) -> bool {
        // Native::_lock spans this mount. If the directory entry has been
        // lost or replaced, preserve normal publication and error reporting.
        fs::symlink_metadata(self.path(Key::Manifest))
            .is_ok_and(|m| m.is_file() && m.len() == length as u64)
    }
    fn space(&self) -> Option<VolumeSpace> {
        #[cfg(windows)]
        let (total_bytes, available_bytes) = trames_platform::fs::volume_space(&self.root).ok()?;
        #[cfg(unix)]
        let (total_bytes, available_bytes) = {
            use std::os::fd::AsRawFd;
            // The owner lock may be on a different volume. Query the store.
            let directory = File::open(&self.root).ok()?;
            let mut out = core::mem::MaybeUninit::<libc::statvfs>::uninit();
            // SAFETY: the directory is retained and success initializes statvfs.
            if unsafe { libc::fstatvfs(directory.as_raw_fd(), out.as_mut_ptr()) } != 0 {
                return None;
            }
            let out = unsafe { out.assume_init() };
            // libc uses different field widths across supported targets.
            fn bytes(blocks: impl Into<u64>, size: impl Into<u64>) -> u64 {
                blocks.into().saturating_mul(size.into())
            }
            (
                bytes(out.f_blocks, out.f_frsize),
                bytes(out.f_bavail, out.f_frsize),
            )
        };
        (total_bytes > 0 && available_bytes <= total_bytes).then_some(VolumeSpace {
            total_bytes,
            available_bytes,
        })
    }
    fn info(&self, key: Key) -> Result<Option<provider::Info>> {
        let meta = match fs::symlink_metadata(self.path(key)) {
            Ok(meta) if meta.is_file() => meta,
            Ok(_) => return Err(Errno(22)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(host_errno(e)),
        };
        if key == Key::Manifest && meta.len() == 0 && self.installing() {
            return Ok(None);
        }
        #[cfg(unix)]
        let blocks = {
            use std::os::unix::fs::MetadataExt;
            Some(meta.blocks())
        };
        #[cfg(not(unix))]
        let blocks = None;
        if let Key::Data(inode) = key {
            if let Some(length) = self.reservations.length(inode) {
                return Ok(Some(provider::Info {
                    length: length.min(meta.len()),
                    reserved: Some(meta.len()),
                    blocks: None,
                }));
            }
        }
        Ok(Some(provider::Info {
            length: meta.len(),
            reserved: None,
            blocks,
        }))
    }
    fn visit(&self, visit: &mut dyn FnMut(Key) -> Result<()>) -> Result<()> {
        self.keys()?.try_for_each(|key| visit(key?))?;
        Ok(())
    }
    fn open_object(&self, inode: u64, write: bool) -> Result<DiskLease> {
        Ok(self
            .reservations
            .wrap(inode, self.open_regular(Key::Data(inode), write)?, write))
    }
    fn create_object(&self, inode: u64) -> Result<DiskLease> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options
            .open(self.path(Key::Data(inode)))
            .map_err(host_errno)?;
        #[cfg(windows)]
        trames_platform::mark_sparse(&file).map_err(host_errno)?;
        self.reservations.remove(inode)?;
        Ok(self.reservations.wrap(inode, file, true))
    }
    fn read(&self, key: Key) -> Result<Box<dyn Read + Send>> {
        let file = self.open_regular(key, false)?;
        if let Key::Data(inode) = key {
            if let Some(length) = self.reservations.length(inode) {
                return Ok(Box::new(file.take(length)));
            }
        }
        Ok(Box::new(file))
    }
    fn record(&self, key: Key) -> Result<Box<dyn provider::RecordIo>> {
        let mut options = OpenOptions::new();
        options.write(true);
        match key {
            Key::Journal => {
                options.read(true).create(true).truncate(false);
                #[cfg(unix)]
                options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt;
                    options.custom_flags(0x00200000);
                }
            }
            Key::PendingManifest
            | Key::PendingGrant(_)
            | Key::Staged(_, _, provider::Stage::New) => {
                options.create_new(true);
            }
            _ => return Err(Errno(22)),
        }
        #[cfg(unix)]
        options.mode(0o600);
        let file = options.open(self.path(key)).map_err(host_errno)?;
        if key == Key::Journal && !file.metadata().map_err(host_errno)?.is_file() {
            return Err(Errno(22));
        }
        Ok(Box::new(file))
    }
    fn remove(&self, key: Key) -> Result<()> {
        fs::remove_file(self.path(key)).map_err(host_errno)?;
        if let Key::Data(inode) = key {
            self.reservations.remove(inode)?;
        }
        Ok(())
    }
    fn link(&self, from: Key, to: Key) -> Result<()> {
        self.check_alias(from, to)?;
        fs::hard_link(self.path(from), self.path(to)).map_err(host_errno)
    }
    fn rename(&self, from: Key, to: Key) -> Result<()> {
        self.check_alias(from, to)?;
        fs::rename(self.path(from), self.path(to)).map_err(host_errno)
    }
    fn sync_file(&self, key: Key) -> Result<()> {
        self.open_regular(key, self.sync_needs_write())?
            .sync_all()
            .map_err(host_errno)
    }
    fn sync_directory(&self, directory: Directory) -> Result<()> {
        match directory {
            Directory::Root => sync_host_directory(&self.root),
            Directory::Objects => sync_host_directory(&self.root.join("objects")),
        }
    }
    fn sync_needs_write(&self) -> bool {
        cfg!(windows)
    }
}

#[cfg(test)]
impl DiskBacking {
    pub(crate) fn test_path(&self) -> PathBuf {
        self._store.as_ref().unwrap().object_path(self.inode)
    }
}
impl DiskStore {
    pub(super) fn open(path: &Path, owner_lock: Option<&Path>) -> Result<Arc<Self>> {
        let native = Native::open(path, owner_lock)?;
        #[cfg(test)]
        let root = native.root.clone();
        let store = Self::from_provider(Box::new(native));
        #[cfg(test)]
        let store = {
            let mut store = store;
            Arc::get_mut(&mut store).unwrap().root = Some(root);
            store
        };
        Ok(store)
    }
    #[cfg(test)]
    pub(super) fn object_path(&self, inode: u64) -> PathBuf {
        self.root
            .as_ref()
            .unwrap()
            .join("objects")
            .join(format!("{inode:016x}.dat"))
    }
}

impl Vfs {
    /// Native-only destructive reset of an app-owned private store. The caller
    /// must serialize reset with new opens. A live worker/orphan keeps the lock
    /// and returns EBUSY; unsupported/corrupt manifests need not be decoded.
    pub fn reset_disk(path: impl AsRef<Path>) -> Result<()> {
        Self::reset_disk_locked(path.as_ref(), None)
    }
    /// The native adapter must use the same owner lock for every open/reset.
    /// iOS keeps it in the containing app's private container, outside the shared
    /// data container whose file locks cannot survive application suspension.
    pub fn reset_disk_with_owner_lock(path: impl AsRef<Path>, owner_lock: &Path) -> Result<()> {
        Self::reset_disk_locked(path.as_ref(), Some(owner_lock))
    }
    fn reset_disk_locked(path: &Path, owner_lock: Option<&Path>) -> Result<()> {
        let disk = Native::open_inner(path, owner_lock, true)?;
        fs::remove_dir_all(&disk.root).map_err(host_errno)
    }
    /// Open an app-owned store. Guest path bytes never become host file names.
    pub fn open_disk(path: impl AsRef<Path>, options: DiskOptions) -> Result<Self> {
        Self::open_disk_locked(path.as_ref(), options, None)
    }
    /// Native single-writer embedding with an app-private owner lock. All opens
    /// and resets of this store must supply the same lock path. Read-only file
    /// providers must read the manifest/objects without opening another VFS.
    pub fn open_disk_with_owner_lock(
        path: impl AsRef<Path>,
        options: DiskOptions,
        owner_lock: &Path,
    ) -> Result<Self> {
        Self::open_disk_locked(path.as_ref(), options, Some(owner_lock))
    }
    fn open_disk_locked(
        path: &Path,
        options: DiskOptions,
        owner_lock: Option<&Path>,
    ) -> Result<Self> {
        Self::restore_disk(DiskStore::open(path, owner_lock)?, options)
    }
}

/// A native attachment can be passed through the public provider boundary
/// without giving a path to VFS, including in the test build.
#[cfg(test)]
pub(super) fn attach(path: &Path) -> Result<Box<dyn StoreIo>> {
    Ok(Box::new(Native::open(path, None)?))
}
