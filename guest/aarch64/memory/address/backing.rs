// SPDX-License-Identifier: GPL-3.0-or-later
//! Clean pages of files on a writable volume. EL0 can only read these
//! frames. A private write promotes the translation to its bank's frame.
//! Only the single-vCPU dynamic profile enters here, with IRQs masked.
use super::{clean_code, pages, sync_code, BLOCK, PAGE_SIZE};
use crate::root::Root;
use alloc::rc::Rc;
use core::{mem::MaybeUninit, num::NonZeroU16};

pub(super) const BASE: u64 = super::EXEC + super::SIZE * super::BANKS as u64;
pub(super) const END: u64 = 1 << 30;
const FIRST: u64 = BASE + BLOCK;
const COUNT: usize = ((END - FIRST) / PAGE_SIZE) as usize;
const BUCKETS: usize = 1 << 15;
const SIZE: usize = PAGE_SIZE as usize;

pub(super) fn enabled() -> bool {
    // SAFETY: immutable EL1 launch record. Old launchers leave it zero.
    unsafe { (0x11f0a8 as *const u64).read() == BASE }
}

// Index zero terminates a chain. Recycle both the slot and its physical
// frame only after the last PTE and any pending mmap have let go.
struct Slot {
    inode: u64,
    offset: usize,
    pin: MaybeUninit<Rc<()>>,
    refs: u32,
    next: u16,
    beyond: bool,
    code: bool,
}
struct Pool {
    heads: [u16; BUCKETS],
    slots: [Slot; COUNT + 1],
    used: usize,
    free: u16,
    live: usize,
}
const _: () = assert!(COUNT < u16::MAX as usize && size_of::<Pool>() as u64 <= BLOCK);
fn pool<T>(f: impl FnOnce(&mut Pool) -> T) -> T {
    // SAFETY: fresh zero-filled metadata (pin is uninitialized for free
    // slots). Exclusive until return. No closure may drop/clone a Frame,
    // reenter the pool, keep a reference into it or schedule.
    unsafe { f(&mut *(BASE as *mut Pool)) }
}
fn bucket(inode: u64, offset: usize) -> usize {
    (inode as usize)
        .wrapping_mul(0x9e3779b1)
        .wrapping_add(offset / SIZE)
        % BUCKETS
}
fn address(index: u16) -> u64 {
    FIRST + (index as u64 - 1) * PAGE_SIZE
}
impl Pool {
    fn find(&self, inode: u64, offset: usize) -> u16 {
        let mut i = self.heads[bucket(inode, offset)];
        while i != 0 {
            let s = &self.slots[i as usize];
            if s.inode == inode && s.offset == offset {
                break;
            }
            i = s.next;
        }
        i
    }
    fn allocate(
        &mut self,
        inode: u64,
        offset: usize,
        pin: Rc<()>,
        data: &[u8],
    ) -> Result<u16, u32> {
        let i = if self.free != 0 {
            let i = self.free;
            self.free = self.slots[i as usize].next;
            i
        } else {
            if self.used == COUNT {
                return Err(12);
            }
            self.used += 1;
            self.used as u16
        };
        let head = &mut self.heads[bucket(inode, offset)];
        self.slots[i as usize] = Slot {
            inode,
            offset,
            pin: MaybeUninit::new(pin),
            refs: 1,
            next: *head,
            beyond: data.is_empty(),
            code: false,
        };
        *head = i;
        self.live += 1;
        // Keep holes beyond EOF sparse. Growth zeroes the old contents
        // before publishing a valid page, including after slot reuse.
        if data.is_empty() {
            return Ok(i);
        }
        // SAFETY: unpublished clean frame, separate from the read cache.
        let dst = address(i) as *mut u8;
        let n = SIZE.min(data.len());
        unsafe {
            dst.copy_from_nonoverlapping(data.as_ptr(), n);
            dst.add(n).write_bytes(0, SIZE - n);
        }
        Ok(i)
    }
    fn affected(
        &mut self,
        inode: u64,
        start: usize,
        end: usize,
        mut visit: impl FnMut(u64, &mut Slot),
    ) {
        // A small append costs only the affected lookups. Bound the
        // work for a sparse resize by the pool size, not file length.
        let pages = start / SIZE..end.div_ceil(SIZE);
        if pages.len() < self.used {
            for page in pages {
                let i = self.find(inode, page * SIZE);
                if i != 0 {
                    visit(address(i), &mut self.slots[i as usize]);
                }
            }
        } else {
            for (i, s) in self.slots[..=self.used].iter_mut().enumerate() {
                if s.refs != 0 && s.inode == inode && pages.contains(&(s.offset / SIZE)) {
                    visit(address(i as u16), s);
                }
            }
        }
    }
    fn release(&mut self, i: u16) {
        let slot = &mut self.slots[i as usize];
        slot.refs -= 1;
        if slot.refs != 0 {
            return;
        }
        // SAFETY: initialized once per allocation, dropped on last release.
        unsafe { slot.pin.assume_init_drop() };
        let b = bucket(slot.inode, slot.offset);
        let mut at = self.heads[b];
        if at == i {
            self.heads[b] = slot.next;
        } else {
            while self.slots[at as usize].next != i {
                at = self.slots[at as usize].next;
            }
            self.slots[at as usize].next = self.slots[i as usize].next;
        }
        self.slots[i as usize].next = self.free;
        self.free = i;
        self.live -= 1;
    }
}

pub(crate) struct Frame(NonZeroU16);
impl Frame {
    pub(crate) fn get(root: &Root, id: usize, pos: usize) -> Result<Option<Self>, u32> {
        if !enabled() {
            return Err(19);
        }
        let inode = root.number(id);
        let index = pool(|p| {
            let i = p.find(inode, pos);
            if i != 0 {
                p.slots[i as usize].refs += 1;
                return Ok(i);
            }
            let Some(data) = root.range(id, pos) else {
                return Ok(0);
            };
            p.allocate(inode, pos, root.pin(id).unwrap(), data)
        })?;
        Ok(NonZeroU16::new(index).map(Self))
    }
    pub(super) fn address(&self, execute: bool) -> u64 {
        if execute {
            pool(|p| p.slots[self.0.get() as usize].code = true);
        }
        address(self.0.get())
    }
    pub(super) fn beyond(&self) -> bool {
        pool(|p| p.slots[self.0.get() as usize].beyond)
    }
}
impl Clone for Frame {
    fn clone(&self) -> Self {
        pool(|p| p.slots[self.0.get() as usize].refs += 1);
        Self(self.0)
    }
}
impl Drop for Frame {
    fn drop(&mut self) {
        pool(|p| p.release(self.0.get()));
    }
}

// Called only for the committed prefix. A resize has an empty payload.
// All clean aliases use this frame, including pages of a parked mmap.
// Existing COW pages are independent until discarded or truncated away.
pub(crate) fn changed(inode: u64, old: usize, at: usize, bytes: &[u8]) {
    if !enabled() {
        return;
    }
    let end = if bytes.is_empty() {
        at
    } else {
        old.max(at + bytes.len())
    };
    let mut code = false;
    let mut revoke = false;
    pool(|p| {
        if p.live == 0 {
            return;
        }
        if end != old {
            p.affected(inode, old.min(end), old.max(end), |base, s| {
                if end < old && s.offset >= end {
                    s.beyond = true;
                    revoke = true;
                    return;
                }
                if end < old || s.beyond {
                    let start = if s.beyond { 0 } else { end - s.offset };
                    // SAFETY: no EL0 writer to the clean frame. Newly
                    // valid pages are still absent from every table.
                    unsafe {
                        (base as *mut u8).add(start).write_bytes(0, SIZE - start);
                    }
                    s.beyond = false;
                    if s.code {
                        clean_code(base);
                        code = true;
                    }
                }
            });
        }
        let mut done = 0;
        while done < bytes.len() {
            let pos = at + done;
            let off = pos % SIZE;
            let n = (SIZE - off).min(bytes.len() - done);
            let i = p.find(inode, pos - off);
            if i != 0 {
                let base = address(i);
                // SAFETY: source is in the separate completion packet.
                unsafe {
                    (base as *mut u8)
                        .add(off)
                        .copy_from_nonoverlapping(bytes.as_ptr().add(done), n);
                }
                if p.slots[i as usize].code {
                    clean_code(base);
                    code = true;
                }
            }
            done += n;
        }
    });
    if code {
        sync_code();
    }
    if revoke {
        pages::revoke_eof();
    }
}
