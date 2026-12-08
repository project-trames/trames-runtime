// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold SDK selection and bounded reuse of an already installed guest library.
use crate::{AT_FDCWD, Error, Vfs};
use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

#[cfg(feature = "guest-amd64")]
pub const BUNDLE_ARCH: &str = "amd64";
#[cfg(not(feature = "guest-amd64"))]
pub const BUNDLE_ARCH: &str = "aarch64";
#[cfg(feature = "guest-amd64")]
pub(crate) const GLIBC_LOADER: &[u8] = b"/lib64/ld-linux-x86-64.so.2";
#[cfg(not(feature = "guest-amd64"))]
pub(crate) const GLIBC_LOADER: &[u8] = b"/lib/ld-linux-aarch64.so.1";

pub(crate) fn exists(vfs: &mut Vfs, path: &[u8]) -> Result<bool, Error> {
    match vfs.stat_at(AT_FDCWD, path) {
        Ok(_) => Ok(true),
        Err(crate::Errno(2)) => Ok(false),
        Err(e) => Err(e.into()),
    }
}
pub(crate) enum Library {
    Bundle(File),
    Installed(io::Cursor<Vec<u8>>),
}
impl Read for Library {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Bundle(file) => file.read(bytes),
            Self::Installed(cursor) => cursor.read(bytes),
        }
    }
}
/// ISA is compile-selected. libc is resolved once at cold startup. The original
/// installer owns ELF validation, atomic replacement and unchanged-file handling.
/// `installed` contains [musl, glibc] paths in the caller's current VFS namespace.
pub(crate) fn prepare(
    bundle: &Path,
    vfs: &mut Vfs,
    name: &str,
    installed: [&[u8]; 2],
    description: &str,
    install: impl FnOnce(&mut Library, &mut Vfs, bool) -> Result<bool, Error>,
) -> Result<bool, Error> {
    prepare_with_limit(
        bundle,
        vfs,
        name,
        installed,
        description,
        4 * 1024 * 1024,
        install,
    )
}

pub(crate) fn prepare_with_limit(
    bundle: &Path,
    vfs: &mut Vfs,
    name: &str,
    installed: [&[u8]; 2],
    description: &str,
    limit: usize,
    install: impl FnOnce(&mut Library, &mut Vfs, bool) -> Result<bool, Error>,
) -> Result<bool, Error> {
    let glibc = match (exists(vfs, GLIBC_LOADER)?, exists(vfs, crate::MUSL_LOADER)?) {
        (true, false) => true,
        (false, true) => false,
        _ => {
            return Err(Error::Invalid(
                "guest SDK requires an unambiguous glibc or musl guest loader",
            ));
        }
    };
    let source = bundle
        .join(BUNDLE_ARCH)
        .join(if glibc { "glibc" } else { "musl" })
        .join(name);
    let mut library = match File::open(&source) {
        Ok(file) => Library::Bundle(file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let fd = vfs
                .open_at(AT_FDCWD, installed[usize::from(glibc)], 0, 0)
                .map_err(|e| {
                    if e.0 == 2 {
                        Error::Io(io::Error::new(
                            io::ErrorKind::NotFound,
                            format!("missing guest {description}; install {}", source.display()),
                        ))
                    } else {
                        e.into()
                    }
                })?;
            let read = (|| -> Result<Vec<u8>, Error> {
                let mut bytes = Vec::new();
                loop {
                    let chunk = vfs.read(fd, 64 * 1024)?;
                    if chunk.is_empty() {
                        return Ok(bytes);
                    }
                    if bytes.len() + chunk.len() > limit {
                        return Err(Error::Invalid("guest SDK exceeds size limit"));
                    }
                    bytes.extend_from_slice(&chunk);
                }
            })();
            let closed = vfs.close(fd);
            let bytes = read?;
            closed?;
            Library::Installed(io::Cursor::new(bytes))
        }
        Err(e) => return Err(e.into()),
    };
    install(&mut library, vfs, glibc)
}
