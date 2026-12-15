// SPDX-License-Identifier: GPL-3.0-or-later
//! File provenance is independent of the permission intervals. In particular,
//! mprotect must not duplicate file pins, import data or allocate on a fault.
use super::*;
use crate::files::Description;
use alloc::{rc::Rc, vec::Vec};
use backing::Frame;
use core::ops::Range;
use pages::{Sharing, Source};

#[derive(Clone)]
enum Data {
    Shmem(Rc<shmem::Object>),
    // Original virtual start and exclusive end of installed pages.
    // Splits retain both bounds independently of the reported pgoff.
    Ring(Rc<shmem::Object>, u64, u64),
    Archive(&'static [u8]),
    // Each slice owns precisely the clean frames it may refault after
    // discard. Fork shares the immutable vector until a mapping is cut.
    Volume(Rc<Vec<Frame>>),
}

#[derive(Clone)]
pub(in crate::memory::address) struct Region {
    pub range: Range<u64>,
    pub open: Option<Rc<Description>>,
    pub sharing: Sharing,
    noexec: bool,
    offset: u64,
    data: Data,
}

impl Region {
    pub fn shared(range: Range<u64>) -> Self {
        Self {
            data: Data::Shmem(shmem::Object::new(range.end - range.start)),
            range,
            offset: 0,
            open: None,
            sharing: Sharing::Writable,
            noexec: false,
        }
    }

    pub fn object(&self) -> Option<&shmem::Object> {
        match &self.data {
            Data::Shmem(object) | Data::Ring(object, ..) => Some(object),
            _ => None,
        }
    }

    pub fn new(
        range: Range<u64>,
        offset: u64,
        source: &Source,
        shared: bool,
        frames: &mut Vec<Frame>,
    ) -> Option<Self> {
        let (data, open) = match source {
            Source::Anonymous => return shared.then(|| Self::shared(range)),
            Source::Ring(file, object) => (
                Data::Ring(object.clone(), range.start, range.start + object.len),
                file,
            ),
            Source::Archive(bytes, file, _) => (Data::Archive(bytes), file),
            Source::Volume(_, file, ..) => (Data::Volume(Rc::new(core::mem::take(frames))), file),
        };
        Some(Self {
            range,
            offset,
            open: Some(open.clone()),
            data,
            sharing: source.sharing(shared),
            noexec: source.noexec(),
        })
    }

    // The two queue mmap offsets refer to one object. SQEs have
    // another object. Keep the ABI offsets intact for procfs and splits.
    pub fn shared_offset(&self, va: u64) -> u64 {
        match &self.data {
            Data::Ring(_, start, _) => va - start,
            _ => self.offset(va),
        }
    }

    pub fn ring(&self) -> bool {
        matches!(self.data, Data::Ring(..))
    }

    pub fn offset(&self, va: u64) -> u64 {
        self.offset + (va - self.range.start)
    }

    fn piece(&self, range: Range<u64>) -> Result<Self, u32> {
        let data = match &self.data {
            Data::Shmem(_) | Data::Ring(..) => self.data.clone(),
            Data::Archive(data) => Data::Archive(data),
            Data::Volume(list) => {
                let from = self.index(range.start);
                let to = self.index(range.end);
                let mut copy = Vec::new();
                copy.try_reserve_exact(to - from).map_err(|_| 12u32)?;
                copy.extend_from_slice(&list[from..to]);
                Data::Volume(Rc::new(copy))
            }
        };
        Ok(Self {
            offset: self.offset(range.start),
            range,
            data,
            ..self.clone()
        })
    }

    fn index(&self, va: u64) -> usize {
        ((va - self.range.start) / PAGE_SIZE) as usize
    }

    pub fn frame(&self, va: u64) -> Option<&Frame> {
        match &self.data {
            Data::Archive(_) | Data::Shmem(_) | Data::Ring(..) => None,
            Data::Volume(list) => Some(&list[self.index(va)]),
        }
    }

    pub fn archive_page(&self, va: u64) -> &'static [u8] {
        let Data::Archive(bytes) = self.data else {
            unreachable!()
        };
        let data = bytes.get(self.offset(va) as usize..).unwrap_or_default();
        &data[..data.len().min(PAGE_SIZE as usize)]
    }

    pub fn beyond(&self, va: u64) -> bool {
        match &self.data {
            Data::Shmem(_) => false,
            Data::Ring(_, _, end) => va >= *end,
            Data::Archive(bytes) => self.offset(va) >= bytes.len() as u64,
            Data::Volume(list) => list[self.index(va)].beyond(),
        }
    }

    pub fn writable(&self) -> bool {
        self.sharing == Sharing::Writable
    }

    pub fn allows(&self, p: Permissions) -> bool {
        !(p.write && self.sharing == Sharing::ReadOnly || p.execute && self.noexec)
    }
}

// None is the empty, zero-initialized supervisor state. No allocation on
// fork or anonymous edits outside file mappings.
#[derive(Clone, Default)]
pub(in crate::memory::address) struct Files(Option<Rc<Vec<Region>>>);

pub(in crate::memory::address) struct Change {
    cut: Range<usize>,
    pieces: [Option<Region>; 3],
}

impl Files {
    pub fn all(&self) -> &[Region] {
        self.0.as_deref().map_or(&[], Vec::as_slice)
    }

    pub fn after(&self, va: u64) -> &[Region] {
        let list = self.all();
        &list[list.partition_point(|file| file.range.end <= va)..]
    }

    pub fn get(&self, va: u64) -> Option<&Region> {
        self.after(va).first().filter(|r| r.range.start <= va)
    }

    pub fn overlaps(&self, range: Range<u64>) -> &[Region] {
        let rest = self.after(range.start);
        &rest[..rest.partition_point(|file| file.range.start < range.end)]
    }

    // Linux inserts these pages once. DONTNEED removes them only in
    // this mm. At most two boundary pieces survive an interval cut.
    pub fn discard_rings(&mut self, range: Range<u64>) -> Result<(), u32> {
        if !self.overlaps(range.clone()).iter().any(Region::ring) {
            return Ok(());
        }
        let mut next = Vec::new();
        next.try_reserve_exact(self.all().len() + 2)
            .map_err(|_| 12u32)?;
        for r in self.all() {
            let start = range.start.max(r.range.start);
            let stop = range.end.min(r.range.end);
            if start >= stop || !r.ring() || r.beyond(start) {
                next.push(r.clone());
                continue;
            }
            if start > r.range.start {
                next.push(r.piece(r.range.start..start)?);
            }
            let mut hole = r.piece(start..stop)?;
            if let Data::Ring(_, _, end) = &mut hole.data {
                *end = start;
            }
            next.push(hole);
            if stop < r.range.end {
                next.push(r.piece(stop..r.range.end)?);
            }
        }
        self.0 = Some(Rc::new(next));
        Ok(())
    }

    // Stage all allocations before changing permissions or retiring a
    // translation. An exhausted interval table must leave both views intact.
    pub fn prepare(
        &mut self,
        range: Range<u64>,
        next: Option<Region>,
    ) -> Result<Option<Change>, u32> {
        let list = self.all();
        let first = list.partition_point(|f| f.range.end <= range.start);
        let last = list.partition_point(|f| f.range.start < range.end);
        if first == last && next.is_none() {
            return Ok(None);
        }
        let cut = &list[first..last];
        let left = cut
            .first()
            .filter(|f| f.range.start < range.start)
            .map(|f| f.piece(f.range.start..range.start))
            .transpose()?;
        let right = cut
            .last()
            .filter(|f| f.range.end > range.end)
            .map(|f| f.piece(range.end..f.range.end))
            .transpose()?;
        let pieces = [left, next, right];
        let grow = pieces.iter().flatten().count().saturating_sub(cut.len());
        if let Some(owned) = self.0.as_mut().and_then(Rc::get_mut) {
            owned.try_reserve(grow).map_err(|_| 12u32)?;
        } else {
            let mut owned = Vec::new();
            owned
                .try_reserve(self.all().len() + grow)
                .map_err(|_| 12u32)?;
            owned.extend_from_slice(self.all());
            self.0 = Some(Rc::new(owned));
        }
        Ok(Some(Change {
            cut: first..last,
            pieces,
        }))
    }

    pub fn apply(&mut self, change: Option<Change>) {
        let Some(Change { cut, pieces }) = change else {
            return;
        };
        let list = Rc::get_mut(self.0.as_mut().unwrap()).unwrap();
        // Flatten does not report an exact size. Avoid splice's temporary
        // allocation by using the known upper bound of three pieces.
        let first = cut.start;
        list.drain(cut);
        for part in pieces.into_iter().rev().flatten() {
            list.insert(first, part);
        }
        if list.is_empty() {
            self.0 = None;
        }
    }
}
