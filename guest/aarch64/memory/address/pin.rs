// SPDX-License-Identifier: GPL-3.0-or-later
//! Writable leases on the actual frames reached during admission. No task
//! address, VMA or temporary user borrow is used for later I/O.
use super::*;
use alloc::{rc::Rc, vec::Vec};
use core::sync::atomic::{AtomicU16, Ordering::Acquire};
use trames_execution::memory::Access;
use trames_kernel::files::uring::{buffers::DescriptorMemory, resources::Charge};

enum Page {
    Ram(frames::Pin),
    File(backing::Frame),
    // Owned by the shmem root retained alongside the address array.
    Mapped(u64),
}
impl Page {
    fn address(&self) -> u64 {
        match self {
            Self::Ram(p) => p.address(),
            Self::File(f) => f.address(false),
            Self::Mapped(pa) => *pa,
        }
    }

    fn acquire(va: u64) -> Result<Self, u32> {
        if !contains(va) || !admit(va, Access::Write) {
            return Err(14);
        }
        // SAFETY: write admission populated a leaf and resolved private COW
        // on the current CPU. No scheduling occurs before retaining the frame.
        let pte = unsafe { entry(va).read_volatile() };
        let pa = pte & crate::memory::FRAME;
        if pte & (1 | crate::memory::USER | crate::memory::RO) != 1 | crate::memory::USER
            || pa == 0
            || pa == crate::memory::ZERO
        {
            return Err(14);
        }
        if backing::contains(pa) {
            let file = if low(va) {
                pages::file_pin(va)
            } else {
                sparse::file_pin(va)
            };
            return file
                .filter(|f| f.address(false) == pa)
                .map(Self::File)
                .ok_or(14);
        }
        frames::Pin::new(pa).map(Self::Ram)
    }
}

pub(crate) struct PinnedPages {
    base: u64,
    len: usize,
    pages: Vec<Page>,
    mapped: Option<Rc<shmem::Object>>,
    _charge: Option<Charge>,
}
/// A partially imported vector is private to its issuing operation. A
/// storage wait retains its charge and the physical prefix across remap.
pub(crate) struct PinBuilder(PinnedPages);
impl PinBuilder {
    pub(crate) fn new(base: u64, len: u64, charge: Option<Charge>) -> Result<Self, u32> {
        let start = base & !(PAGE_SIZE - 1);
        let end = base.checked_add(len).ok_or(75u32)?;
        let mut pages = Vec::new();
        pages
            .try_reserve_exact((end - start).div_ceil(PAGE_SIZE) as usize)
            .map_err(|_| 12u32)?;
        Ok(Self(PinnedPages {
            base,
            len: len as usize,
            pages,
            mapped: None,
            _charge: charge,
        }))
    }
    pub(crate) fn next_page(&self) -> Option<u64> {
        let p = &self.0;
        let va = (p.base & !(PAGE_SIZE - 1)) + p.pages.len() as u64 * PAGE_SIZE;
        (va < p.base + p.len as u64).then_some(va)
    }
    pub(crate) fn acquire(&mut self) -> Result<(), u32> {
        self.0.pages.push(Page::acquire(self.next_page().unwrap())?);
        Ok(())
    }
    pub(crate) fn finish(self) -> Rc<PinnedPages> {
        assert!(self.next_page().is_none());
        Rc::new(self.0)
    }
}
impl PinnedPages {
    pub(crate) fn descriptors(len: u64, charge: Option<Charge>) -> Result<Self, u32> {
        let object = shmem::Object::new(len);
        let mut pages = Vec::new();
        pages
            .try_reserve_exact((len / PAGE_SIZE) as usize)
            .map_err(|_| 12u32)?;
        for at in (0..len).step_by(PAGE_SIZE as usize) {
            pages.push(Page::Mapped(object.pin(at).ok_or(12u32)?.address()));
        }
        Ok(Self {
            base: 0,
            len: len as usize,
            pages,
            mapped: Some(object),
            _charge: charge,
        })
    }
    pub(crate) fn source(
        &self,
        open: Rc<crate::files::Description>,
        len: u64,
    ) -> Result<Source, u32> {
        let o = self.mapped.as_ref().ok_or(12u32)?;
        if len.div_ceil(PAGE_SIZE) < self.pages.len() as u64 {
            return Err(14);
        }
        Ok(Source::Ring(open, o.clone()))
    }
    fn transfer(
        &self,
        at: usize,
        len: usize,
        mut copy: impl FnMut(*mut u8, usize, usize),
    ) -> Result<(), u32> {
        if at.checked_add(len).is_none_or(|end| end > self.len) {
            return Err(14);
        }
        let mut done = 0;
        let page = PAGE_SIZE as usize;
        while done < len {
            let pos = self.base as usize % page + at + done;
            let n = (len - done).min(page - pos % page);
            let pa = self.pages[pos / page].address() as usize + pos % page;
            copy(pa as *mut u8, done, n);
            done += n;
        }
        Ok(())
    }
    pub(crate) fn offset(&self, address: u64, count: usize) -> Result<usize, u32> {
        let at = address.checked_sub(self.base).ok_or(14u32)? as usize;
        if at > self.len || count > self.len - at {
            return Err(14);
        }
        Ok(at)
    }
    pub(crate) fn read_into(&self, at: usize, out: &mut [u8]) -> Result<(), u32> {
        self.transfer(at, out.len(), |src, done, n| {
            // SAFETY: each frame is retained and disjoint from the EL1 output.
            unsafe { out.as_mut_ptr().add(done).copy_from_nonoverlapping(src, n) }
        })
    }
    pub(crate) fn write(&self, at: usize, input: &[u8]) -> Result<(), u32> {
        self.transfer(at, input.len(), |dst, done, n| {
            // SAFETY: the checked slice is writable and disjoint from EL1 input.
            unsafe { dst.copy_from_nonoverlapping(input.as_ptr().add(done), n) }
        })
    }
}

pub(crate) struct DescriptorPages(pub(crate) Rc<PinnedPages>);
impl DescriptorMemory for DescriptorPages {
    fn acquire_tail(&self) -> u16 {
        // SAFETY: both group allocation modes provide at least one aligned
        // page. The producer publishes all descriptor writes through byte 14.
        let ptr = (self.0.pages[0].address() + 14) as *const AtomicU16;
        unsafe { (*ptr).load(Acquire) }
    }
    fn load(&self, at: usize, out: &mut [u8]) {
        self.0
            .read_into(at, out)
            .expect("validated descriptor index");
    }
    fn store(&self, at: usize, input: &[u8]) {
        self.0.write(at, input).expect("validated descriptor index");
    }
}
