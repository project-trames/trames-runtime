// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use core::ptr;
use std::{
    fs::OpenOptions,
    os::windows::{
        fs::{FileExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle},
    },
};
pub(super) use windows_sys::{
    Wdk::{Foundation::OBJECT_ATTRIBUTES, Storage::FileSystem as nt},
    Win32::{
        Foundation::{RtlNtStatusToDosError, UNICODE_STRING},
        Storage::FileSystem::*,
        System::IO::IO_STATUS_BLOCK,
    },
};

const SHARING: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

pub fn root(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    use std::os::windows::fs::MetadataExt;
    let m = file.metadata()?;
    if !m.is_dir() || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other("expected an ordinary directory"));
    }
    Ok(file)
}
pub(super) fn errno(error: io::Error) -> Errno {
    Errno(match error.raw_os_error() {
        Some(2 | 3 | 303) => 2,
        Some(5 | 1314) => 13,
        Some(32 | 33) => 16,
        Some(80 | 183) => 17,
        Some(87 | 123) => 22,
        Some(112) => 28,
        Some(145) => 39,
        Some(267) => 20,
        Some(206) => 36,
        _ => 5,
    })
}
pub(super) fn last() -> Errno {
    errno(io::Error::last_os_error())
}
pub(super) fn component(name: &[u8]) -> Result<Vec<u16>> {
    let s = core::str::from_utf8(name).map_err(|_| Errno(84))?;
    if s.is_empty()
        || s.ends_with(['.', ' '])
        || s.contains(['/', '\\', ':', '\0', '*', '?', '"', '<', '>', '|'])
    {
        return Err(Errno(22));
    }
    let wide: Vec<_> = s.encode_utf16().collect();
    if wide.len() > 255 {
        return Err(Errno(36));
    }
    Ok(wide)
}
pub(super) fn info(file: &File) -> Result<BY_HANDLE_FILE_INFORMATION> {
    let mut i = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: valid handle and initialized output of the expected size.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut i) } == 0 {
        return Err(last());
    }
    if i.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (i.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 && i.nNumberOfLinks > 1)
    {
        return Err(Errno(13));
    }
    Ok(i)
}
pub(super) fn child(parent: &File, name: &[u8], access: u32, create: Option<bool>) -> Result<File> {
    relative(parent, component(name)?, access, create)
}
pub(super) fn relative(
    parent: &File,
    mut wide: Vec<u16>,
    access: u32,
    create: Option<bool>,
) -> Result<File> {
    let len = (wide.len() * 2) as u16;
    let text = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: wide.as_mut_ptr(),
    };
    let attrs = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw_handle(),
        ObjectName: &text,
        Attributes: 0x40,
        ..Default::default()
    };
    let mut handle = ptr::null_mut();
    let kind = match create {
        Some(true) => nt::FILE_DIRECTORY_FILE,
        Some(false) => nt::FILE_NON_DIRECTORY_FILE,
        None => 0,
    };
    // SAFETY: one counted component relative to a retained parent. Never
    // follow a junction/symlink, even if replaced during the operation.
    let status = unsafe {
        nt::NtCreateFile(
            &mut handle,
            access | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attrs,
            &mut IO_STATUS_BLOCK::default(),
            ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            SHARING,
            if create.is_some() {
                nt::FILE_CREATE
            } else {
                nt::FILE_OPEN
            },
            kind | nt::FILE_OPEN_REPARSE_POINT | nt::FILE_SYNCHRONOUS_IO_NONALERT,
            ptr::null(),
            0,
        )
    };
    if status < 0 {
        // SAFETY: pure conversion of a returned NTSTATUS.
        return Err(errno(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        )));
    }
    // SAFETY: successful NtCreateFile transfers a new handle.
    let file = unsafe { File::from_raw_handle(handle) };
    info(&file)?;
    Ok(file)
}
pub(super) fn reopen(file: &File, access: u32) -> Result<File> {
    // A zero-length NT name reopens a pinned object with a fresh cursor.
    relative(file, Vec::new(), access, None)
}

pub(super) fn remove(parent: &File, name: &[u8], dir: bool) -> Result<()> {
    let f = child(parent, name, DELETE, None)?;
    if (info(&f)?.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != dir {
        return Err(Errno(if dir { 20 } else { 21 }));
    }
    let flags = FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS;
    // SAFETY: FileDispositionInfoEx consumes a single DWORD.
    if unsafe {
        SetFileInformationByHandle(
            f.as_raw_handle(),
            FileDispositionInfoEx,
            ptr::from_ref(&flags).cast(),
            4,
        )
    } == 0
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
    let file = child(parent, old, DELETE, None)?;
    let wide = component(new)?;
    let mut buf = [0u64; 68];
    // SAFETY: aligned storage fits FILE_RENAME_INFO and 255 UTF-16 code units.
    unsafe {
        let p = buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        (*p).Anonymous.Flags = 2 | u32::from(replace); // POSIX semantics, optional replace
        (*p).RootDirectory = target.as_raw_handle();
        (*p).FileNameLength = (wide.len() * 2) as u32;
        ptr::copy_nonoverlapping(
            wide.as_ptr(),
            ptr::addr_of_mut!((*p).FileName).cast(),
            wide.len(),
        );
        // The Win32 wrapper expects an absolute destination. NT accepts
        // a single name relative to the already-authorized target directory.
        let status = nt::NtSetInformationFile(
            file.as_raw_handle(),
            &mut IO_STATUS_BLOCK::default(),
            p.cast(),
            size_of_val(&buf) as u32,
            nt::FileRenameInformationEx,
        );
        if status < 0 {
            return Err(errno(io::Error::from_raw_os_error(
                RtlNtStatusToDosError(status) as i32,
            )));
        }
    }
    Ok(())
}
pub(super) fn directory(file: &File) -> Result<Vec<Vec<u8>>> {
    let f = reopen(file, FILE_GENERIC_READ)?;
    let mut entries = vec![dirent(1, 1, 4, b"."), dirent(1, 2, 4, b"..")];
    let mut buf = vec![0u64; 8192];
    loop {
        // SAFETY: fresh directory cursor, aligned 64 KiB output buffer.
        if unsafe {
            GetFileInformationByHandleEx(
                f.as_raw_handle(),
                FileIdBothDirectoryInfo,
                buf.as_mut_ptr().cast(),
                65536,
            )
        } == 0
        {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(18) {
                break;
            }
            return Err(errno(err));
        }
        let mut at = 0usize;
        loop {
            if at + size_of::<FILE_ID_BOTH_DIR_INFO>() > 65536 || at % 8 != 0 {
                return Err(Errno(5));
            }
            // SAFETY: checked header size/alignment, then name bounds.
            let row = unsafe {
                &*buf
                    .as_ptr()
                    .cast::<u8>()
                    .add(at)
                    .cast::<FILE_ID_BOTH_DIR_INFO>()
            };
            let start = at + core::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
            let bytes = row.FileNameLength as usize;
            if start + bytes > 65536 || bytes % 2 != 0 {
                return Err(Errno(5));
            }
            let raw = unsafe {
                core::slice::from_raw_parts(
                    buf.as_ptr().cast::<u8>().add(start).cast::<u16>(),
                    bytes / 2,
                )
            };
            if row.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                if let Ok(name) = String::from_utf16(raw) {
                    if component(name.as_bytes()).is_ok() {
                        let kind = if row.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                            4
                        } else {
                            8
                        };
                        entries.push(dirent(
                            row.FileId as u64,
                            entries.len() as u64 + 1,
                            kind,
                            name.as_bytes(),
                        ));
                    }
                }
            }
            if row.NextEntryOffset == 0 {
                break;
            }
            at += row.NextEntryOffset as usize;
        }
    }
    Ok(entries)
}
pub(super) fn pair(hi: u32, lo: u32) -> u64 {
    (hi as u64) << 32 | lo as u64
}
pub(super) fn attrs(i: &BY_HANDLE_FILE_INFORMATION, readonly: bool) -> [u8; 88] {
    let mut a = [0; 88];
    put(&mut a, 0, pair(i.nFileIndexHigh, i.nFileIndexLow));
    let len = pair(i.nFileSizeHigh, i.nFileSizeLow);
    put(&mut a, 8, len);
    put(&mut a, 16, len.div_ceil(512));
    for (n, t) in [i.ftLastAccessTime, i.ftLastWriteTime, i.ftLastWriteTime]
        .iter()
        .enumerate()
    {
        let ticks = pair(t.dwHighDateTime, t.dwLowDateTime).saturating_sub(116444736000000000);
        put(&mut a, 24 + n * 8, ticks / 10000000);
        put32(&mut a, 48 + n * 4, (ticks % 10000000) as u32 * 100);
    }
    let mode = if i.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        0o40777
    } else {
        0o100666
    };
    put32(
        &mut a,
        60,
        if readonly || i.dwFileAttributes & FILE_ATTRIBUTE_READONLY != 0 {
            mode & !0o222
        } else {
            mode
        },
    );
    put32(&mut a, 64, i.nNumberOfLinks);
    put32(&mut a, 80, 4096);
    a
}

pub(super) fn volume(file: &File) -> Result<Vec<u8>> {
    // FILE_FS_FULL_SIZE_INFORMATION: three allocation counts
    // followed by sectors per unit and bytes per sector.
    let mut volume = [0u64; 4];
    // SAFETY: synchronous handle, aligned output of the ABI size.
    let status = unsafe {
        nt::NtQueryVolumeInformationFile(
            file.as_raw_handle(),
            &mut IO_STATUS_BLOCK::default(),
            volume.as_mut_ptr().cast(),
            32,
            nt::FileFsFullSizeInformation,
        )
    };
    if status != 0 {
        return Err(Errno(5));
    }
    let block = (volume[3] as u32)
        .checked_mul((volume[3] >> 32) as u32)
        .ok_or(Errno(75))?;
    let mut out = vec![0; 80];
    put(&mut out, 0, volume[0]);
    put(&mut out, 8, volume[2]);
    put(&mut out, 16, volume[1]);
    put32(&mut out, 40, block);
    put32(&mut out, 44, 255);
    put32(&mut out, 48, block);
    Ok(out)
}
pub(super) fn identity(i: &BY_HANDLE_FILE_INFORMATION) -> u64 {
    pair(i.nFileIndexHigh, i.nFileIndexLow)
}
pub(super) fn lookup(_: bool) -> u32 {
    0
}
pub(super) fn read_at(file: &File, buf: &mut [u8], at: u64) -> io::Result<usize> {
    file.seek_read(buf, at)
}
pub(super) fn write_at(file: &File, buf: &[u8], at: u64) -> io::Result<usize> {
    file.seek_write(buf, at)
}
