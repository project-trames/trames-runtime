// SPDX-License-Identifier: GPL-3.0-or-later
//! Byte streams for freestanding resource providers. These types never
//! represent a native handle or borrow a guest address across a wait.
use super::{Error, ErrorKind, Result};
use alloc::{boxed::Box, string::String, vec::Vec};
use core::{
    fmt, mem,
    ops::{Deref, DerefMut},
};

#[derive(Debug, Clone, Copy)]
pub struct IoSlice<'a>(&'a [u8]);
#[derive(Debug)]
pub struct IoSliceMut<'a>(&'a mut [u8]);

macro_rules! io_slice {
    ($name:ident, $slice:ty) => {
        impl<'a> $name<'a> {
            pub fn new(bytes: $slice) -> Self {
                Self(bytes)
            }
            pub fn advance_slices(bufs: &mut &mut [Self], mut n: usize) {
                let mut skip = 0;
                for buf in bufs.iter_mut() {
                    if n < buf.len() {
                        if n > 0 {
                            buf.advance(n);
                            n = 0;
                        }
                        break;
                    }
                    n -= buf.len();
                    skip += 1;
                }
                assert_eq!(n, 0, "advanced beyond end of buffers");
                *bufs = &mut mem::take(bufs)[skip..];
            }
        }
        impl Deref for $name<'_> {
            type Target = [u8];
            fn deref(&self) -> &[u8] {
                &*self.0
            }
        }
    };
}
impl IoSlice<'_> {
    pub fn advance(&mut self, n: usize) {
        self.0 = &self.0[n..];
    }
}
impl IoSliceMut<'_> {
    pub fn advance(&mut self, n: usize) {
        self.0 = &mut mem::take(&mut self.0)[n..];
    }
}
io_slice!(IoSlice, &'a [u8]);
io_slice!(IoSliceMut, &'a mut [u8]);
impl DerefMut for IoSliceMut<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.0
    }
}

fn checked(n: usize, len: usize) -> Result<usize> {
    if n <= len {
        Ok(n)
    } else {
        Err(ErrorKind::InvalidData.into())
    }
}

pub trait Read {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize>;

    fn read_vectored(&mut self, bufs: &mut [IoSliceMut<'_>]) -> Result<usize> {
        match bufs.iter_mut().find(|buf| !buf.is_empty()) {
            Some(buf) => self.read(buf),
            None => self.read(&mut []),
        }
    }

    fn read_exact(&mut self, mut buf: &mut [u8]) -> Result<()> {
        while !buf.is_empty() {
            match self.read(buf) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    let n = checked(n, buf.len())?;
                    buf = &mut buf[n..];
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn read_to_end(&mut self, dst: &mut Vec<u8>) -> Result<usize> {
        let start = dst.len();
        loop {
            let old = dst.len();
            // Read into initialized heap storage. Keep the kernel stack small.
            dst.try_reserve(8192).map_err(|_| ErrorKind::OutOfMemory)?;
            dst.resize(old + 8192, 0);
            let result = self.read(&mut dst[old..]).and_then(|n| checked(n, 8192));
            dst.truncate(old + result.as_ref().copied().unwrap_or(0));
            match result {
                Ok(0) => return Ok(old - start),
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    fn read_to_string(&mut self, dst: &mut String) -> Result<usize> {
        let mut bytes = Vec::new();
        let result = self.read_to_end(&mut bytes);
        match core::str::from_utf8(&bytes) {
            Ok(s) => {
                dst.try_reserve(s.len())
                    .map_err(|_| ErrorKind::OutOfMemory)?;
                dst.push_str(s);
                result
            }
            Err(_) => Err(result
                .err()
                .unwrap_or_else(|| ErrorKind::InvalidData.into())),
        }
    }

    fn take(self, limit: u64) -> Take<Self>
    where
        Self: Sized,
    {
        Take { inner: self, limit }
    }
    fn by_ref(&mut self) -> &mut Self
    where
        Self: Sized,
    {
        self
    }
}

#[derive(Debug)]
pub struct Take<R> {
    inner: R,
    limit: u64,
}
impl<R> Take<R> {
    pub fn limit(&self) -> u64 {
        self.limit
    }
    pub fn set_limit(&mut self, limit: u64) {
        self.limit = limit;
    }
    pub fn get_ref(&self) -> &R {
        &self.inner
    }
    pub fn get_mut(&mut self) -> &mut R {
        &mut self.inner
    }
    pub fn into_inner(self) -> R {
        self.inner
    }
}
impl<R: Read> Read for Take<R> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if self.limit == 0 {
            return Ok(0);
        }
        let max = self.limit.min(buf.len() as u64) as usize;
        let n = checked(self.inner.read(&mut buf[..max])?, max)?;
        self.limit -= n as u64;
        Ok(n)
    }
}

pub trait Write {
    fn write(&mut self, buf: &[u8]) -> Result<usize>;
    fn flush(&mut self) -> Result<()>;
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<usize> {
        match bufs.iter().find(|buf| !buf.is_empty()) {
            Some(buf) => self.write(buf),
            None => self.write(&[]),
        }
    }
    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        super::write_record(self, buf).1
    }
    fn write_fmt(&mut self, args: fmt::Arguments<'_>) -> Result<()> {
        struct Adapter<'a, W: ?Sized>(&'a mut W, Option<Error>);
        impl<W: Write + ?Sized> fmt::Write for Adapter<'_, W> {
            fn write_str(&mut self, s: &str) -> fmt::Result {
                self.0.write_all(s.as_bytes()).map_err(|e| {
                    self.1 = Some(e);
                    fmt::Error
                })
            }
        }
        let mut out = Adapter(self, None);
        fmt::write(&mut out, args)
            .map_err(|_| out.1.unwrap_or_else(|| Error::other("formatter failed")))
    }
    fn by_ref(&mut self) -> &mut Self
    where
        Self: Sized,
    {
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekFrom {
    Start(u64),
    End(i64),
    Current(i64),
}
pub trait Seek {
    fn seek(&mut self, pos: SeekFrom) -> Result<u64>;
    fn stream_position(&mut self) -> Result<u64> {
        self.seek(SeekFrom::Current(0))
    }
    fn rewind(&mut self) -> Result<()> {
        self.seek(SeekFrom::Start(0)).map(|_| ())
    }
    fn seek_relative(&mut self, offset: i64) -> Result<()> {
        self.seek(SeekFrom::Current(offset)).map(|_| ())
    }
}

macro_rules! forward {
    ($ty:ty) => {
        impl<T: Read + ?Sized> Read for $ty {
            fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
                (**self).read(buf)
            }
            fn read_vectored(&mut self, bufs: &mut [IoSliceMut<'_>]) -> Result<usize> {
                (**self).read_vectored(bufs)
            }
            fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
                (**self).read_exact(buf)
            }
            fn read_to_end(&mut self, dst: &mut Vec<u8>) -> Result<usize> {
                (**self).read_to_end(dst)
            }
            fn read_to_string(&mut self, dst: &mut String) -> Result<usize> {
                (**self).read_to_string(dst)
            }
        }
        impl<T: Write + ?Sized> Write for $ty {
            fn write(&mut self, buf: &[u8]) -> Result<usize> {
                (**self).write(buf)
            }
            fn flush(&mut self) -> Result<()> {
                (**self).flush()
            }
            fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<usize> {
                (**self).write_vectored(bufs)
            }
            fn write_all(&mut self, buf: &[u8]) -> Result<()> {
                (**self).write_all(buf)
            }
            fn write_fmt(&mut self, args: fmt::Arguments<'_>) -> Result<()> {
                (**self).write_fmt(args)
            }
        }
        impl<T: Seek + ?Sized> Seek for $ty {
            fn seek(&mut self, pos: SeekFrom) -> Result<u64> {
                (**self).seek(pos)
            }
        }
    };
}
forward!(&mut T);
forward!(Box<T>);

#[derive(Clone, Copy, Default, Debug)]
pub struct Empty;
pub const fn empty() -> Empty {
    Empty
}
impl Read for Empty {
    fn read(&mut self, _: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
}
impl Write for Empty {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        Ok(buf.len())
    }
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}
impl Seek for Empty {
    fn seek(&mut self, _: SeekFrom) -> Result<u64> {
        Ok(0)
    }
}

impl Read for &[u8] {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let n = self.len().min(buf.len());
        buf[..n].copy_from_slice(&self[..n]);
        *self = &self[n..];
        Ok(n)
    }
    fn read_vectored(&mut self, bufs: &mut [IoSliceMut<'_>]) -> Result<usize> {
        let start = self.len();
        for buf in bufs {
            if self.is_empty() {
                break;
            }
            self.read(buf)?;
        }
        Ok(start - self.len())
    }
    fn read_to_end(&mut self, dst: &mut Vec<u8>) -> Result<usize> {
        let n = dst.write(self)?;
        *self = &[];
        Ok(n)
    }
}

fn write_vectors(out: &mut impl Write, bufs: &[IoSlice<'_>]) -> Result<usize> {
    let mut total = 0;
    for buf in bufs {
        if buf.is_empty() {
            continue;
        }
        match out.write(buf) {
            Ok(n) => {
                total += n;
                if n < buf.len() {
                    break;
                }
            }
            Err(_) if total != 0 => break,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}
impl Write for &mut [u8] {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        let n = self.len().min(buf.len());
        let (left, rest) = mem::take(self).split_at_mut(n);
        left.copy_from_slice(&buf[..n]);
        *self = rest;
        Ok(n)
    }
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<usize> {
        write_vectors(self, bufs)
    }
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}
impl Write for Vec<u8> {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        self.try_reserve(buf.len())
            .map_err(|_| ErrorKind::OutOfMemory)?;
        self.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<usize> {
        write_vectors(self, bufs)
    }
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}
mod cursor;
pub use cursor::Cursor;
