// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux size-negotiated user structures. Read the size first, preserve
//! the original prefix, then verify an unknown extension in bounded pieces.
//! Offsets, minimum and capacity are properties of the ABI, never user data.
pub struct Extensible<const N: usize> {
    bytes: [u8; N],
    tail: [u8; 64],
    size: usize,
    offset: usize,
}
impl<const N: usize> Default for Extensible<N> {
    fn default() -> Self {
        Self {
            bytes: [0; N],
            tail: [0; 64],
            size: 0,
            offset: 0,
        }
    }
}
impl<const N: usize> Extensible<N> {
    /// The caller owns the page cursor for each read. Resume with the same
    /// address and cursor only on a temporary fault. None requests E2BIG.
    pub fn read<E>(
        &mut self,
        address: u64,
        size_offset: usize,
        minimum: usize,
        mut read: impl FnMut(u64, &mut [u8]) -> Result<(), E>,
        fault: impl Fn() -> E,
    ) -> Result<Option<&[u8; N]>, E> {
        if self.size == 0 {
            let at = address.checked_add(size_offset as u64).ok_or_else(&fault)?;
            let field = &mut self.bytes[size_offset..size_offset + 4];
            read(at, field)?;
            let supplied = u32::from_le_bytes(field[..].try_into().unwrap()) as usize;
            self.size = if supplied == 0 { minimum } else { supplied };
        }
        if !(minimum..=4096).contains(&self.size) {
            return Ok(None);
        }
        if self.offset == 0 {
            read(address, &mut self.bytes[..self.size.min(N)])?;
            self.offset = N;
        }
        while self.offset < self.size {
            let n = (self.size - self.offset).min(self.tail.len());
            let at = address.checked_add(self.offset as u64).ok_or_else(&fault)?;
            read(at, &mut self.tail[..n])?;
            if self.tail[..n].iter().any(|byte| *byte != 0) {
                return Ok(None);
            }
            self.offset += n;
        }
        Ok(Some(&self.bytes))
    }
}
