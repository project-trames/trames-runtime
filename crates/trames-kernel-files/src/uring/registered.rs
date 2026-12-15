// SPDX-License-Identifier: GPL-3.0-or-later
//! Task-local registered ring files and atomic fixed-buffer table cloning.
//! Task and ring custody are supplied by the embedding.
use super::resources::{Slot, Table, Tag};
use super::{Errno, Queue, Result};
use alloc::{collections::BTreeMap, vec::Vec};

pub const USE_REGISTERED: u32 = 1 << 31;
pub const ENTER_REGISTERED: u32 = 1 << 4;
pub const MAX_BUFFERS: u32 = 1 << 14;
const RING_FILES: u32 = 16;
const SRC_REGISTERED: u32 = 1;
const DST_REPLACE: u32 = 2;
pub const fn operation(raw: u64) -> u32 {
    raw as u32 & !USE_REGISTERED
}

/// Validate the register selector before selecting an FD or a task index.
/// Blind operations (fd == -1) do not address a ring.
pub fn registered_target(fd: u32, raw: u64) -> Result<bool> {
    if operation(raw) >= 38 || fd == u32::MAX {
        return Err(Errno(22));
    }
    Ok(raw as u32 & USE_REGISTERED != 0)
}

pub fn indexed(args: [u64; 6], register: bool) -> Result<bool> {
    if register {
        registered_target(args[0] as u32, args[1])
    } else {
        Ok(args[3] as u32 & ENTER_REGISTERED != 0)
    }
}

/// Task contexts are independent of the fd table. A parked operation keeps
/// the original handle even if exec or exit detaches that task's context.
#[derive(Default)]
pub struct TaskFiles<K, S>(BTreeMap<K, S>);
impl<K: Ord, S: Default + Clone> TaskFiles<K, S> {
    pub fn slots(&mut self, key: K, create: bool) -> Option<S> {
        if create {
            Some(self.0.entry(key).or_default().clone())
        } else {
            self.0.get(&key).cloned()
        }
    }
    pub fn forget(&mut self, key: K) -> Option<S> {
        self.0.remove(&key)
    }
}

/// io_uring_task::registered_rings, distinct from the shared files_struct.
/// Even the same OFD can independently occupy multiple entries.
pub struct RingFiles<T>([Option<T>; RING_FILES as usize]);
impl<T> Default for RingFiles<T> {
    fn default() -> Self {
        Self(core::array::from_fn(|_| None))
    }
}
impl<T> RingFiles<T> {
    pub fn lookup(&self, index: u32) -> Result<&T> {
        self.0
            .get(index as usize)
            .ok_or(Errno(22))?
            .as_ref()
            .ok_or(Errno(9))
    }
    pub fn vacancy(&self, index: u32) -> Result<u32> {
        if index == u32::MAX {
            return self
                .0
                .iter()
                .position(Option::is_none)
                .map(|i| i as u32)
                .ok_or(Errno(16));
        }
        if self.0.get(index as usize).ok_or(Errno(22))?.is_some() {
            return Err(Errno(16));
        }
        Ok(index)
    }
    pub fn install(&mut self, index: u32, file: T) {
        let slot = &mut self.0[index as usize];
        debug_assert!(slot.is_none());
        *slot = Some(file);
    }
    pub fn remove(&mut self, index: u32) -> Option<T> {
        self.0[index as usize].take()
    }
}
pub struct Update {
    pub index: u32,
    pub fd: u32,
}
impl Update {
    pub fn count(n: u32) -> Result<u32> {
        if (1..=RING_FILES).contains(&n) {
            Ok(n)
        } else {
            Err(Errno(22))
        }
    }
    pub fn decode(b: &[u8; 16], remove: bool) -> Result<Self> {
        let index = word(b, 0);
        if word(b, 4) != 0
            || (index >= RING_FILES && (remove || index != u32::MAX))
            || (remove && b[8..].iter().any(|&v| v != 0))
        {
            return Err(Errno(22));
        }
        Ok(Self {
            index,
            fd: word(b, 8),
        })
    }
}
fn word(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

pub struct CloneBuffers {
    pub source: u32,
    pub registered: bool,
    replace: bool,
    src: u32,
    dst: u32,
    count: u32,
}
pub struct Transfer<T> {
    start: u32,
    end: u32,
    slots: Vec<(u32, T)>,
    retired: Vec<T>,
}
impl CloneBuffers {
    /// The early busy check precedes padding validation and source lookup.
    pub fn decode(b: &[u8; 32], occupied: bool) -> Result<Self> {
        let flags = word(b, 4);
        if flags & !(SRC_REGISTERED | DST_REPLACE) != 0 {
            return Err(Errno(22));
        }
        let replace = flags & DST_REPLACE != 0;
        if occupied && !replace {
            return Err(Errno(16));
        }
        if b[20..].iter().any(|&v| v != 0) {
            return Err(Errno(22));
        }
        Ok(Self {
            source: word(b, 0),
            registered: flags & SRC_REGISTERED != 0,
            replace,
            src: word(b, 8),
            dst: word(b, 12),
            count: word(b, 16),
        })
    }
    /// The caller holds both rings, or just the destination for a self
    /// clone. Capture all references before publishing an overlapping range.
    pub fn apply<T: Clone>(
        &self,
        src: Option<&Option<Table<T>>>,
        dst: &mut Option<Table<T>>,
        queue: &mut Queue,
        same_account: bool,
    ) -> Result<(Vec<T>, bool)> {
        let transfer = self.prepare(src.unwrap_or(dst), dst, same_account)?;
        let before = queue.overflow.len();
        let retired = transfer.publish(dst, queue);
        Ok((retired, queue.overflow.len() != before))
    }

    /// Both rings are now held in stable order, or once for self-clone.
    /// Freeze the input before touching the destination, including holes and
    /// overlapping ranges. Only the pinned byte owner is shared, never tags.
    pub fn prepare<T: Clone>(
        &self,
        src: &Option<Table<T>>,
        dst: &Option<Table<T>>,
        same_account: bool,
    ) -> Result<Transfer<T>> {
        if !same_account || (self.count == 0 && (self.src != 0 || self.dst != 0)) {
            return Err(Errno(22));
        }
        if dst.is_some() && !self.replace {
            return Err(Errno(16));
        }
        let src = src.as_ref().ok_or(Errno(6))?;
        let count = if self.count == 0 {
            src.size
        } else {
            self.count
        };
        if count > src.size || count > MAX_BUFFERS {
            return Err(Errno(22));
        }
        let src_end = self
            .src
            .checked_add(count)
            .filter(|&end| end <= src.size)
            .ok_or(Errno(75))?;
        let end = self.dst.checked_add(count).ok_or(Errno(75))?;
        if end > MAX_BUFFERS {
            return Err(Errno(22));
        }
        let mut slots = Vec::new();
        let mut retired = Vec::new();
        slots
            .try_reserve_exact(src.slots.range(self.src..src_end).count())
            .map_err(|_| Errno(12))?;
        if let Some(old) = dst {
            retired
                .try_reserve_exact(old.slots.range(self.dst..end).count())
                .map_err(|_| Errno(12))?;
        }
        for (&i, slot) in src.slots.range(self.src..src_end) {
            slots.push((self.dst + (i - self.src), slot.value.clone()));
        }
        Ok(Transfer {
            start: self.dst,
            end,
            slots,
            retired,
        })
    }
}
impl<T> Transfer<T> {
    /// Return displaced pins for final release outside both ring locks.
    #[must_use]
    pub fn publish(mut self, dst: &mut Option<Table<T>>, queue: &mut Queue) -> Vec<T> {
        let table = dst.get_or_insert_with(|| Table {
            size: self.end,
            allocation: super::direct::Allocation::new(self.end),
            slots: BTreeMap::new(),
        });
        table.size = table.size.max(self.end);
        while let Some((&index, _)) = table.slots.range(self.start..self.end).next_back() {
            let mut slot = table.slots.remove(&index).unwrap();
            slot.tag.release(queue);
            self.retired.push(slot.value);
        }
        for (index, value) in self.slots {
            table.slots.insert(
                index,
                Slot {
                    delivery: None,
                    value,
                    tag: Tag::default(),
                },
            );
        }
        self.retired
    }
}
