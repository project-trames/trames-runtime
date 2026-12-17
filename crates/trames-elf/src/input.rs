// SPDX-License-Identifier: GPL-3.0-or-later
//! File-relative ELF input. Keep the original metadata and a single window of
//! segment bytes. A suspended destination write retries from the same window.
use super::*;
use alloc::{borrow::Cow, boxed::Box};
use core::ops::Range;
use trames_execution::elf::Metadata;

/// Read exactly one requested range or retain its progress and return the
/// original MemoryError::Pending. Requests never run concurrently.
pub trait Source: Send {
    /// Offer an inode-backed MAP_PRIVATE source for complete PT_LOAD pages.
    /// Byte-only and streaming inputs keep the resumable copy path.
    fn mapping(
        &self,
        _offset: u64,
    ) -> Result<Option<alloc::sync::Arc<dyn trames_memory::PageBacking>>, ElfError> {
        Ok(None)
    }
    fn read(&mut self, range: Range<usize>) -> Result<Vec<u8>, ElfError>;
}

struct Part {
    start: usize,
    data: Vec<u8>,
}
impl Part {
    fn end(&self) -> usize {
        self.start + self.data.len()
    }
    fn get(&self, range: &Range<usize>) -> Option<&[u8]> {
        if self.start <= range.start && range.end <= self.end() {
            Some(&self.data[range.start - self.start..range.end - self.start])
        } else {
            None
        }
    }
}

struct File {
    length: usize,
    source: Box<dyn Source>,
    metadata: Metadata,
    payload: Option<Part>,
}
impl File {
    fn segment(&mut self, range: Range<usize>, end: usize) -> Result<&[u8], ElfError> {
        if let Some(bytes) = self.metadata.get(range.clone()) {
            return Ok(bytes);
        }
        if self
            .payload
            .as_ref()
            .is_none_or(|p| p.get(&range).is_none())
        {
            // Read ahead within this PT_LOAD only. Never fetch sparse gaps
            // between segments or the unused suffix of the executable.
            let mut stop = end.min(range.start.saturating_add(64 * 1024));
            if let Some(next) = self.metadata.next_start(range.start) {
                stop = stop.min(next);
            }
            let data = self.source.read(range.start..stop)?;
            if data.len() != stop - range.start {
                return Err(ElfError::Interpreter(5));
            }
            self.payload = Some(Part {
                start: range.start,
                data,
            });
        }
        self.payload
            .as_ref()
            .and_then(|p| p.get(&range))
            .ok_or(ElfError::Invalid("segment range"))
    }
}

enum Backing<'a> {
    Bytes(Cow<'a, [u8]>),
    File(File),
}
pub struct Input<'a>(Backing<'a>);

impl<'a> Input<'a> {
    pub fn borrowed(bytes: &'a [u8]) -> Self {
        Self(Backing::Bytes(Cow::Borrowed(bytes)))
    }
    pub fn owned(bytes: Vec<u8>) -> Self {
        Self(Backing::Bytes(Cow::Owned(bytes)))
    }
    pub fn file(length: usize, source: impl Source + 'static) -> Result<Self, ElfError> {
        if length > MAX_ELF_SIZE {
            return Err(ElfError::Invalid("file size"));
        }
        Ok(Self(Backing::File(File {
            length,
            source: Box::new(source),
            metadata: Metadata::default(),
            payload: None,
        })))
    }
    pub(super) fn mapping(
        &self,
        offset: u64,
    ) -> Result<Option<alloc::sync::Arc<dyn trames_memory::PageBacking>>, ElfError> {
        match &self.0 {
            Backing::File(file) => file.source.mapping(offset),
            Backing::Bytes(_) => Ok(None),
        }
    }
    pub(super) fn len(&self) -> usize {
        match &self.0 {
            Backing::Bytes(bytes) => bytes.len(),
            Backing::File(file) => file.length,
        }
    }
    fn get(&self, range: Range<usize>) -> Option<&[u8]> {
        match &self.0 {
            Backing::Bytes(bytes) => bytes.get(range),
            Backing::File(file) => file.metadata.get(range),
        }
    }
    /// Fetch metadata without committing a format verdict. The caller checks
    /// shebangs, credentials and interpreters in the original order. A failed
    /// parse with no missing bytes is reported by the ordinary header parser.
    pub fn prepare<A: GuestAbi>(&mut self) -> Result<(), ElfError> {
        let Backing::File(file) = &mut self.0 else {
            return Ok(());
        };
        file.metadata.prepare::<A, _>(
            file.length,
            |range| file.source.read(range),
            ElfError::Interpreter,
        )
    }
    pub fn prefix(&self) -> &[u8] {
        self.get(0..self.len().min(PAGE_SIZE as usize))
            .unwrap_or_default()
    }
    pub fn interpreter<A: GuestAbi>(&self) -> Result<Option<&[u8]>, ElfError> {
        Ok(self.header::<A>(0x4000_0000)?.interpreter)
    }
    pub(super) fn header<A: GuestAbi>(&self, bias: u64) -> Result<Header<'_, A>, ElfError> {
        Ok(Header::parse_with(self.len(), bias, |r| self.get(r))?)
    }
    pub(super) fn segment(&mut self, range: Range<usize>, end: usize) -> Result<&[u8], ElfError> {
        match &mut self.0 {
            Backing::Bytes(bytes) => bytes.get(range).ok_or(ElfError::Invalid("segment range")),
            Backing::File(file) => file.segment(range, end),
        }
    }
}
