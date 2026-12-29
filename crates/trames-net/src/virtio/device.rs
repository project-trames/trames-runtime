// SPDX-License-Identifier: GPL-3.0-or-later
//! Device end of the Session's two split virtqueues. The driver never
//! supplies host pointers. Each descriptor can only refer to its own slot.
use super::{Layout, HEADER, PAGE, WRITE};
use crate::{EthernetFrame, NetError, Result};
use core::sync::atomic::{
    AtomicU16,
    Ordering::{Acquire, Release},
};

pub struct Device {
    base: *mut u8,
    dma: u64,
    layout: Layout,
    next: [u16; 2],
}

struct Entry {
    id: u16,
    data: *mut u8,
    len: usize,
}

impl Device {
    /// # Safety
    /// The board owns a zero-initialized, coherent grant of layout.bytes()
    /// bytes at base, mapped at dma for this NIC. It must outlive this device.
    /// One driver and one device transfer slot ownership with the ring indices.
    pub unsafe fn new(base: *mut u8, dma: u64, layout: Layout) -> Option<Self> {
        if base.is_null()
            || !base.addr().is_multiple_of(PAGE)
            || !dma.is_multiple_of(PAGE as u64)
            || layout.bytes() > isize::MAX as usize
        {
            return None;
        }
        dma.checked_add(layout.bytes() as u64)?;
        Some(Self {
            base,
            dma,
            layout,
            next: [0; 2],
        })
    }

    fn front(&self, queue: usize) -> Result<Option<Entry>> {
        let layout = self.layout;
        let offset = queue * layout.span;
        let head = self.next[queue];
        // SAFETY: all offsets below are derived from the immutable Layout
        // and a checked ID. Only avail.idx transfers driver-owned bytes.
        let base = unsafe { self.base.add(offset) };
        let avail = unsafe { base.add(layout.avail) };
        let published = unsafe { &*avail.add(2).cast::<AtomicU16>() }.load(Acquire);
        let pending = published.wrapping_sub(head);
        if pending == 0 {
            return Ok(None);
        }
        if pending > layout.count {
            return Err(NetError(71));
        }
        let pos = usize::from(head & (layout.count - 1));
        let id = unsafe { avail.add(4 + pos * 2).cast::<u16>().read_volatile() };
        if id >= layout.count {
            return Err(NetError(71));
        }
        let desc = unsafe { base.add(16 * usize::from(id)).cast::<u64>() };
        let addr = unsafe { desc.read_volatile() };
        let info = unsafe { desc.add(1).read_volatile() };
        let len = info as u32 as usize;
        let slot = layout.data + usize::from(id) * layout.stride;
        let flags = if queue == 0 { WRITE } else { 0 };
        if addr != self.dma + (offset + slot) as u64
            || info >> 32 != u64::from(flags)
            || !(HEADER + 14..=layout.stride).contains(&len)
            || queue == 0 && len != layout.stride
        {
            return Err(NetError(71));
        }
        Ok(Some(Entry {
            id,
            data: unsafe { base.add(slot) },
            len,
        }))
    }

    fn complete(&mut self, queue: usize, id: u16, len: usize) {
        let layout = self.layout;
        let next = &mut self.next[queue];
        let pos = usize::from(*next & (layout.count - 1));
        // SAFETY: the device alone advances this queue. Publish used.idx
        // only once the full element and any RX payload are visible.
        unsafe {
            let used = self.base.add(queue * layout.span + layout.used);
            let entry = used.add(4 + pos * 8).cast::<u32>();
            entry.write(u32::from(id));
            entry.add(1).write(len as u32);
            *next = next.wrapping_add(1);
            (&*used.add(2).cast::<AtomicU16>()).store(*next, Release);
        }
    }

    /// Pop one frame transmitted by the driver. Interrupt after a batch.
    pub fn pop_tx(&mut self) -> Result<Option<EthernetFrame>> {
        Ok(self.pop_record(false)?.map(|(_, frame)| frame))
    }
    pub(super) fn pop_record(
        &mut self,
        tagged: bool,
    ) -> Result<Option<([u8; HEADER], EthernetFrame)>> {
        let Some(slot) = self.front(1)? else {
            return Ok(None);
        };
        let mut header = [0u8; HEADER];
        // SAFETY: the checked slot is owned until complete. Never return
        // a view of guest RAM to the networking stack.
        unsafe {
            header
                .as_mut_ptr()
                .copy_from_nonoverlapping(slot.data, HEADER)
        };
        if !tagged && header != [0; HEADER] {
            return Err(NetError(71));
        }
        let len = slot.len - HEADER;
        let mut payload = alloc::sync::Arc::<[u8]>::new_uninit_slice(len);
        // SAFETY: the fresh, disjoint frame receives exactly len bytes.
        let frame = unsafe {
            let dst = alloc::sync::Arc::get_mut(&mut payload).unwrap();
            dst.as_mut_ptr()
                .cast::<u8>()
                .copy_from_nonoverlapping(slot.data.add(HEADER), len);
            EthernetFrame(payload.assume_init(), 0)
        };
        self.complete(1, slot.id, 0);
        Ok(Some((header, frame)))
    }

    /// Supply one frame to the driver. False means wait for RX space.
    pub fn push_rx(&mut self, frame: &EthernetFrame) -> Result<bool> {
        self.push_record(frame, [0; HEADER])
    }
    pub(super) fn push_record(&mut self, frame: &EthernetFrame, tag: [u8; HEADER]) -> Result<bool> {
        let Some(slot) = self.front(0)? else {
            return Ok(false);
        };
        if !(14..=slot.len - HEADER).contains(&frame.0.len()) {
            return Err(NetError(90));
        }
        // SAFETY: only the validated, posted receive slot is written.
        unsafe {
            slot.data.copy_from_nonoverlapping(tag.as_ptr(), HEADER);
            slot.data
                .add(HEADER)
                .copy_from_nonoverlapping(frame.0.as_ptr(), frame.0.len());
        }
        self.complete(0, slot.id, HEADER + frame.0.len());
        Ok(true)
    }
}
