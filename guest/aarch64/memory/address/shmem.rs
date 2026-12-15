// SPDX-License-Identifier: GPL-3.0-or-later
//! Anonymous MAP_SHARED objects. The object owns a sparse page index,
//! independently of installed translations. Only the dynamic CPU touches
//! it, with IRQs masked. No Rust heap allocation or sleep on a fault.
use super::{frames, AtomicUsize, Relaxed, PAGE_SIZE};
use alloc::rc::Rc;
use core::cell::Cell;

pub(crate) struct Object {
    pub inode: u64,
    pub(super) len: u64,
    root: Cell<u64>,
    levels: u32,
}

impl Object {
    pub fn new(len: u64) -> Rc<Self> {
        static SERIAL: AtomicUsize = AtomicUsize::new(1);
        let inode = SERIAL.load(Relaxed);
        SERIAL.store(inode.wrapping_add(1), Relaxed);
        let last = len / PAGE_SIZE - 1;
        Rc::new(Self {
            inode: inode as u64,
            len,
            levels: (64 - last.leading_zeros()).div_ceil(9),
            root: Cell::new(0),
        })
    }

    // Each supervisor-only index page holds 512 direct-map addresses.
    // For a one-page mapping the root points directly at the data page.
    pub(super) fn pin(&self, offset: u64) -> Option<frames::Private> {
        if offset >= self.len {
            return None;
        }
        let mut link = &self.root;
        let mut depth = self.levels;
        loop {
            let mut pa = link.get();
            if pa == 0 {
                if !frames::room(depth as usize + 1) {
                    return None;
                }
                pa = frames::allocate(&[]);
                frames::charge_shmem(depth != 0, true);
                link.set(pa);
            }
            if depth == 0 {
                frames::retain(pa);
                return Some(frames::Private::owned(pa));
            }
            depth -= 1;
            let index = (offset / PAGE_SIZE >> (depth * 9)) & 511;
            // SAFETY: only non-leaf frames are interpreted as links.
            // They are zero-initialized and pinned by this live object.
            link = unsafe { &*(pa as *const Cell<u64>).add(index as usize) };
        }
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        fn release(pa: u64, depth: u32) {
            if pa == 0 {
                return;
            }
            if depth != 0 {
                // SAFETY: last object owner. Depth is at most four and
                // no index frame was exposed to EL0.
                for child in unsafe { &*(pa as *const [u64; 512]) } {
                    if *child != 0 {
                        release(*child, depth - 1);
                    }
                }
            }
            frames::charge_shmem(depth != 0, false);
            frames::release(pa);
        }
        release(self.root.get(), self.levels);
    }
}
