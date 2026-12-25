// SPDX-License-Identifier: GPL-3.0-or-later
//! Hold each inode by descriptor. Never rebuild a host path from FUSE names.
use super::*;
use alloc::ffi::CString;
use core::{ffi::CStr, mem::MaybeUninit};
use std::{
    fs::{Metadata, OpenOptions},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    },
};

pub(super) const FILE_GENERIC_READ: u32 = 1;
pub(super) const FILE_GENERIC_WRITE: u32 = 2;
pub(super) const FILE_WRITE_ATTRIBUTES: u32 = 4;
pub(super) const FILE_READ_ATTRIBUTES: u32 = 8;
pub(super) fn lookup(readonly: bool) -> u32 {
    if readonly {
        FILE_GENERIC_READ
    } else {
        0
    }
}
pub(super) fn root(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}
pub(super) fn errno(e: io::Error) -> Errno {
    match e.raw_os_error() {
        Some(libc::ELOOP) => Errno(40),
        Some(libc::ENOTEMPTY) => Errno(39),
        Some(libc::ENAMETOOLONG) => Errno(36),
        Some(libc::EXDEV) => Errno(18),
        Some(n @ 1..=34) => Errno(n as u32),
        _ => crate::resource_io::host_errno(e),
    }
}
fn last() -> Errno {
    errno(io::Error::last_os_error())
}
fn component(name: &[u8]) -> Result<CString> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
        return Err(Errno(22));
    }
    CString::new(name).map_err(|_| Errno(22))
}
pub(super) fn info(file: &File) -> Result<Metadata> {
    let m = file.metadata().map_err(errno)?;
    if m.is_dir() || m.is_file() && m.nlink() <= 1 {
        Ok(m)
    } else {
        Err(Errno(13))
    }
}
pub(super) fn identity(m: &Metadata) -> u64 {
    m.ino()
}
pub(super) fn attrs(m: &Metadata, readonly: bool) -> [u8; 88] {
    let mut a = [0; 88];
    put(&mut a, 0, m.ino());
    put(&mut a, 8, m.len());
    put(&mut a, 16, m.blocks());
    for (i, (t, ns)) in [
        (m.atime(), m.atime_nsec()),
        (m.mtime(), m.mtime_nsec()),
        (m.ctime(), m.ctime_nsec()),
    ]
    .into_iter()
    .enumerate()
    {
        put(&mut a, 24 + i * 8, t as u64);
        put32(&mut a, 48 + i * 4, ns as u32);
    }
    put32(
        &mut a,
        60,
        m.mode() & if readonly { 0o170555 } else { 0o170777 },
    );
    put32(&mut a, 64, m.nlink() as u32);
    put32(&mut a, 80, m.blksize() as u32);
    a
}
fn open(parent: &File, name: &CStr, flags: i32) -> Result<File> {
    // SAFETY: parent and the single NUL-terminated component stay live.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY,
            0o666 as libc::c_int,
        )
    };
    if fd < 0 {
        return Err(last());
    }
    // SAFETY: openat returned a fresh owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    if info(&file)?.dev() != parent.metadata().map_err(errno)?.dev() {
        return Err(Errno(18));
    }
    Ok(file)
}
pub(super) fn child(parent: &File, name: &[u8], access: u32, create: Option<bool>) -> Result<File> {
    let name = component(name)?;
    if create == Some(true) {
        // SAFETY: the directory and validated component are live.
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o777) } < 0 {
            return Err(last());
        }
        return open(parent, &name, libc::O_RDONLY | libc::O_DIRECTORY);
    }
    if create == Some(false) {
        return open(parent, &name, libc::O_RDWR | libc::O_CREAT | libc::O_EXCL);
    }
    // Keep the original inode usable across unlink and rename. A readonly
    // export never acquires a writable descriptor, even for lookup.
    if access == 0 {
        match open(parent, &name, libc::O_RDWR) {
            Err(Errno(13 | 21 | 30)) => (),
            other => return other,
        }
    }
    open(parent, &name, libc::O_RDONLY)
}
pub(super) fn reopen(file: &File, access: u32) -> Result<File> {
    if access & FILE_GENERIC_WRITE != 0 {
        // SAFETY: F_GETFL takes only the live descriptor.
        let f = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if f < 0 {
            return Err(last());
        }
        if f & libc::O_ACCMODE == libc::O_RDONLY {
            return Err(Errno(13));
        }
    }
    file.try_clone().map_err(errno)
}
pub(super) fn read_at(file: &File, buf: &mut [u8], at: u64) -> io::Result<usize> {
    file.read_at(buf, at)
}
pub(super) fn write_at(file: &File, buf: &[u8], at: u64) -> io::Result<usize> {
    file.write_at(buf, at)
}
pub(super) fn remove(parent: &File, name: &[u8], dir: bool) -> Result<()> {
    let name = component(name)?;
    // SAFETY: no path traversal, both arguments live through the call.
    if unsafe {
        libc::unlinkat(
            parent.as_raw_fd(),
            name.as_ptr(),
            if dir { libc::AT_REMOVEDIR } else { 0 },
        )
    } < 0
    {
        return Err(last());
    }
    Ok(())
}
pub(super) fn rename(
    parent: &File,
    old: &[u8],
    target: &File,
    new: &[u8],
    replace: bool,
) -> Result<()> {
    let (a, b) = (component(old)?, component(new)?);
    let (from, to) = (parent.as_raw_fd(), target.as_raw_fd());
    // SAFETY: both names are validated leaf components and both directories
    // stay pinned. Exclusive rename is atomic even against host writers.
    let ret = unsafe {
        if replace {
            libc::renameat(from, a.as_ptr(), to, b.as_ptr())
        } else {
            #[cfg(target_os = "macos")]
            {
                libc::renameatx_np(from, a.as_ptr(), to, b.as_ptr(), libc::RENAME_EXCL)
            }
            #[cfg(target_os = "linux")]
            {
                libc::syscall(libc::SYS_renameat2, from, a.as_ptr(), to, b.as_ptr(), 1) as i32
            }
        }
    };
    if ret < 0 {
        return Err(last());
    }
    Ok(())
}
pub(super) fn directory(file: &File) -> Result<Vec<Vec<u8>>> {
    use std::os::fd::IntoRawFd;
    let fd = open(file, c".", libc::O_RDONLY | libc::O_DIRECTORY)?;
    // SAFETY: fdopendir consumes this fresh descriptor only on success.
    let dir = unsafe { libc::fdopendir(fd.as_raw_fd()) };
    if dir.is_null() {
        return Err(last());
    }
    let _ = fd.into_raw_fd();
    let mut entries = vec![dirent(1, 1, 4, b"."), dirent(1, 2, 4, b"..")];
    loop {
        // SAFETY: exclusive cursor. Copy the name before the next readdir.
        let row = unsafe { libc::readdir(dir) };
        if row.is_null() {
            break;
        }
        // SAFETY: a successful readdir returns a terminated directory entry.
        let (name, ino, kind) = unsafe {
            (
                CStr::from_ptr((*row).d_name.as_ptr()).to_bytes(),
                (*row).d_ino as u64,
                (*row).d_type,
            )
        };
        if name != b"."
            && name != b".."
            && matches!(kind, libc::DT_DIR | libc::DT_REG | libc::DT_UNKNOWN)
        {
            entries.push(dirent(ino, entries.len() as u64 + 1, kind.into(), name));
        }
    }
    // SAFETY: this cursor exclusively owns the directory descriptor.
    unsafe { libc::closedir(dir) };
    Ok(entries)
}
pub(super) fn volume(file: &File) -> Result<Vec<u8>> {
    let mut stat = MaybeUninit::uninit();
    // SAFETY: valid descriptor and full-size output, read only after success.
    let stat = unsafe {
        if libc::fstatvfs(file.as_raw_fd(), stat.as_mut_ptr()) < 0 {
            return Err(last());
        }
        stat.assume_init()
    };
    let mut out = vec![0; 80];
    for (i, n) in [
        stat.f_blocks,
        stat.f_bfree,
        stat.f_bavail,
        stat.f_files,
        stat.f_ffree,
    ]
    .into_iter()
    .enumerate()
    {
        put(&mut out, 8 * i, n);
    }
    put32(&mut out, 40, stat.f_bsize as u32);
    put32(&mut out, 44, stat.f_namemax as u32);
    put32(&mut out, 48, stat.f_frsize as u32);
    Ok(out)
}
