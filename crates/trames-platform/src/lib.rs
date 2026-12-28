// SPDX-License-Identifier: GPL-3.0-or-later
//! Native host resources behind the Runtime's existing POSIX-shaped interfaces.
//! Unix reexports preserve the original ABI. Windows descriptors keep explicit
//! HANDLE/SOCKET kinds and original ownership; no integer handle truncation.
#![cfg_attr(target_os = "none", no_std)]
extern crate alloc;

#[cfg(unix)]
pub use system_libc::*;
#[cfg(unix)]
pub mod fd {
    pub use std::os::fd::*;
}
#[cfg(unix)]
pub mod fs {
    pub use std::os::unix::fs::*;
}
#[cfg(unix)]
pub mod unix_net {
    pub use std::os::unix::net::*;
}
/// Filesystem-addressed host IPC. Windows uses native Winsock AF_UNIX;
/// this is separate from the in-process capability transport used by Wayland.
#[cfg(unix)]
pub mod local_net {
    pub use std::os::unix::net::{UnixListener, UnixStream};
}
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;
#[cfg(windows)]
pub mod fiber;

#[cfg(unix)]
pub fn page_size() -> usize {
    // SAFETY: process constant; no retained pointer or guest authority.
    usize::try_from(unsafe { system_libc::sysconf(system_libc::_SC_PAGESIZE) })
        .expect("host page size")
}

/// Host-side capacity hint for native mapping caches. procfs may be
/// unavailable to a sandboxed process. Guest VM policy lives in the kernel.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn host_max_map_count() -> Option<usize> {
    std::fs::read_to_string("/proc/sys/vm/max_map_count")
        .ok()?
        .trim()
        .parse()
        .ok()
}
#[cfg(unix)]
pub fn file_key(file: &std::fs::File) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

/// Import only a retained native file, rejecting event/channel capabilities.
#[cfg(unix)]
pub fn file_from_fd(fd: fd::OwnedFd) -> std::io::Result<std::fs::File> {
    Ok(fd.into())
}
#[cfg(windows)]
pub fn file_from_fd(fd: fd::OwnedFd) -> std::io::Result<std::fs::File> {
    use fd::AsRawFd;
    if !matches!(fd.as_raw_fd(), fd::RawFd::File(_) | fd::RawFd::Crt(_)) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    Ok(fd.into())
}

pub mod dxg;

#[cfg(unix)]
mod file_alias;
#[cfg(unix)]
pub use file_alias::FileAliasMapping;
#[cfg(windows)]
pub use windows::Mapping as FileAliasMapping;

#[cfg(not(target_os = "none"))]
mod notify;
#[cfg(not(target_os = "none"))]
pub use notify::{notification, NotifyReceiver, NotifySender};
