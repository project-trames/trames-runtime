// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct Cursor<T> {
    inner: T,
    pos: u64,
}
impl<T> Cursor<T> {
    pub const fn new(inner: T) -> Self {
        Self { inner, pos: 0 }
    }
    pub const fn position(&self) -> u64 {
        self.pos
    }
    pub fn set_position(&mut self, pos: u64) {
        self.pos = pos;
    }
    pub fn get_ref(&self) -> &T {
        &self.inner
    }
    pub fn get_mut(&mut self) -> &mut T {
        &mut self.inner
    }
    pub fn into_inner(self) -> T {
        self.inner
    }
}
impl<T: AsRef<[u8]>> Cursor<T> {
    fn remaining(&self) -> &[u8] {
        let bytes = self.inner.as_ref();
        &bytes[self.pos.min(bytes.len() as u64) as usize..]
    }
}
impl<T: AsRef<[u8]>> Seek for Cursor<T> {
    fn seek(&mut self, pos: SeekFrom) -> Result<u64> {
        let next = match pos {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => (self.inner.as_ref().len() as u64).checked_add_signed(n),
            SeekFrom::Current(n) => self.pos.checked_add_signed(n),
        };
        self.pos = next.ok_or(ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}
impl<T: AsRef<[u8]>> Read for Cursor<T> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let n = self.remaining().read(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
    fn read_vectored(&mut self, bufs: &mut [IoSliceMut<'_>]) -> Result<usize> {
        let n = self.remaining().read_vectored(bufs)?;
        self.pos += n as u64;
        Ok(n)
    }
    fn read_to_end(&mut self, out: &mut Vec<u8>) -> Result<usize> {
        let n = self.remaining().read_to_end(out)?;
        self.pos += n as u64;
        Ok(n)
    }
}
trait Destination {
    fn write_at(&mut self, pos: u64, bytes: &[u8]) -> Result<usize>;
}
impl Destination for Vec<u8> {
    fn write_at(&mut self, pos: u64, bytes: &[u8]) -> Result<usize> {
        let start = usize::try_from(pos).map_err(|_| ErrorKind::InvalidInput)?;
        let end = start
            .checked_add(bytes.len())
            .ok_or(ErrorKind::InvalidInput)?;
        if end > self.len() {
            self.try_reserve(end - self.len())
                .map_err(|_| ErrorKind::OutOfMemory)?;
            if start > self.len() {
                self.resize(start, 0);
            }
        }
        let overlap = bytes.len().min(self.len() - start);
        self[start..start + overlap].copy_from_slice(&bytes[..overlap]);
        self.extend_from_slice(&bytes[overlap..]);
        Ok(bytes.len())
    }
}
impl Destination for &mut Vec<u8> {
    fn write_at(&mut self, pos: u64, bytes: &[u8]) -> Result<usize> {
        (**self).write_at(pos, bytes)
    }
}
fn fixed(dst: &mut [u8], pos: u64, bytes: &[u8]) -> Result<usize> {
    let start = pos.min(dst.len() as u64) as usize;
    (&mut dst[start..]).write(bytes)
}
impl Destination for &mut [u8] {
    fn write_at(&mut self, pos: u64, bytes: &[u8]) -> Result<usize> {
        fixed(self, pos, bytes)
    }
}
impl<const N: usize> Destination for [u8; N] {
    fn write_at(&mut self, pos: u64, bytes: &[u8]) -> Result<usize> {
        fixed(self, pos, bytes)
    }
}
impl Destination for Box<[u8]> {
    fn write_at(&mut self, pos: u64, bytes: &[u8]) -> Result<usize> {
        fixed(self, pos, bytes)
    }
}
impl<T: Destination> Write for Cursor<T> {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        let n = self.inner.write_at(self.pos, buf)?;
        self.pos += n as u64;
        Ok(n)
    }
    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<usize> {
        write_vectors(self, bufs)
    }
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}
