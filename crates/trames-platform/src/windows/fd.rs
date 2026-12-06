// SPDX-License-Identifier: GPL-3.0-or-later
use std::{
    fs::File,
    io,
    marker::PhantomData,
    mem::ManuallyDrop,
    os::windows::io::{AsRawHandle, AsRawSocket, FromRawHandle, IntoRawHandle, OwnedHandle},
    sync::Arc,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, DuplicateHandle, DUPLICATE_SAME_ACCESS},
    Networking::WinSock::{
        closesocket, WSADuplicateSocketW, WSASocketW, FROM_PROTOCOL_INFO, INVALID_SOCKET,
        WSAPROTOCOL_INFOW, WSA_FLAG_OVERLAPPED,
    },
    System::Threading::{GetCurrentProcess, GetCurrentProcessId},
};

/// Native resources have different destruction and readiness APIs. Carry the
/// kind with the value, including clipboard pipe direction, rather than tagging
/// undocumented spare bits or narrowing SOCKET/HANDLE to a Unix int.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RawFd {
    File(isize),
    Socket(usize),
    Event(isize),
    Channel {
        read: isize,
        write: isize,
        access: ChannelAccess,
    },
    Crt(i32),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ChannelAccess {
    Duplex,
    Read,
    Write,
}
impl std::fmt::Display for RawFd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}
impl RawFd {
    pub const INVALID: Self = Self::Crt(-1);
    pub fn socket(self) -> io::Result<usize> {
        match self {
            Self::Socket(raw) => Ok(raw),
            _ => Err(io::Error::from(io::ErrorKind::InvalidInput)),
        }
    }
    pub fn wait_handle(self, write_interest: bool) -> io::Result<isize> {
        match self {
            Self::Channel { read, write, .. } => Ok(if write_interest { write } else { read }),
            _ => self.handle(),
        }
    }
    pub fn handle(self) -> io::Result<isize> {
        match self {
            Self::File(raw) | Self::Event(raw) => Ok(raw),
            Self::Channel { read, .. } => Ok(read),
            Self::Crt(fd) => {
                // SAFETY: querying the CRT descriptor does not transfer ownership.
                let handle = unsafe { system_libc::get_osfhandle(fd) };
                if handle == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(handle)
                }
            }
            _ => Err(io::Error::from(io::ErrorKind::InvalidInput)),
        }
    }
}
impl From<i32> for RawFd {
    fn from(value: i32) -> Self {
        Self::Crt(value)
    }
}
impl PartialEq<i32> for RawFd {
    fn eq(&self, other: &i32) -> bool {
        matches!(self, Self::Crt(value) if value == other)
    }
}
impl PartialOrd<i32> for RawFd {
    fn partial_cmp(&self, other: &i32) -> Option<std::cmp::Ordering> {
        Some(match self {
            Self::Crt(value) => value.cmp(other),
            _ => 0.cmp(other),
        })
    }
}
#[derive(Clone, Copy)]
pub struct BorrowedFd<'a> {
    raw: RawFd,
    _owner: PhantomData<&'a OwnedFd>,
    lease: Option<&'a dyn Retain>,
}
pub struct OwnedFd {
    raw: RawFd,
    lease: Option<Arc<dyn std::any::Any + Send + Sync>>,
}
trait Retain: Send + Sync {
    fn retain(&self) -> Arc<dyn std::any::Any + Send + Sync>;
}
impl<T: Send + Sync + 'static> Retain for Arc<T> {
    fn retain(&self) -> Arc<dyn std::any::Any + Send + Sync> {
        self.clone()
    }
}
impl Retain for Arc<dyn std::any::Any + Send + Sync> {
    fn retain(&self) -> Arc<dyn std::any::Any + Send + Sync> {
        self.clone()
    }
}
impl std::fmt::Debug for OwnedFd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.raw.fmt(f)
    }
}
impl std::fmt::Debug for BorrowedFd<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.raw.fmt(f)
    }
}
pub trait AsFd {
    fn as_fd(&self) -> BorrowedFd<'_>;
}
pub trait AsRawFd {
    fn as_raw_fd(&self) -> RawFd;
}
impl AsRawFd for RawFd {
    fn as_raw_fd(&self) -> RawFd {
        *self
    }
}
pub trait IntoRawFd {
    fn into_raw_fd(self) -> RawFd;
}
pub trait FromRawFd {
    /// # Safety
    /// Transfer exactly one owned resource of the recorded native kind.
    unsafe fn from_raw_fd(raw: impl Into<RawFd>) -> Self;
}
impl BorrowedFd<'_> {
    /// # Safety
    /// The original native resource must remain open for this borrow's lifetime.
    pub unsafe fn borrow_raw(raw: impl Into<RawFd>) -> Self {
        Self {
            raw: raw.into(),
            _owner: PhantomData,
            lease: None,
        }
    }
    pub(crate) unsafe fn retained<T: Send + Sync + 'static>(
        raw: RawFd,
        owner: &Arc<T>,
    ) -> BorrowedFd<'_> {
        BorrowedFd {
            raw,
            _owner: PhantomData,
            lease: Some(owner),
        }
    }
    pub fn try_clone_to_owned(self) -> io::Result<OwnedFd> {
        let mut duplicate = duplicate(self.raw)?;
        duplicate.lease = self.lease.map(Retain::retain);
        Ok(duplicate)
    }
}
impl OwnedFd {
    pub(crate) fn resource<T: Send + Sync + 'static>(&self) -> io::Result<Arc<T>> {
        self.lease
            .clone()
            .ok_or(io::ErrorKind::InvalidInput)?
            .downcast()
            .map_err(|_| io::ErrorKind::InvalidInput.into())
    }
    pub(crate) fn channel_access(&mut self, mode: ChannelAccess) -> io::Result<()> {
        let RawFd::Channel { access, .. } = &mut self.raw else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        *access = mode;
        Ok(())
    }
    pub fn try_clone(&self) -> io::Result<Self> {
        self.as_fd().try_clone_to_owned()
    }
}
fn duplicate(raw: RawFd) -> io::Result<OwnedFd> {
    let next = match raw {
        RawFd::Socket(socket) => {
            let mut info = WSAPROTOCOL_INFOW::default();
            // SAFETY: source remains owned by the caller; initialized SDK output.
            if unsafe { WSADuplicateSocketW(socket, GetCurrentProcessId(), &mut info) } != 0 {
                return Err(socket_error());
            }
            let next = unsafe {
                WSASocketW(
                    FROM_PROTOCOL_INFO,
                    FROM_PROTOCOL_INFO,
                    FROM_PROTOCOL_INFO,
                    &info,
                    0,
                    WSA_FLAG_OVERLAPPED,
                )
            };
            if next == INVALID_SOCKET {
                return Err(socket_error());
            }
            RawFd::Socket(next)
        }
        RawFd::Channel {
            read,
            write,
            access,
        } => {
            // Own each native event duplicate before attempting the next one.
            let first = duplicate(RawFd::Event(read))?;
            let second = duplicate(RawFd::Event(write))?;
            RawFd::Channel {
                read: first.into_raw_fd().handle()?,
                write: second.into_raw_fd().handle()?,
                access,
            }
        }
        _ => {
            let mut next = std::ptr::null_mut();
            // SAFETY: process-local duplicate of the exact original object.
            if unsafe {
                DuplicateHandle(
                    GetCurrentProcess(),
                    raw.handle()? as _,
                    GetCurrentProcess(),
                    &mut next,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            if matches!(raw, RawFd::Event(_)) {
                RawFd::Event(next as isize)
            } else {
                RawFd::File(next as isize)
            }
        }
    };
    Ok(OwnedFd {
        raw: next,
        lease: None,
    })
}
pub(crate) fn socket_error() -> io::Error {
    io::Error::from_raw_os_error(unsafe {
        windows_sys::Win32::Networking::WinSock::WSAGetLastError()
    })
}
impl Drop for OwnedFd {
    fn drop(&mut self) {
        // SAFETY: this value owns exactly one resource of the recorded native kind.
        unsafe {
            match self.raw {
                RawFd::Socket(raw) => {
                    closesocket(raw);
                }
                RawFd::File(raw) | RawFd::Event(raw) => {
                    CloseHandle(raw as _);
                }
                RawFd::Channel { read, write, .. } => {
                    CloseHandle(read as _);
                    CloseHandle(write as _);
                }
                RawFd::Crt(raw) => {
                    system_libc::close(raw);
                }
            }
        }
    }
}
impl FromRawFd for OwnedFd {
    unsafe fn from_raw_fd(raw: impl Into<RawFd>) -> Self {
        Self {
            raw: raw.into(),
            lease: None,
        }
    }
}
impl IntoRawFd for OwnedFd {
    fn into_raw_fd(self) -> RawFd {
        assert!(
            self.lease.is_none(),
            "native channel capabilities must retain their owned metadata"
        );
        ManuallyDrop::new(self).raw
    }
}
impl AsFd for OwnedFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        BorrowedFd {
            raw: self.raw,
            _owner: PhantomData,
            lease: self.lease.as_ref().map(|lease| lease as &dyn Retain),
        }
    }
}
impl AsRawFd for OwnedFd {
    fn as_raw_fd(&self) -> RawFd {
        self.raw
    }
}
impl AsFd for BorrowedFd<'_> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        *self
    }
}
impl AsRawFd for BorrowedFd<'_> {
    fn as_raw_fd(&self) -> RawFd {
        self.raw
    }
}
impl<T: AsFd + ?Sized> AsFd for &T {
    fn as_fd(&self) -> BorrowedFd<'_> {
        (**self).as_fd()
    }
}
impl<T: AsFd + ?Sized> AsFd for std::sync::Arc<T> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        (**self).as_fd()
    }
}
impl<T: AsRawFd + ?Sized> AsRawFd for &T {
    fn as_raw_fd(&self) -> RawFd {
        (**self).as_raw_fd()
    }
}
impl<T: AsRawFd + ?Sized> AsRawFd for std::sync::Arc<T> {
    fn as_raw_fd(&self) -> RawFd {
        (**self).as_raw_fd()
    }
}
impl AsFd for File {
    fn as_fd(&self) -> BorrowedFd<'_> {
        BorrowedFd {
            raw: RawFd::File(self.as_raw_handle() as isize),
            _owner: PhantomData,
            lease: None,
        }
    }
}
impl AsRawFd for File {
    fn as_raw_fd(&self) -> RawFd {
        self.as_fd().raw
    }
}
impl From<File> for OwnedFd {
    fn from(file: File) -> Self {
        Self {
            raw: RawFd::File(file.into_raw_handle() as isize),
            lease: None,
        }
    }
}
impl From<OwnedFd> for File {
    fn from(fd: OwnedFd) -> Self {
        assert!(
            matches!(fd.raw, RawFd::File(_) | RawFd::Crt(_)),
            "native file descriptor kind"
        );
        let raw = fd.raw.handle().expect("file descriptor kind");
        // CRT ownership needs a native duplicate before closing the CRT slot.
        if matches!(fd.raw, RawFd::Crt(_)) {
            return File::from(fd.try_clone().expect("duplicate CRT file"));
        }
        let _fd = ManuallyDrop::new(fd);
        unsafe { Self::from_raw_handle(raw as _) }
    }
}
impl FromRawFd for File {
    unsafe fn from_raw_fd(raw: impl Into<RawFd>) -> Self {
        File::from(unsafe { OwnedFd::from_raw_fd(raw) })
    }
}
impl IntoRawFd for File {
    fn into_raw_fd(self) -> RawFd {
        RawFd::File(self.into_raw_handle() as isize)
    }
}
impl From<OwnedHandle> for OwnedFd {
    fn from(handle: OwnedHandle) -> Self {
        Self {
            raw: RawFd::Event(handle.into_raw_handle() as isize),
            lease: None,
        }
    }
}
macro_rules! socket_traits { ($($kind:ty),*) => { $(
    impl AsFd for $kind { fn as_fd(&self) -> BorrowedFd<'_> { BorrowedFd { raw:RawFd::Socket(self.as_raw_socket().try_into().expect("native SOCKET fits usize")), _owner:PhantomData, lease:None } } }
    impl AsRawFd for $kind { fn as_raw_fd(&self) -> RawFd { self.as_fd().raw } }
)* }; }
socket_traits!(
    std::net::TcpStream,
    std::net::TcpListener,
    std::net::UdpSocket,
    socket2::Socket,
    std::os::windows::io::OwnedSocket
);
