// SPDX-License-Identifier: GPL-3.0-or-later
//! Unpublished contiguous aliases of retained physical files. No byte owner or
//! guest address lives here; the caller retains the original files and pins.
use crate::fd::{AsRawFd, BorrowedFd};
use std::{io, ptr::NonNull};

pub struct FileAliasMapping {
    base: NonNull<u8>,
    length: usize,
    filled: usize,
}
// SAFETY: immutable mapping geometry; users own all byte-access synchronization.
unsafe impl Send for FileAliasMapping {}
unsafe impl Sync for FileAliasMapping {}
impl FileAliasMapping {
    pub fn reserve(length: usize) -> io::Result<Self> {
        if length == 0 || !length.is_multiple_of(crate::page_size()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let pointer = unsafe {
            crate::mmap(
                std::ptr::null_mut(),
                length,
                crate::PROT_NONE,
                crate::MAP_PRIVATE | crate::MAP_ANON,
                -1,
                0,
            )
        };
        if pointer == crate::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            base: NonNull::new(pointer.cast()).unwrap(),
            length,
            filled: 0,
        })
    }
    pub fn pointer(&self) -> NonNull<u8> {
        self.base
    }
    pub fn map_descriptor(
        &mut self,
        file: BorrowedFd<'_>,
        file_offset: u64,
        offset: usize,
        length: usize,
    ) -> io::Result<()> {
        let granule = crate::page_size();
        if offset != self.filled
            || length == 0
            || !length.is_multiple_of(granule)
            || !file_offset.is_multiple_of(granule as u64)
            || length > self.length.saturating_sub(offset)
            || offset > self.length
            || file_offset > i64::MAX as u64
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let address = unsafe { self.base.as_ptr().add(offset) };
        // SAFETY: replaces only a disjoint part of this unpublished reservation.
        let pointer = unsafe {
            crate::mmap(
                address.cast(),
                length,
                crate::PROT_READ | crate::PROT_WRITE,
                crate::MAP_SHARED | crate::MAP_FIXED,
                file.as_raw_fd(),
                file_offset as crate::off_t,
            )
        };
        if pointer == crate::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        assert_eq!(pointer, address.cast());
        self.filled += length;
        Ok(())
    }
}
impl Drop for FileAliasMapping {
    fn drop(&mut self) {
        unsafe {
            crate::munmap(self.base.as_ptr().cast(), self.length);
        }
    }
}
