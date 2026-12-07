// SPDX-License-Identifier: GPL-3.0-or-later
//! Retained file views with owned placeholders. MAP_FIXED-style replacement is
//! restricted to this object's unpublished reservation, never arbitrary host VA.
use std::{fs::File, io, os::windows::io::AsRawHandle, ptr::NonNull};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION},
    System::{
        Ioctl::FSCTL_SET_SPARSE,
        Memory::{
            CreateFileMappingW, MapViewOfFile3, UnmapViewOfFileEx, VirtualAlloc2, VirtualFree,
            MEMORY_MAPPED_VIEW_ADDRESS, MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE,
            MEM_REPLACE_PLACEHOLDER, MEM_RESERVE, MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS,
            PAGE_READWRITE,
        },
        SystemInformation::{GetSystemInfo, SYSTEM_INFO},
        SystemServices::MEM_COALESCE_PLACEHOLDERS,
        Threading::GetCurrentProcess,
        IO::DeviceIoControl,
    },
};
pub fn page_size() -> usize {
    let mut info = SYSTEM_INFO::default();
    // SAFETY: exact initialized SDK output, immutable process metadata.
    unsafe { GetSystemInfo(&mut info) };
    info.dwPageSize as usize
}
pub fn file_key(file: &File) -> io::Result<(u64, u64)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: retained original file, exact SDK output; no integer FD lookup.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        u64::from(info.dwVolumeSerialNumber),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}
pub fn mark_sparse(file: &File) -> io::Result<()> {
    let mut bytes = 0;
    // SAFETY: retained private file; FSCTL needs no input or output payload.
    if unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut bytes,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
pub fn file_allocated_bytes(file: &File) -> io::Result<u64> {
    use windows_sys::Win32::Storage::FileSystem::{
        FileStandardInfo, GetFileInformationByHandleEx, FILE_STANDARD_INFO,
    };
    let mut info = FILE_STANDARD_INFO::default();
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            (&raw mut info).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    u64::try_from(info.AllocationSize).map_err(|_| io::ErrorKind::InvalidData.into())
}
/// Reserve backing space without changing EOF or releasing an earlier extent.
/// The caller holds the original file's byte/extent guard, as on Unix.
pub fn reserve_file(file: &File, end: u64) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        FileAllocationInfo, FileStandardInfo, GetFileInformationByHandleEx,
        SetFileInformationByHandle, FILE_ALLOCATION_INFO, FILE_STANDARD_INFO,
    };
    let end = i64::try_from(end).map_err(|_| io::ErrorKind::InvalidInput)?;
    let mut attributes = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut attributes) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // NTFS accepts FileAllocationInfo on a sparse file without reserving any
    // physical space. Never report a Linux KEEP_SIZE reservation for that no-op.
    if attributes.dwFileAttributes
        & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_SPARSE_FILE
        != 0
    {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let mut info = FILE_STANDARD_INFO::default();
    // SAFETY: retained writable file and exact initialized SDK buffers.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            (&raw mut info).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if info.AllocationSize >= end || info.EndOfFile >= end {
        return Ok(());
    }
    let allocation = FILE_ALLOCATION_INFO {
        AllocationSize: end,
    };
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileAllocationInfo,
            (&raw const allocation).cast(),
            std::mem::size_of_val(&allocation) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
pub fn file_length(file: super::fd::BorrowedFd<'_>) -> io::Result<u64> {
    use super::fd::AsRawFd;
    let mut size = 0i64;
    if unsafe {
        windows_sys::Win32::Storage::FileSystem::GetFileSizeEx(
            file.as_raw_fd().handle()? as _,
            &mut size,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    u64::try_from(size).map_err(|_| io::ErrorKind::InvalidInput.into())
}
pub fn zero_file_range(file: &File, offset: u64, length: u64) -> io::Result<()> {
    #[repr(C)]
    struct ZeroRange {
        first: i64,
        end: i64,
    }
    let first = i64::try_from(offset).map_err(|_| io::ErrorKind::InvalidInput)?;
    let end = offset
        .checked_add(length)
        .and_then(|end| i64::try_from(end).ok())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let range = ZeroRange { first, end };
    let mut bytes = 0;
    if unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            windows_sys::Win32::System::Ioctl::FSCTL_SET_ZERO_DATA,
            (&raw const range).cast(),
            std::mem::size_of::<ZeroRange>() as u32,
            std::ptr::null_mut(),
            0,
            &mut bytes,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
struct Section(HANDLE);
impl Drop for Section {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}
struct Piece {
    offset: usize,
    length: usize,
}
pub struct Mapping {
    base: NonNull<u8>,
    length: usize,
    pieces: Vec<Piece>,
}
// SAFETY: only ownership/geometry are shared. No Rust byte reference is created;
// callers retain their original region/protocol leases for all actual accesses.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}
impl Mapping {
    pub fn reserve(length: usize) -> io::Result<Self> {
        if length == 0 || !length.is_multiple_of(page_size()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // SAFETY: OS-selected unpublished reservation, with matching Drop.
        let base = unsafe {
            VirtualAlloc2(
                GetCurrentProcess(),
                std::ptr::null(),
                length,
                MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
                PAGE_NOACCESS,
                std::ptr::null_mut(),
                0,
            )
        };
        let base = NonNull::new(base.cast()).ok_or_else(io::Error::last_os_error)?;
        Ok(Self {
            base,
            length,
            pieces: Vec::new(),
        })
    }
    pub fn pointer(&self) -> NonNull<u8> {
        self.base
    }
    pub fn len(&self) -> usize {
        self.length
    }
    pub fn is_empty(&self) -> bool {
        false
    }
    /// Map an original file into a disjoint, aligned part of this unpublished
    /// reservation. No CPU/protocol consumer may access it until setup ends.
    pub fn map_file(
        &mut self,
        file: &File,
        file_offset: u64,
        offset: usize,
        length: usize,
    ) -> io::Result<()> {
        self.map_descriptor(super::fd::AsFd::as_fd(file), file_offset, offset, length)
    }
    pub fn map_descriptor(
        &mut self,
        file: super::fd::BorrowedFd<'_>,
        file_offset: u64,
        offset: usize,
        length: usize,
    ) -> io::Result<()> {
        use super::fd::{AsRawFd, RawFd};
        if !matches!(file.as_raw_fd(), RawFd::File(_) | RawFd::Crt(_)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if !offset.is_multiple_of(page_size())
            || length == 0
            || !length.is_multiple_of(page_size())
            || !file_offset.is_multiple_of(page_size() as u64)
            || offset
                .checked_add(length)
                .is_none_or(|end| end > self.length)
            || self
                .pieces
                .iter()
                .any(|p| offset < p.offset + p.length && p.offset < offset + length)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // Only sequential filling is accepted, making the remaining placeholder
        // exactly [offset,length). Failed replacement retains that placeholder.
        if offset != self.pieces.iter().map(|p| p.length).sum::<usize>() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let address = unsafe { self.base.as_ptr().add(offset) };
        if offset + length < self.length {
            // SAFETY: split only our remaining placeholder into two owned parts.
            if unsafe {
                VirtualFree(
                    address.cast(),
                    length,
                    MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        // SAFETY: retained initialized file. The view keeps the section alive
        // independently of this temporary section handle.
        let section = unsafe {
            CreateFileMappingW(
                file.as_raw_fd().handle()? as _,
                std::ptr::null(),
                PAGE_READWRITE,
                0,
                0,
                std::ptr::null(),
            )
        };
        if section.is_null() {
            return Err(io::Error::last_os_error());
        }
        let section = Section(section);
        let mapped = unsafe {
            MapViewOfFile3(
                section.0,
                GetCurrentProcess(),
                address.cast(),
                file_offset,
                length,
                MEM_REPLACE_PLACEHOLDER,
                PAGE_READWRITE,
                std::ptr::null_mut(),
                0,
            )
        };
        if mapped.Value.is_null() {
            return Err(io::Error::last_os_error());
        }
        debug_assert_eq!(mapped.Value, address.cast());
        self.pieces.push(Piece { offset, length });
        Ok(())
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: final original mapping owner; all byte/hardware leases ended.
        // Preserve placeholders while unmapping, then coalesce our reservation.
        for piece in &self.pieces {
            unsafe {
                UnmapViewOfFileEx(
                    MEMORY_MAPPED_VIEW_ADDRESS {
                        Value: self.base.as_ptr().add(piece.offset).cast(),
                    },
                    MEM_PRESERVE_PLACEHOLDER,
                );
            }
        }
        unsafe {
            VirtualFree(
                self.base.as_ptr().cast(),
                self.length,
                MEM_RELEASE | MEM_COALESCE_PLACEHOLDERS,
            );
            VirtualFree(self.base.as_ptr().cast(), 0, MEM_RELEASE);
        }
    }
}
