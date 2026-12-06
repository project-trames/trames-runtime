// SPDX-License-Identifier: GPL-3.0-or-later
//! Filesystem identities and lifetime leases for native local IPC discovery.
use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};
use windows_sys::Win32::{
    Foundation::ERROR_LOCK_VIOLATION,
    Storage::FileSystem::*,
    System::{SystemServices::IO_REPARSE_TAG_AF_UNIX, IO::OVERLAPPED},
};
fn tag(file: &File) -> io::Result<FILE_ATTRIBUTE_TAG_INFO> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}
pub fn open(path: &Path, create: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    // Never follow a substituted symlink/reparse target into an unrelated file.
    if !file.metadata()?.is_file() || tag(&file)?.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}
/// Lock outside the bounded discovery record. Windows byte locks exclude other
/// handles' reads as well, so locking the record itself would hide live names.
pub fn try_lease(file: &File) -> io::Result<bool> {
    let mut overlapped = OVERLAPPED::default();
    overlapped.Anonymous.Anonymous.Offset = 4096;
    if unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
            return Ok(false);
        }
        return Err(error);
    }
    Ok(true)
}
pub fn socket_key(path: &Path) -> io::Result<(u64, u64)> {
    let file = OpenOptions::new()
        .read(true)
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if tag(&file)?.ReparseTag != IO_REPARSE_TAG_AF_UNIX {
        return Err(io::ErrorKind::InvalidData.into());
    }
    super::file_key(&file)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    #[test]
    fn native_name_lease_keeps_the_record_readable_and_rejects_socket_path_replacement() {
        let root = std::env::temp_dir().join(format!("tn-record-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let socket_path = root.join("p2");
        let listener = super::super::local_net::UnixListener::bind(&socket_path).unwrap();
        let key = socket_key(&socket_path).unwrap();
        let path = root.join("id-2");
        let mut owner = open(&path, true).unwrap();
        assert!(try_lease(&owner).unwrap());
        owner.write_all(b"original record").unwrap();
        let mut other = open(&path, false).unwrap();
        assert!(!try_lease(&other).unwrap());
        let mut record = String::new();
        other.read_to_string(&mut record).unwrap();
        assert_eq!(record, "original record");
        assert_eq!(socket_key(&socket_path).unwrap(), key);
        drop(owner);
        assert!(try_lease(&other).unwrap());
        drop((other, listener));
        std::fs::remove_file(&socket_path).unwrap();
        File::create(&socket_path).unwrap();
        assert!(socket_key(&socket_path).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
