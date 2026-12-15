// SPDX-License-Identifier: GPL-3.0-or-later
//! Direct descriptors use zero-based slots. Only the SQE file_index field
//! encodes explicit destinations as index + 1. An update offset never does.
use super::{
    resources::{Failure, Import, Slot, Table, Tag},
    Errno, Queue, Result, UringSqe,
};
use alloc::{sync::Arc, vec::Vec};
use core::ops::Range;
pub const ALLOC: u32 = u32::MAX;
impl UringSqe {
    pub fn defer_fixed(&self, defer: bool) -> bool {
        defer && self.flags() & 1 != 0 && self.opcode() != 14 && self.takes_file()
    }
    pub fn descriptor_op(&self) -> bool {
        matches!(self.opcode(), 19 | 20 | 45 | 54 | 62)
    }
    pub fn changes_files(&self) -> bool {
        self.opcode() == 20
            || (self.file_index() != 0 && matches!(self.opcode(), 13 | 18 | 19 | 28 | 45 | 62))
    }
    pub fn file_index(&self) -> u32 {
        self.u32(44)
    }
    pub(super) fn validate_direct(&self) -> Result<()> {
        let fixed = self.flags() & 1 != 0;
        let dest = self.file_index();
        let invalid = match self.opcode() {
            13 if dest != 0 => {
                self.op_flags() & 0x80000 != 0 || (self.multishot() && dest != ALLOC)
            }
            18 | 28 if fixed => return Err(Errno(9)),
            19 | 54 => {
                if self.offset() != 0
                    || self.address() != 0
                    || self.length() != 0
                    || (self.opcode() == 19 && self.op_flags() != 0)
                {
                    return Err(Errno(22));
                }
                if fixed != (self.opcode() == 54) {
                    return Err(Errno(9));
                }
                (dest != 0 && self.fd() != 0) || self.op_flags() & !1 != 0
            }
            20 => fixed || self.length() == 0 || self.op_flags() != 0,
            45 => {
                self.address() != 0
                    || self.offset() > u32::MAX as u64
                    || self.op_flags() & !(0x80000 | 0x800) != 0
                    || dest != 0 && (self.offset() as u32 | self.op_flags()) & 0x80000 != 0
            }
            62 => {
                self.fd() != 0
                    || self.offset() != 0
                    || (dest != 0 && self.op_flags() & 0x80000 != 0)
            }
            _ => false,
        };
        if invalid {
            Err(Errno(22))
        } else {
            Ok(())
        }
    }
}
pub(super) struct Allocation {
    range: Range<u32>,
    hint: u32,
}
impl Allocation {
    pub(super) fn new(size: u32) -> Self {
        Self {
            range: 0..size,
            hint: 0,
        }
    }
    pub(super) fn changed(&mut self, index: u32, present: bool) {
        self.hint = index + u32::from(present);
    }
}
/// Decode FILE_ALLOC_RANGE after the ABI copy. The empty range is valid even
/// before the first file registration. Re-registration resets the allocator.
pub fn set_range<T>(table: &mut Option<Table<T>>, bytes: [u8; 16]) -> Result<u64> {
    let start = u32::from_le_bytes(bytes[..4].try_into().unwrap());
    let len = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let end = start.checked_add(len).ok_or(Errno(75))?;
    if bytes[8..] != [0; 8] || end > table.as_ref().map_or(0, |t| t.size) {
        return Err(Errno(22));
    }
    if let Some(t) = table {
        t.allocation = Allocation {
            range: start..end,
            hint: start,
        };
    }
    Ok(0)
}
pub fn update_bounds<T>(table: &Option<Table<T>>, offset: u32, count: u32) -> Result<()> {
    if offset == ALLOC {
        return table.as_ref().map(|_| ()).ok_or(Errno(6));
    }
    let end = offset.checked_add(count).ok_or(Errno(75))?;
    if end > table.as_ref().ok_or(Errno(6))?.size {
        return Err(Errno(22));
    }
    Ok(())
}
/// Copyout may park after installation. Match this exact installation on
/// rollback, even when another writer installed the very same OFD again.
#[derive(Default)]
pub struct Delivery(Arc<()>);
impl<T> Table<T> {
    fn vacant(&self, range: Range<u32>) -> Option<u32> {
        let mut candidate = range.start;
        for (&key, _) in self.slots.range(range.clone()) {
            if key != candidate {
                break;
            }
            candidate += 1;
        }
        (candidate < range.end).then_some(candidate)
    }
    fn allocate(&mut self) -> Result<u32> {
        let range = self.allocation.range.clone();
        let hint = if range.contains(&self.allocation.hint) {
            self.allocation.hint
        } else {
            range.start
        };
        self.vacant(hint..range.end)
            .or_else(|| self.vacant(range.start..hint))
            .ok_or_else(|| {
                self.allocation.hint = range.start;
                Errno(23)
            })
    }
    fn detach(&mut self, index: u32, queue: &mut Queue) -> Option<T> {
        let mut slot = self.slots.remove(&index)?;
        self.allocation.changed(index, false);
        slot.tag.release(queue);
        Some(slot.value)
    }
    pub fn rollback(&mut self, index: u32, delivery: &Delivery, queue: &mut Queue) -> Option<T> {
        if Arc::ptr_eq(self.slots.get(&index)?.delivery.as_ref()?, &delivery.0) {
            self.detach(index, queue)
        } else {
            None
        }
    }
}
/// The caller holds the ring lock. Move discarded descriptions to retired so
/// endpoint close and graph callbacks happen after both table and CQ unlock.
pub struct Files<'a, T> {
    pub table: &'a mut Option<Table<T>>,
    pub queue: &'a mut Queue,
    pub retired: &'a mut Vec<T>,
}
impl<T> Files<'_, T> {
    pub fn install(&mut self, dest: u32, value: T, delivery: Option<&Delivery>) -> Result<u32> {
        let index = if dest == ALLOC {
            self.table
                .as_mut()
                .ok_or(Errno(23))
                .and_then(Table::allocate)
        } else {
            self.table
                .as_ref()
                .ok_or(Errno(6))
                .and_then(|t| dest.checked_sub(1).filter(|i| *i < t.size).ok_or(Errno(22)))
        };
        let index = match index {
            Ok(i) => i,
            Err(e) => {
                self.retired.push(value);
                return Err(e);
            }
        };
        let table = self.table.as_mut().unwrap();
        let old = table.slots.insert(
            index,
            Slot {
                value,
                tag: Tag::default(),
                delivery: delivery.map(|d| d.0.clone()),
            },
        );
        if let Some(mut old) = old {
            old.tag.release(self.queue);
            self.retired.push(old.value);
        } else {
            table.allocation.changed(index, true);
        }
        Ok(index)
    }
    pub fn create(&mut self, dest: u32, file: T) -> Result<i32> {
        let index = self.install(dest, file, None)?;
        Ok(if dest == ALLOC { index as i32 } else { 0 })
    }
    pub fn close(&mut self, index: u32) -> Result<()> {
        let table = self.table.as_mut().ok_or(Errno(6))?;
        if index >= table.size {
            return Err(Errno(22));
        }
        let old = table.detach(index, self.queue).ok_or(Errno(9))?;
        self.retired.push(old);
        Ok(())
    }
    /// FILES_UPDATE detaches the old entry even when importing its replacement
    /// fails. A skipped descriptor (-2) never reaches this operation.
    pub fn update(&mut self, index: u32, file: Result<Option<T>>) -> Result<()> {
        if let Err(e) = self.close(index) {
            if e != Errno(9) {
                if let Ok(Some(file)) = file {
                    self.retired.push(file);
                }
                return Err(e);
            }
        }
        if let Some(file) = file? {
            self.install(index + 1, file, None)?;
        }
        Ok(())
    }
}

/// Only transact may borrow ring state. In particular, importing a descriptor
/// and faulting in either half of a split user word must run outside it.
pub trait Access {
    type File;
    fn transact<R>(&mut self, f: impl FnOnce(&mut Files<'_, Self::File>) -> Result<R>)
        -> Result<R>;
    fn file(&mut self, fd: u32) -> Result<Self::File>;
    fn pipe(&mut self, flags: u32) -> Result<[Self::File; 2]>;
    fn read(&mut self, at: u64, bytes: &mut [u8]) -> Import<()>;
    fn write(&mut self, at: u64, bytes: &[u8]) -> Import<()>;
}

// A single automatic update returns one index, PIPE returns two. Neither
// operation owns the destination slot after the last byte is delivered.
#[derive(Default)]
struct Publication {
    token: Delivery,
    slots: [u32; 2],
    count: usize,
    copied: usize,
}
impl Publication {
    fn rollback<T>(&self, files: &mut Files<'_, T>) {
        if let Some(table) = files.table {
            for &index in &self.slots[..self.count] {
                files
                    .retired
                    .extend(table.rollback(index, &self.token, files.queue));
            }
        }
    }
    fn copy(&mut self, access: &mut impl Access, base: u64) -> Import<()> {
        let mut bytes = [0; 8];
        for (dst, index) in bytes.chunks_exact_mut(4).zip(self.slots) {
            dst.copy_from_slice(&index.to_le_bytes());
        }
        while self.copied < self.count * 4 {
            let at = base.checked_add(self.copied as u64).ok_or(Errno(14))?;
            let end = (self.copied + 4096 - (at as usize & 4095)).min(self.count * 4);
            access.write(at, &bytes[self.copied..end])?;
            self.copied = end;
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct Operation {
    done: u32,
    input: crate::iovec::Input<4>,
    pending: Option<Publication>,
}
impl Operation {
    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }
    pub fn rollback<T>(&mut self, files: &mut Files<'_, T>) {
        if let Some(output) = self.pending.take() {
            output.rollback(files)
        }
    }
    fn publish<A: Access, const N: usize>(
        &mut self,
        access: &mut A,
        dest: u32,
        values: [A::File; N],
    ) -> Result<()> {
        let mut output = Publication::default();
        let mut values = values.into_iter();
        access.transact(|files| {
            for file in values.by_ref() {
                let encoded = if dest == ALLOC {
                    ALLOC
                } else {
                    dest + output.count as u32
                };
                match files.install(encoded, file, Some(&output.token)) {
                    Ok(index) => {
                        output.slots[output.count] = index;
                        output.count += 1;
                    }
                    Err(e) => {
                        output.rollback(files);
                        return Err(e);
                    }
                }
            }
            Ok(())
        })?;
        self.pending = Some(output);
        Ok(())
    }
    fn progress(&mut self, access: &mut impl Access, s: &UringSqe) -> Import<i32> {
        if s.opcode() == 62 {
            if self.pending.is_none() {
                let pair = access.pipe(s.op_flags())?;
                self.publish(access, s.file_index(), pair)?;
            }
            self.pending.as_mut().unwrap().copy(access, s.address())?;
            self.pending = None;
            return Ok(0);
        }
        let offset = s.offset() as u32;
        if self.done == 0 && self.pending.is_none() {
            access.transact(|files| update_bounds(files.table, offset, s.length()))?;
        }
        while self.done < s.length() {
            let at = s
                .address()
                .checked_add(4 * u64::from(self.done))
                .ok_or(Errno(14))?;
            if self.pending.is_none() {
                let fd = u32::from_le_bytes(self.input.read(at, |p, b| access.read(p, b))?);
                self.input = Default::default();
                if offset == ALLOC {
                    let file = access.file(fd)?;
                    self.publish(access, ALLOC, [file])?;
                } else if fd != u32::MAX - 1 {
                    let file = (fd != u32::MAX).then(|| access.file(fd)).transpose();
                    access.transact(|files| files.update(offset + self.done, file))?;
                }
            }
            if let Some(output) = &mut self.pending {
                output.copy(access, at)?;
                self.pending = None;
            }
            self.done += 1;
        }
        Ok(self.done as i32)
    }
    /// Retry keeps the exact output and input cursors. A terminal fault
    /// undoes only the undelivered indices and preserves the completed prefix.
    pub fn drive(
        &mut self,
        access: &mut impl Access,
        s: &UringSqe,
        fault: Option<Errno>,
    ) -> Import<i32> {
        let result = match fault {
            Some(e) => Err(Failure::Error(e)),
            None => self.progress(access, s),
        };
        if let Err(Failure::Error(_)) = result {
            if self.pending() {
                access.transact(|files| {
                    self.rollback(files);
                    Ok(())
                })?;
            }
            if self.done != 0 {
                return Ok(self.done as i32);
            }
        }
        result
    }
}
