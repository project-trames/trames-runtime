// SPDX-License-Identifier: GPL-3.0-or-later
//! Scoped native names and one confined Linux path walk. No guest text escapes
//! the retained grant, and no pointer to a stack name survives the callback.
use super::*;
use core::ffi::CStr;
pub(super) fn with_c_path<T>(bytes: &[u8], call: impl FnOnce(&CStr) -> Result<T>) -> Result<T> {
    if bytes.len() < 512 {
        if bytes.contains(&0) {
            return Err(Errno(22));
        }
        let mut buffer = core::mem::MaybeUninit::<[u8; 512]>::uninit();
        let pointer = buffer.as_mut_ptr().cast::<u8>();
        // SAFETY: initialize every byte through the terminator in this bounded
        // stack buffer. The callback only borrows the resulting native string.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer, bytes.len());
            pointer.add(bytes.len()).write(0);
            call(CStr::from_ptr(pointer.cast()))
        }
    } else {
        let name = CString::new(bytes).map_err(|_| Errno(22))?;
        call(&name)
    }
}
#[cfg(target_os = "linux")]
pub(super) fn open_beneath(parent: &File, name: &CStr, flags: i32) -> Option<Result<File>> {
    use core::sync::atomic::AtomicU8;
    static SUPPORT: AtomicU8 = AtomicU8::new(0);
    let support = SUPPORT.load(Ordering::Relaxed);
    if support == 2 {
        return None;
    }
    #[repr(C)]
    struct How {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    // openat2 validates flags more strictly than openat: O_PATH rejects
    // O_NONBLOCK, so only data descriptors receive that original flag.
    let flags = flags
        | libc::O_CLOEXEC
        | libc::O_NOFOLLOW
        | if flags & libc::O_PATH == 0 {
            libc::O_NONBLOCK
        } else {
            0
        };
    let how = How {
        flags: flags as u64,
        mode: 0,
        resolve: 0x0c,
    };
    // NO_SYMLINKS | BENEATH. SAFETY: retained directory, scoped C name and exact initialized open_how.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            parent.as_raw_fd(),
            name.as_ptr(),
            &how,
            core::mem::size_of::<How>(),
        )
    };
    if fd < 0 {
        let error = trames_shared::io::Error::last_os_error();
        if matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL))
            || support == 0 && error.raw_os_error() == Some(libc::EPERM)
        {
            SUPPORT.store(2, Ordering::Relaxed);
            return None;
        }
        if matches!(error.raw_os_error(), Some(libc::EAGAIN | libc::EPERM)) {
            return None;
        }
        return Some(Err(errno(error)));
    }
    if support == 0 {
        SUPPORT.store(1, Ordering::Relaxed);
    }
    // SAFETY: successful syscall returned a new owned descriptor.
    Some(Ok(unsafe { File::from_raw_fd(fd as i32) }))
}
