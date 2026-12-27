// SPDX-License-Identifier: GPL-3.0-or-later
//! Private supervisor DMA windows. A doorbell hands the calling CPU's lane
//! to the monitor until return. Driver jobs and contexts outlive the lane.
//! No pointer, OS descriptor, or Rust object crosses the boundary.
use alloc::vec::Vec;
use core::mem::size_of;

#[cfg(not(target_os = "none"))]
mod host;
#[cfg(not(target_os = "none"))]
pub use host::{GuestRam, Lane, Service};
#[cfg(not(target_os = "none"))]
pub use trames_audio::bridge::Bridge as AudioBridge;
#[cfg(any(test, target_os = "none"))]
mod batch;
#[cfg(any(test, target_os = "none"))]
mod events;
#[cfg(any(test, target_os = "none"))]
mod fences;
#[cfg(any(test, target_os = "none"))]
pub use events::{Events, Routes};
#[cfg(any(test, target_os = "none"))]
mod guest;
#[cfg(any(test, target_os = "none"))]
mod reply;
#[cfg(any(test, target_os = "none"))]
mod snapshot;
#[cfg(any(test, target_os = "none"))]
pub use guest::{Channel, Connector};

// The supervisor and monitor are deployed as one unit. Batch, DMA,
// client IDs and local fence facts are part of this wire version.
pub const VERSION: u64 = 0x54524d53564b3033;
const OPEN: u64 = 1;
const CALL: u64 = 2;
const POLL: u64 = 3;
const CANCEL: u64 = 4;
const CLOSE: u64 = 5;
const DRAIN: u64 = 6;
const DISPLAY: u64 = 7;
const VIDEO: u64 = 16;
const AUDIO: u64 = 17;
const DXG: u64 = 18;
const CALL_PLAN: u64 = 9;
const POLL_PLAN: u64 = 10;
const BATCH: u64 = 11;
const BATCH_CALL: u64 = 12;
const BATCH_CALL_PLAN: u64 = 13;
const BATCH_POLL: u64 = 14;
const BATCH_POLL_PLAN: u64 = 15;
// OPEN reports actual device facilities. args[1] is the host mapping
// granule for retained CPU views, args[2] the allocation budget.
const RETAINED_RAM: u64 = 1;
const QUEUE_EVENTS: u64 = 2;
const FENCE_WAITS: u64 = 4;

/// The ICD reserves complete Guest pages with the same intra-page offset
/// as VkDeviceMemory. Only the backing allocation needs host-page padding.
pub(crate) fn map_span(offset: u64, len: u64, address: u64) -> Option<(u64, u64)> {
    let page = trames_memory::PAGE_SIZE;
    let pad = offset % page;
    if len == 0 || address % page != pad {
        return None;
    }
    let base = address - pad;
    let span = len.checked_add(pad)?.checked_next_multiple_of(page)?;
    base.checked_add(span)?;
    Some((base, span))
}
fn queue_call(op: u64) -> bool {
    matches!(op, 52 | 56 | 120 | 271)
}
pub(crate) const MAP_SHARED: u64 = 0x5348_4152_4544;
const CLIENT_ID_BIT: u64 = 1 << 63;
const DMA_FLAG: u64 = 1 << 63;
const DMA_OUT_WRITTEN: u64 = 1;
const DMA_DESC_BYTES: usize = 32;
const RECEIVING: u64 = 3;
const DONE: u64 = 1;
const PENDING: u64 = 2;
const NEED_MAPPINGS: u64 = 4;
const MAX_BATCH_ITEMS: usize = 512;
#[cfg(any(target_os = "none", test))]
const BATCH_BYTE_LIMIT: usize = 256 * 1024;
const LOST: u64 = (-4i64) as u64;
#[cfg(not(target_os = "none"))]
const INVALID: u64 = (-13i64) as u64;
#[cfg(not(target_os = "none"))]
const UNSUPPORTED: u64 = (-8i64) as u64;
const OOM: u64 = (-1i64) as u64;
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Packet {
    version: u64,
    action: u64,
    context: u64,
    job: u64,
    operation: u64,
    args: [u64; 16],
    offset: u64,
    input: u64,
    output: u64,
    status: u64,
    value: u64,
    // PENDING: relative deadline. DONE: device id
    // with no outstanding coherent writeback, or MAX for no assurance.
    deadline_ns: u64,
}
pub const HEADER: usize = size_of::<Packet>();
#[cfg(not(target_os = "none"))]
impl Packet {
    fn finish(&mut self, value: u64) {
        self.status = DONE;
        self.value = value;
    }
}

fn word(data: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        data.get(offset..offset.checked_add(8)?)?.try_into().ok()?,
    ))
}
/// Records can be unaligned. Check the complete record before using its
/// virtual address as an offset into the caller's own buffers.
fn record(data: &[u8]) -> Option<(u64, &[u8], &[u8])> {
    let address = word(data, 0)?;
    let length = word(data, 8)?;
    address.checked_add(length)?;
    let (bytes, tail) = data
        .get(16..)?
        .split_at_checked(usize::try_from(length).ok()?)?;
    Some((address, bytes, tail))
}
fn append(out: &mut Vec<u8>, capacity: usize, address: u64, len: usize) -> Option<&mut [u8]> {
    address.checked_add(len as u64)?;
    let needed = len.checked_add(16)?;
    if needed > capacity.checked_sub(out.len())? {
        return None;
    }
    out.try_reserve(needed).ok()?;
    out.extend_from_slice(&address.to_le_bytes());
    out.extend_from_slice(&(len as u64).to_le_bytes());
    let at = out.len();
    out.resize(at + len, 0);
    Some(&mut out[at..])
}

/// Operations that produce no guest-memory output, never suspend as PENDING,
/// never carry display/image capabilities, and never introduce new coherent
/// GPU producers. Both endpoints enforce this exact allowlist.
pub(super) fn batchable_prefix(op: u64) -> bool {
    crate::protocol::records_only(op)
        || matches!(
            op,
            12 | 15
                | 16
                | 18
                | 22
                | 24
                | 26
                | 28
                | 30
                | 33
                | 35
                | 37
                | 38
                | 39
                | 40
                | 49
                | 50
                | 53
                | 55
                | 61
                | 63
                | 65
                | 67
                | 69
                | 88
                | 93
                | 113
                | 116
                | 128
                | 139
                | 209
                | 216
                | 219
                | 221
                | 231
                | 250
                | 276
                | 277
        )
}

/// Validates whether a batch prefix item (op + args) is permitted.
/// Client-assigned handle creators (`11` CreateBuffer, `127` CreateBufferView)
/// are permitted only when carrying a `CLIENT_ID_BIT` handle in `args[15]` and
/// a cleared output pointer so they produce zero guest output in the batch.
#[cfg(any(not(target_os = "none"), test))]
pub(super) fn batchable_item(op: u64, args: &[u64; 16]) -> bool {
    match op {
        11 => args[3] == 0 && args[15] & CLIENT_ID_BIT != 0,
        127 => args[5] == 0 && args[15] & CLIENT_ID_BIT != 0,
        _ => batchable_prefix(op),
    }
}

#[cfg(any(target_os = "none", test))]
fn append_batch_item(
    out: &mut Vec<u8>,
    capacity: usize,
    op: u64,
    args: &[u64; 16],
    data: &[u8],
) -> bool {
    let Some(needed) = data.len().checked_add(18 * 8) else {
        return false;
    };
    if needed > capacity.saturating_sub(out.len()) || out.try_reserve(needed).is_err() {
        return false;
    }
    out.extend_from_slice(&op.to_le_bytes());
    for word in args {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(&(data.len() as u64).to_le_bytes());
    out.extend_from_slice(data);
    true
}

#[cfg(not(target_os = "none"))]
pub(super) struct BatchItem<'a> {
    pub(super) op: u64,
    pub(super) args: [u64; 16],
    pub(super) payload: &'a [u8],
}

#[cfg(not(target_os = "none"))]
fn next_batch_item(data: &[u8]) -> Option<(BatchItem<'_>, &[u8])> {
    let op = word(data, 0)?;
    let mut args = [0u64; 16];
    for (i, dst) in args.iter_mut().enumerate() {
        *dst = word(data, 8 + i * 8)?;
    }
    let len = usize::try_from(word(data, 17 * 8)?).ok()?;
    let (payload, tail) = data.get(18 * 8..)?.split_at_checked(len)?;
    Some((BatchItem { op, args, payload }, tail))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DmaDesc {
    in_offset: u64,
    in_len: u64,
    out_offset: u64,
    out_cap: u64,
}
impl DmaDesc {
    #[cfg(any(target_os = "none", test))]
    fn write_to(self, dst: &mut [u8]) {
        dst[0..8].copy_from_slice(&self.in_offset.to_le_bytes());
        dst[8..16].copy_from_slice(&self.in_len.to_le_bytes());
        dst[16..24].copy_from_slice(&self.out_offset.to_le_bytes());
        dst[24..32].copy_from_slice(&self.out_cap.to_le_bytes());
    }
    #[cfg(not(target_os = "none"))]
    fn read_from(src: &[u8]) -> Option<Self> {
        Some(Self {
            in_offset: word(src, 0)?,
            in_len: word(src, 8)?,
            out_offset: word(src, 16)?,
            out_cap: word(src, 24)?,
        })
    }
}

/// A turn transfers at most one window in each direction. Large requests
/// wrap the window only after the other endpoint has consumed that part.
/// The driver sees one immutable command, and is never replayed to drain
/// the result. Keep even the partial transaction on the original CPU.
#[cfg(any(target_os = "none", test))]
impl Packet {
    #[cfg(test)]
    pub fn transfer(
        &mut self,
        input: &[u8],
        limit: usize,
        window: &mut [u8],
        notify: impl FnMut(&mut Self, &mut [u8]),
    ) -> Result<Vec<u8>, i32> {
        // SAFETY: no DMA descriptors can be issued.
        unsafe { self.transfer_dma(input, 0, limit, window, |_, _| None, notify) }
    }

    /// Use single-exit DMA descriptors whenever
    /// the payload exceeds the fixed window and `dma_offset` validates the
    /// Guest supervisor buffer in contiguous RAM.
    ///
    /// # Safety
    /// Offsets must identify the supplied buffers for the synchronous call.
    /// The endpoint must finish all DMA before returning and only acknowledge
    /// DMA_OUT_WRITTEN after initializing the reported output (the remaining
    /// suffix for DRAIN). It must never read uninitialized output storage.
    pub unsafe fn transfer_dma(
        &mut self,
        input: &[u8],
        expected_out: usize,
        limit: usize,
        window: &mut [u8],
        dma_offset: impl Fn(*const u8, usize) -> Option<u64>,
        mut notify: impl FnMut(&mut Self, &mut [u8]),
    ) -> Result<Vec<u8>, i32> {
        if input.len() > limit || input.len() as u64 != self.input || window.is_empty() {
            return Err(-1);
        }
        let mut pre_out = Vec::new();
        let out_dma = if expected_out > window.len()
            && expected_out <= limit
            && window.len() >= DMA_DESC_BYTES
            && pre_out.try_reserve_exact(expected_out).is_ok()
        {
            dma_offset(pre_out.as_mut_ptr(), expected_out)
        } else {
            None
        };
        let in_dma = if input.len() > window.len() && window.len() >= DMA_DESC_BYTES {
            dma_offset(input.as_ptr(), input.len())
        } else {
            None
        };
        let used_dma_call = in_dma.is_some()
            || (out_dma.is_some()
                && input
                    .len()
                    .checked_add(DMA_DESC_BYTES)
                    .is_some_and(|n| n <= window.len()));
        if used_dma_call {
            let desc = DmaDesc {
                in_offset: in_dma.unwrap_or(0),
                in_len: if in_dma.is_some() {
                    input.len() as u64
                } else {
                    0
                },
                out_offset: out_dma.unwrap_or(0),
                out_cap: if out_dma.is_some() {
                    expected_out as u64
                } else {
                    0
                },
            };
            desc.write_to(&mut window[..DMA_DESC_BYTES]);
            if in_dma.is_none() && !input.is_empty() {
                window[DMA_DESC_BYTES..DMA_DESC_BYTES + input.len()].copy_from_slice(input);
            }
            let base_action = self.action;
            self.action = base_action | DMA_FLAG;
            self.offset = 0;
            notify(self, window);
            self.action = base_action;
        } else {
            let mut at = 0;
            loop {
                let n = window.len().min(input.len() - at);
                window[..n].copy_from_slice(&input[at..at + n]);
                self.offset = at as u64;
                notify(self, window);
                at += n;
                if self.status != RECEIVING {
                    break;
                }
                if at == input.len() {
                    return Err(-4);
                }
            }
        }
        if self.version != VERSION
            || !matches!(self.status, DONE | PENDING | NEED_MAPPINGS)
            || self.output > limit as u64
        {
            return Err(-4);
        }
        let total = self.output as usize;
        if used_dma_call && out_dma.is_some() && self.offset == DMA_OUT_WRITTEN {
            if total > expected_out {
                return Err(-4);
            }
            // SAFETY: the synchronous write completed within the advertised
            // capacity, which is at most the successful reservation.
            unsafe { pre_out.set_len(total) };
            return Ok(pre_out);
        }
        drop(pre_out);
        let mut out = Vec::new();
        out.try_reserve_exact(total).map_err(|_| -1)?;
        if total != 0 {
            let first = window.len().min(total);
            out.extend_from_slice(&window[..first]);
            if first < total && window.len() >= DMA_DESC_BYTES {
                let rem = total - first;
                if let Some(off) = dma_offset(out.spare_capacity_mut().as_mut_ptr().cast(), rem) {
                    DmaDesc {
                        in_offset: 0,
                        in_len: 0,
                        out_offset: off,
                        out_cap: rem as u64,
                    }
                    .write_to(&mut window[..DMA_DESC_BYTES]);
                    let mut drain = *self;
                    drain.action = DRAIN | DMA_FLAG;
                    drain.offset = first as u64;
                    notify(&mut drain, window);
                    if drain.status != DONE
                        || drain.value != 0
                        || drain.output != self.output
                        || drain.offset != DMA_OUT_WRITTEN
                    {
                        return Err(-4);
                    }
                    // SAFETY: the prefix was copied above. The acknowledged
                    // drain initialized exactly the rest of this reservation.
                    unsafe { out.set_len(total) };
                    return Ok(out);
                }
            }
        }
        while out.len() < total {
            let mut drain = *self;
            drain.action = DRAIN;
            drain.offset = out.len() as u64;
            notify(&mut drain, window);
            if drain.status != DONE || drain.value != 0 || drain.output != self.output {
                return Err(-4);
            }
            let n = window.len().min(total - out.len());
            out.extend_from_slice(&window[..n]);
        }
        Ok(out)
    }
}
