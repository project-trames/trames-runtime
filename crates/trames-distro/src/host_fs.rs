// SPDX-License-Identifier: GPL-3.0-or-later
//! Native cold-store primitives. Guest modes and ownership stay in the VFS.
#[cfg(unix)]
use std::fs::File;
use std::{io, path::Path};
pub(crate) fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()
    }
    #[cfg(windows)]
    {
        trames_platform::fs::sync_directory(path)
    }
}
pub(crate) fn sync_file(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()
    }
    #[cfg(windows)]
    {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)?
            .sync_all()
    }
}
pub(crate) fn identity(path: &Path, metadata: &std::fs::Metadata) -> io::Result<(u64, u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        Ok((metadata.dev(), metadata.ino(), metadata.nlink()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::*;
        let _ = metadata;
        let file = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((
            u64::from(info.dwVolumeSerialNumber),
            u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
            u64::from(info.nNumberOfLinks),
        ))
    }
}
pub(crate) fn is_socket(path: &Path, metadata: &std::fs::Metadata) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        let _ = path;
        Ok(metadata.file_type().is_socket())
    }
    #[cfg(windows)]
    {
        use std::os::windows::{ffi::OsStrExt, fs::MetadataExt};
        use windows_sys::Win32::{Foundation::INVALID_HANDLE_VALUE, Storage::FileSystem::*};
        // Winsock AF_UNIX names are reparse points which cannot reliably be
        // opened for file I/O. Query their own directory entry, never a target.
        if metadata.is_dir() {
            return Ok(false);
        }
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            let mut entry = WIN32_FIND_DATAW::default();
            let handle = unsafe { FindFirstFileW(path.as_ptr(), &mut entry) };
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            unsafe {
                FindClose(handle);
            }
            return Ok(entry.dwReserved0 == 0x80000023);
        }
        if !metadata.is_file() {
            return Ok(false);
        }
        match trames_platform::local_record::socket_key(path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => Ok(false),
            Err(e) => Err(e),
        }
    }
}

pub(crate) fn random_bytes(bytes: &mut [u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Read;
        File::open("/dev/urandom")?.read_exact(bytes)
    }
    #[cfg(windows)]
    {
        getrandom::fill(bytes).map_err(|e| io::Error::other(e.to_string()))
    }
}
