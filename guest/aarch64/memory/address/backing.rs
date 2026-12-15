// SPDX-License-Identifier: GPL-3.0-or-later
//! File frames. Private writes promote the translation to a bank-local
//! frame. Only tmpfs may grant EL0 shared writes to a retained frame.
//! Only the single-vCPU dynamic profile enters here, with IRQs masked.
use super::{clean_code, pages, sync_code, BLOCK, PAGE_SIZE};
use crate::root::{Root, BLOCK_SIZE};
use alloc::rc::Rc;
use core::{mem::MaybeUninit, num::NonZeroU32};

const BUCKETS: usize = 1 << 15;
const SIZE: usize = PAGE_SIZE as usize;

// The provider writes both words after copying the launch image. They
// remain immutable for the lifetime of the single-vCPU address spaces.
pub(super) fn base() -> u64 {
    unsafe { (0x11f0a8 as *const u64).read() }
}
pub(super) fn bytes() -> u64 {
    unsafe { (0x11f0f0 as *const u64).read() }
}
pub(super) fn enabled() -> bool {
    bytes() != 0
}
pub(super) fn valid(archive_end: u64, writable: bool) -> bool {
    if !writable {
        return base() == 0 && bytes() == 0;
    }
    // A GiB-aligned start lets the archive and writable grant use
    // separate tail tables even when both end on a partial GiB.
    let limit = if base() == 2 << 30 {
        4 << 30
    } else if base() == archive_end.next_multiple_of(1 << 30) {
        1 << 36
    } else {
        return false;
    };
    bytes() != 0 && bytes().is_multiple_of(BLOCK) && bytes() <= limit - base()
}
pub(super) fn contains(pa: u64) -> bool {
    pa.wrapping_sub(base()) < bytes()
}

// Index zero terminates a chain. Recycle both the slot and its physical
// frame only after the last PTE and any pending mmap have let go.
struct Slot {
    inode: u64,
    offset: usize,
    pin: MaybeUninit<Option<Rc<()>>>,
    id: usize,
    ready: bool,
    refs: u32,
    next: u32,
    beyond: bool,
    code: bool,
}
struct Header {
    heads: [u32; BUCKETS],
    used: usize,
    free: u32,
    cold: usize,
    live: usize,
}
const _: () = assert!(
    (1u64 << 36) / PAGE_SIZE < u32::MAX as u64
        && size_of::<Header>().is_multiple_of(align_of::<Slot>())
        && size_of::<Header>() + 2 * size_of::<Slot>() + SIZE <= BLOCK as usize
);
struct Pool<'a> {
    header: &'a mut Header,
    slots: &'a mut [Slot],
}
// The prefix holds the hash and exactly one descriptor per granted
// frame plus the null descriptor. Pack frames backwards from the end
// so the prefix never requires a separate host mapping or allocation.
fn count() -> usize {
    (bytes() as usize - size_of::<Header>() - size_of::<Slot>()) / (SIZE + size_of::<Slot>())
}
fn pool<T>(f: impl FnOnce(&mut Pool<'_>) -> T) -> T {
    // SAFETY: valid() checked the disjoint zero-filled grant before
    // EL0 launch. A free slot has an uninitialized pin. Neither borrow
    // crosses a scheduler call or a recursive frame operation.
    unsafe {
        let header = base() as *mut Header;
        let slots = core::slice::from_raw_parts_mut(header.add(1).cast::<Slot>(), count() + 1);
        f(&mut Pool {
            header: &mut *header,
            slots,
        })
    }
}
fn bucket(inode: u64, offset: usize) -> usize {
    (inode as usize)
        .wrapping_mul(0x9e3779b1)
        .wrapping_add(offset / SIZE)
        % BUCKETS
}
fn address(index: u32) -> u64 {
    base() + bytes() - index as u64 * PAGE_SIZE
}
impl Pool<'_> {
    fn find(&self, inode: u64, offset: usize) -> u32 {
        let mut i = self.header.heads[bucket(inode, offset)];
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
        id: usize,
        root: &Root,
        data: Option<&[u8]>,
    ) -> Result<u32, u32> {
        let i = if self.header.free != 0 {
            let i = self.header.free;
            self.header.free = self.slots[i as usize].next;
            i
        } else {
            if self.header.used + 1 == self.slots.len() {
                return Err(12);
            }
            self.header.used += 1;
            self.header.used as u32
        };
        let head = &mut self.header.heads[bucket(inode, offset)];
        self.slots[i as usize] = Slot {
            inode,
            offset,
            // Every mapping retains its open description. A tmpfs inode can
            // itself retain a frame, so the frame must not pin the inode.
            // Disk pages still need their original grant for cold faults.
            pin: MaybeUninit::new(if root.ram(id).is_some() {
                None
            } else {
                root.pin(id)
            }),
            id,
            ready: data.is_some(),
            refs: 1,
            next: *head,
            beyond: offset >= root.length(id),
            code: false,
        };
        *head = i;
        self.header.live += 1;
        // Keep holes beyond EOF sparse. Growth zeroes the old contents
        // before publishing a valid page, including after slot reuse.
        if let Some(bytes) = data {
            if !bytes.is_empty() {
                Self::fill(i, bytes);
            }
        } else {
            self.header.cold += 1;
        }
        Ok(i)
    }
    fn fill(i: u32, data: &[u8]) {
        // SAFETY: unpublished clean frame, separate from the read cache.
        let dst = address(i) as *mut u8;
        let n = SIZE.min(data.len());
        unsafe {
            dst.copy_from_nonoverlapping(data.as_ptr(), n);
            dst.add(n).write_bytes(0, SIZE - n);
        }
    }
    fn supply(&mut self, inode: u64, base: usize, data: &[u8]) {
        if self.header.cold == 0 {
            return;
        }
        for off in (0..data.len()).step_by(SIZE) {
            let i = self.find(inode, base + off);
            if i == 0 {
                continue;
            }
            let slot = &mut self.slots[i as usize];
            if !slot.ready && !slot.beyond {
                Self::fill(i, &data[off..]);
                slot.ready = true;
                self.header.cold -= 1;
            }
        }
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
        if pages.len() < self.header.used {
            for page in pages {
                let i = self.find(inode, page * SIZE);
                if i != 0 {
                    visit(address(i), &mut self.slots[i as usize]);
                }
            }
        } else {
            for (i, s) in self.slots[..=self.header.used].iter_mut().enumerate() {
                if s.refs != 0 && s.inode == inode && pages.contains(&(s.offset / SIZE)) {
                    visit(address(i as u32), s);
                }
            }
        }
    }
    fn release(&mut self, i: u32) {
        let slot = &mut self.slots[i as usize];
        slot.refs -= 1;
        if slot.refs != 0 {
            return;
        }
        if !slot.ready {
            self.header.cold -= 1;
        }
        // SAFETY: initialized once per allocation, dropped on last release.
        unsafe { slot.pin.assume_init_drop() };
        let b = bucket(slot.inode, slot.offset);
        let mut at = self.header.heads[b];
        if at == i {
            self.header.heads[b] = slot.next;
        } else {
            while self.slots[at as usize].next != i {
                at = self.slots[at as usize].next;
            }
            self.slots[at as usize].next = self.slots[i as usize].next;
        }
        self.slots[i as usize].next = self.header.free;
        self.header.free = i;
        self.header.live -= 1;
    }
}

#[derive(PartialEq, Eq)]
pub(crate) struct Frame(NonZeroU32);
impl Frame {
    pub(crate) fn get(
        root: &Root,
        id: usize,
        pos: usize,
        populate: bool,
    ) -> Result<Option<Self>, u32> {
        if !enabled() {
            return Err(19);
        }
        let inode = root.number(id);
        let index = pool(|p| {
            let i = p.find(inode, pos);
            if i != 0 && (p.slots[i as usize].ready || !populate) {
                p.slots[i as usize].refs += 1;
                return Ok(i);
            }
            let data = root.range(id, pos);
            if populate && data.is_none() {
                return Ok(0);
            }
            if i != 0 {
                p.supply(inode, pos, data.unwrap());
                p.slots[i as usize].refs += 1;
                return Ok(i);
            }
            p.allocate(inode, pos, id, root, data)
        })?;
        Ok(NonZeroU32::new(index).map(Self))
    }
    pub(crate) fn exclusive(&self) -> bool {
        pool(|p| p.slots[self.0.get() as usize].refs == 1)
    }
    pub(crate) fn resident_bytes(&self) -> &[u8] {
        // SAFETY: retained tmpfs frames are initialized and never cold.
        // IRQs are masked. No EL0 task can run until the borrow ends.
        // Callers snapshot data before copying to any user alias.
        unsafe { core::slice::from_raw_parts(address(self.0.get()) as *const u8, SIZE) }
    }
    pub(super) fn inode(&self) -> u64 {
        pool(|p| p.slots[self.0.get() as usize].inode)
    }
    pub(super) fn cold(&self) -> bool {
        pool(|p| !p.slots[self.0.get() as usize].ready)
    }
    pub(crate) fn source(&self) -> (usize, usize) {
        pool(|p| {
            let s = &p.slots[self.0.get() as usize];
            (s.id, s.offset - s.offset % BLOCK_SIZE)
        })
    }
    pub(crate) fn supply(&self, root: &Root) -> bool {
        let (id, base) = self.source();
        let Some(data) = root.range(id, base) else {
            return false;
        };
        pool(|p| p.supply(root.number(id), base, data));
        !self.cold()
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
pub(super) fn usage() -> (usize, usize) {
    if !enabled() {
        return (0, 0);
    }
    // Each live slot already reserves one usable frame, even when
    // the first data read is deferred. Aliases only raise refs.
    (count() * SIZE, pool(|p| p.header.live) * SIZE)
}
pub(super) fn cold() -> bool {
    enabled() && pool(|p| p.header.cold != 0)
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
        if p.header.live == 0 {
            return;
        }
        if end != old {
            let mut removed = 0;
            p.affected(inode, old.min(end), old.max(end), |base, s| {
                if end < old && s.offset >= end {
                    if !s.ready {
                        removed += 1;
                        s.ready = true;
                    }
                    s.beyond = true;
                    revoke = true;
                    return;
                }
                if !s.ready {
                    return;
                }
                // EL0 can dirty the tail of the last partial page past
                // EOF. Clear newly exposed bytes before applying a write.
                let (start, limit) = if s.beyond {
                    (0, SIZE)
                } else if end < old {
                    (end - s.offset, SIZE)
                } else {
                    (old.saturating_sub(s.offset), SIZE.min(end - s.offset))
                };
                // SAFETY: EL0 is stopped and affected() visits only
                // pages intersecting the changed interval.
                unsafe {
                    (base as *mut u8).add(start).write_bytes(0, limit - start);
                }
                s.beyond = false;
                if s.code {
                    clean_code(base);
                    code = true;
                }
            });
            p.header.cold -= removed;
        }
        let mut done = 0;
        while done < bytes.len() {
            let pos = at + done;
            let off = pos % SIZE;
            let n = (SIZE - off).min(bytes.len() - done);
            let i = p.find(inode, pos - off);
            // A cold page will read the committed bytes on demand.
            if i != 0 && p.slots[i as usize].ready {
                let base = address(i);
                // SAFETY: source is a separate packet or EL1 snapshot.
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
