// SPDX-License-Identifier: GPL-3.0-or-later
//! Synchronous control calls and independently owned cold page reads.
//! Pending reads occupy a device lane, never a task stack or user buffer.
use super::{time, trames_guest_cpu, word, CPUS, DIRECT};
use alloc::{boxed::Box, sync::Arc};
use core::mem::size_of;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use trames_shared::{state::Slot, Published};
use trames_vfs::{
    disk_provider::device::{Channel, Packet, PageRead, Payload, Remote, Request, VERSION},
    Errno, Vfs,
};

const PAGE_LANE: usize = 8192;
type Lanes = [Slot<Option<Arc<PageRead>>>; CPUS];
static LANES: Published<Lanes> = Published::new();
static RUNNING: AtomicBool = AtomicBool::new(false);
pub(super) fn running(active: bool) {
    RUNNING.store(active, Ordering::Release);
}

fn page_window(cpu: usize) -> *mut Packet {
    ((DIRECT + word(42)) as usize + cpu * PAGE_LANE) as *mut Packet
}

pub(super) fn interrupt() {
    let Some(lanes) = LANES.get() else { return };
    // SAFETY: the grant dedicates this aligned word to completion bits.
    let bits = unsafe { &*(super::HEADER as *const AtomicU64).add(43) };
    let mut done = bits.swap(0, Ordering::Acquire);
    while done != 0 {
        let cpu = done.trailing_zeros() as usize;
        done &= done - 1;
        let Some(lane) = lanes.get(cpu) else { continue };
        let Some(read) = lane.with(|slot| slot.clone()) else {
            continue;
        };
        let packet = page_window(cpu);
        // SAFETY: acquire transfers the lane back. A new read cannot
        // obtain it until the completed bytes have been copied out.
        unsafe {
            read.finish(
                packet.read_volatile(),
                core::slice::from_raw_parts(packet.add(1).cast::<u8>(), read.length()),
            );
        }
        drop(lane.replace(None));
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
        let lane = &LANES.get().unwrap()[cpu];
        lane.with(|slot| {
            if let Some(other) = slot {
                return Err(other.clone());
            }
            *slot = Some(read);
            Ok(())
        })?;
        let control = (self.start + self.stride * cpu) as *mut Packet;
        // SAFETY: exclusive until submission. Zero is reserved as a kick
        // in the synchronous window. No borrowed data enters the request.
        unsafe {
            page_window(cpu).write_volatile(Packet {
                request,
                length: len as u64,
                error: 5,
                reply: [0; 3],
            });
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
    if word(44) == 0x54524d5350475231 {
        let base = start + stride * CPUS as u64;
        if word(42) != base || CPUS > 64 || limit - base < (CPUS * PAGE_LANE) as u64 {
            return Err("invalid page read grant".into());
        }
        assert!(LANES.set(core::array::from_fn(|_| Slot::new(None))).is_ok());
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
