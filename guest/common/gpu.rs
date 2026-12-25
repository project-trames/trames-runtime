// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-CPU windows are synchronous. Dedicated coherent buffers use
//! independently retained whole RAM pages until the driver's last release.
use super::{active_cpus, time, trames_guest_cpu, word, DIRECT, LOW};
use alloc::{sync::Arc, vec::Vec};
use trames_shared::{display_wire as wire, Published};
use trames_vulkan::transport::{Channel, Connector, Packet, HEADER, VERSION};

static DEVICE: Published<Arc<Connector>> = Published::new();
static RING: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static CONSUMER: wire::WakeConsumer = wire::WakeConsumer::new();

use core::alloc::Layout;
use core::sync::atomic::{AtomicU64, Ordering};
use trames_memory::SharedMapping;
use trames_shared::{collections::CatalogMap, state::Catalog};

struct Pages(usize, Layout);
impl Drop for Pages {
    fn drop(&mut self) {
        // SAFETY: last mapping, CPU and device references have all retired.
        unsafe { alloc::alloc::dealloc(self.0 as *mut u8, self.1) }
    }
}
struct Board {
    next: AtomicU64,
    retained: Catalog<CatalogMap<u64, SharedMapping>>,
    start: usize,
    stride: usize,
}
impl Board {
    fn dma_offset(ptr: *const u8, len: usize) -> Option<u64> {
        if len == 0 {
            return None;
        }
        let offset = (ptr as u64).checked_sub(DIRECT)?;
        let floor = word(5);
        let limit = super::arena::growth::granted() as u64;
        if offset < floor || offset.checked_add(len as u64).is_none_or(|end| end > limit) {
            return None;
        }
        Some(offset)
    }
}
impl Channel for Board {
    fn offer(&self, len: usize) -> Option<(u64, u64, SharedMapping)> {
        if len == 0 || !len.is_multiple_of(4096) || len > self.capacity() {
            return None;
        }
        let layout = Layout::from_size_align(len, 4096).ok()?;
        // SAFETY: only initialized pages are offered. A scattered virtual
        // allocation cannot be pinned as a contiguous monitor interval.
        let base = unsafe { alloc::alloc::alloc_zeroed(layout) };
        if base.is_null() {
            return None;
        }
        let owner = Pages(base as usize, layout);
        let offset = Self::dma_offset(base, len)?;
        let token = self
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .ok()?;
        // SAFETY: stable page-aligned storage with independent device and
        // mm references. A release message removes only the device reference.
        let memory = unsafe { SharedMapping::from_allocation(base, len, owner) };
        self.retained.edit(|all| {
            all.insert(token, memory.clone());
        });
        Some((token, offset, memory))
    }
    fn retire(&self, token: u64) {
        drop(self.retained.edit(|all| all.remove(&token)));
    }
    fn capacity(&self) -> usize {
        super::arena::growth::granted()
    }
    fn exchange(&self, p: &mut Packet, input: &[u8]) -> Result<Vec<u8>, i32> {
        let header = (self.start + self.stride * trames_guest_cpu()) as *mut Packet;
        // SAFETY: one stack per CPU, no scheduling point or reentrant
        // interrupt handler in this transaction. The monitor may only
        // access this grant while the CPU has stopped at the doorbell.
        unsafe {
            let data =
                core::slice::from_raw_parts_mut(header.add(1).cast::<u8>(), self.stride - HEADER);
            p.transfer(input, self.capacity(), data, |packet, window| {
                header.write_volatile(*packet);
                time::notify_gpu(window.as_mut_ptr());
                *packet = header.read_volatile();
            })
        }
    }
    fn exchange_dma(
        &self,
        p: &mut Packet,
        input: &[u8],
        expected_out: usize,
    ) -> Result<Vec<u8>, i32> {
        let header = (self.start + self.stride * trames_guest_cpu()) as *mut Packet;
        // SAFETY: one stack per CPU; the calling vCPU is stopped at the
        // doorbell for the entire synchronous transfer, keeping supervisor
        // heap DMA buffers valid and exclusive until return.
        unsafe {
            let data =
                core::slice::from_raw_parts_mut(header.add(1).cast::<u8>(), self.stride - HEADER);
            p.transfer_dma(
                input,
                expected_out,
                self.capacity(),
                data,
                Self::dma_offset,
                |packet, window| {
                    header.write_volatile(*packet);
                    time::notify_gpu(window.as_mut_ptr());
                    *packet = header.read_volatile();
                },
            )
        }
    }
}
fn deliver_wake_item(device: &Connector, item: wire::WakeItem) {
    if item.flags == wire::WAKE_FLAG_RETIRE_RAM {
        device.retire_ram(item.token);
    } else if item.flags & wire::WAKE_FLAG_DONE != 0 {
        // Video tokens are reserved from the same monotonic namespace but
        // have no Vulkan job bell. Never steal a Vulkan completion.
        if !device
            .events()
            .complete(item.token, item.value, item.clean_device)
        {
            super::video::complete(item.token, item.value as i64);
        }
    } else if !device.events().deliver(item.token) {
        super::display::release(item.token);
    }
}
pub(super) fn connector() -> Option<Arc<Connector>> {
    DEVICE.get().cloned()
}
pub(super) fn enabled() -> bool {
    word(32) == VERSION
}
pub(super) fn interrupt() {
    if let Some(device) = DEVICE.get() {
        use core::sync::atomic::{AtomicU64, Ordering};
        // SAFETY: the monitor reserves aligned word 35 as an atomic
        // completion bitmap. No other device or ordinary RAM uses it.
        let bits = unsafe { &*(super::HEADER as *const AtomicU64).add(35) };
        if bits.load(Ordering::Relaxed) != 0 {
            let ready = bits.swap(0, Ordering::Acquire);
            if ready & 1 != 0 && word(36) != 0 && word(37) == 0 {
                super::display::retire();
            }
            device.interrupt(ready);
        }
        let ring_addr = RING.load(Ordering::Acquire);
        if ring_addr != 0 {
            // SAFETY: attach validated the exclusive 2-page WakeRing after gpu_windows.
            let ring = unsafe { &*(ring_addr as *const wire::WakeRing) };
            CONSUMER.service(ring, |items, spill| {
                for &item in items {
                    deliver_wake_item(device, item);
                }
                if spill {
                    if let Ok((_, raw)) = device.display(wire::OVERFLOW, 0, &mut [0; 16], &[]) {
                        for chunk in raw.chunks_exact(wire::WAKE_RECORD_BYTES) {
                            if let Some(item) = wire::WakeItem::from_le_bytes(chunk) {
                                deliver_wake_item(device, item);
                            }
                        }
                    }
                }
            });
        }
        let offset = word(37).max(word(39));
        if offset != 0 {
            // SAFETY: attach validated the adjacent, exclusive event page
            // and the monitor owns the release side of summary word 38.
            let groups = unsafe { &*(super::HEADER as *const AtomicU64).add(38) };
            if groups.load(Ordering::Relaxed) != 0 {
                let pending = groups.swap(0, Ordering::Acquire);
                let page = unsafe {
                    &*((DIRECT + offset) as *const trames_shared::display_wire::EventPage)
                };
                let deliver = |id| {
                    if !device.events().deliver(id) {
                        super::display::release(id);
                    }
                };
                page.take(pending, deliver);
                if pending & (1 << wire::SPILL) != 0 {
                    if let Ok((_, ids)) = device.display(wire::OVERFLOW, 0, &mut [0; 16], &[]) {
                        for chunk in ids.chunks_exact(8) {
                            deliver(u64::from_le_bytes(chunk.try_into().unwrap()));
                        }
                    }
                }
            }
        }
    }
}
pub(super) fn attach() -> Option<Arc<Connector>> {
    if !enabled() {
        return None;
    }
    let start = word(33);
    let stride = word(34);
    let limit = if word(27) != 0 {
        word(28)
    } else if word(19) != 0 {
        word(20)
    } else {
        word(5)
    };
    let end = start.checked_add(stride.checked_mul(active_cpus() as u64)?)?;
    let ring = word(40);
    let region_end = if ring != 0 {
        if ring != end {
            return None;
        }
        end.checked_add(wire::WAKE_RING_BYTES as u64)?
    } else {
        end
    };
    // Display and GPU negotiate independently but share one page.
    let page = word(37).max(word(39));
    if page != 0
        && ((word(37) != 0 && (word(36) != wire::VERSION || word(37) != page))
            || (word(39) != 0 && word(39) != page)
            || page.checked_add(4096)? != start)
    {
        return None;
    }
    if start % 4096 != 0
        || stride % 4096 != 0
        || stride < 4096
        || (if page == 0 { start } else { page }) < word(3).checked_add(word(4))?
        || region_end > limit
        || limit > word(5)
        || region_end > LOW
        || region_end > word(2)
    {
        return None;
    }
    if ring != 0 {
        let addr = (DIRECT + ring) as usize;
        // SAFETY: validated exclusive 2-page WakeRing reserved by the monitor.
        unsafe { &*(addr as *const wire::WakeRing) }.activate();
        RING.store(addr, core::sync::atomic::Ordering::Release);
    }
    let connector = Arc::new(Connector::new(
        Arc::new(Board {
            next: AtomicU64::new(1),
            retained: Catalog::new(Default::default()),
            start: (DIRECT + start) as usize,
            stride: stride as usize,
        }),
        word(39) != 0 || ring != 0,
    ));
    DEVICE.set(connector.clone()).ok()?;
    Some(connector)
}
