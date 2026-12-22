// SPDX-License-Identifier: GPL-3.0-or-later
//! Synchronous control calls and independently owned cold page reads.
//! Pending reads occupy a device lane, never a task stack or user buffer.
use super::{time, trames_guest_cpu, word, CPUS, DIRECT};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::mem::size_of;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use trames_shared::{state::Slot, Published};
use trames_vfs::{
    disk_provider::device::{Channel, Packet, PageRead, Payload, Remote, Request, VERSION},
    Errno, Vfs,
};

const PAGE_LANE: usize = 8192;
// The grant, not vCPU affinity or a machine word, bounds outstanding IO.
// Submission and completion maps occupy separate words before the payload.
struct Lanes {
    slots: Box<[Slot<Option<Arc<PageRead>>>]>,
    base: usize,
    payload: usize,
    words: usize,
}
impl Lanes {
    fn flags(&self, word: usize) -> &AtomicU64 {
        // SAFETY: the negotiated bitmap region is aligned and permanently reserved.
        unsafe { &*(self.base as *const AtomicU64).add(word) }
    }
    fn packet(&self, index: usize) -> *mut Packet {
        (self.payload + index * PAGE_LANE) as *mut Packet
    }
    fn reserve(&self, cpu: usize, read: &Arc<PageRead>) -> Result<usize, Arc<PageRead>> {
        let mut busy = None;
        let start = cpu * self.slots.len() / CPUS;
        for index in (start..self.slots.len()).chain(0..start) {
            if self.slots[index].with(|slot| match slot {
                Some(peer) => {
                    busy.get_or_insert_with(|| peer.clone());
                    false
                }
                None => {
                    *slot = Some(read.clone());
                    true
                }
            }) {
                return Ok(index);
            }
        }
        Err(busy.expect("nonempty IO grant"))
    }
}
static LANES: Published<Lanes> = Published::new();
static RUNNING: AtomicBool = AtomicBool::new(false);
pub(super) fn running(active: bool) {
    RUNNING.store(active, Ordering::Release);
}

pub(super) fn interrupt() {
    let Some(lanes) = LANES.get() else { return };
    // SAFETY: the board posts a coalesced summary after publishing reply words.
    let summary = unsafe { &*(super::HEADER as *const AtomicU64).add(43) };
    if summary.swap(0, Ordering::Acquire) == 0 {
        return;
    }
    for group in 0..lanes.words {
        let mut done = lanes.flags(lanes.words + group).swap(0, Ordering::Acquire);
        while done != 0 {
            let index = group * 64 + done.trailing_zeros() as usize;
            done &= done - 1;
            let Some(lane) = lanes.slots.get(index) else {
                continue;
            };
            let Some(read) = lane.with(|slot| slot.clone()) else {
                continue;
            };
            let packet = lanes.packet(index);
            // SAFETY: completion transferred the entire window back. Release
            // its slot after copying, before waking anyone who may reuse it.
            let completed = unsafe {
                read.complete(
                    packet.read_volatile(),
                    core::slice::from_raw_parts(packet.add(1).cast::<u8>(), read.length()),
                )
            };
            drop(lane.replace(None));
            if completed {
                read.wake();
            }
        }
    }
}

struct Board {
    start: usize,
    stride: usize,
}
impl Channel for Board {
    fn async_pages(&self) -> bool {
        RUNNING.load(Ordering::Acquire) && LANES.get().is_some()
    }
    fn submit_page(&self, request: Request, read: Arc<PageRead>) -> Result<(), Arc<PageRead>> {
        let cpu = trames_guest_cpu();
        let len = read.length();
        let lanes = LANES.get().unwrap();
        let index = lanes.reserve(cpu, &read)?;
        let control = (self.start + self.stride * cpu) as *mut Packet;
        // SAFETY: exclusive until submission. Zero is reserved as a kick
        // in the synchronous window. No borrowed data enters the request.
        unsafe {
            lanes.packet(index).write_volatile(Packet {
                request,
                length: len as u64,
                error: 5,
                reply: [0; 3],
            });
            // The host swaps a whole word on receipt. A second producer
            // either joins that batch or owns the next doorbell.
            if lanes
                .flags(index / 64)
                .fetch_or(1 << (index % 64), Ordering::Release)
                != 0
            {
                return Ok(());
            }
            control.write_volatile(Packet::default());
        }
        #[cfg(session_write_probe)]
        super::LOCAL[cpu].disk_calls.fetch_add(1, Ordering::Relaxed);
        time::notify_disk();
        Ok(())
    }
    fn max_payload(&self) -> usize {
        self.stride - size_of::<Packet>()
    }
    fn exchange(&self, request: Request, mut payload: Payload<'_>) -> Result<[u64; 3], Errno> {
        let capacity = self.max_payload();
        let len = match &payload {
            Payload::None => 0,
            Payload::Read(b) | Payload::Exchange(b) => b.len(),
            Payload::Write(b) => b.len(),
        };
        if len > capacity {
            return Err(Errno(22));
        }
        let cpu = trames_guest_cpu();
        let header = (self.start + self.stride * cpu) as *mut Packet;
        // SAFETY: validated before publication. There is one active kernel
        // stack per CPU. No scheduler call, borrowed buffer or interrupt
        // handler can enter this device between publication and completion.
        // The monitor only accesses this CPU's window while it is stopped.
        unsafe {
            let data = header.add(1).cast::<u8>();
            if let Payload::Exchange(src) = &payload {
                core::ptr::copy_nonoverlapping(src.as_ptr(), data, len);
            } else if let Payload::Write(src) = &payload {
                core::ptr::copy_nonoverlapping(src.as_ptr(), data, len);
            }
            header.write_volatile(Packet {
                request,
                length: len as u64,
                error: 5,
                reply: [0; 3],
            });
            #[cfg(session_write_probe)]
            super::LOCAL[cpu]
                .disk_calls
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            time::notify_disk();
            let reply = header.read_volatile();
            if reply.error != 0 {
                return Err(Errno(u32::try_from(reply.error).unwrap_or(5)));
            }
            if let Payload::Read(dst) | Payload::Exchange(dst) = &mut payload {
                let n = reply.reply[0];
                if n > len as u64 {
                    return Err(Errno(5));
                }
                core::ptr::copy_nonoverlapping(data, dst.as_mut_ptr(), n as usize);
            }
            Ok(reply.reply)
        }
    }
}
pub(super) fn present() -> bool {
    word(23) != 0
}
pub(super) fn initialize() -> bool {
    word(26) == 1
}
pub(super) fn root() -> Result<(Vfs, Option<Remote>), Box<dyn core::error::Error>> {
    let start = word(24);
    let stride = word(25);
    let limit = if word(32) != 0 {
        word(33)
    } else if word(27) != 0 {
        word(28)
    } else if word(19) != 0 {
        word(20)
    } else {
        word(5)
    };
    if word(23) != VERSION
        || word(26) > 1
        || stride < 4096
        || stride % 4096 != 0
        || start % 4096 != 0
        || word(3).checked_add(word(4)).is_none_or(|n| start < n)
        || limit > word(5)
        || limit > word(2)
        || stride
            .checked_mul(CPUS as u64)
            .and_then(|n| start.checked_add(n))
            .is_none_or(|end| end > limit)
    {
        return Err("invalid disk grant".into());
    }
    if word(44) == 0x54524d5350475232 {
        let base = start + stride * CPUS as u64;
        let n = word(45) as usize;
        let words = n.div_ceil(64);
        let maps = (words * 16).next_multiple_of(4096);
        if word(42) != base
            || n == 0
            || n.checked_mul(PAGE_LANE)
                .and_then(|v| v.checked_add(maps))
                .is_none_or(|v| v as u64 > limit - base)
        {
            return Err("invalid page read grant".into());
        }
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(n)
            .map_err(|_| "page queue allocation")?;
        slots.resize_with(n, || Slot::new(None));
        let base = (DIRECT + base) as usize;
        assert!(LANES
            .set(Lanes {
                slots: slots.into_boxed_slice(),
                base,
                payload: base + maps,
                words
            })
            .is_ok());
    }
    let board = Board {
        start: (DIRECT + start) as usize,
        stride: stride as usize,
    };
    let remote = Remote::attach(Arc::new(board), initialize())?;
    let publish = initialize().then(|| remote.clone());
    Ok((
        Vfs::open_store(Box::new(remote), Default::default())?,
        publish,
    ))
}
