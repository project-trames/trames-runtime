// SPDX-License-Identifier: GPL-3.0-or-later
//! A ring owns its data and SQEs even with no EL0 mappings. Each
//! mapping also retains the open description, including across fork.
//! Only the single dynamic vCPU runs here, with interrupts masked.
use super::{shmem, Source, PAGE_SIZE};
use crate::files::Description;
use alloc::{rc::Rc, vec::Vec};
use core::sync::atomic::{
    AtomicU32,
    Ordering::{Acquire, Relaxed, Release},
};
use trames_kernel::files::uring::{Layout, RingMemory};

pub(crate) struct RingPages {
    pub(crate) layout: Layout,
    queues: Rc<shmem::Object>,
    sqes: Rc<shmem::Object>,
    // Non-owning EL1 aliases. The two object roots keep every frame
    // resident until the last kernel and VMA references disappear.
    addresses: Vec<u64>,
}

impl RingPages {
    pub(crate) fn allocate(layout: Layout) -> Result<Self, u32> {
        let mut addresses = Vec::new();
        let bytes = layout.ring_bytes() + layout.sqe_bytes();
        addresses
            .try_reserve_exact((bytes / PAGE_SIZE) as usize)
            .map_err(|_| 12u32)?;
        let mut region = |len| -> Result<_, u32> {
            let object = shmem::Object::new(len);
            for at in (0..len).step_by(PAGE_SIZE as usize) {
                addresses.push(object.pin(at).ok_or(12u32)?.address());
            }
            Ok(object)
        };
        let queues = region(layout.ring_bytes())?;
        let sqes = region(layout.sqe_bytes())?;
        let pages = Self {
            layout,
            queues,
            sqes,
            addresses,
        };
        layout.initialize(&pages);
        Ok(pages)
    }

    pub(crate) fn source(
        &self,
        open: Rc<Description>,
        offset: u64,
        len: u64,
        shared: bool,
    ) -> Result<Source, u32> {
        let start = self
            .layout
            .mapping_offset(offset, len, shared)
            .map_err(|e| e.0)?;
        let object = if start == 0 { &self.queues } else { &self.sqes };
        Ok(Source::Ring(open, object.clone()))
    }

    fn pointer(&self, offset: usize, len: usize) -> *mut u8 {
        let page = PAGE_SIZE as usize;
        let within = offset % page;
        assert!(len <= page - within);
        (self.addresses[offset / page] as usize + within) as *mut u8
    }
    fn word(&self, offset: usize) -> &AtomicU32 {
        assert!(offset.is_multiple_of(4));
        // SAFETY: frames are aligned and live throughout this access.
        // No Rust references to EL0 payloads are retained between calls.
        unsafe { &*self.pointer(offset, 4).cast::<AtomicU32>() }
    }
}

impl RingMemory for RingPages {
    fn load_word(&self, offset: usize) -> u32 {
        self.word(offset).load(if matches!(offset, 4 | 64) {
            Acquire
        } else {
            Relaxed
        })
    }
    fn store_word(&self, offset: usize, value: u32) {
        self.word(offset).store(
            value,
            if matches!(offset, 0 | 68) {
                Release
            } else {
                Relaxed
            },
        );
    }
    fn read_submission(&self, offset: usize) -> [u8; 64] {
        // SAFETY: the queue reader has acquired the SQ tail. The checked
        // 64-byte span lies entirely in a live, initialized frame.
        unsafe { self.pointer(offset, 64).cast::<[u8; 64]>().read() }
    }
    fn write_completion(&self, offset: usize, bytes: &[u8]) {
        // SAFETY: the source is kernel-local and the destination is a
        // checked span. Release of the CQ tail follows the last write.
        unsafe {
            self.pointer(offset, bytes.len())
                .copy_from_nonoverlapping(bytes.as_ptr(), bytes.len())
        }
    }
}
