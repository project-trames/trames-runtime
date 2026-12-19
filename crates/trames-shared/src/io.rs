// SPDX-License-Identifier: GPL-3.0-or-later
//! Errors at the resource boundary. Linux-visible syscall policy stays at
//! the original callers. Only a host adapter can read an ambient OS errno.
#[cfg(not(feature = "hosted"))]
pub use guest::{Error, ErrorKind, Result};
#[cfg(feature = "hosted")]
pub use std::io::{
    empty, Cursor, Empty, Error, ErrorKind, IoSlice, IoSliceMut, Read, Result, Seek, SeekFrom,
    Take, Write,
};

#[cfg(not(feature = "hosted"))]
mod stream;
#[cfg(not(feature = "hosted"))]
pub use stream::*;

#[cfg(any(not(feature = "hosted"), test))]
mod guest {
    use alloc::boxed::Box;
    use core::{error, fmt};

    pub type Result<T> = core::result::Result<T, Error>;
    type Cause = dyn error::Error + Send + Sync + 'static;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    #[non_exhaustive]
    pub enum ErrorKind {
        NotFound,
        PermissionDenied,
        ConnectionRefused,
        ConnectionReset,
        HostUnreachable,
        NetworkUnreachable,
        ConnectionAborted,
        NotConnected,
        AddrInUse,
        AddrNotAvailable,
        NetworkDown,
        BrokenPipe,
        AlreadyExists,
        WouldBlock,
        NotADirectory,
        IsADirectory,
        DirectoryNotEmpty,
        ReadOnlyFilesystem,
        FilesystemLoop,
        StaleNetworkFileHandle,
        InvalidInput,
        InvalidData,
        TimedOut,
        WriteZero,
        StorageFull,
        NotSeekable,
        QuotaExceeded,
        FileTooLarge,
        ResourceBusy,
        ExecutableFileBusy,
        Deadlock,
        CrossesDevices,
        TooManyLinks,
        InvalidFilename,
        ArgumentListTooLong,
        Interrupted,
        Unsupported,
        UnexpectedEof,
        OutOfMemory,
        Other,
        InProgress,
        TooManyOpenFiles,
        InputOutputError,
        Uncategorized,
    }

    // Standard Linux errno numbering shared by the two supported guest ABIs.
    // Never interpret a Darwin or Windows native error with this table.
    fn linux_kind(code: i32) -> ErrorKind {
        use ErrorKind::*;
        match code {
            1 | 13 => PermissionDenied,
            2 => NotFound,
            4 => Interrupted,
            5 => InputOutputError,
            7 => ArgumentListTooLong,
            11 => WouldBlock,
            12 => OutOfMemory,
            16 => ResourceBusy,
            17 => AlreadyExists,
            18 => CrossesDevices,
            20 => NotADirectory,
            21 => IsADirectory,
            22 => InvalidInput,
            23 | 24 => TooManyOpenFiles,
            26 => ExecutableFileBusy,
            27 => FileTooLarge,
            28 => StorageFull,
            29 => NotSeekable,
            30 => ReadOnlyFilesystem,
            31 => TooManyLinks,
            32 => BrokenPipe,
            35 => Deadlock,
            36 => InvalidFilename,
            38 | 95 => Unsupported,
            39 => DirectoryNotEmpty,
            40 => FilesystemLoop,
            98 => AddrInUse,
            99 => AddrNotAvailable,
            100 => NetworkDown,
            101 => NetworkUnreachable,
            103 => ConnectionAborted,
            104 => ConnectionReset,
            107 => NotConnected,
            110 => TimedOut,
            111 => ConnectionRefused,
            113 => HostUnreachable,
            115 => InProgress,
            116 => StaleNetworkFileHandle,
            122 => QuotaExceeded,
            _ => Uncategorized,
        }
    }

    #[derive(Debug)]
    enum Repr {
        Os(i32),
        Kind(ErrorKind),
        Custom(ErrorKind, Box<Cause>),
    }
    #[derive(Debug)]
    pub struct Error(Repr);
    impl Error {
        pub fn from_raw_os_error(code: i32) -> Self {
            Self(Repr::Os(code))
        }
        pub fn raw_os_error(&self) -> Option<i32> {
            match self.0 {
                Repr::Os(code) => Some(code),
                _ => None,
            }
        }
        pub fn kind(&self) -> ErrorKind {
            match self.0 {
                Repr::Os(code) => linux_kind(code),
                Repr::Kind(k) | Repr::Custom(k, _) => k,
            }
        }
        pub fn new(kind: ErrorKind, cause: impl Into<Box<Cause>>) -> Self {
            Self(Repr::Custom(kind, cause.into()))
        }
        pub fn other(cause: impl Into<Box<Cause>>) -> Self {
            Self::new(ErrorKind::Other, cause)
        }
        pub fn get_ref(&self) -> Option<&Cause> {
            match &self.0 {
                Repr::Custom(_, inner) => Some(&**inner),
                _ => None,
            }
        }
        pub fn get_mut(&mut self) -> Option<&mut Cause> {
            match &mut self.0 {
                Repr::Custom(_, inner) => Some(&mut **inner),
                _ => None,
            }
        }
        pub fn into_inner(self) -> Option<Box<Cause>> {
            match self.0 {
                Repr::Custom(_, inner) => Some(inner),
                _ => None,
            }
        }
    }
    impl From<ErrorKind> for Error {
        fn from(kind: ErrorKind) -> Self {
            Self(Repr::Kind(kind))
        }
    }
    impl fmt::Display for Error {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match &self.0 {
                Repr::Os(code) => write!(f, "Linux I/O error {code}"),
                Repr::Kind(k) => write!(f, "{k:?}"),
                Repr::Custom(_, inner) => fmt::Display::fmt(inner, f),
            }
        }
    }
    impl error::Error for Error {
        fn source(&self) -> Option<&(dyn error::Error + 'static)> {
            self.get_ref()?.source()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn raw_errors_and_custom_causes_are_disjoint() {
            fn failed_call() -> Result<()> {
                Err(Error::from_raw_os_error(11))
            }
            let raw = failed_call().unwrap_err();
            assert_eq!(raw.raw_os_error(), Some(11));
            assert_eq!(raw.kind(), ErrorKind::WouldBlock);
            assert!(raw.get_ref().is_none());
            let mut typed = Error::other(raw);
            assert_eq!(typed.raw_os_error(), None);
            assert_eq!(
                typed
                    .get_mut()
                    .unwrap()
                    .downcast_mut::<Error>()
                    .unwrap()
                    .raw_os_error(),
                Some(11)
            );
            assert_eq!(
                typed
                    .into_inner()
                    .unwrap()
                    .downcast::<Error>()
                    .unwrap()
                    .kind(),
                ErrorKind::WouldBlock
            );
            let message = Error::new(ErrorKind::InvalidData, "bad record");
            assert_eq!(message.kind(), ErrorKind::InvalidData);
            assert_eq!(Error::from(ErrorKind::WriteZero).raw_os_error(), None);
            assert_eq!(
                Error::from(ErrorKind::UnexpectedEof).kind(),
                ErrorKind::UnexpectedEof
            );
            assert_eq!(
                Error::from_raw_os_error(-1).kind(),
                ErrorKind::Uncategorized
            );
        }
        #[cfg(all(feature = "hosted", target_os = "linux"))]
        #[test]
        fn raw_numbers_match_the_linux_resource_adapter() {
            for n in 0..=4095 {
                let native = std::io::Error::from_raw_os_error(n);
                let local = Error::from_raw_os_error(n);
                assert_eq!(
                    alloc::format!("{:?}", local.kind()),
                    alloc::format!("{:?}", native.kind()),
                    "errno {n}"
                );
            }
        }
    }
}

/// Complete one admitted metadata record and report its actual prefix even
/// when a later write fails. The caller owns the resource admission.
pub fn write_record(writer: &mut (impl Write + ?Sized), bytes: &[u8]) -> (usize, Result<()>) {
    let mut written = 0;
    let result = (|| {
        while written < bytes.len() {
            match writer.write(&bytes[written..]) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(count) if count <= bytes.len() - written => written += count,
                Ok(_) => return Err(ErrorKind::InvalidData.into()),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    })();
    (written, result)
}

#[cfg(test)]
mod tests;
