// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware windows for accepted storage operations. The owning file,
//! page or journal keeps the result, never the submitting vCPU's stack.
use super::{active_cpus, time, trames_guest_cpu, word, DIRECT};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::mem::size_of;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use trames_shared::{state::Slot, Published};
use trames_vfs::{
    disk_provider::device::{Channel, Packet, Payload, Remote, Request, Submission, VERSION},
    Errno, Vfs,
};

const PAGE_LANE: usize = 8192;
// The grant, not vCPU affinity or a machine word, bounds outstanding IO.
// Submission and completion maps occupy separate words before the payload.
struct Lanes {
    slots: Box<[Slot<Option<Arc<Submission>>>]>,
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
    fn reserve(&self, cpu: usize, operation: &Arc<Submission>) -> Result<usize, Arc<Submission>> {
        let mut busy = None;
        let start = cpu * self.slots.len() / active_cpus();
        for index in (start..self.slots.len()).chain(0..start) {
            if self.slots[index].with(|slot| match slot {
                Some(peer) => {
                    busy.get_or_insert_with(|| peer.clone());
                    false
                }
                None => {
                    *slot = Some(operation.clone());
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
/// Session has stopped its producers. Join every accepted request before
/// closing the event source or issuing the final synchronous checkpoint.
pub(super) fn quiesce() -> trames_shared::io::Result<()> {
    running(false);
    if let Some(lanes) = LANES.get() {
        for lane in &lanes.slots {
            let active = lane.with(|slot| slot.clone());
            if let Some(request) = active {
                trames_shared::EmbeddingWait::new()?.resource(request.as_ref())?;
            }
        }
    }
    Ok(())
}

struct Reply {
    lane: &'static Slot<Option<Arc<Submission>>>,
    request: Arc<Submission>,
}
impl Drop for Reply {
    fn drop(&mut self) {
        // Accepted writes also settle on executor teardown. The lane is
        // visible to quiesce until all inode-side effects are published.
        self.request.settle(|| drop(self.lane.replace(None)));
    }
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
            let Some(operation) = lane.with(|slot| slot.clone()) else {
                continue;
            };
            let packet = lanes.packet(index);
            // SAFETY: completion transferred the entire window back. Copy it
            // once, then execute any inode work outside interrupt handling.
            let completed = unsafe {
                operation.complete(
                    packet.read_volatile(),
                    core::slice::from_raw_parts(packet.add(1).cast::<u8>(), operation.length()),
                )
            };
            if completed {
                let reply = Reply {
                    lane,
                    request: operation,
                };
                if reply.request.deferred() {
                    if let Some(executor) = trames_shared::executors() {
                        let _ = executor.submit(Box::new(move || drop(reply)));
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Board {
    start: usize,
    stride: usize,
}
impl Board {
    fn publish(&self, lanes: &Lanes, cpu: usize, group: usize, bits: u64) {
        if lanes.flags(group).fetch_or(bits, Ordering::Release) != 0 {
            return;
        }
        // SAFETY: zero on the current CPU's control window signals the
        // monitor to collect the ready bitmap. The host swaps whole words.
        let control = (self.start + self.stride * cpu) as *mut Packet;
        unsafe { control.write_volatile(Packet::default()) };
        #[cfg(session_write_probe)]
        super::LOCAL[cpu].disk_calls.fetch_add(1, Ordering::Relaxed);
        time::notify_disk();
    }
}
impl Channel for Board {
    fn async_pages(&self) -> bool {
        RUNNING.load(Ordering::Acquire) && LANES.get().is_some()
    }
    fn async_writes(&self) -> bool {
        self.async_pages() && word(49) == 0x54524d5357525433
    }
    fn submit(
        &self,
        request: Request,
        input: &[u8],
        operation: Arc<Submission>,
    ) -> Result<(), Arc<Submission>> {
        let cpu = trames_guest_cpu();
        let len = operation.length();
        let lanes = LANES.get().unwrap();
        assert!(len <= PAGE_LANE - size_of::<Packet>() && (input.is_empty() || input.len() == len));
        let index = lanes.reserve(cpu, &operation)?;
        // SAFETY: reserve transferred the packet and its payload to us.
        unsafe {
            let packet = lanes.packet(index);
            if !input.is_empty() {
                core::ptr::copy_nonoverlapping(input.as_ptr(), packet.add(1).cast::<u8>(), len);
            }
            packet.write_volatile(Packet {
                request,
                length: len as u64,
                error: 5,
                reply: [0; 3],
            });
        }
        self.publish(lanes, cpu, index / 64, 1 << (index % 64));
        Ok(())
    }
    fn submit_reads(&self, reads: &[Arc<Submission>]) -> Result<usize, Arc<Submission>> {
        let cpu = trames_guest_cpu();
        let lanes = LANES.get().unwrap();
        let first = lanes.reserve(cpu, &reads[0])?;
        // One release and at most one doorbell for the entire prefix.
        // A concurrent reader owns its slots until the original replies.
        let group = first / 64;
        let limit = lanes.slots.len().min((group + 1) * 64);
        let mut bits = 0u64;
        for (index, read) in (first..limit).zip(reads) {
            if index != first
                && !lanes.slots[index].with(|slot| {
                    if slot.is_some() {
                        return false;
                    }
                    *slot = Some(read.clone());
                    true
                })
            {
                break;
            }
            // SAFETY: all selected slots are still private to this submitter.
            unsafe {
                lanes.packet(index).write_volatile(Packet {
                    request: read.request(),
                    length: read.length() as u64,
                    error: 5,
                    reply: [0; 3],
                });
            }
            bits |= 1 << (index % 64);
        }
        self.publish(lanes, cpu, group, bits);
        Ok(bits.count_ones() as usize)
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
// Interrupt routing is set up before root() publishes LANES. Use the
// immutable monitor grant here, including on a disk-only offline boot.
pub(super) fn has_async_lanes() -> bool {
    word(44) == 0x54524d5350475232
}
pub(super) fn initialize() -> bool {
    word(26) == 1
}
fn checked_board() -> Result<Board, Box<dyn core::error::Error>> {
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
            .checked_mul(active_cpus() as u64)
            .and_then(|n| start.checked_add(n))
            .is_none_or(|end| end > limit)
    {
        return Err("invalid disk grant".into());
    }
    if has_async_lanes() {
        let base = start + stride * active_cpus() as u64;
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
    Ok(Board {
        start: (DIRECT + start) as usize,
        stride: stride as usize,
    })
}

#[cfg(session_product)]
pub(super) fn grants() -> Result<
    impl Iterator<Item = Arc<dyn trames_vfs::fuse::NativeFilesystem>>,
    Box<dyn core::error::Error>,
> {
    let board = checked_board()?;
    Ok((0..word(59)).map(move |index| {
        Arc::new(Export { board, index }) as Arc<dyn trames_vfs::fuse::NativeFilesystem>
    }))
}

pub(super) fn root() -> Result<(Vfs, Option<Remote>), Box<dyn core::error::Error>> {
    let board = checked_board()?;
    let remote = Remote::attach(Arc::new(board), initialize())?;
    let publish = initialize().then(|| remote.clone());
    Ok((
        Vfs::open_store(Box::new(remote), Default::default())?,
        publish,
    ))
}

pub(super) fn attach_exports(root: &mut Vfs) -> Result<(), Box<dyn core::error::Error>> {
    if !present() || word(59) == 0 {
        return Ok(());
    }
    // root() checked the synchronous window before the store was opened.
    let board = Board {
        start: (DIRECT + word(24)) as usize,
        stride: word(25) as usize,
    };
    root.set_runtime_info(1, Default::default());
    for index in 0..word(59) {
        let export = Export { board, index };
        let mut target = alloc::vec![0; 4096];
        let [length, readonly, _] =
            board.exchange(Request::export(index, 0, 0, 0), Payload::Read(&mut target))?;
        target.truncate(length as usize);
        if !target.starts_with(b"/") || target == b"/" || target.contains(&0) || readonly > 1 {
            return Err("invalid directory export".into());
        }
        trames_vfs::rootfs::mkdirs(root, &target)?;
        root.mount_native(&target, readonly != 0, Arc::new(export))?;
    }
    Ok(())
}

pub(super) fn running(active: bool) {
    RUNNING.store(active, Ordering::Release);
    #[cfg(session_write_probe)]
    if present() {
        // SAFETY: diagnostic word 50 is reserved in the aligned, resident
        // board header. The monitor only observes it during disk exits.
        let phase = unsafe { &*(super::HEADER as *const AtomicU64).add(50) };
        phase.store(if active { 1 } else { 2 }, Ordering::Release);
    }
}

// The VFS owns mount lifetime, lookup counts and open handles. One native
// FUSE operation crosses the device boundary, with no host paths in RAM.
struct Export {
    board: Board,
    index: u64,
}
impl trames_vfs::fuse::NativeFilesystem for Export {
    fn request(&self, op: u32, node: u64, body: &[u8]) -> Result<Vec<u8>, Errno> {
        let reply = if matches!(op, 15 | 28) {
            u32::from_le_bytes(body.get(16..20).ok_or(Errno(22))?.try_into().unwrap()) as usize
        } else {
            4096
        };
        #[cfg(session_product)]
        let reply = trames_vfs::grant_reply_capacity(op, body).unwrap_or(reply);
        let size = body.len().max(reply);
        if size > self.board.max_payload() {
            return Err(Errno(7));
        }
        let mut buf = Vec::new();
        buf.try_reserve_exact(size).map_err(|_| Errno(12))?;
        buf.extend_from_slice(body);
        buf.resize(size, 0);
        let [length, _, _] = self.board.exchange(
            Request::export(self.index, op, node, body.len()),
            Payload::Exchange(&mut buf),
        )?;
        buf.truncate(length as usize);
        Ok(buf)
    }
}
