// SPDX-License-Identifier: GPL-3.0-or-later
//! Direct descriptors use zero-based slots. Only the SQE file_index field
//! encodes explicit destinations as index + 1. An update offset never does.
use super::{
    resources::{Slot, Table, Tag},
    Errno, Queue, Result, UringSqe,
};
use alloc::{sync::Arc, vec::Vec};
use core::ops::Range;
pub const ALLOC: u32 = u32::MAX;
impl UringSqe {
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
            45 if dest != 0 => (self.offset() as u32 | self.op_flags()) & 0x80000 != 0,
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
