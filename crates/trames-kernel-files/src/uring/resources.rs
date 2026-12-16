// SPDX-License-Identifier: GPL-3.0-or-later
//! Fixed resources. The embedding supplies user copies, original open file
//! descriptions and physical pins. Only the ring's own lock protects its tables.
use super::*;
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Only ring creation consults the uid index. A surviving pin keeps its
/// original account alive even after the last ring for that user closes.
#[derive(Clone, Default)]
pub struct Users(BTreeMap<u32, alloc::sync::Weak<Account>>);
impl Users {
    pub fn find(&self, uid: u32) -> Option<Arc<Account>> {
        self.0.get(&uid).and_then(alloc::sync::Weak::upgrade)
    }
    pub fn get(&mut self, uid: u32) -> Arc<Account> {
        if let Some(account) = self.find(uid) {
            return account;
        }
        self.0.retain(|_, user| user.strong_count() != 0);
        let account = Arc::new(Account::default());
        self.0.insert(uid, Arc::downgrade(&account));
        account
    }
}

/// Charge full pages against a user shared by all its rings. A pin and its
/// charge survive slot replacement for as long as an accepted operation needs it.
#[derive(Default)]
pub struct Account(AtomicU64);
pub struct Charge {
    account: Arc<Account>,
    pages: u64,
}
impl Account {
    pub fn compatible(left: (u64, &Option<Arc<Self>>), right: (u64, &Option<Arc<Self>>)) -> bool {
        left.0 == right.0
            && match (left.1, right.1) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
    }

    pub fn charge(self: &Arc<Self>, base: u64, len: u64, limit: u64) -> Result<Charge> {
        let pages = (base & 4095)
            .checked_add(len)
            .ok_or(Errno(75))?
            .div_ceil(4096);
        self.0
            .try_update(Relaxed, Relaxed, |n| {
                n.checked_add(pages).filter(|&x| x <= limit / 4096)
            })
            .map_err(|_| Errno(12))?;
        Ok(Charge {
            account: self.clone(),
            pages,
        })
    }
}
impl Drop for Charge {
    fn drop(&mut self) {
        self.account.0.fetch_sub(self.pages, Relaxed);
    }
}

/// No ring pointer or lock in Drop. A tag has exactly one reference from its
/// installed slot and one per accepted SQE, independent of OFD alias counts.
#[derive(Clone, Default)]
pub struct Tag(Option<Arc<u64>>);
impl Tag {
    fn new(value: u64) -> Self {
        Self((value != 0).then(|| Arc::new(value)))
    }
    pub fn release(&mut self, queue: &mut Queue) {
        if let Some(tag) = self.0.take().and_then(Arc::into_inner) {
            queue.overflow.push_back((tag, 0, 0));
        }
    }
}

pub(super) struct Slot<T> {
    pub(super) value: T,
    pub(super) tag: Tag,
    pub(super) delivery: Option<Arc<()>>,
}
/// Empty slots consume no resource nodes, including a sparse million-file table.
pub struct Table<T> {
    pub(super) size: u32,
    pub(super) allocation: super::direct::Allocation,
    pub(super) slots: BTreeMap<u32, Slot<T>>,
}
impl<T> Table<T> {
    pub fn values(&self) -> impl Iterator<Item = &T> {
        self.slots.values().map(|slot| &slot.value)
    }
    pub fn get(&self, index: usize) -> Option<&T> {
        Some(&self.slots.get(&u32::try_from(index).ok()?)?.value)
    }
    pub fn acquire(&self, index: usize, tag: &mut Tag) -> Option<&T> {
        let slot = self.slots.get(&u32::try_from(index).ok()?)?;
        *tag = slot.tag.clone();
        Some(&slot.value)
    }
    pub fn single(value: T) -> Self {
        Self {
            size: 1,
            allocation: super::direct::Allocation::new(1),
            slots: BTreeMap::from([(
                0,
                Slot {
                    delivery: None,
                    value,
                    tag: Tag::default(),
                },
            )]),
        }
    }
}

/// Retry is an internal park / checkpoint, never a Linux error or a
/// partially published prefix. Successful fragments belong to the caller.
pub enum Failure {
    Retry,
    Error(Errno),
}
impl From<Errno> for Failure {
    fn from(e: Errno) -> Self {
        Self::Error(e)
    }
}
pub type Import<T> = core::result::Result<T, Failure>;
pub trait Source {
    type File;
    type Buffer;
    fn read<const N: usize>(&mut self, address: u64) -> Import<[u8; N]>;
    fn file(&mut self, fd: u32) -> Import<Self::File>;
    fn pin(&mut self, base: u64, len: u64) -> Import<Self::Buffer>;
}

#[derive(Clone, Copy)]
struct Spec {
    offset: u32,
    count: u32,
    data: u64,
    tags: u64,
    update: bool,
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}
fn at(base: u64, index: u32, stride: u64) -> Result<u64> {
    base.checked_add(u64::from(index) * stride).ok_or(Errno(14))
}
impl Spec {
    fn decode(op: u32, arg: u64, n: u32, src: &mut impl Source) -> Import<Self> {
        let invalid = Failure::Error(Errno(22));
        let s = match op {
            0 | 2 => {
                if arg == 0 {
                    return Err(Errno(14).into());
                }
                Self {
                    offset: 0,
                    count: n,
                    data: arg,
                    tags: 0,
                    update: false,
                }
            }
            6 if n != 0 => {
                let b = src.read::<16>(arg)?;
                if u32_at(&b, 4) != 0 {
                    return Err(invalid);
                }
                Self {
                    offset: u32_at(&b, 0),
                    count: n,
                    data: u64_at(&b, 8),
                    tags: 0,
                    update: true,
                }
            }
            13 | 15 if n == 32 => {
                let b = src.read::<32>(arg)?;
                let flags = u32_at(&b, 4);
                let data = u64_at(&b, 16);
                if u32_at(&b, 0) == 0 || u64_at(&b, 8) != 0 || flags > 1 || flags == 1 && data != 0
                {
                    return Err(invalid);
                }
                Self {
                    offset: 0,
                    count: u32_at(&b, 0),
                    data,
                    tags: u64_at(&b, 24),
                    update: false,
                }
            }
            14 | 16 if n == 32 => {
                let b = src.read::<32>(arg)?;
                if u32_at(&b, 4) != 0 || u32_at(&b, 28) != 0 || u32_at(&b, 24) == 0 {
                    return Err(invalid);
                }
                Self {
                    offset: u32_at(&b, 0),
                    count: u32_at(&b, 24),
                    data: u64_at(&b, 8),
                    tags: u64_at(&b, 16),
                    update: true,
                }
            }
            _ => return Err(invalid),
        };
        s.offset.checked_add(s.count).ok_or(Errno(75))?;
        Ok(s)
    }
    fn tag(&self, i: u32, src: &mut impl Source) -> Import<u64> {
        if self.tags == 0 {
            return Ok(0);
        }
        Ok(u64::from_le_bytes(src.read(at(self.tags, i, 8)?)?))
    }
    fn file<S: Source>(&self, i: u32, src: &mut S, change: &mut Change<S::File>) -> Import<()> {
        let tag = self.tag(i, src)?;
        let fd = if self.data == 0 && !self.update {
            -1
        } else {
            i32::from_le_bytes(src.read(at(self.data, i, 4)?)?)
        };
        if tag != 0 && (fd == -1 || self.update && fd == -2) {
            return Err(Errno(22).into());
        }
        if self.update && fd == -2 {
            return Ok(());
        }
        // Linux detaches a replaced file *before* looking up the new fd.
        // A failed fget therefore leaves this slot empty even on EBADF.
        *change = Change::Set(None);
        if fd != -1 {
            *change = Change::Set(Some(Slot {
                delivery: None,
                value: src.file(fd as u32)?,
                tag: Tag::new(tag),
            }));
        }
        Ok(())
    }
    fn buffer<S: Source>(&self, i: u32, src: &mut S, change: &mut Change<S::Buffer>) -> Import<()> {
        let b = if self.data == 0 && !self.update {
            [0; 16]
        } else {
            src.read::<16>(at(self.data, i, 16)?)?
        };
        let (base, len) = (u64_at(&b, 0), u64_at(&b, 8));
        if len > i64::MAX as u64 {
            return Err(Errno(22).into());
        }
        let tag = self.tag(i, src)?;
        let slot = if base == 0 && len == 0 {
            if tag != 0 {
                return Err(Errno(22).into());
            }
            None
        } else {
            if base == 0 || len == 0 || len > 1 << 30 {
                return Err(Errno(14).into());
            }
            base.checked_add(len.next_multiple_of(4096))
                .ok_or(Errno(75))?;
            Some(Slot {
                delivery: None,
                value: src.pin(base, len)?,
                tag: Tag::new(tag),
            })
        };
        *change = Change::Set(slot);
        Ok(())
    }
}
enum Change<T> {
    Skip,
    Set(Option<Slot<T>>),
}

/// Lives outside the ring lock so discarded imports and replaced capabilities
/// cannot run close callbacks during a table transaction.
struct Batch<T> {
    changes: Vec<(u32, Option<Slot<T>>)>,
    detached: Option<Table<T>>,
}
impl<T> Default for Batch<T> {
    fn default() -> Self {
        Self {
            changes: Vec::new(),
            detached: None,
        }
    }
}
impl<T> Batch<T> {
    fn run(
        &mut self,
        table: &mut Option<Table<T>>,
        queue: &mut Queue,
        s: Spec,
        capacity: impl FnOnce(u32) -> Result<()>,
        mut import: impl FnMut(u32, &mut Change<T>) -> Import<()>,
    ) -> Import<u64> {
        if s.update {
            let current = table.as_ref().ok_or(Errno(6))?;
            if s.offset + s.count > current.size {
                return Err(Errno(22).into());
            }
        } else {
            if table.is_some() {
                return Err(Errno(16).into());
            }
            capacity(s.count)?;
        }
        let mut result = Ok(if s.update { u64::from(s.count) } else { 0 });
        if s.update || s.data != 0 || s.tags != 0 {
            for i in 0..s.count {
                let mut change = Change::Skip;
                let step = import(i, &mut change);
                if let Change::Set(slot) = change {
                    if s.update || slot.is_some() {
                        self.changes.push((s.offset + i, slot));
                    }
                }
                match step {
                    Ok(()) => {}
                    Err(Failure::Error(e)) if s.update => {
                        result = if i == 0 {
                            Err(Failure::Error(e))
                        } else {
                            Ok(u64::from(i))
                        };
                        break;
                    }
                    Err(failure) => return Err(failure),
                }
            }
        }
        let current = table.get_or_insert_with(|| Table {
            size: s.count,
            allocation: super::direct::Allocation::new(s.count),
            slots: BTreeMap::new(),
        });
        for (index, slot) in &mut self.changes {
            let installed = slot.is_some();
            let mut old = match slot.take() {
                None => current.slots.remove(index),
                Some(new) => current.slots.insert(*index, new),
            };
            if s.update && (installed || old.is_some()) {
                current.allocation.changed(*index, installed);
            }
            if let Some(old) = &mut old {
                old.tag.release(queue);
            }
            *slot = old;
        }
        result
    }
    fn unregister(
        &mut self,
        table: &mut Option<Table<T>>,
        queue: &mut Queue,
        arg: u64,
        n: u32,
    ) -> Import<u64> {
        if arg != 0 || n != 0 {
            return Err(Errno(22).into());
        }
        let mut old = table.take().ok_or(Errno(6))?;
        for slot in old.slots.values_mut().rev() {
            slot.tag.release(queue);
        }
        self.detached = Some(old);
        Ok(0)
    }
}

/// Owns all replaced and discarded imports, even when an update returns
/// an error. Drop this only after leaving the embedding's ring lock.
#[must_use]
pub struct Retirement<F, B> {
    _files: Batch<F>,
    _buffers: Batch<B>,
}
pub struct Tables<'a, F, B> {
    pub files: &'a mut Option<Table<F>>,
    pub buffers: &'a mut Option<Table<B>>,
    pub queue: &'a mut Queue,
}
impl<F, B> Tables<'_, F, B> {
    pub fn register(
        &mut self,
        args: [u64; 6],
        nofile: u32,
        src: &mut impl Source<File = F, Buffer = B>,
    ) -> (Import<u64>, Retirement<F, B>) {
        let mut files = Batch::default();
        let mut buffers = Batch::default();
        let value = (|| {
            let (op, arg, n) = (args[1] as u32, args[2], args[3] as u32);
            match op {
                1 => buffers.unregister(self.buffers, self.queue, arg, n),
                3 => files.unregister(self.files, self.queue, arg, n),
                2 | 6 | 13 | 14 => {
                    let s = Spec::decode(op, arg, n, src)?;
                    files.run(
                        self.files,
                        self.queue,
                        s,
                        |n| file_count(n, nofile),
                        |i, c| s.file(i, src, c),
                    )
                }
                0 | 15 | 16 => {
                    let s = Spec::decode(op, arg, n, src)?;
                    buffers.run(
                        self.buffers,
                        self.queue,
                        s,
                        |n| {
                            if (1..=super::registered::MAX_BUFFERS).contains(&n) {
                                Ok(())
                            } else {
                                Err(Errno(22))
                            }
                        },
                        |i, c| s.buffer(i, src, c),
                    )
                }
                _ => Err(Errno(22).into()),
            }
        })();
        (
            value,
            Retirement {
                _files: files,
                _buffers: buffers,
            },
        )
    }
}
