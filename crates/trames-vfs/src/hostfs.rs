// SPDX-License-Identifier: GPL-3.0-or-later
//! Explicit directory and single-file capabilities. No host pathname is inferred from guest input.
use super::*;
use alloc::ffi::CString;
use core::ffi::CStr;
use core::sync::atomic::AtomicBool;
mod path_syscalls;
#[cfg(target_os = "linux")]
use path_syscalls::open_beneath;
use path_syscalls::with_c_path;
use std::fs::{File, Metadata};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Mutex;
mod attach;
#[cfg(target_os = "linux")]
mod export;
#[cfg(target_os = "linux")]
mod metadata_cache;
pub(super) mod native_wait;
pub(super) mod notify;
mod path;
#[cfg(target_os = "linux")]
pub use export::{export, export_as};
#[cfg(target_os = "linux")]
mod posix_acl;
mod private_map;
mod xattr;
pub(super) use path::Position;
pub(super) use private_map::source as private_source;
pub(super) use xattr::XattrTarget;

fn errno(error: trames_shared::io::Error) -> Errno {
    let code = match error.raw_os_error() {
        Some(libc::ENOTDIR) => 20,
        Some(libc::EISDIR) => 21,
        Some(libc::ENOTEMPTY) => 39,
        Some(libc::ELOOP) => 40,
        Some(libc::EROFS) => 30,
        Some(libc::EXDEV) => 18,
        Some(libc::EOPNOTSUPP) => 95,
        Some(libc::EBUSY) => 16,
        Some(libc::EMLINK) => 31,
        Some(libc::EBADF) => 9,
        _ => return storage::host_errno(error),
    };
    Errno(code)
}
fn status(result: libc::c_int) -> Result<()> {
    if result < 0 {
        Err(errno(trames_shared::io::Error::last_os_error()))
    } else {
        Ok(())
    }
}
use attach::validate_component;
fn component(name: &[u8]) -> Result<CString> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
        return Err(Errno(22));
    }
    // CString's slice constructor reserves its terminator in the same allocation.
    CString::new(name).map_err(|_| Errno(22))
}
fn metadata_flags() -> i32 {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        libc::O_EVTONLY | libc::O_SYMLINK
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        libc::O_PATH
    }
}
fn directory_flags() -> i32 {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        libc::O_SEARCH
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        libc::O_PATH | libc::O_DIRECTORY
    }
}
fn open_at(parent: &File, name: &CStr, flags: i32, mode: u32) -> Result<File> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    let nofollow = if flags & (libc::O_NOFOLLOW_ANY | libc::O_SYMLINK) != 0 {
        0
    } else {
        libc::O_NOFOLLOW
    };
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    let nofollow = libc::O_NOFOLLOW;
    // SAFETY: a live directory capability and NUL-terminated component; the
    // resulting owned fd is CLOEXEC and never follows a native symbolic link.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | nofollow | libc::O_NONBLOCK,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(errno(trames_shared::io::Error::last_os_error()));
    }
    // SAFETY: openat returned a fresh owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}
fn meta_at(parent: &File, name: &CStr) -> Result<libc::stat> {
    meta_at_flags(parent, name, libc::AT_SYMLINK_NOFOLLOW)
}
fn meta_at_flags(parent: &File, name: &CStr, flags: i32) -> Result<libc::stat> {
    let mut out = core::mem::MaybeUninit::uninit();
    // SAFETY: one initialized stat on success, retained directory, valid name.
    status(unsafe { libc::fstatat(parent.as_raw_fd(), name.as_ptr(), out.as_mut_ptr(), flags) })?;
    // SAFETY: successful fstatat initialized all fields.
    Ok(unsafe { out.assume_init() })
}
pub(super) struct Root {
    // A file grant holds only the granted inode. It never opens its parent.
    directory: File,
    single_file: bool,
    readonly: bool,
    fast: bool,
    uid: (u32, u32),
    gid: (u32, u32),
}
pub(super) enum Parent<'a> {
    Root(&'a File),
    Open(File),
    Shared(Arc<OpenFile>),
}
impl core::ops::Deref for Parent<'_> {
    type Target = File;
    fn deref(&self) -> &File {
        match self {
            Self::Root(file) => file,
            Self::Open(file) => file,
            Self::Shared(file) => &file.file,
        }
    }
}
impl Root {
    fn guest_id(&self, group: bool, id: u32) -> u32 {
        let (native, guest) = if group { self.gid } else { self.uid };
        if id == native {
            guest
        } else {
            id
        }
    }
    fn native_id(&self, group: bool, id: u32) -> Result<u32> {
        let (native, guest) = if group { self.gid } else { self.uid };
        if id == u32::MAX {
            return Ok(id);
        }
        if id == guest {
            return Ok(native);
        }
        // A grant substitutes its native owner; its old numerical ID cannot
        // independently name another guest principal through the same grant.
        if id == native {
            return Err(Errno(22));
        }
        Ok(id)
    }
    fn metadata(&self, key: &[u8]) -> Result<libc::stat> {
        let relative = self.relative(key)?;
        if self.single_file {
            if relative != b"." {
                return Err(Errno(20));
            }
            let mut out = core::mem::MaybeUninit::uninit();
            // SAFETY: the grant owns the descriptor, fstat initializes the output on success.
            status(unsafe { libc::fstat(self.directory.as_raw_fd(), out.as_mut_ptr()) })?;
            return Ok(unsafe { out.assume_init() });
        }
        #[cfg(target_vendor = "apple")]
        {
            const NOFOLLOW_ANY: i32 = 0x0800;
            let invoke = |name: &CStr| {
                meta_at_flags(
                    &self.directory,
                    name,
                    libc::AT_SYMLINK_NOFOLLOW | NOFOLLOW_ANY,
                )
            };
            let result = if self.fast {
                with_c_path(relative, invoke)
            } else {
                invoke(&CString::new(relative).map_err(|_| Errno(22))?)
            };
            match result {
                Err(Errno(22)) => {}
                result => return result,
            }
        }
        #[cfg(target_os = "linux")]
        if self.fast {
            let (prefix, name) = Self::split_parent(relative);
            if prefix.is_empty() {
                return with_c_path(name, |name| meta_at(&self.directory, name));
            }
            let fast = with_c_path(prefix, |prefix| {
                Ok(open_beneath(&self.directory, prefix, directory_flags()))
            })?;
            if let Some(parent) = fast {
                return with_c_path(name, |name| meta_at(&parent?, name));
            }
        }
        let (parent, name) = self.parent(key)?;
        meta_at(&parent, &name)
    }
    fn relative<'a>(&self, key: &'a [u8]) -> Result<&'a [u8]> {
        if key
            .split(|&b| b == b'/')
            .any(|part| part == b"." || part == b"..")
        {
            return Err(Errno(22));
        }
        let start = key.iter().position(|&b| b != b'/').unwrap_or(key.len());
        let end = key
            .iter()
            .rposition(|&b| b != b'/')
            .map_or(start, |at| at + 1);
        let key = &key[start..end];
        Ok(if key.is_empty() { b"." } else { key })
    }
    fn split_parent(key: &[u8]) -> (&[u8], &[u8]) {
        key.iter()
            .rposition(|&b| b == b'/')
            .map_or((b"".as_slice(), key), |at| (&key[..at], &key[at + 1..]))
    }
    fn parent(&self, key: &[u8]) -> Result<(Parent<'_>, CString)> {
        let relative = self.relative(key)?;
        let (prefix, leaf) = Self::split_parent(relative);
        let name = CString::new(leaf).map_err(|_| Errno(22))?;
        if prefix.is_empty() {
            return Ok((Parent::Root(&self.directory), name));
        }
        #[cfg(target_vendor = "apple")]
        {
            let directory = with_c_path(prefix, |path| {
                open_at(
                    &self.directory,
                    path,
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW_ANY,
                    0,
                )
            })?;
            Ok((Parent::Open(directory), name))
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            #[cfg(target_os = "linux")]
            if self.fast {
                if let Some(directory) = with_c_path(prefix, |prefix| {
                    Ok(open_beneath(&self.directory, prefix, directory_flags()))
                })? {
                    return Ok((Parent::Open(directory?), name));
                }
            }
            let mut directory = Parent::Root(&self.directory);
            for part in prefix.split(|&b| b == b'/').filter(|p| !p.is_empty()) {
                directory = Parent::Open(with_c_path(part, |part| {
                    open_at(&directory, part, libc::O_RDONLY | libc::O_DIRECTORY, 0)
                })?);
            }
            Ok((directory, name))
        }
    }
    fn open(&self, key: &[u8], access: u32, directory: bool) -> Result<File> {
        if access != 0 && self.readonly {
            return Err(Errno(30));
        }
        if self.single_file {
            if directory || self.relative(key)? != b"." {
                return Err(Errno(20));
            }
            return self.directory.try_clone().map_err(errno);
        }
        let flags = match access {
            0 => libc::O_RDONLY,
            1 => libc::O_WRONLY,
            _ => libc::O_RDWR,
        } | if directory { libc::O_DIRECTORY } else { 0 };
        #[cfg(target_os = "linux")]
        if self.fast {
            if let Some(file) = with_c_path(self.relative(key)?, |name| {
                Ok(open_beneath(&self.directory, name, flags))
            })? {
                return file;
            }
        }
        let (parent, name) = self.parent(key)?;
        open_at(&parent, &name, flags, 0)
    }
    fn writable(&self) -> Result<()> {
        if self.readonly {
            Err(Errno(30))
        } else {
            Ok(())
        }
    }
}
pub(super) struct OpenFile {
    pub file: File,
    root: Arc<Root>,
}
#[cfg(not(target_vendor = "apple"))]
struct MetadataPath([u8; 32]);
#[cfg(not(target_vendor = "apple"))]
impl MetadataPath {
    fn as_ptr(&self) -> *const libc::c_char {
        self.0.as_ptr().cast()
    }
}
#[cfg(not(target_vendor = "apple"))]
fn metadata_path(file: &File) -> Result<Option<MetadataPath>> {
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    status(flags)?;
    if flags & libc::O_PATH == 0 {
        return Ok(None);
    }
    use trames_shared::io::Write as _;
    let mut path = MetadataPath([0; 32]);
    // An i32 FD and this literal fit within 31 bytes; the last stays NUL.
    write!(
        trames_shared::io::Cursor::new(&mut path.0[..31]),
        "/proc/self/fd/{}",
        file.as_raw_fd()
    )
    .map_err(errno)?;
    Ok(Some(path))
}
impl OpenFile {
    fn chmod(&self, mode: u32) -> Result<()> {
        let mode = (mode & 0o7777) as libc::mode_t;
        #[cfg(not(target_vendor = "apple"))]
        if let Some(path) = metadata_path(&self.file)? {
            // SAFETY: this proc magic link jumps to the retained inode, even
            // after unlink; it never re-resolves the guest's original name.
            return status(unsafe { libc::chmod(path.as_ptr(), mode) });
        }
        // SAFETY: live descriptor and scalar mode, no user pointer or lookup.
        status(unsafe { libc::fchmod(self.file.as_raw_fd(), mode) })
    }
    fn chown(&self, uid: u32, gid: u32) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: AT_EMPTY_PATH addresses this original O_PATH/ordinary
            // descriptor, including a symlink, without using its mutable name.
            status(unsafe {
                libc::fchownat(
                    self.file.as_raw_fd(),
                    c"".as_ptr(),
                    uid,
                    gid,
                    libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW,
                )
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            // SAFETY: the original descriptor also retains an O_SYMLINK vnode.
            status(unsafe { libc::fchown(self.file.as_raw_fd(), uid, gid) })
        }
    }
    pub fn refresh_permissions(&self, node: &NodeRef) -> Result<()> {
        let native = self.native_stat()?;
        #[cfg(target_os = "linux")]
        posix_acl::refresh(self, node, &native)?;
        let stat = encode_stat(&self.root, &native);
        let word = |offset| u32::from_le_bytes(stat[offset..offset + 4].try_into().unwrap());
        let (mode, uid, gid) = (word(16), word(24), word(28));
        let changed = {
            let state = node.borrow();
            state.mode != mode || state.uid != uid || state.gid != gid
        };
        if changed {
            let mut state = node.borrow_mut();
            state.mode = mode;
            state.uid = uid;
            state.gid = gid;
        }
        Ok(())
    }
    pub fn stat(&self) -> Result<[u8; 128]> {
        Ok(encode_stat(&self.root, &self.native_stat()?))
    }
    fn native_stat(&self) -> Result<libc::stat> {
        let mut native = core::mem::MaybeUninit::uninit();
        // SAFETY: retained original fd and space for one initialized native stat.
        status(unsafe { libc::fstat(self.file.as_raw_fd(), native.as_mut_ptr()) })?;
        Ok(unsafe { native.assume_init() })
    }
}
#[allow(clippy::unnecessary_cast)]
fn encode_stat(root: &Root, meta: &libc::stat) -> [u8; 128] {
    let mut out = [0; 128];
    for (offset, value) in [
        (0, meta.st_dev as u64),
        (8, meta.st_ino as u64),
        (48, meta.st_size.max(0) as u64),
        (64, meta.st_blocks as u64),
    ] {
        out[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    for (offset, value) in [
        (16, meta.st_mode as u32),
        (20, meta.st_nlink as u32),
        (
            24,
            if meta.st_uid == root.uid.0 {
                root.uid.1
            } else {
                meta.st_uid
            },
        ),
        (
            28,
            if meta.st_gid == root.gid.0 {
                root.gid.1
            } else {
                meta.st_gid
            },
        ),
        (56, 4096),
    ] {
        out[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    for (offset, time) in [72, 88, 104].into_iter().zip(stat_times(meta)) {
        out[offset..offset + 8].copy_from_slice(&time.seconds.to_le_bytes());
        out[offset + 8..offset + 16].copy_from_slice(&(time.nanos as u64).to_le_bytes());
    }
    out
}

fn creation_mode(parent: &File, mode: u32, umask: u32) -> Result<u32> {
    #[cfg(target_os = "linux")]
    {
        // Query the same retained directory used by mkdirat/openat. A native
        // default ACL replaces umask; the kernel applies its mask to mode.
        let name = CString::new(acl::DEFAULT).unwrap();
        match xattr::Native::from_file(parent)?.read(Some(&name), &mut []) {
            Ok(_) => return Ok(mode),
            Err(Errno(61 | 95)) => {}
            Err(error) => return Err(error),
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = parent;
    Ok(mode & !umask)
}
use attach::FileState;
pub(super) struct HostFile {
    root: Arc<Root>,
    identity: (u64, u64),
    directory: bool,
    key: parking_lot::RwLock<Vec<u8>>,
    state: Mutex<FileState>,
    length: AtomicU64,
    length_generation: AtomicU64,
    mapping_events: trames_shared::ChangeSource,
}
impl HostFile {
    pub fn key_hint(&self) -> Vec<u8> {
        self.key.read().clone()
    }
    pub(super) fn matches_stat(&self, stat: &[u8; 128]) -> bool {
        stat[..8] == self.identity.0.to_le_bytes() && stat[8..16] == self.identity.1.to_le_bytes()
    }
    pub fn chmod(&self, node: &NodeRef, mode: u32) -> Result<()> {
        self.root.writable()?;
        let file = self.metadata_file()?;
        file.chmod(mode)?;
        file.refresh_permissions(node)
    }
    pub fn chown(&self, node: &NodeRef, uid: u32, gid: u32) -> Result<()> {
        self.root.writable()?;
        let uid = self.root.native_id(false, uid)?;
        let gid = self.root.native_id(true, gid)?;
        let file = self.metadata_file()?;
        file.chown(uid, gid)?;
        file.refresh_permissions(node)
    }
    pub fn times(&self, node: &NodeRef, values: [Option<storage::Timestamp>; 2]) -> Result<()> {
        self.root.writable()?;
        let times: [libc::timespec; 2] = values.map(|time| match time {
            Some(time) => libc::timespec {
                tv_sec: time.seconds,
                tv_nsec: time.nanos as _,
            },
            None => libc::timespec {
                tv_sec: 0,
                tv_nsec: libc::UTIME_OMIT,
            },
        });
        if matches!(node.borrow().content, Content::Symlink(_)) {
            let (parent, name) = self.root.parent(&self.key.read())?;
            // SAFETY: two initialized timespecs and anchored link pathname.
            status(unsafe {
                libc::utimensat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    times.as_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            })
        } else {
            let file = self.any_file()?;
            // SAFETY: two initialized timespecs and the retained file descriptor.
            #[cfg(target_vendor = "apple")]
            return status(unsafe { libc::futimens(file.file.as_raw_fd(), times.as_ptr()) });
            #[cfg(not(target_vendor = "apple"))]
            status(unsafe {
                libc::utimensat(
                    file.file.as_raw_fd(),
                    c"".as_ptr(),
                    times.as_ptr(),
                    libc::AT_EMPTY_PATH,
                )
            })
        }
    }

    pub fn append(&self, bytes: &[u8]) -> Result<(usize, u64)> {
        let file = self.file(true)?;
        // PlainFile's existing data write guard excludes changes to these
        // private descriptor flags by other guest writes. The actual append is
        // one native write, atomic against independent host appenders too.
        let fd = file.file.as_raw_fd();
        // SAFETY: live owned descriptor, scalar fcntl commands.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        status(flags)?;
        status(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_APPEND) })?;
        // SAFETY: input lives through the call; the descriptor is retained.
        let count = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        let error = trames_shared::io::Error::last_os_error();
        let end = unsafe { libc::lseek(fd, 0, libc::SEEK_CUR) };
        let restored = unsafe { libc::fcntl(fd, libc::F_SETFL, flags) };
        status(restored)?;
        if count < 0 {
            return Err(errno(error));
        }
        if end < 0 {
            return Err(Errno(5));
        }
        Ok((count as usize, end as u64))
    }
    // A new guest open always goes through native open admission. Retained
    // descriptors/mappings subsequently use the original native inode.
    pub fn acquire(&self, access: u32) -> Result<Arc<OpenFile>> {
        let key = self.key.read().clone();
        let file = self.root.open(&key, access, self.directory)?;
        self.retain(file, access)
    }
    fn retain(&self, file: File, access: u32) -> Result<Arc<OpenFile>> {
        let meta = file.metadata().map_err(errno)?;
        if (meta.dev(), meta.ino()) != self.identity {
            return Err(Errno(2));
        }
        if !meta.is_file() && !meta.is_dir() {
            return Err(Errno(95));
        }
        self.publish_length(meta.len());
        let handle = Arc::new(OpenFile {
            file,
            root: self.root.clone(),
        });
        let mut state = self.state.lock().unwrap();
        let handles = &mut state.handles[access as usize];
        handles.retain(|file| file.strong_count() != 0);
        handles.push(Arc::downgrade(&handle));
        Ok(handle)
    }
    pub fn file(&self, write: bool) -> Result<Arc<OpenFile>> {
        if write {
            self.root.writable()?;
        }
        let found = self.state.lock().unwrap().retained(Some(write));
        if let Some(file) = found {
            return Ok(file);
        }
        #[cfg(target_os = "linux")]
        let original = self.state.lock().unwrap().metadata.upgrade();
        #[cfg(target_os = "linux")]
        if let Some(original) = original {
            let path =
                CString::new(format!("/proc/self/fd/{}", original.file.as_raw_fd())).unwrap();
            let access = u32::from(write);
            let flags = if write {
                libc::O_WRONLY
            } else {
                libc::O_RDONLY
            };
            // SAFETY: this live original descriptor, rather than the mutable
            // guest name, identifies the inode. Native open still checks the
            // requested access; no new guest pathname open uses this helper.
            let fd =
                unsafe { libc::open(path.as_ptr(), flags | libc::O_CLOEXEC | libc::O_NONBLOCK) };
            if fd < 0 {
                return Err(errno(trames_shared::io::Error::last_os_error()));
            }
            // SAFETY: open returned a fresh owned descriptor.
            return self.retain(unsafe { File::from_raw_fd(fd) }, access);
        }
        self.acquire(u32::from(write))
    }
    pub fn len(&self) -> u64 {
        if let Ok(meta) = self.metadata() {
            self.publish_length(meta.len());
        }
        self.length.load(Ordering::Relaxed)
    }
    pub(super) fn publish_length(&self, length: u64) {
        if self.length.load(Ordering::Relaxed) == length {
            return;
        }
        let old = self.length.swap(length, Ordering::Relaxed);
        if old != length {
            self.length_generation.fetch_add(1, Ordering::Relaxed);
            self.mapping_events.resized(old, length);
            trames_memory::backing_changed();
        }
    }
    pub(super) fn blocks(&self) -> Result<u64> {
        Ok(self.metadata()?.blocks())
    }
    pub fn metadata(&self) -> Result<Metadata> {
        self.any_file()?.file.metadata().map_err(errno)
    }
    pub fn any_file(&self) -> Result<Arc<OpenFile>> {
        let mut state = self.state.lock().unwrap();
        let handle = state.retained(None).or_else(|| state.metadata.upgrade());
        drop(state);
        match handle {
            Some(handle) => Ok(handle),
            None => self.acquire(0),
        }
    }
    pub(super) fn metadata_file(&self) -> Result<Arc<OpenFile>> {
        let mut state = self.state.lock().unwrap();
        let file = state.retained(None).or_else(|| state.metadata.upgrade());
        drop(state);
        file.map_or_else(|| self.pin_path(), Ok)
    }
    pub(super) fn pin_path(&self) -> Result<Arc<OpenFile>> {
        if self.root.single_file {
            return self.acquire(0);
        }
        let (parent, name) = self.root.parent(&self.key.read())?;
        let file = if self.directory {
            match open_at(&parent, &name, directory_flags(), 0) {
                Err(Errno(13)) => open_at(&parent, &name, metadata_flags(), 0)?,
                result => result?,
            }
        } else {
            open_at(&parent, &name, metadata_flags(), 0)?
        };
        let meta = file.metadata().map_err(errno)?;
        if (meta.dev(), meta.ino()) != self.identity {
            return Err(Errno(2));
        }
        let handle = Arc::new(OpenFile {
            file,
            root: self.root.clone(),
        });
        self.state.lock().unwrap().metadata = Arc::downgrade(&handle);
        Ok(handle)
    }
}
struct Entry {
    kind: u32,
    node: alloc::sync::Weak<Inode>,
    file: Arc<HostFile>,
}
pub(super) struct HostFs {
    root: Arc<Root>,
    entries: parking_lot::RwLock<BTreeMap<(u64, u64), Entry>>,
}
fn native_path(file: &File) -> Result<std::path::PathBuf> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        use std::os::unix::ffi::OsStringExt;
        let mut path = vec![0; libc::MAXPATHLEN as usize];
        // SAFETY: F_GETPATH writes at most MAXPATHLEN bytes to this buffer.
        status(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) })?;
        path.truncate(path.iter().position(|&b| b == 0).ok_or(Errno(36))?);
        Ok(std::path::PathBuf::from(std::ffi::OsString::from_vec(path)))
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).map_err(errno)
    }
}
impl HostFs {
    pub(super) fn reconfigure_writable(&self) -> Result<()> {
        self.root.writable()
    }
    pub fn stat_at(&self, key: &[u8]) -> Result<[u8; 128]> {
        Ok(encode_stat(&self.root, &self.root.metadata(key)?))
    }
    #[allow(clippy::unnecessary_cast)]
    pub fn key_of(&self, filesystem: &FsHandle, node: &NodeRef) -> Result<Vec<u8>> {
        let file = node.host.get().ok_or(Errno(2))?;
        let handle = file.any_file()?;
        if handle.file.metadata().map_err(errno)?.nlink() == 0 {
            return Err(Errno(2));
        }
        let root = native_path(&self.root.directory)?;
        let path = native_path(&handle.file)?;
        let relative = path.strip_prefix(&root).map_err(|_| Errno(2))?;
        let mut key = b"/".to_vec();
        key.extend_from_slice(relative.as_os_str().as_bytes());
        if file.directory {
            // Darwin can keep a removed directory's old F_GETPATH spelling
            // and a nonzero link count. Validate the name's inode, not just
            // its text. Ancestor DAC failure must not add a getcwd policy.
            match self.root.metadata(&key) {
                Ok(meta) if (meta.st_dev as u64, meta.st_ino) != file.identity => {
                    return Err(Errno(2));
                }
                Err(Errno(2)) => return Err(Errno(2)),
                Err(Errno(13)) | Ok(_) => {}
                Err(error) => return Err(error),
            }
        }
        let previous = file.key.read().clone();
        if key != previous {
            let mut fs = filesystem.borrow_mut();
            if file.directory {
                fs.paths.remove(&previous);
            }
            fs.paths.insert(key.clone(), node.clone());
            drop(fs);
            *file.key.write() = key.clone();
        }
        Ok(key)
    }
    // libc's stat/statvfs scalar widths differ between Darwin and Linux.
    #[allow(clippy::unnecessary_cast)]
    pub fn statfs(&self, flags: u64) -> Result<[u8; 120]> {
        let mut native = core::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: retained directory and space for one initialized statvfs.
        status(unsafe { libc::fstatvfs(self.root.directory.as_raw_fd(), native.as_mut_ptr()) })?;
        let native = unsafe { native.assume_init() };
        let mut out = [0; 120];
        for (offset, value) in [
            (0, 0x686f7374),
            (8, native.f_frsize as u64),
            (16, native.f_blocks as u64),
            (24, native.f_bfree as u64),
            (32, native.f_bavail as u64),
            (40, native.f_files as u64),
            (48, native.f_ffree as u64),
            (64, native.f_namemax as u64),
            (72, native.f_frsize as u64),
            (80, flags),
        ] {
            out[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        Ok(out)
    }
    fn new(path: &Path, readonly: bool, uid: u32, gid: u32) -> Result<Arc<Self>> {
        use std::os::unix::fs::OpenOptionsExt;
        let path = std::fs::canonicalize(path).map_err(errno)?;
        let directory = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)
            .map_err(errno)?;
        Self::from_file(directory, readonly, uid, gid)
    }
    fn from_file(directory: File, readonly: bool, uid: u32, gid: u32) -> Result<Arc<Self>> {
        let meta = directory.metadata().map_err(errno)?;
        let single_file = meta.is_file();
        if single_file {
            // Positional reads and writes share a private open description. Do
            // not accept append-only handles or upgrade a read-only grant.
            // SAFETY: the descriptor is live, F_GETFL has no pointer argument.
            let flags = unsafe { libc::fcntl(directory.as_raw_fd(), libc::F_GETFL) };
            status(flags)?;
            if flags & libc::O_APPEND != 0
                || flags & libc::O_ACCMODE == libc::O_WRONLY
                || (!readonly && flags & libc::O_ACCMODE != libc::O_RDWR)
            {
                return Err(Errno(13));
            }
            #[cfg(target_os = "linux")]
            if flags & libc::O_PATH != 0 {
                return Err(Errno(9));
            }
        } else if !meta.is_dir() {
            return Err(Errno(95));
        }
        // SAFETY: getuid/getgid have no memory arguments or effects.
        let (native_uid, native_gid) = unsafe { (libc::getuid(), libc::getgid()) };
        Ok(Arc::new(Self {
            root: Arc::new(Root {
                directory,
                single_file,
                readonly,
                fast: std::env::var_os("TRAMES_VFS_FAST_PATHS")
                    .is_none_or(|value| value != "0" && value != "off" && value != "false"),
                uid: (native_uid, uid),
                gid: (native_gid, gid),
            }),
            entries: parking_lot::RwLock::new(BTreeMap::new()),
        }))
    }
    pub fn readonly(&self) -> bool {
        self.root.readonly
    }
    #[allow(clippy::unnecessary_cast)]
    pub fn lookup(&self, filesystem: &FsHandle, key: &[u8]) -> Result<NodeRef> {
        let meta = match self.root.metadata(key) {
            Ok(meta) => meta,
            Err(error) => {
                if !self.root.fast || filesystem.borrow().paths.contains_key(key) {
                    filesystem.borrow_mut().paths.remove(key);
                }
                return Err(error);
            }
        };
        self.lookup_metadata(filesystem, key, meta, None, None)
    }
    #[allow(clippy::unnecessary_cast)]
    fn lookup_metadata(
        &self,
        filesystem: &FsHandle,
        key: &[u8],
        meta: libc::stat,
        relative: Option<(&File, &CStr)>,
        original: Option<&Arc<OpenFile>>,
    ) -> Result<NodeRef> {
        #[cfg(not(target_os = "linux"))]
        let _ = original;
        let kind = meta.st_mode as u32 & 0o170000;
        if !matches!(kind, 0o100000 | 0o40000 | 0o120000) {
            return Err(Errno(95));
        }
        let identity = (meta.st_dev as u64, meta.st_ino);
        let existing = self
            .entries
            .read()
            .get(&identity)
            .filter(|entry| entry.kind == kind)
            .and_then(|entry| entry.node.upgrade());
        let mut created = existing.is_none();
        let node = match existing {
            Some(node) => node,
            None => {
                let file = Arc::new(HostFile {
                    root: self.root.clone(),
                    identity,
                    directory: kind == 0o40000,
                    key: parking_lot::RwLock::new(key.to_vec()),
                    state: Mutex::new(FileState {
                        handles: core::array::from_fn(|_| Vec::new()),
                        metadata: alloc::sync::Weak::new(),
                    }),
                    length: AtomicU64::new(meta.st_size.max(0) as u64),
                    length_generation: AtomicU64::new(0),
                    mapping_events: Default::default(),
                });
                let content = match kind {
                    0o40000 => Content::Directory,
                    0o120000 => {
                        let (parent, name) = match relative {
                            Some((parent, name)) => (Parent::Root(parent), name.to_owned()),
                            None => self.root.parent(key)?,
                        };
                        let mut target = vec![0; MAX_PATH];
                        // SAFETY: retained parent, valid name and writable output buffer.
                        let count = unsafe {
                            libc::readlinkat(
                                parent.as_raw_fd(),
                                name.as_ptr(),
                                target.as_mut_ptr().cast(),
                                target.len(),
                            )
                        };
                        if count < 0 {
                            return Err(errno(trames_shared::io::Error::last_os_error()));
                        }
                        if count as usize == target.len() {
                            return Err(Errno(36));
                        }
                        target.truncate(count as usize);
                        Content::Symlink(target)
                    }
                    _ => attach::regular(&file, identity, meta.st_size.max(0) as u64),
                };
                let node = Arc::new(Inode::new(Node {
                    identity: 0,
                    record_locks: trames_shared::Published::new(),
                    whole_locks: trames_shared::Published::new(),
                    notifications: inotify::Marks::default(),
                    path_hint: Default::default(),
                    device: identity.0,
                    content,
                    mode: meta.st_mode as u32,
                    uid: 0,
                    gid: 0,
                    volatile: false,
                    inode: identity.1,
                    links: meta.st_nlink as u32,
                    times: [storage::Timestamp::default(); 3],
                    seals: None,
                    xattrs: BTreeMap::new(),
                }));
                node.host.set(file.clone()).ok().expect("new host inode");
                node
            }
        };
        let node = if created {
            let mut entries = self.entries.write();
            if let Some(existing) = entries
                .get(&identity)
                .filter(|entry| entry.kind == kind)
                .and_then(|entry| entry.node.upgrade())
            {
                created = false;
                existing
            } else {
                entries.insert(
                    identity,
                    Entry {
                        kind,
                        node: Arc::downgrade(&node),
                        file: node.host.get().unwrap().clone(),
                    },
                );
                node
            }
        } else {
            node
        };
        let file = node.host.get().expect("host identity");
        if !self.root.fast || file.key.read().as_slice() != key {
            let mut hint = file.key.write();
            hint.clear();
            hint.extend_from_slice(key);
        }
        file.publish_length(meta.st_size.max(0) as u64);
        let (mode, uid, gid, links, times) = (
            meta.st_mode as u32,
            self.root.guest_id(false, meta.st_uid),
            self.root.guest_id(true, meta.st_gid),
            meta.st_nlink as u32,
            stat_times(&meta),
        );
        let changed = !self.root.fast || {
            let n = node.borrow();
            n.mode != mode || n.uid != uid || n.gid != gid || n.links != links || n.times != times
        };
        if changed {
            let mut n = node.borrow_mut();
            n.mode = mode;
            n.uid = uid;
            n.gid = gid;
            n.links = links;
            n.times = times;
        }
        #[cfg(target_os = "linux")]
        if kind != 0o120000 {
            if let Some(original) = original {
                posix_acl::refresh(original, &node, &meta)?;
            } else {
                let host = node.host.get().expect("host inode");
                metadata_cache::with(
                    host,
                    || match relative {
                        Some((parent, name)) => {
                            let file = open_at(parent, name, metadata_flags(), 0)?;
                            let current = file.metadata().map_err(errno)?;
                            if (current.dev(), current.ino()) != host.identity {
                                return Err(Errno(2));
                            }
                            Ok(Arc::new(OpenFile {
                                file,
                                root: self.root.clone(),
                            }))
                        }
                        None => host.metadata_file(),
                    },
                    |original| posix_acl::refresh(original, &node, &meta),
                )?;
            }
        }
        let mapped = self.root.fast && !created && filesystem.borrow().paths.points_to(key, &node);
        let collect = if !mapped {
            let mut fs = filesystem.borrow_mut();
            if !self.root.fast
                || fs
                    .paths
                    .get(key)
                    .is_none_or(|existing| !Arc::ptr_eq(existing, &node))
            {
                fs.paths.insert(key.to_vec(), node.clone());
            }
            let collect = if created {
                fs.track_inode(&node)?;
                fs.next_inode = fs.next_inode.wrapping_add(1);
                fs.next_inode.is_multiple_of(1024)
            } else {
                false
            };
            if collect {
                fs.inodes.retain(|node| node.strong_count() != 0);
            }
            collect
        } else {
            false
        };
        if collect {
            self.entries
                .write()
                .retain(|_, entry| entry.node.strong_count() != 0);
        }
        Ok(node)
    }
    pub fn lease(&self, node: &NodeRef, flags: u32) -> Result<Option<Arc<OpenFile>>> {
        let n = node.borrow();
        let file = self
            .entries
            .read()
            .get(&(n.device, n.inode))
            .ok_or(Errno(2))?
            .file
            .clone();
        drop(n);
        if flags & O_PATH != 0 {
            file.pin_path().map(Some)
        } else {
            file.acquire(flags & 3).map(Some)
        }
    }
    pub fn create(
        &self,
        filesystem: &FsHandle,
        path: &ResolvedPath,
        content: &Content,
        mode: u32,
        umask: u32,
    ) -> Result<NodeRef> {
        self.root.writable()?;
        let (parent, name) = self.parent_path(filesystem, path)?;
        let mode = if matches!(content, Content::Symlink(_)) {
            mode
        } else {
            creation_mode(&parent, mode, umask)?
        };
        match content {
            Content::Directory => {
                // SAFETY: retained directory capability, valid final component.
                status(unsafe {
                    libc::mkdirat(
                        parent.as_raw_fd(),
                        name.as_ptr(),
                        (mode & 0o7777) as libc::mode_t,
                    )
                })?;
            }
            Content::Symlink(target) => {
                let target = CString::new(target.as_slice()).map_err(|_| Errno(22))?;
                // SAFETY: both strings valid; symlink contents are never resolved natively.
                status(unsafe {
                    libc::symlinkat(target.as_ptr(), parent.as_raw_fd(), name.as_ptr())
                })?;
            }
            Content::File(_) => {
                open_at(
                    &parent,
                    &name,
                    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
                    mode & 0o7777,
                )?;
            }
            _ => return Err(Errno(95)),
        }
        self.lookup_path(filesystem, path)
    }
    pub fn create_open(
        &self,
        filesystem: &FsHandle,
        path: &ResolvedPath,
        flags: u32,
        mode: u32,
        umask: u32,
    ) -> Result<(NodeRef, Arc<OpenFile>)> {
        self.root.writable()?;
        let (parent, name) = self.parent_path(filesystem, path)?;
        let mode = creation_mode(&parent, mode, umask)?;
        let access = flags & 3;
        let native = match access {
            0 => libc::O_RDONLY,
            1 => libc::O_WRONLY,
            _ => libc::O_RDWR,
        };
        let file = open_at(
            &parent,
            &name,
            native | libc::O_CREAT | libc::O_EXCL,
            mode & 0o7777,
        )?;
        let node = self.lookup_path(filesystem, path)?;
        let lease = node.host.get().ok_or(Errno(2))?.retain(file, access)?;
        Ok((node, lease))
    }
    pub fn unlink(
        &self,
        filesystem: &FsHandle,
        path: &ResolvedPath,
        directory: bool,
    ) -> Result<()> {
        self.root.writable()?;
        let (parent, name) = self.parent_path(filesystem, path)?;
        // SAFETY: anchored directory and one component, no native link traversal.
        status(unsafe {
            libc::unlinkat(
                parent.as_raw_fd(),
                name.as_ptr(),
                if directory { libc::AT_REMOVEDIR } else { 0 },
            )
        })
    }
    pub fn rename(
        &self,
        filesystem: &FsHandle,
        old: &ResolvedPath,
        new: &ResolvedPath,
        flags: u32,
    ) -> Result<()> {
        self.root.writable()?;
        let (old_dir, old_name) = self.parent_path(filesystem, old)?;
        let (new_dir, new_name) = self.parent_path(filesystem, new)?;
        // SAFETY: both parents are anchored and both names are valid for this call.
        // Use one native operation so host observers also see an atomic exchange.
        let result = unsafe {
            if flags != 0 {
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                {
                    libc::renameatx_np(
                        old_dir.as_raw_fd(),
                        old_name.as_ptr(),
                        new_dir.as_raw_fd(),
                        new_name.as_ptr(),
                        if flags == namespace::RENAME_EXCHANGE {
                            libc::RENAME_SWAP
                        } else {
                            libc::RENAME_EXCL
                        },
                    )
                }
                #[cfg(any(target_os = "linux", target_os = "android"))]
                {
                    // musl does not export renameat2; use the same kernel ABI
                    // for both libc environments.
                    libc::syscall(
                        libc::SYS_renameat2,
                        old_dir.as_raw_fd(),
                        old_name.as_ptr(),
                        new_dir.as_raw_fd(),
                        new_name.as_ptr(),
                        if flags == namespace::RENAME_EXCHANGE {
                            libc::RENAME_EXCHANGE
                        } else {
                            libc::RENAME_NOREPLACE
                        },
                    ) as libc::c_int
                }
                #[cfg(not(any(
                    target_os = "macos",
                    target_os = "ios",
                    target_os = "linux",
                    target_os = "android"
                )))]
                {
                    return Err(Errno(95));
                }
            } else {
                libc::renameat(
                    old_dir.as_raw_fd(),
                    old_name.as_ptr(),
                    new_dir.as_raw_fd(),
                    new_name.as_ptr(),
                )
            }
        };
        status(result)?;
        for entry in self.entries.read().values() {
            let mut hint = entry.file.key.write();
            let (from, to) = if mounts::below(&hint, old) {
                (old, new)
            } else if flags == namespace::RENAME_EXCHANGE && mounts::below(&hint, new) {
                (new, old)
            } else {
                continue;
            };
            let mut key = to.to_vec();
            key.extend_from_slice(&hint[from.len()..]);
            *hint = key;
        }
        Ok(())
    }
    pub fn link(
        &self,
        filesystem: &FsHandle,
        old: &ResolvedPath,
        new: &ResolvedPath,
    ) -> Result<()> {
        self.root.writable()?;
        // A retained regular/symlink inode is not a directory whose leaf is
        // ".". Refresh its current name from the pinned native file while the
        // caller holds the filesystem namespace transaction.
        let original_key = old
            .host_position
            .as_ref()
            .filter(|position| position.known_node().is_some_and(|node| !node.directory))
            .map(|position| {
                position
                    .pin(self, filesystem, &old.key)
                    .and_then(|pin| self.key_of(filesystem, &pin.node))
            })
            .transpose()?;
        let (old_dir, old_name) = match &original_key {
            Some(key) => self.root.parent(key)?,
            None => self.parent_path(filesystem, old)?,
        };
        let (new_dir, new_name) = self.parent_path(filesystem, new)?;
        // SAFETY: both operations are relative to retained directory capabilities.
        status(unsafe {
            libc::linkat(
                old_dir.as_raw_fd(),
                old_name.as_ptr(),
                new_dir.as_raw_fd(),
                new_name.as_ptr(),
                0,
            )
        })
    }
    pub fn children(
        &self,
        filesystem: &FsHandle,
        path: &ResolvedPath,
    ) -> Result<BTreeMap<Vec<u8>, (u64, u8)>> {
        let directory = if let Some(position) = &path.host_position {
            let pin = position.pin(self, filesystem, &path.key)?;
            open_at(
                &pin.file.file,
                &CString::new(".").unwrap(),
                libc::O_RDONLY | libc::O_DIRECTORY,
                0,
            )?
        } else {
            self.root.open(&path.key, 0, true)?
        };
        use std::os::fd::IntoRawFd;
        let fd = directory.into_raw_fd();
        // SAFETY: transfers ownership of this fresh fd on success.
        let stream = unsafe { libc::fdopendir(fd) };
        if stream.is_null() {
            let error = errno(trames_shared::io::Error::last_os_error());
            // SAFETY: fdopendir did not take ownership on failure.
            unsafe {
                libc::close(fd);
            }
            return Err(error);
        }
        struct Directory(*mut libc::DIR);
        impl Drop for Directory {
            fn drop(&mut self) {
                // SAFETY: one owned directory stream, dropped exactly once.
                unsafe {
                    libc::closedir(self.0);
                }
            }
        }
        let stream = Directory(stream);
        let mut result = BTreeMap::new();
        loop {
            // SAFETY: exclusive access to this local stream; errno distinguishes EOF.
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            unsafe {
                *libc::__error() = 0;
            }
            #[cfg(any(target_os = "linux", target_os = "android"))]
            unsafe {
                *libc::__errno_location() = 0;
            }
            let entry = unsafe { libc::readdir(stream.0) };
            if entry.is_null() {
                let error = trames_shared::io::Error::last_os_error();
                if error.raw_os_error() != Some(0) {
                    return Err(errno(error));
                }
                break;
            }
            // SAFETY: readdir's current dirent is valid until the next call.
            let entry = unsafe { &*entry };
            let name = unsafe { core::ffi::CStr::from_ptr(entry.d_name.as_ptr()) }.to_bytes();
            if name != b"." && name != b".." {
                result.insert(name.to_vec(), (entry.d_ino, entry.d_type));
            }
        }
        Ok(result)
    }
}
fn stat_times(meta: &libc::stat) -> [storage::Timestamp; 3] {
    [
        storage::Timestamp {
            seconds: meta.st_atime,
            nanos: meta.st_atime_nsec as u32,
        },
        storage::Timestamp {
            seconds: meta.st_mtime,
            nanos: meta.st_mtime_nsec as u32,
        },
        storage::Timestamp {
            seconds: meta.st_ctime,
            nanos: meta.st_ctime_nsec as u32,
        },
    ]
}

impl Vfs {
    /// Cold embedding control on the original namespace. Cloning a view retains
    /// its shared resources; it neither forks a guest nor stops execution slots.
    pub fn mount_host_authorized(
        &self,
        target: &[u8],
        host: impl AsRef<Path>,
        readonly: bool,
    ) -> Result<()> {
        let mut view = self.clone();
        view.mount_host(target, host, readonly)
    }
    pub fn unmount_host_authorized(&self, target: &[u8]) -> Result<()> {
        let mut view = self.clone();
        let path = view.mount_location(target, true)?;
        if !path
            .mount
            .as_ref()
            .is_some_and(|m| m.kind == mounts::Kind::Host)
        {
            return Err(Errno(1));
        }
        view.umount(target, 0)
    }
    /// Embedding-only mount: Linux mount(2) cannot manufacture host authority.
    /// The selected directory already exists; mounts are session-local.
    pub fn mount_host(
        &mut self,
        target: &[u8],
        host: impl AsRef<Path>,
        readonly: bool,
    ) -> Result<()> {
        let backend = HostFs::new(
            host.as_ref(),
            readonly,
            self.credentials.fsuid,
            self.credentials.fsgid,
        )?;
        self.mount_host_backend(target, backend)
    }
    /// Consume a private directory or regular file grant. The caller must not
    /// share the native open description with users of its offset/status flags.
    /// A file mount admits no directory traversal and survives rename/unlink.
    pub fn mount_host_file(&mut self, target: &[u8], grant: File, readonly: bool) -> Result<()> {
        self.mount_host_file_as(
            target,
            grant,
            readonly,
            self.credentials.fsuid,
            self.credentials.fsgid,
        )
    }
    /// Select global owner IDs before translating into a process user
    /// namespace. Supplying the native IDs preserves on-disk ownership.
    pub fn mount_host_file_as(
        &mut self,
        target: &[u8],
        grant: File,
        readonly: bool,
        uid: u32,
        gid: u32,
    ) -> Result<()> {
        let backend = HostFs::from_file(grant, readonly, uid, gid)?;
        self.mount_host_backend(target, backend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    pub(super) struct Fixture(pub(super) std::path::PathBuf);
    impl Fixture {
        pub(super) fn new() -> Self {
            let name = format!(
                "trames-hostfs-{}-{}",
                std::process::id(),
                trames_memory::new_backing_identity()
            );
            let path = std::env::temp_dir().join(name);
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        pub(super) fn vfs(&self, readonly: bool) -> Vfs {
            let mut vfs = Vfs::default();
            vfs.mkdir_at(AT_FDCWD, b"/host", 0o755).unwrap();
            vfs.mount_host(b"/host", &self.0, readonly).unwrap();
            vfs
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn contended_create_rechecks_existence_and_keeps_the_original_fd_reservation() {
        for exclusive in [false, true] {
            let source = Fixture::new();
            let mut v = source.vfs(false);
            let here = v.mount_location(b"/host", true).unwrap();
            let namespace = here.filesystem(&v).namespace.clone();
            let original = v.available(0).unwrap();
            let mut epoch = FileEpoch::default();
            let files = epoch.capture(&v, true);
            let paths = v.path_queries();
            let flags = 1 | O_CREAT | 0x400 | if exclusive { 0x80 } else { 0 };
            let blocked = namespace.for_caller().unwrap();
            let submit = || {
                assert!(paths
                    .open_at_resolve(AT_FDCWD, b"/host/result", flags, 0o600, 0, &files)
                    .is_none());
                let work = paths.take_open_work().unwrap();
                assert!(work.waiting());
                assert!(!work.ready());
                work
            };
            drop(submit());
            assert_eq!(v.available(0).unwrap(), original);
            assert!(!source.0.join("result").exists());
            let work = submit();
            assert_ne!(v.available(0).unwrap(), original);
            std::fs::write(source.0.join("result"), b"first").unwrap();
            drop(blocked);
            assert!(work.ready());
            let FileOutcome::Complete(reply) = work.run() else {
                panic!("open after native create");
            };
            if exclusive {
                assert!(matches!(reply.result, Err(Errno(17))));
                assert_eq!(std::fs::read(source.0.join("result")).unwrap(), b"first");
            } else {
                assert!(matches!(reply.result,Ok(FileValue::Count(fd)) if fd==u64::from(original)));
                v.write(original, b"second").unwrap();
                v.close(original).unwrap();
                assert_eq!(
                    std::fs::read(source.0.join("result")).unwrap(),
                    b"firstsecond"
                );
            }
            assert_eq!(v.available(0).unwrap(), original);
            epoch.finish();
        }
    }
    #[test]
    fn named_file_grant_pins_only_the_original_inode() {
        let source = Fixture::new();
        let path = source.0.join("config");
        std::fs::write(&path, b"original").unwrap();
        let grant = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let mut v = Vfs::default();
        let target = b"/config";
        let fd = v.open_at(AT_FDCWD, target, 0o101, 0o644).unwrap();
        v.close(fd).unwrap();
        let read_grant = || File::open(&path).unwrap();
        assert_eq!(
            v.mount_host_file(target, read_grant(), false),
            Err(Errno(13))
        );
        assert_eq!(v.mount_host_file(b"/", read_grant(), true), Err(Errno(21)));
        v.mount_host_file(target, grant, false).unwrap();
        std::fs::rename(&path, source.0.join("moved")).unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        let first = v.open_at(AT_FDCWD, target, 0, 0).unwrap();
        let second = v.open_at(AT_FDCWD, target, 2, 0).unwrap();
        assert_eq!(v.read(first, 20).unwrap(), b"original");
        assert_eq!(v.write(second, b"new").unwrap(), 3);
        assert_eq!(std::fs::read(source.0.join("moved")).unwrap(), b"newginal");
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
        assert_eq!(v.open_at(AT_FDCWD, b"/config/child", 0, 0), Err(Errno(20)));
        v.close(first).unwrap();
        v.close(second).unwrap();
        std::fs::remove_file(source.0.join("moved")).unwrap();
        let fd = v.open_at(AT_FDCWD, target, 0, 0).unwrap();
        assert_eq!(v.read(fd, 20).unwrap(), b"newginal");
        v.close(fd).unwrap();
        v.umount(target, 0).unwrap();
        v.mount_host_file(target, read_grant(), true).unwrap();
        assert_eq!(v.open_at(AT_FDCWD, target, 1, 0), Err(Errno(30)));
    }
    #[test]
    fn host_root_mount_renders_one_separator_for_cwd_and_descriptor_names() {
        let root = Fixture::new();
        std::fs::create_dir(root.0.join("tree")).unwrap();
        let mut v = Vfs::default();
        v.mount_host(b"/", &root.0, false).unwrap();
        assert_eq!(v.cwd().unwrap(), b"/");
        v.chdir(b"/tree").unwrap();
        assert_eq!(v.cwd().unwrap(), b"/tree");
        let paths = v.context.paths.borrow();
        assert_eq!(v.cwd_name::<true>(&paths).unwrap(), b"/tree");
    }
    fn size(stat: [u8; 128]) -> u64 {
        u64::from_le_bytes(stat[48..56].try_into().unwrap())
    }
    #[test]
    fn control_only_open_keeps_host_file_metadata_across_unlink() {
        let root = Fixture::new();
        let mut v = root.vfs(false);
        let fd = v
            .open_at(AT_FDCWD, b"/host/file", O_CREAT | 3, 0o600)
            .unwrap();
        let other = v.open_at(AT_FDCWD, b"/host/file", 3, 0).unwrap();
        v.unlink_at(AT_FDCWD, b"/host/file", false).unwrap();
        assert_eq!(v.stat_fd(fd).unwrap(), v.stat_fd(other).unwrap());
        assert_eq!(v.write(fd, b"x"), Err(Errno(9)));
        assert_eq!(v.read(other, 1), Err(Errno(9)));
    }

    #[test]
    fn statx_follows_host_bind_mount_identity_after_detach() {
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("a"), b"data").unwrap();
        std::fs::hard_link(fixture.0.join("a"), fixture.0.join("alias")).unwrap();
        let mut v = fixture.vfs(false);
        v.import_file(b"/mounted", vec![]).unwrap();
        v.mount(Some(b"/host/a"), b"/mounted", None, 4096, None)
            .unwrap();
        assert!(v.statx_at(AT_FDCWD, b"/host", false).unwrap().1.is_root);
        for p in [b"/host/a".as_slice(), b"/host/alias"] {
            assert!(!v.statx_at(AT_FDCWD, p, false).unwrap().1.is_root);
        }
        let mount = v.statx_at(AT_FDCWD, b"/mounted", false).unwrap().1;
        assert!(mount.is_root);
        let fd = v.open_at(AT_FDCWD, b"/mounted", O_PATH, 0).unwrap();
        v.umount(b"/mounted", 2).unwrap();
        assert_eq!(v.statx_fd(fd).unwrap().1, mount);
        assert!(!v.statx_at(AT_FDCWD, b"/mounted", false).unwrap().1.is_root);
    }
    #[test]
    fn bidirectional_bytes_live_size_and_retained_replacement() {
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("file"), b"first").unwrap();
        let mut v = fixture.vfs(false);
        let fd = v.open_at(AT_FDCWD, b"/host/file", 2, 0).unwrap();
        assert_eq!(v.read(fd, 10).unwrap(), b"first");
        std::fs::write(fixture.0.join("file"), b"host extended").unwrap();
        assert_eq!(size(v.stat_fd(fd).unwrap()), 13);
        assert_eq!(v.pread(fd, 30, 0).unwrap(), b"host extended");
        v.pwrite(fd, b"guest", 0).unwrap();
        assert_eq!(
            std::fs::read(fixture.0.join("file")).unwrap(),
            b"guestextended"
        );
        std::fs::write(fixture.0.join("temp"), b"replacement").unwrap();
        std::fs::rename(fixture.0.join("temp"), fixture.0.join("file")).unwrap();
        let fresh = v.open_at(AT_FDCWD, b"/host/file", 0, 0).unwrap();
        assert_eq!(v.read(fresh, 30).unwrap(), b"replacement");
        assert_eq!(v.pread(fd, 30, 0).unwrap(), b"guestextended");
        v.unlink_at(AT_FDCWD, b"/host/file", false).unwrap();
        assert_eq!(v.pread(fresh, 30, 0).unwrap(), b"replacement");
        assert!(!fixture.0.join("file").exists());
    }
    #[test]
    fn closing_the_newest_handle_does_not_lose_an_older_open_inode() {
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("file"), b"original").unwrap();
        let mut v = fixture.vfs(false);
        let old = v.open_at(AT_FDCWD, b"/host/file", 0, 0).unwrap();
        let newest = v.open_at(AT_FDCWD, b"/host/file", 0, 0).unwrap();
        v.close(newest).unwrap();
        v.unlink_at(AT_FDCWD, b"/host/file", false).unwrap();
        assert_eq!(v.pread(old, 8, 0).unwrap(), b"original");
        v.close(old).unwrap();
    }
    #[test]
    fn named_host_mount_operand_keeps_its_accepted_position() {
        let fixture = Fixture::new();
        let mut v = fixture.vfs(false);
        v.import_file(b"/source", b"payload".to_vec()).unwrap();
        let fd = v
            .open_at(AT_FDCWD, b"/host/target", O_CREAT | 0x80, 0)
            .unwrap();
        v.close(fd).unwrap();
        let work = v
            .path_queries()
            .namespace_work(crate::NamespaceCall::Mount {
                source: Some(b"/source".to_vec()),
                target: b"/host/target".to_vec(),
                kind: None,
                flags: 4096,
                data: None,
            });
        let result = match work.run() {
            crate::FileOutcome::Complete(reply) => reply.result,
            crate::FileOutcome::Owner(work) => work.run_owner(&mut v).result,
            _ => panic!("unexpected wait"),
        };
        assert_eq!(
            result.map(|v| matches!(v, crate::FileValue::Count(0))),
            Ok(true)
        );
        let fd = v.open_at(AT_FDCWD, b"/host/target", 0, 0).unwrap();
        assert_eq!(v.read(fd, 16).unwrap(), b"payload");
    }
    #[test]
    fn directory_metadata_uses_retained_inode_after_rename_and_unlink() {
        let fixture = Fixture::new();
        let mut v = fixture.vfs(false);
        v.mkdir_at(AT_FDCWD, b"/host/original", 0o700).unwrap();
        let dir = v
            .open_at(AT_FDCWD, b"/host/original", O_DIRECTORY, 0)
            .unwrap();
        v.rename_at(AT_FDCWD, b"/host/original", AT_FDCWD, b"/host/moved", 0)
            .unwrap();
        v.chown_fd(dir, 0, 0).unwrap();
        v.chmod_fd(dir, 0o750).unwrap();
        v.set_times(dir as i32, None, Some([[123, 0], [456, 0]]))
            .unwrap();
        let meta = std::fs::metadata(fixture.0.join("moved")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o750);
        assert_eq!(meta.mtime(), 456);
        v.unlink_at(AT_FDCWD, b"/host/moved", true).unwrap();
        v.chmod_fd(dir, 0o700).unwrap();
        v.chown_fd(dir, 0, 0).unwrap();
        v.set_times(dir as i32, None, Some([[567, 0], [678, 0]]))
            .unwrap();
        let stat = v.stat_fd(dir).unwrap();
        assert_eq!(i64::from_le_bytes(stat[88..96].try_into().unwrap()), 678);
    }
    #[test]
    fn namespace_metadata_append_and_directory_refresh() {
        let fixture = Fixture::new();
        let mut v = fixture.vfs(false);
        v.mkdir_at(AT_FDCWD, b"/host/sub", 0o750).unwrap();
        let fd = v
            .open_at(AT_FDCWD, b"/host/sub/file", 0x442, 0o640)
            .unwrap();
        v.write(fd, b"a").unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(fixture.0.join("sub/file"))
            .unwrap()
            .write_all(b"h")
            .unwrap();
        v.pwrite(fd, b"b", 0).unwrap(); // Linux append also applies to pwrite.
        assert_eq!(std::fs::read(fixture.0.join("sub/file")).unwrap(), b"ahb");
        v.link_at(AT_FDCWD, b"/host/sub/file", AT_FDCWD, b"/host/sub/link")
            .unwrap();
        v.chdir(b"/host/sub").unwrap();
        v.rename_at(AT_FDCWD, b"/host/sub", AT_FDCWD, b"/host/moved", 0)
            .unwrap();
        assert_eq!(v.cwd().unwrap(), b"/host/moved");
        assert_eq!(v.pread(fd, 30, 0).unwrap(), b"ahb");
        v.chmod_fd(fd, 0o600).unwrap();
        assert_eq!(
            std::fs::metadata(fixture.0.join("moved/file"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        v.set_times(fd as i32, None, Some([[123, 0], [456, 0]]))
            .unwrap();
        assert_eq!(
            std::fs::metadata(fixture.0.join("moved/file"))
                .unwrap()
                .mtime(),
            456
        );
        let dir = v.open_at(AT_FDCWD, b"/host/moved", O_DIRECTORY, 0).unwrap();
        std::fs::write(fixture.0.join("moved/new"), b"new").unwrap();
        let names = v.getdents(dir, 4096).unwrap();
        assert!(names.windows(4).any(|n| n == b"new\0"));
        v.unlink_at(AT_FDCWD, b"/host/moved/new", false).unwrap();
        assert!(!fixture.0.join("moved/new").exists());
        assert_eq!(
            v.rename_at(
                AT_FDCWD,
                b"/host/moved/file",
                AT_FDCWD,
                b"/host/moved/link",
                1
            ),
            Err(Errno(17))
        );
    }
    #[test]
    fn creating_readonly_files_preserves_the_original_write_description() {
        let fixture = Fixture::new();
        let mut v = fixture.vfs(false);
        let fd = v.open_at(AT_FDCWD, b"/host/object", 0xc2, 0o444).unwrap();
        v.write(fd, b"git object").unwrap();
        assert_eq!(v.pread(fd, 10, 0).unwrap(), b"git object");
        assert_eq!(
            std::fs::metadata(fixture.0.join("object")).unwrap().mode() & 0o777,
            0o444
        );
        v.sync_fd(fd, false).unwrap();
        v.close(fd).unwrap();
        assert_eq!(
            std::fs::read(fixture.0.join("object")).unwrap(),
            b"git object"
        );
    }
    #[test]
    fn readonly_grants_allow_shared_reads_but_cannot_grant_write() {
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("file"), b"readonly").unwrap();
        let mut v = fixture.vfs(true);
        assert_eq!(v.open_at(AT_FDCWD, b"/host/file", 2, 0), Err(Errno(30)));
        assert_eq!(v.mkdir_at(AT_FDCWD, b"/host/new", 0o755), Err(Errno(30)));
        assert_eq!(v.unlink_at(AT_FDCWD, b"/host/file", false), Err(Errno(30)));
        assert_eq!(v.mount(None, b"/host", None, 32, None), Err(Errno(30)));
        let fd = v.open_at(AT_FDCWD, b"/host/file", 0, 0).unwrap();
        let pages = v.mapping_pages(fd, 0, 4096, true, false).unwrap();
        assert!(!pages[0].writable());
        let mut bytes = [0; 8];
        pages[0].read(0, &mut bytes).unwrap();
        assert_eq!(&bytes, b"readonly");
        assert!(pages[0].write(0, b"X").is_err());
        assert_eq!(
            v.mapping_pages(fd, 0, 4096, true, true).err(),
            Some(Errno(13))
        );
        assert_eq!(v.read(fd, 30).unwrap(), b"readonly");
    }
    #[test]
    fn shared_grant_keeps_one_inode_through_alias_io_sync_and_replacement() {
        use trames_memory::{Memory, Permissions, PAGE_SIZE};
        let fixture = Fixture::new();
        let path = fixture.0.join("file");
        let alias = fixture.0.join("alias");
        std::fs::write(&path, b"abcde").unwrap();
        std::fs::hard_link(&path, &alias).unwrap();
        let mut v = fixture.vfs(false);
        let fd = v.open_at(AT_FDCWD, b"/host/file", 2, 0).unwrap();
        let reader = v.open_at(AT_FDCWD, b"/host/alias", 0, 0).unwrap();
        let mut mem = Memory::default();
        for (addr, desc, write) in [(0x10000, fd, true), (0x20000, reader, false)] {
            mem.map_backed(
                addr,
                v.mapping_pages(desc, 0, PAGE_SIZE, true, write).unwrap(),
                true,
                if write {
                    Permissions::RW
                } else {
                    Permissions::R
                },
                false,
            )
            .unwrap();
        }
        mem.write(0x10001, b"12").unwrap();
        assert_eq!(mem.read_array::<5>(0x20000).unwrap(), *b"a12de");
        assert_eq!(v.pread(reader, 5, 0).unwrap(), b"a12de");
        mem.map_backed(
            0x30000,
            v.mapping_pages(fd, 0, PAGE_SIZE, false, true).unwrap(),
            false,
            Permissions::RW,
            false,
        )
        .unwrap();
        assert_eq!(mem.read_array::<5>(0x30000).unwrap(), *b"a12de");
        mem.write(0x30001, b"CC").unwrap();
        assert_eq!(v.pwrite(fd, b"D", 3).unwrap(), 1);
        assert_eq!(mem.read_array::<5>(0x10000).unwrap(), *b"a12De");
        assert_eq!(mem.read_array::<5>(0x30000).unwrap(), *b"aCCde");
        v.sync_fd(reader, true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"a12De");
        let append = v.open_at(AT_FDCWD, b"/host/file", 1 | 0x400, 0).unwrap();
        v.write(append, b"fg").unwrap();
        assert_eq!(mem.read_array::<7>(0x10000).unwrap(), *b"a12Defg");
        v.close(append).unwrap();
        mem.write(0x10004, b"E").unwrap();
        v.sync_fd(fd, false).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"a12DEfg");
        v.unlink_at(AT_FDCWD, b"/host/file", false).unwrap();
        std::fs::write(&path, b"new inode").unwrap();
        v.close(fd).unwrap();
        v.close(reader).unwrap();
        mem.write(0x10005, b"F").unwrap();
        mem.sync_range(0x10000, PAGE_SIZE).unwrap();
        assert_eq!(std::fs::read(&alias).unwrap(), b"a12DEFg");
        mem.write(0x10006, b"G").unwrap();
        drop(mem);
        assert_eq!(std::fs::read(&alias).unwrap(), b"a12DEFG");
        assert_eq!(std::fs::read(&path).unwrap(), b"new inode");
    }
    #[test]
    fn shared_grant_truncation_discards_the_tail_in_every_mapping() {
        use trames_memory::{Memory, Permissions, PAGE_SIZE};
        let fixture = Fixture::new();
        let path = fixture.0.join("shrunk");
        std::fs::write(&path, vec![8; 2 * PAGE_SIZE as usize]).unwrap();
        let mut v = fixture.vfs(false);
        let fd = v.open_at(AT_FDCWD, b"/host/shrunk", 2, 0).unwrap();
        let mut mem = Memory::default();
        mem.map_backed(
            0x10000,
            v.mapping_pages(fd, 0, 2 * PAGE_SIZE, true, true).unwrap(),
            true,
            Permissions::RW,
            false,
        )
        .unwrap();
        mem.write(0x10002, b"ab").unwrap();
        mem.write(0x11000, b"cd").unwrap();
        v.truncate_fd(fd, 3).unwrap();
        assert_eq!(mem.read_array::<4>(0x10000).unwrap(), [8, 8, b'a', 0]);
        assert!(mem.read_array::<1>(0x11000).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), [8, 8, b'a']);
        v.truncate_fd(fd, PAGE_SIZE + 2).unwrap();
        assert_eq!(mem.read_array::<2>(0x11000).unwrap(), [0, 0]);
        mem.write(0x11000, b"new").unwrap();
        v.sync_fd(fd, true).unwrap();
        let result = std::fs::read(&path).unwrap();
        assert_eq!(&result[PAGE_SIZE as usize..], b"ne");
    }
    #[test]
    fn private_page_in_checks_one_mapping_and_only_changed_offsets() {
        use trames_memory::{parallel::Registry, CpuMemory, Memory, Permissions, PAGE_SIZE};
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("file"), vec![7; PAGE_SIZE as usize * 512]).unwrap();
        let mut v = fixture.vfs(false);
        let fd = v.open_at(AT_FDCWD, b"/host/file", 2, 0).unwrap();
        let pages = v
            .mapping_pages(fd, 0, PAGE_SIZE * 512, false, true)
            .unwrap();
        let domain = pages[0].parallel_change_domain().unwrap().0;
        assert!(pages
            .iter()
            .all(|p| p.parallel_change_domain().unwrap().0 == domain));
        assert_ne!(pages[0].parallel_key(), pages[1].parallel_key());
        let alias = pages[7].clone();
        let sources: Vec<_> = [2, 7, 13, 21]
            .map(|n| pages[n].page_source().unwrap())
            .into();
        let mut memory = Memory::default();
        memory
            .map_backed(0x10000, pages, false, Permissions::RW, false)
            .unwrap();
        memory
            .map_backed(0x400000, vec![alias], false, Permissions::R, false)
            .unwrap();
        let mut registry = Registry::default();
        drop(memory.parallel_view(&mut registry).unwrap());
        let loaders: Vec<_> = sources
            .into_iter()
            .map(|source| std::thread::spawn(move || source.load().unwrap()))
            .collect();
        for loader in loaders {
            loader.join().unwrap();
        }
        let before = registry.metrics;
        let view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(
            registry.metrics.backing_domain_checks - before.backing_domain_checks,
            1
        );
        assert_eq!(
            registry.metrics.backing_page_checks - before.backing_page_checks,
            5
        );
        for n in [2, 7, 13, 21] {
            assert_eq!(view.read_array::<1>(0x10000 + n * PAGE_SIZE), Ok([7]));
        }
        assert_eq!(view.read_array::<1>(0x400000), Ok([7]));
        drop(view);
        memory.publish_joined().unwrap();
        // COW is still per page, not per change domain or alias.
        memory.write(0x17000, b"COW!").unwrap();
        assert_eq!(memory.read_array::<4>(0x400000), Ok([7; 4]));
        v.truncate_fd(fd, PAGE_SIZE * 7).unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert!(matches!(
            view.read_array::<1>(0x17000),
            Err(trames_memory::MemoryError::Bus(_))
        ));
        assert!(matches!(
            view.read_array::<1>(0x400000),
            Err(trames_memory::MemoryError::Bus(_))
        ));
        drop(view);
        v.truncate_fd(fd, PAGE_SIZE * 512).unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        // A page entirely removed by truncate loses even its private
        // copy. Extending the same inode supplies new zeroes at that offset.
        assert_eq!(view.read_array::<4>(0x17000), Ok([0; 4]));
        assert_eq!(view.read_array::<4>(0x400000), Ok([0; 4]));
    }
    #[test]
    fn private_page_in_history_expiry_and_eof_gaps_refresh_conservatively() {
        use trames_memory::{parallel::Registry, CpuMemory, Memory, Permissions, PAGE_SIZE};
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("file"), vec![9; PAGE_SIZE as usize * 512]).unwrap();
        let mut v = fixture.vfs(false);
        let fd = v.open_at(AT_FDCWD, b"/host/file", 2, 0).unwrap();
        let pages = v
            .mapping_pages(fd, 0, PAGE_SIZE * 512, false, true)
            .unwrap();
        let original = pages[0].parallel_change_domain().unwrap().1;
        for n in (0..260).step_by(2) {
            pages[n].page_source().unwrap().load().unwrap();
        }
        assert_eq!(pages[0].parallel_changes_since(original), None);
        let before_resize = pages[0].parallel_change_domain().unwrap().1;
        v.truncate_fd(fd, PAGE_SIZE * 3).unwrap();
        pages[1].page_source().unwrap().load().unwrap();
        assert_eq!(pages[0].parallel_changes_since(before_resize), None);
        let mut memory = Memory::default();
        memory
            .map_backed(0x10000, pages, false, Permissions::RX, false)
            .unwrap();
        let mut registry = Registry::default();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert!(matches!(
            view.fetch_u32(0x14000),
            Err(trames_memory::MemoryError::Bus(_))
        ));
        drop(view);
        v.truncate_fd(fd, PAGE_SIZE * 512).unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        // A stale page-in from before shrink must not repopulate the hole.
        assert_eq!(view.fetch_u32(0x14000), Ok(0));
        assert_eq!(view.fetch_u32(0x10000), Ok(u32::from_le_bytes([9; 4])));
    }
    #[test]
    fn private_mapping_is_lazy_cow_and_does_not_shadow_native_file_io() {
        use trames_memory::{Memory, Permissions, PAGE_SIZE};
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("file"), vec![7; PAGE_SIZE as usize * 2]).unwrap();
        let mut v = fixture.vfs(true);
        let fd = v.open_at(AT_FDCWD, b"/host/file", 0, 0).unwrap();
        let pages = v
            .mapping_pages(fd, PAGE_SIZE, PAGE_SIZE, false, true)
            .unwrap();
        assert!(pages[0].shared_page().is_none());
        let mut memory = Memory::new(1 << 20);
        memory
            .map_backed(0x10000, pages, false, Permissions::RW, false)
            .unwrap();
        assert_eq!(memory.read_array::<4>(0x10000).unwrap(), [7; 4]);
        memory.write(0x10000, b"COW!").unwrap();
        assert_eq!(memory.read_array::<4>(0x10000).unwrap(), *b"COW!");
        std::fs::write(fixture.0.join("file"), vec![9; PAGE_SIZE as usize * 2]).unwrap();
        assert_eq!(v.pread(fd, 4, PAGE_SIZE).unwrap(), [9; 4]);
        assert_eq!(memory.read_array::<4>(0x10000).unwrap(), *b"COW!");
        assert_eq!(v.allocated_bytes(), 0);
        assert_eq!(
            &std::fs::read(fixture.0.join("file")).unwrap()[4096..4100],
            &[9; 4]
        );
    }
    #[test]
    fn private_mapping_and_exec_keep_the_original_inode_after_native_replacement() {
        use trames_memory::{Memory, Permissions, PAGE_SIZE};
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("file"), vec![5; 100]).unwrap();
        std::fs::set_permissions(
            fixture.0.join("file"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let mut v = fixture.vfs(false);
        let executable = v.executable_file_at(AT_FDCWD, b"/host/file", 0).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/host/file", 0, 0).unwrap();
        let pages = v.mapping_pages(fd, 0, 2 * PAGE_SIZE, false, false).unwrap();
        assert!(matches!(
            pages[1].check(0x11000),
            Err(trames_memory::MemoryError::Bus(0x11000))
        ));
        let first = pages[0].clone();
        let mut memory = Memory::new(1 << 20);
        memory
            .map_backed(0x10000, vec![first], false, Permissions::R, false)
            .unwrap();
        v.close(fd).unwrap();
        std::fs::write(fixture.0.join("new"), vec![8; 100]).unwrap();
        std::fs::rename(fixture.0.join("new"), fixture.0.join("file")).unwrap();
        assert_eq!(executable.bytes().unwrap(), vec![5; 100]);
        assert_eq!(memory.read_array::<4>(0x10000).unwrap(), [5; 4]);
        assert_eq!(memory.read_array::<4>(0x10000 + 100).unwrap(), [0; 4]);
        pages[0].sync().unwrap();
        let fd = v.open_at(AT_FDCWD, b"/host/file", 0, 0).unwrap();
        assert_eq!(v.read(fd, 4).unwrap(), [8; 4]);
    }
    #[test]
    fn private_mapping_faults_after_guest_truncates_a_resident_page() {
        use trames_memory::{Memory, Permissions, PAGE_SIZE};
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("file"), vec![3; PAGE_SIZE as usize]).unwrap();
        let mut v = fixture.vfs(false);
        let fd = v.open_at(AT_FDCWD, b"/host/file", 2, 0).unwrap();
        let pages = v.mapping_pages(fd, 0, PAGE_SIZE, false, true).unwrap();
        let mut memory = Memory::new(1 << 20);
        memory
            .map_backed(0x10000, pages, false, Permissions::RW, false)
            .unwrap();
        assert_eq!(memory.read_array::<4>(0x10000).unwrap(), [3; 4]);
        memory.write(0x10000, b"COW!").unwrap();
        v.truncate_fd(fd, 0).unwrap();
        assert!(matches!(
            memory.read_array::<4>(0x10000),
            Err(trames_memory::MemoryError::Bus(_))
        ));
        v.truncate_fd(fd, PAGE_SIZE).unwrap();
        assert_eq!(memory.read_array::<4>(0x10000).unwrap(), [0; 4]);
    }
    #[test]
    fn symlinks_resolve_in_guest_and_native_ancestor_replacement_cannot_escape() {
        let fixture = Fixture::new();
        let outside = Fixture::new();
        std::fs::write(outside.0.join("secret"), b"host secret").unwrap();
        std::os::unix::fs::symlink(&outside.0, fixture.0.join("escape")).unwrap();
        std::os::unix::fs::symlink("/private", fixture.0.join("absolute")).unwrap();
        let mut v = fixture.vfs(false);
        v.import_file(b"/private", b"guest private".to_vec())
            .unwrap();
        let fd = v.open_at(AT_FDCWD, b"/host/absolute", 0, 0).unwrap();
        assert_eq!(v.read(fd, 30).unwrap(), b"guest private");
        assert_eq!(
            v.open_at(AT_FDCWD, b"/host/escape/secret", 0, 0),
            Err(Errno(2))
        );
        std::fs::create_dir(fixture.0.join("parent")).unwrap();
        let resolved = v.resolve(AT_FDCWD, b"/host/parent/secret").unwrap();
        std::fs::remove_dir(fixture.0.join("parent")).unwrap();
        std::os::unix::fs::symlink(&outside.0, fixture.0.join("parent")).unwrap();
        let host = resolved.mount.as_ref().unwrap().fs.host.as_ref().unwrap();
        assert!(host.root.open(&resolved.key, 0, false).is_err());
    }
    #[test]
    fn bulk_disk_job_retains_the_original_host_file_after_close_and_reuse() {
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("file"), vec![7; 128 * 1024]).unwrap();
        let mut v = fixture.vfs(false);
        let fd = v.open_at(AT_FDCWD, b"/host/file", 0, 0).unwrap();
        let (read, job) = v.prepare_disk_read(fd, 128 * 1024, None).unwrap().unwrap();
        v.close(fd).unwrap();
        v.unlink_at(AT_FDCWD, b"/host/file", false).unwrap();
        let replacement = v.open_at(AT_FDCWD, b"/host/new", 0x42, 0o600).unwrap();
        assert_eq!(fd, replacement);
        let bytes = read.finish(job.run()).unwrap();
        assert_eq!(bytes, vec![7; 128 * 1024]);
        v.write(replacement, b"new").unwrap();
        v.sync_fd(replacement, false).unwrap();
    }
    #[test]
    fn parallel_metadata_admission_and_rename_do_not_invert_cache_locks() {
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("left"), b"moving").unwrap();
        for i in 0..256 {
            std::fs::write(fixture.0.join(format!("side-{i}")), b"metadata").unwrap();
        }
        let mut v = fixture.vfs(false);
        let filesystem = v.resolve(AT_FDCWD, b"/host").unwrap().filesystem(&v);
        let host = filesystem.host.as_ref().unwrap().clone();
        let worker = std::thread::spawn(move || {
            for i in 0..256 {
                host.lookup(&filesystem, format!("/side-{i}").as_bytes())
                    .unwrap();
            }
        });
        for i in 0..256 {
            let (old, new) = if i % 2 == 0 {
                (b"/host/left".as_slice(), b"/host/right".as_slice())
            } else {
                (b"/host/right".as_slice(), b"/host/left".as_slice())
            };
            v.rename_at(AT_FDCWD, old, AT_FDCWD, new, 0).unwrap();
        }
        worker.join().unwrap();
    }
    #[test]
    fn a_later_guest_bind_mount_invalidates_the_no_child_shortcut() {
        let fixture = Fixture::new();
        let mut v = fixture.vfs(false);
        v.mkdir_at(AT_FDCWD, b"/source", 0o755).unwrap();
        v.import_file(b"/source/inside", b"bound".to_vec()).unwrap();
        v.mkdir_at(AT_FDCWD, b"/host/sub", 0o755).unwrap();
        v.mount(Some(b"/source"), b"/host/sub", None, 4096, None)
            .unwrap();
        let fd = v.open_at(AT_FDCWD, b"/host/sub/inside", 0, 0).unwrap();
        assert_eq!(v.read(fd, 10).unwrap(), b"bound");
        v.close(fd).unwrap();
        v.umount(b"/host/sub", 0).unwrap();
        assert_eq!(
            v.open_at(AT_FDCWD, b"/host/sub/inside", 0, 0),
            Err(Errno(2))
        );
    }
    #[test]
    fn path_only_handles_retain_native_symlinks_after_replacement() {
        let fixture = Fixture::new();
        std::os::unix::fs::symlink("old target", fixture.0.join("link")).unwrap();
        let mut v = fixture.vfs(false);
        let fd = v
            .open_at(AT_FDCWD, b"/host/link", O_PATH | O_NOFOLLOW, 0)
            .unwrap();
        std::fs::remove_file(fixture.0.join("link")).unwrap();
        std::os::unix::fs::symlink("new target", fixture.0.join("link")).unwrap();
        assert_eq!(v.readlink_at(fd as i32, b"").unwrap(), b"old target");
        let stat = v.stat_fd(fd).unwrap();
        assert_eq!(
            u32::from_le_bytes(stat[16..20].try_into().unwrap()) & 0o170000,
            0o120000
        );
        assert_eq!(v.read(fd, 8), Err(Errno(9)));
    }
    #[test]
    fn opath_metadata_changes_use_the_unlinked_inode_instead_of_its_replacement_name() {
        let root = Fixture::new();
        std::fs::write(root.0.join("file"), b"original").unwrap();
        let mut v = root.vfs(false);
        let fd = v.open_at(AT_FDCWD, b"/host/file", O_PATH, 0).unwrap();
        let original = v
            .descriptor(fd)
            .unwrap()
            .open
            .borrow()
            .host_file
            .clone()
            .unwrap();
        std::fs::rename(root.0.join("file"), root.0.join("old")).unwrap();
        std::fs::write(root.0.join("file"), b"replacement").unwrap();
        let replacement_mode = std::fs::metadata(root.0.join("file"))
            .unwrap()
            .permissions()
            .mode();
        std::fs::remove_file(root.0.join("old")).unwrap();
        assert_eq!(v.chmod_fd(fd, 0o600), Err(Errno(9)));
        v.chmod_fd_at(fd, 0o600).unwrap();
        v.chown_fd_at(fd, u32::MAX, u32::MAX).unwrap();
        assert_eq!(
            u64::from(original.native_stat().unwrap().st_mode) & 0o7777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(root.0.join("file"))
                .unwrap()
                .permissions()
                .mode(),
            replacement_mode
        );
    }
    #[test]
    fn retained_symlink_chown_survives_guest_close_reuse_and_unlink_without_a_path() {
        let root = Fixture::new();
        std::fs::write(root.0.join("file"), b"target").unwrap();
        std::os::unix::fs::symlink("file", root.0.join("link")).unwrap();
        let mut v = root.vfs(false);
        let fd = v
            .open_at(AT_FDCWD, b"/host/link", O_PATH | O_NOFOLLOW, 0)
            .unwrap();
        let (node, original) = {
            let open = v.descriptor(fd).unwrap().open;
            let open = open.borrow();
            (open.node.clone().unwrap(), open.host_file.clone().unwrap())
        };
        let inode = original.native_stat().unwrap().st_ino;
        v.close(fd).unwrap();
        assert_eq!(v.open_at(AT_FDCWD, b"/host/file", 0, 0).unwrap(), fd);
        std::fs::remove_file(root.0.join("link")).unwrap();
        node.host
            .get()
            .unwrap()
            .chown(&node, u32::MAX, u32::MAX)
            .unwrap();
        let stat = original.native_stat().unwrap();
        assert_eq!(stat.st_ino, inode);
        assert_eq!(stat.st_mode & libc::S_IFMT, libc::S_IFLNK);
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn exec_by_opath_fd_reopens_the_original_unlinked_inode_and_keeps_its_bytes() {
        use std::os::unix::fs::FileExt;
        let root = Fixture::new();
        std::fs::write(root.0.join("file"), b"original program").unwrap();
        std::fs::set_permissions(root.0.join("file"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let mut v = root.vfs(false);
        let fd = v.open_at(AT_FDCWD, b"/host/file", O_PATH, 0).unwrap();
        let inode = v
            .descriptor(fd)
            .unwrap()
            .open
            .borrow()
            .host_file
            .as_ref()
            .unwrap()
            .native_stat()
            .unwrap()
            .st_ino;
        std::fs::remove_file(root.0.join("file")).unwrap();
        std::fs::write(root.0.join("file"), b"replacement program").unwrap();
        let executable = v.executable_file_at(fd as i32, b"", 0x1000).unwrap();
        let original = executable.node.host.get().unwrap().file(false).unwrap();
        assert_eq!(original.native_stat().unwrap().st_ino, inode);
        v.close(fd).unwrap();
        let mut bytes = [0; 32];
        let count = original.file.read_at(&mut bytes, 0).unwrap();
        assert_eq!(&bytes[..count], b"original program");
        assert_eq!(
            std::fs::read(root.0.join("file")).unwrap(),
            b"replacement program"
        );
    }
    #[test]
    fn rename_exchange_updates_native_names_and_retained_handles() {
        let fixture = Fixture::new();
        for name in ["left", "right"] {
            let path = fixture.0.join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("file"), name).unwrap();
        }
        let mut v = fixture.vfs(false);
        let fd = v.open_at(AT_FDCWD, b"/host/left/file", 0, 0).unwrap();
        v.chdir(b"/host/right").unwrap();
        v.rename_at(
            AT_FDCWD,
            b"/host/left",
            AT_FDCWD,
            b"/host/right",
            namespace::RENAME_EXCHANGE,
        )
        .unwrap();
        assert_eq!(v.cwd().unwrap(), b"/host/left");
        assert_eq!(v.read(fd, 8).unwrap(), b"left");
        let relative = v.open_at(AT_FDCWD, b"file", 0, 0).unwrap();
        assert_eq!(v.read(relative, 8).unwrap(), b"right");
        assert_eq!(
            std::fs::read(fixture.0.join("right/file")).unwrap(),
            b"left"
        );
        assert_eq!(
            std::fs::read(fixture.0.join("left/file")).unwrap(),
            b"right"
        );
    }
    #[test]
    fn native_directory_emptiness_is_not_inferred_from_a_stale_lookup_cache() {
        let fixture = Fixture::new();
        std::fs::create_dir(fixture.0.join("source")).unwrap();
        std::fs::create_dir(fixture.0.join("target")).unwrap();
        std::fs::write(fixture.0.join("target/deleted"), b"old").unwrap();
        let mut v = fixture.vfs(false);
        v.stat_at(AT_FDCWD, b"/host/target/deleted").unwrap();
        std::fs::remove_file(fixture.0.join("target/deleted")).unwrap();
        v.rename_at(AT_FDCWD, b"/host/source", AT_FDCWD, b"/host/target", 0)
            .unwrap();
        assert!(fixture.0.join("target").is_dir());
    }
    #[test]
    fn mount_marker_uses_the_visible_pseudo_inode_over_an_imported_directory() {
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/proc", 0o755).unwrap();
        v.initialize_mounts().unwrap();
        v.pseudo.borrow_mut().enabled = true;
        assert_eq!(
            v.resolve(AT_FDCWD, b"/proc").unwrap().mount.unwrap().kind,
            mounts::Kind::Proc
        );
    }
    #[test]
    fn cwd_and_directory_fd_follow_a_native_directory_rename() {
        let fixture = Fixture::new();
        std::fs::create_dir(fixture.0.join("sub")).unwrap();
        std::fs::write(fixture.0.join("sub/file"), b"live directory").unwrap();
        let mut v = fixture.vfs(false);
        let dir = v.open_at(AT_FDCWD, b"/host/sub", O_DIRECTORY, 0).unwrap();
        v.chdir_fd(dir).unwrap();
        v.close(dir).unwrap();
        std::fs::rename(fixture.0.join("sub"), fixture.0.join("moved")).unwrap();
        assert_eq!(v.cwd().unwrap(), b"/host/moved");
        let fd = v.open_at(AT_FDCWD, b"file", 0, 0).unwrap();
        assert_eq!(v.read(fd, 64).unwrap(), b"live directory");
    }
    #[test]
    fn mount_does_not_walk_the_host_tree_or_charge_native_bytes_to_guest_storage() {
        let fixture = Fixture::new();
        let file = File::create(fixture.0.join("sparse")).unwrap();
        file.set_len(8 << 30).unwrap();
        let v = fixture.vfs(false);
        let m = v.resolve(AT_FDCWD, b"/host").unwrap().mount.unwrap();
        assert_eq!(m.fs.host.as_ref().unwrap().entries.read().len(), 1);
        assert_eq!(size(v.stat_at(AT_FDCWD, b"/host/sparse").unwrap()), 8 << 30);
        assert_eq!(v.allocated_bytes(), 0);
        let fs = v.statfs_at(b"/host").unwrap();
        assert_ne!(u64::from_le_bytes(fs[16..24].try_into().unwrap()), 0);
    }
    use trames_shared::io::Write;
    #[test]
    fn authorized_control_mount_updates_original_namespace_without_a_new_owner() {
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("visible"), b"original").unwrap();
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/share", 0o755).unwrap();
        v.mount_host_authorized(b"/share", &fixture.0, true)
            .unwrap();
        let fd = v.open_at(AT_FDCWD, b"/share/visible", 0, 0).unwrap();
        assert_eq!(v.read(fd, 32).unwrap(), b"original");
        v.close(fd).unwrap();
        v.unmount_host_authorized(b"/share").unwrap();
        assert_eq!(v.open_at(AT_FDCWD, b"/share/visible", 0, 0), Err(Errno(2)));
        assert_eq!(v.unmount_host_authorized(b"/"), Err(Errno(1)));
    }
    #[test]
    fn hot_native_metadata_keeps_name_generation_and_observes_external_replacement() {
        use std::os::unix::fs::PermissionsExt;
        let root = Fixture::new();
        std::fs::write(root.0.join("file"), b"original").unwrap();
        let v = root.vfs(false);
        let resolved = v.resolve(AT_FDCWD, b"/host/file").unwrap();
        let fs = resolved.filesystem(&v).clone();
        let before = v.stat_at(AT_FDCWD, b"/host/file").unwrap();
        let generation = fs.borrow().paths.generation_for_test();
        for _ in 0..100 {
            assert_eq!(v.stat_at(AT_FDCWD, b"/host/file").unwrap(), before);
        }
        if fs.host.as_ref().unwrap().root.fast {
            assert_eq!(fs.borrow().paths.generation_for_test(), generation);
        }
        std::fs::set_permissions(root.0.join("file"), std::fs::Permissions::from_mode(0o640))
            .unwrap();
        let changed = v.stat_at(AT_FDCWD, b"/host/file").unwrap();
        assert_eq!(
            u32::from_le_bytes(changed[16..20].try_into().unwrap()) & 0o7777,
            0o640
        );
        std::fs::rename(root.0.join("file"), root.0.join("old")).unwrap();
        std::fs::write(root.0.join("file"), b"replacement").unwrap();
        assert_ne!(
            &v.stat_at(AT_FDCWD, b"/host/file").unwrap()[8..16],
            &before[8..16]
        );
        assert!(v.stat_at(AT_FDCWD, b"/host/old").is_ok());
    }
}

#[cfg(test)]
mod interop_tests;
