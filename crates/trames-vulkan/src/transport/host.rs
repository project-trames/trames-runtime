// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::{Backend, Budget, Context, Invocation, JobSubscription};
use alloc::{borrow::Cow, collections::BTreeMap, sync::Arc, sync::Weak};
use core::{sync::atomic::AtomicU64, sync::atomic::AtomicU8, sync::atomic::Ordering};
use std::sync::Mutex;
use trames_memory::{Access, CpuMemory, MemoryError, ADDRESS_LIMIT};
use trames_shared::time::Instant;
use trames_shared::{display_wire::WakeItem, IoSignal, IoWake};

/// Synchronous DMA ranges expire at doorbell return. An optional, separately
/// pinned allocation may instead remain live through driver destruction.
pub trait GuestRam: Send + Sync {
    /// Independent capability. The owner must retain RAM through the last
    /// driver reference and acknowledge retirement using the wake ring.
    fn supports_import(&self) -> bool {
        false
    }
    fn pin_buffer(
        &self,
        _token: u64,
        _offset: u64,
        _len: usize,
    ) -> Option<trames_memory::SharedMapping> {
        None
    }
    fn retained(&self, _token: u64) -> bool {
        false
    }
    fn read_range(&self, offset: u64, dst: &mut [u8]) -> bool;
    fn write_range(&self, offset: u64, src: &[u8]) -> bool;
}

/// The backend gets an immutable input image and an ordered write log. Even
/// a malformed list cannot access RAM outside the stopped CPU's window.
fn validate_records(mut tail: &[u8]) -> bool {
    while !tail.is_empty() {
        let Some((_, _, rest)) = record(tail) else {
            return false;
        };
        tail = rest;
    }
    true
}

struct Image<'a> {
    input: Cow<'a, [u8]>,
    output: Vec<u8>,
    capacity: usize,
}
impl Image<'_> {
    // A map may read its freshly initialized baseline before returning.
    // Reconstruct even partially overwritten ranges in publication order.
    fn read_image(
        &self,
        address: u64,
        len: usize,
        mut out: Option<&mut [u8]>,
    ) -> Result<(), MemoryError> {
        let end = address
            .checked_add(len as u64)
            .ok_or(MemoryError::InvalidRange)?;
        let mut cursor = address;
        while cursor < end {
            let mut covered = cursor;
            for mut data in [self.input.as_ref(), self.output.as_slice()] {
                while let Some((base, bytes, rest)) = record(data) {
                    data = rest;
                    let left = base.max(cursor);
                    let right = (base + bytes.len() as u64).min(end);
                    if left >= right {
                        continue;
                    }
                    if left <= covered {
                        covered = covered.max(right)
                    }
                    if let Some(dst) = out.as_deref_mut() {
                        dst[(left - address) as usize..(right - address) as usize].copy_from_slice(
                            &bytes[(left - base) as usize..(right - base) as usize],
                        );
                    }
                }
            }
            if covered == cursor {
                return Err(MemoryError::Unmapped(cursor));
            }
            cursor = covered;
        }
        Ok(())
    }
}
impl CpuMemory for Image<'_> {
    fn mapped_at_or_after(&self, _: u64) -> bool {
        false
    }
    fn read(&self, address: u64, out: &mut [u8]) -> Result<(), MemoryError> {
        self.read_image(address, out.len(), Some(out))
    }
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        self.check(address, bytes.len(), Access::Write)?;
        append(&mut self.output, self.capacity, address, bytes.len())
            .ok_or(MemoryError::InvalidRange)?
            .copy_from_slice(bytes);
        Ok(())
    }
    fn check(&self, address: u64, len: usize, access: Access) -> Result<(), MemoryError> {
        match access {
            Access::Read => self.read_image(address, len, None),
            Access::Write
                if address != 0
                    && address < ADDRESS_LIMIT
                    && len as u64 <= ADDRESS_LIMIT - address
                    && len <= self.capacity =>
            {
                Ok(())
            }
            _ => Err(MemoryError::InvalidRange),
        }
    }
    fn check_translation(&self, address: u64) -> core::result::Result<(), MemoryError> {
        Err(MemoryError::Unmapped(address))
    }
    fn fetch_u32(&self, _: u64) -> core::result::Result<u32, MemoryError> {
        Err(MemoryError::InvalidRange)
    }
    fn instruction_identity(&self) -> (u64, u64, u64) {
        (0, 0, 0)
    }
    fn instruction_page_identity(
        &self,
        _: u64,
    ) -> core::result::Result<(u64, u64, u64), MemoryError> {
        Err(MemoryError::InvalidRange)
    }
    fn atomic_update<T>(
        &mut self,
        _: u64,
        _: usize,
        _: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> core::result::Result<T, MemoryError> {
        Err(MemoryError::InvalidRange)
    }
    fn exclusive_read(&mut self, _: u64, _: &mut [u8]) -> core::result::Result<u128, MemoryError> {
        Err(MemoryError::InvalidRange)
    }
    fn exclusive_write(
        &mut self,
        _: u64,
        _: &[u8],
        _: Option<u128>,
    ) -> core::result::Result<bool, MemoryError> {
        Err(MemoryError::InvalidRange)
    }
}

/// A monitor-owned lane is exclusive to one vCPU, even on partial turns.
/// Stale fragments cannot finish a previous caller's operation.
#[derive(Default)]
pub struct Lane {
    header: Option<Packet>,
    bytes: Vec<u8>,
    owner: u64,
    sent: usize,
}
impl Lane {
    fn copy_reply(&mut self, p: &mut Packet, window: &mut [u8]) {
        p.output = self.bytes.len() as u64;
        let n = window.len().min(self.bytes.len() - self.sent);
        window[..n].copy_from_slice(&self.bytes[self.sent..self.sent + n]);
        self.sent += n;
        if self.sent == self.bytes.len() {
            *self = Self::default()
        }
    }
}

// The driver can notify during subscribe or the deciding poll. Publish
// exactly once, and only if that poll actually left a job pending.
struct JobRoute {
    binding: Weak<Binding>,
    job: u64,
    op: u64,
}
struct JobWake {
    events: Arc<dyn trames_wayland::device::Events>,
    token: u64,
    state: AtomicU8,
    route: Option<JobRoute>,
}
impl JobWake {
    const FIRED: u8 = 1;
    const ARMED: u8 = 2;
    fn arrive(&self, bit: u8) {
        let previous = self.state.fetch_or(bit, Ordering::AcqRel);
        if !matches!(
            (previous, bit),
            (Self::FIRED, Self::ARMED) | (Self::ARMED, Self::FIRED)
        ) {
            return;
        }
        if let Some(route) = &self.route {
            let Some(binding) = route.binding.upgrade() else {
                return;
            };
            if matches!(route.op, 2 | 9 | 201 | 202) && self.complete_inline(&binding, route) {
                return;
            }
            if !self.current(&binding, route.job) {
                return;
            }
        }
        self.events.post(WakeItem::wake(self.token));
    }
    // A re-poll can arm a different subscription to the very same job.
    // Only the callback installed by that poll may consume its reply.
    fn current(&self, binding: &Binding, job: u64) -> bool {
        binding
            .jobs
            .lock()
            .unwrap()
            .get(&job)
            .is_some_and(|pending| pending.belongs_to(self))
    }
    fn complete_inline(&self, binding: &Binding, route: &JobRoute) -> bool {
        let call = binding.context.prepare_job(route.job);
        let Some(mut lease) = call.try_lock() else {
            return false;
        };
        if matches!(route.op, 201 | 202) && lease.clean_device() == u64::MAX {
            return false;
        }
        if !self.current(binding, route.job) {
            return true;
        }
        let mut empty = Image {
            input: Cow::Borrowed(&[]),
            output: Vec::new(),
            capacity: 0,
        };
        let Ok(Some(value)) = lease.poll(&mut empty, route.job) else {
            return false;
        };
        if !empty.output.is_empty() {
            return false;
        }
        let clean = lease.clean_device();
        let removed = {
            let mut jobs = binding.jobs.lock().unwrap();
            if jobs
                .get(&route.job)
                .is_some_and(|pending| pending.belongs_to(self))
            {
                jobs.remove(&route.job)
            } else {
                None
            }
        };
        drop(lease);
        if let Some(job) = removed {
            drop(job);
            self.events.post(WakeItem::done(self.token, value, clean));
        }
        true
    }
}
impl IoWake for JobWake {
    fn wake_io(&self, _: &Arc<IoSignal>) {
        self.arrive(Self::FIRED);
    }
}
struct PendingJob {
    op: u64,
    // IoSignal holds only a weak reference to its wake target.
    wake: Arc<JobWake>,
    _signal: Arc<IoSignal>,
    _subscription: JobSubscription,
}

impl PendingJob {
    fn belongs_to(&self, wake: &JobWake) -> bool {
        core::ptr::eq(self.wake.as_ref(), wake)
    }
}
// A single read-only capability. CPU mappings belong to the Guest, which
// reports a logical linear pitch independent of CoreVideo's native stride.
struct ImageFile(Arc<dyn trames_graphics::Image>);
struct VideoPlane(Arc<dyn trames_graphics::Image>);
// SAFETY: retain the real plane and forward only the original native texture.
// No host CPU access is exposed through this view.
unsafe impl trames_graphics::Image for VideoPlane {
    fn info(&self) -> trames_graphics::ImageInfo {
        let mut info = self.0.info();
        info.pitch = (u64::from(info.width) * u64::from(info.format.bytes())).next_multiple_of(64);
        info.size = info.pitch * u64::from(info.height);
        info
    }
    unsafe fn native_texture(
        &self,
        device: trames_graphics::NativeDevice,
    ) -> trames_shared::io::Result<Arc<trames_graphics::Texture>> {
        unsafe { self.0.native_texture(device) }
    }
}
impl trames_graphics::ImageFds for ImageFile {
    fn lookup(&self, fd: u32) -> trames_shared::io::Result<Arc<dyn trames_graphics::Image>> {
        if fd != 0 {
            return Err(trames_shared::io::Error::from_raw_os_error(9));
        }
        Ok(self.0.clone())
    }
    fn insert(&self, _: Arc<dyn trames_graphics::Image>) -> trames_shared::io::Result<u32> {
        Err(trames_shared::io::Error::from_raw_os_error(95))
    }
    fn close(&self, _: u32) {}
}
struct Binding {
    context: Context,
    // A subscription owns its signal through completion. Only table edits
    // are serialized. Never call the driver with the table locked.
    jobs: Mutex<BTreeMap<u64, PendingJob>>,
}
impl Drop for Binding {
    fn drop(&mut self) {
        self.jobs.get_mut().unwrap().clear();
        self.context.retire();
    }
}
// Only fully captured, result-only queue calls enter the board event loop.
// The next call on this context can finish the same entry before proceeding.
// Neither a borrowed DMA range nor a device lease survives the doorbell.
struct Submission {
    packet: Packet,
    binding: Arc<Binding>,
    input: Vec<u8>,
    _charge: crate::budget::Charge,
    run: std::sync::Once,
}
pub type DxgRequest = dyn Fn(u64, u64, &mut [u64; 16], &[u8], &mut Vec<u8>) -> u64 + Send + Sync;
pub struct Service {
    pub dxg: Option<Arc<DxgRequest>>,
    pub audio: trames_audio::bridge::Bridge,
    pub video: Option<trames_video::bridge::Bridge>,
    pub queue_kick: Option<extern "C" fn()>,
    queued: Mutex<BTreeMap<u64, Arc<Submission>>>,
    pub display: Option<trames_wayland::device::Device>,
    events: Arc<dyn trames_wayland::device::Events>,
    pub ram: Option<Arc<dyn GuestRam>>,
    budget: Budget,
    graphics: bool,
    next: AtomicU64,
    bindings: Mutex<BTreeMap<u64, Arc<Binding>>>,
    pub calls: AtomicU64,
    pub uploads: AtomicU64,
    pub downloads: AtomicU64,
    pub submissions: AtomicU64,
    pub queued_submissions: AtomicU64,
    pub recordings: AtomicU64,
    pub polls: AtomicU64,
    pub lost: AtomicU64,
}
impl Service {
    pub fn new(budget: Budget, events: Arc<dyn trames_wayland::device::Events>) -> Self {
        Self {
            budget,
            graphics: true,
            dxg: None,
            audio: Default::default(),
            video: None,
            queue_kick: None,
            queued: Default::default(),
            display: None,
            events,
            ram: None,
            next: AtomicU64::new(1),
            bindings: Default::default(),
            calls: Default::default(),
            uploads: Default::default(),
            downloads: Default::default(),
            submissions: Default::default(),
            queued_submissions: Default::default(),
            recordings: Default::default(),
            polls: Default::default(),
            lost: Default::default(),
        }
    }
    /// A desktop may allow SHM surfaces while denying access to the
    /// host graphics driver. Enforce this before allocating any context.
    pub fn restrict_to_display(&mut self) {
        self.graphics = false;
    }
    pub fn submit(&self, lane: &mut Lane, p: &mut Packet, data: &mut [u8]) {
        self.calls.fetch_add(1, Ordering::Relaxed);
        p.output = 0;
        p.deadline_ns = u64::MAX;
        p.finish(LOST);
        if p.version != VERSION || data.is_empty() {
            return;
        }
        let limit = self.budget.limit();
        let dma = p.action & DMA_FLAG != 0;
        if dma {
            let Some(ram) = &self.ram else {
                return;
            };
            if data.len() < DMA_DESC_BYTES {
                p.finish(INVALID);
                return;
            }
            let Some(desc) = DmaDesc::read_from(&data[..DMA_DESC_BYTES]) else {
                p.finish(INVALID);
                return;
            };
            let action = p.action & !DMA_FLAG;
            if action == DRAIN {
                if lane.sent == 0 || p.offset != lane.sent as u64 || lane.owner != p.context {
                    return;
                }
                let remaining = lane.bytes.len().saturating_sub(lane.sent);
                if desc.out_offset == 0
                    || desc.out_cap < remaining as u64
                    || !ram.write_range(desc.out_offset, &lane.bytes[lane.sent..])
                {
                    p.finish(INVALID);
                    return;
                }
                p.output = lane.bytes.len() as u64;
                p.offset = DMA_OUT_WRITTEN;
                *lane = Lane::default();
                p.finish(0);
                return;
            }
            *lane = Lane::default();
            p.offset = 0;
            p.action = action;
            if p.input > limit {
                p.finish(OOM);
                return;
            }
            let mut output = Vec::new();
            if desc.in_offset != 0 {
                if desc.in_len != p.input {
                    p.finish(INVALID);
                    return;
                }
                let len = match usize::try_from(desc.in_len) {
                    Ok(len) => len,
                    Err(_) => {
                        p.finish(OOM);
                        return;
                    }
                };
                let mut owned = Vec::new();
                if owned.try_reserve_exact(len).is_err() {
                    p.finish(OOM);
                    return;
                }
                owned.resize(len, 0);
                if !ram.read_range(desc.in_offset, &mut owned) {
                    p.finish(INVALID);
                    return;
                }
                self.dispatch(p, Cow::Owned(owned), &mut output);
            } else {
                let inline_cap = data.len() - DMA_DESC_BYTES;
                if desc.in_len != 0 || p.input > inline_cap as u64 {
                    p.finish(INVALID);
                    return;
                }
                let end = DMA_DESC_BYTES + p.input as usize;
                self.dispatch(p, Cow::Borrowed(&data[DMA_DESC_BYTES..end]), &mut output);
            }
            if desc.out_offset != 0 && output.len() as u64 <= desc.out_cap {
                if output.is_empty() || ram.write_range(desc.out_offset, &output) {
                    p.output = output.len() as u64;
                    p.offset = DMA_OUT_WRITTEN;
                    return;
                }
                p.finish(INVALID);
                p.output = 0;
                return;
            }
            lane.bytes = output;
            lane.owner = p.context;
            lane.copy_reply(p, data);
            return;
        }
        if p.action == DRAIN {
            if lane.sent == 0 || p.offset != lane.sent as u64 || lane.owner != p.context {
                return;
            }
            lane.copy_reply(p, data);
            p.finish(0);
            return;
        }
        let offset = p.offset;
        p.offset = 0;
        if offset == 0 {
            *lane = Lane::default();
        }
        if p.input > limit || offset > p.input {
            p.finish(OOM);
            return;
        }
        let n = data.len().min((p.input - offset) as usize);
        let mut output = Vec::new();
        if offset != 0 || n as u64 != p.input {
            if offset == 0 {
                lane.header = Some(*p)
            }
            if lane.header.as_ref() != Some(p) || lane.bytes.len() as u64 != offset || n == 0 {
                return;
            }
            if lane.bytes.try_reserve(n).is_err() {
                *lane = Lane::default();
                p.finish(OOM);
                return;
            }
            lane.bytes.extend_from_slice(&data[..n]);
            if lane.bytes.len() as u64 != p.input {
                p.status = RECEIVING;
                return;
            }
            let input = core::mem::take(&mut lane.bytes);
            lane.header = None;
            self.dispatch(p, Cow::Owned(input), &mut output);
        } else {
            self.dispatch(p, Cow::Borrowed(&data[..n]), &mut output);
        }
        lane.bytes = output;
        lane.owner = p.context;
        lane.copy_reply(p, data);
    }
    fn dispatch(&self, p: &mut Packet, payload: Cow<'_, [u8]>, out: &mut Vec<u8>) {
        let input = payload.as_ref();
        if p.action == DXG {
            let value = self.dxg.as_ref().map_or((-19i64) as u64, |request| {
                request(p.operation, p.context, &mut p.args, input, out)
            });
            p.finish(value);
            return;
        }
        if p.action == AUDIO {
            let token = p.context;
            let value = self
                .audio
                .request(p.operation, token, &p.args, input, out, || {
                    let sink = self.events.clone();
                    Arc::new(move || sink.post(WakeItem::wake(token)))
                })
                .unwrap_or_else(|e| e as u64);
            p.finish(value);
            return;
        }
        if p.action == VIDEO {
            // Bit 32 independently reports Vulkan authorization.
            let mut value = if let Some(video) = &self.video {
                let sink = self.events.clone();
                video
                    .request(
                        p.operation,
                        p.context,
                        &p.args,
                        input,
                        out,
                        Arc::new(move |token, value| {
                            sink.post(WakeItem::done(token, value as u64, u64::MAX))
                        }),
                    )
                    .unwrap_or_else(|e| e as u64)
            } else if p.operation == 0 {
                0
            } else {
                (-19i64) as u64
            };
            if p.operation == 0 && self.graphics {
                value |= 1 << 32;
            }
            p.finish(value);
            return;
        }
        if p.action == DISPLAY {
            // One overflow queue also serves compute-only sessions.
            let value = if p.operation == trames_shared::display_wire::OVERFLOW {
                self.events
                    .overflow(out)
                    .map(|()| 0)
                    .map_err(|e| e.raw_os_error().unwrap_or(5))
            } else if p.operation == trames_shared::display_wire::IMAGE_CREATE && !self.graphics {
                Err(19)
            } else if let Some(device) = &self.display {
                device.request(p.operation, p.context, &mut p.args, input, out)
            } else {
                Err(19)
            };
            p.finish(value.unwrap_or_else(|errno| {
                out.clear();
                (-i64::from(errno)) as u64
            }));
            return;
        }
        if !self.graphics {
            p.finish(UNSUPPORTED);
            return;
        }
        if p.action == OPEN {
            let Ok(id) = self
                .next
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
            else {
                return;
            };
            let pins = self.ram.as_ref().filter(|r| r.supports_import());
            let backend = Backend::staged(self.budget.clone());
            let backend = if self.video.is_some() || self.display.is_some() {
                backend.with_native_images()
            } else {
                backend
            };
            let entry = Arc::new(Binding {
                context: Context::new(
                    backend
                        .with_ram(pins.cloned())
                        .with_wayland(self.display.as_ref().map(|d| d.server().clone())),
                ),
                jobs: Default::default(),
            });
            self.bindings.lock().unwrap().insert(id, entry);
            p.context = id;
            p.args[0] = 0;
            // Windows keeps the original driver allocation and pins only
            // the CPU view. Dedicated host-buffer imports are independent.
            if pins.is_some() && !cfg!(windows) {
                p.args[0] |= RETAINED_RAM;
            }
            if self.queue_kick.is_some() {
                p.args[0] |= QUEUE_EVENTS;
            }
            if crate::Backend::fence_waits_supported() {
                p.args[0] |= FENCE_WAITS;
            }
            p.args[1] = trames_memory::host_mapping_granule() as u64;
            p.args[2] = self.budget.max_allocation();
            p.finish(0);
            return;
        }
        if self.queue_kick.is_some() {
            let previous = self.queued.lock().unwrap().get(&p.context).cloned();
            if let Some(previous) = previous {
                self.finish_submission(previous);
            }
        }
        if p.action == CLOSE {
            let retired = self.bindings.lock().unwrap().remove(&p.context);
            if retired.is_some() {
                p.finish(0)
            }
            return;
        }
        let Some(binding) = self.bindings.lock().unwrap().get(&p.context).cloned() else {
            return;
        };
        let capacity = self.budget.limit() as usize;
        let is_batch = matches!(
            p.action,
            BATCH | BATCH_CALL | BATCH_CALL_PLAN | BATCH_POLL | BATCH_POLL_PLAN
        );
        let terminal_input = if is_batch {
            let Some(tail) = self.run_prefix(&binding, p, input, p.action == BATCH, capacity)
            else {
                if p.status == DONE && p.value == LOST {
                    self.lost.fetch_add(1, Ordering::Relaxed);
                }
                return;
            };
            // The prefix has already executed. Never charge or retain its
            // potentially large recording for an asynchronous terminal.
            Cow::Borrowed(tail)
        } else {
            if !validate_records(input) {
                p.finish(INVALID);
                return;
            }
            payload
        };
        self.uploads.fetch_add(p.input, Ordering::Relaxed);
        if p.action == BATCH {
            p.finish(0);
            return;
        }
        let mut image = Image {
            input: terminal_input,
            output: Vec::new(),
            capacity,
        };
        match p.action {
            CALL | BATCH_CALL | CALL_PLAN | BATCH_CALL_PLAN => {
                let check_plan = matches!(p.action, CALL_PLAN | BATCH_CALL_PLAN);
                if !self.defer_submission(&binding, p, &mut image, check_plan) {
                    self.dispatch_call(&binding, p, &mut image, check_plan);
                }
            }
            POLL | BATCH_POLL | POLL_PLAN | BATCH_POLL_PLAN => {
                let check_plan = matches!(p.action, POLL_PLAN | BATCH_POLL_PLAN);
                self.dispatch_poll(&binding, p, &mut image, check_plan);
            }
            CANCEL => {
                let old = binding.jobs.lock().unwrap().remove(&p.job);
                let Some(old) = old else { return };
                drop(old);
                binding.context.abandon(p.job);
                p.finish(0);
            }
            _ => return,
        }
        if p.status == DONE && p.value == LOST {
            self.lost.fetch_add(1, Ordering::Relaxed);
        }
        let output = image.output;
        p.output = output.len() as u64;
        self.downloads.fetch_add(p.output, Ordering::Relaxed);
        *out = output;
    }
    fn run_prefix<'a>(
        &self,
        binding: &Binding,
        p: &mut Packet,
        input: &'a [u8],
        expect_empty_tail: bool,
        capacity: usize,
    ) -> Option<&'a [u8]> {
        let Some(count) = word(input, 0).and_then(|n| usize::try_from(n).ok()) else {
            p.finish(INVALID);
            return None;
        };
        if count == 0 || count > MAX_BATCH_ITEMS {
            p.finish(INVALID);
            return None;
        }
        let mut items = Vec::with_capacity(count);
        let Some(mut cursor) = input.get(8..) else {
            p.finish(INVALID);
            return None;
        };
        for _ in 0..count {
            let Some((item, rest)) = next_batch_item(cursor) else {
                p.finish(INVALID);
                return None;
            };
            if !batchable_item(item.op, &item.args) || !validate_records(item.payload) {
                p.finish(INVALID);
                return None;
            }
            items.push(item);
            cursor = rest;
        }
        if expect_empty_tail {
            if !cursor.is_empty() {
                p.finish(INVALID);
                return None;
            }
        } else if !validate_records(cursor) {
            p.finish(INVALID);
            return None;
        }
        for item in items {
            let mut item_image = Image {
                input: Cow::Borrowed(item.payload),
                output: Vec::new(),
                capacity,
            };
            let call = binding.context.prepare_arguments(item.op, Some(item.args));
            let result = match call.try_recording(&mut item_image) {
                crate::RecordingAdmission::Complete((result, _)) => result,
                _ => {
                    let mut lease = call.lock();
                    call.invoke(&mut lease, &mut item_image, None, None).0
                }
            };
            match result {
                Ok(Invocation::Complete(0)) if item_image.output.is_empty() => {
                    if matches!(item.op, 276 | 277) {
                        self.recordings.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Ok(Invocation::Complete(0)) => {
                    p.finish(INVALID);
                    return None;
                }
                Ok(Invocation::Complete(err)) => {
                    p.finish(err);
                    return None;
                }
                Ok(Invocation::Pending(_) | Invocation::Checkpoint) => {
                    p.finish(UNSUPPORTED);
                    return None;
                }
                Err(_) => {
                    p.finish(INVALID);
                    return None;
                }
            }
        }
        Some(cursor)
    }
    fn defer_submission(
        &self,
        binding: &Arc<Binding>,
        p: &mut Packet,
        image: &mut Image<'_>,
        check_plan: bool,
    ) -> bool {
        if !queue_call(p.operation) || p.job == 0 {
            return false;
        }
        let Some(kick) = self.queue_kick else {
            return false;
        };
        if check_plan {
            let call = binding.context.prepare_arguments(p.operation, Some(p.args));
            if let Some(plan) = call.mapping_inputs(image, image.capacity) {
                if !plan.is_empty() {
                    image.output = plan;
                    p.status = NEED_MAPPINGS;
                    p.value = 0;
                    return true;
                }
            }
        }
        let retained = match &image.input {
            Cow::Owned(v) => v.capacity(),
            Cow::Borrowed(bytes) => bytes.len(),
        };
        let Some(charge) = self.budget.charge(retained as u64) else {
            return false;
        };
        // DMA and reassembled inputs are already private to the monitor.
        // A borrowed window, however, expires when the doorbell returns.
        let input = match &mut image.input {
            Cow::Owned(v) => core::mem::take(v),
            Cow::Borrowed(bytes) => {
                let mut v = Vec::new();
                if v.try_reserve_exact(bytes.len()).is_err() {
                    return false;
                }
                v.extend_from_slice(bytes);
                v
            }
        };
        let item = Arc::new(Submission {
            packet: *p,
            input,
            binding: binding.clone(),
            _charge: charge,
            run: std::sync::Once::new(),
        });
        loop {
            let previous = {
                let mut queued = self.queued.lock().unwrap();
                match queued.entry(p.context) {
                    alloc::collections::btree_map::Entry::Vacant(slot) => {
                        slot.insert(item);
                        break;
                    }
                    alloc::collections::btree_map::Entry::Occupied(slot) => slot.get().clone(),
                }
            };
            self.finish_submission(previous);
        }
        p.status = PENDING;
        p.value = 0;
        p.deadline_ns = u64::MAX;
        // Another context may have arrived after the owner took its batch.
        // Eventfd/the platform event coalesces kicks without losing that edge.
        kick();
        true
    }
    fn finish_submission(&self, item: Arc<Submission>) {
        item.run.call_once(|| {
            self.queued_submissions.fetch_add(1, Ordering::Relaxed);
            let mut packet = item.packet;
            let mut image = Image {
                input: Cow::Borrowed(&item.input),
                output: Vec::new(),
                capacity: 0,
            };
            self.dispatch_call(&item.binding, &mut packet, &mut image, false);
            let value = if packet.status == DONE && image.output.is_empty() {
                packet.value
            } else {
                LOST
            };
            self.events
                .post(WakeItem::done(item.packet.job, value, packet.deadline_ns));
        });
        let mut queued = self.queued.lock().unwrap();
        if queued
            .get(&item.packet.context)
            .is_some_and(|current| Arc::ptr_eq(current, &item))
        {
            queued.remove(&item.packet.context);
        }
    }
    /// Driven by the monitor's existing external event owner.
    pub fn service_submissions(&self) {
        let batch: Vec<_> = self.queued.lock().unwrap().values().cloned().collect();
        for item in batch {
            self.finish_submission(item);
        }
    }
    fn dispatch_call(
        &self,
        binding: &Arc<Binding>,
        p: &mut Packet,
        image: &mut Image<'_>,
        check_plan: bool,
    ) {
        let op = p.operation;
        // No platform handles, host imports or display capability
        // can be obtained by inserting an integer into a packet.
        let authenticated = if matches!(op, 110 | 111) {
            let Some(display) = &self.display else {
                p.finish(UNSUPPORTED);
                return;
            };
            let grant = display.authenticate(p.job);
            p.job = 0;
            grant
        } else {
            None
        };
        let files = if matches!(op, 241 | 275) || (op == 14 && p.args[7] != 0) {
            let token = core::mem::take(&mut p.job);
            let plane = core::mem::take(&mut p.args[15]);
            let image = if plane == u64::MAX {
                self.display
                    .as_ref()
                    .and_then(|device| device.image(token).ok())
            } else {
                self.video
                    .as_ref()
                    .and_then(|v| v.frame(token).ok())
                    .and_then(|frame| frame.plane(u32::try_from(plane).ok()?).ok())
                    .map(|image| Arc::new(VideoPlane(image)) as Arc<dyn trames_graphics::Image>)
            };
            let Some(image) = image else {
                p.finish((-1000072003i64) as u64);
                return;
            };
            Some(Arc::new(ImageFile(image)) as Arc<dyn trames_graphics::ImageFds>)
        } else {
            None
        };
        if matches!(op, 240 | 272..=274) {
            p.finish(UNSUPPORTED);
            return;
        }
        let call = binding.context.prepare_arguments(op, Some(p.args));
        let result = if check_plan {
            let mut lease = call.lock();
            if let Some(plan) = lease.mapping_inputs(image, op, p.args, image.capacity) {
                if !plan.is_empty() {
                    image.output = plan;
                    p.status = NEED_MAPPINGS;
                    p.value = 0;
                    return;
                }
            }
            let result = call
                .invoke(&mut lease, image, authenticated, files.as_ref())
                .0;
            if matches!(result, Ok(Invocation::Complete(_))) {
                p.deadline_ns = lease.clean_device();
            }
            result
        } else {
            match call.try_recording(image) {
                crate::RecordingAdmission::Complete((result, _)) => result,
                _ => {
                    let mut lease = call.lock();
                    let result = call
                        .invoke(&mut lease, image, authenticated, files.as_ref())
                        .0;
                    if matches!(result, Ok(Invocation::Complete(_))) {
                        p.deadline_ns = lease.clean_device();
                    }
                    result
                }
            }
        };
        match result {
            Ok(Invocation::Pending(id)) => {
                let token = core::mem::replace(&mut p.job, id);
                if token == 0 {
                    binding.context.abandon(id);
                    p.finish(INVALID);
                    return;
                }
                self.advance(binding, op, p, image, token);
            }
            Ok(Invocation::Complete(value)) => {
                if ((op == 14 && p.args[7] == 0) || (op == 17 && p.args[5] != MAP_SHARED))
                    && p.args[8] != 0
                    && !self.ram.as_ref().is_some_and(|r| r.retained(p.args[8]))
                {
                    p.args[8] = 0;
                }
                if value == 0 {
                    if queue_call(op) {
                        self.submissions.fetch_add(1, Ordering::Relaxed);
                    }
                    if matches!(op, 276 | 277) {
                        self.recordings.fetch_add(1, Ordering::Relaxed);
                    }
                }
                p.finish(value);
            }
            Ok(Invocation::Checkpoint) => p.finish(UNSUPPORTED),
            Err(_) => p.finish(INVALID),
        }
    }
    fn dispatch_poll(
        &self,
        binding: &Arc<Binding>,
        p: &mut Packet,
        image: &mut Image<'_>,
        check_plan: bool,
    ) {
        if check_plan {
            if !binding.jobs.lock().unwrap().contains_key(&p.job) {
                return;
            }
            let call = binding.context.prepare_job(p.job);
            let mut lease = call.lock();
            if let Some(plan) = lease.mapping_inputs(image, p.operation, p.args, image.capacity) {
                if !plan.is_empty() {
                    image.output = plan;
                    p.status = NEED_MAPPINGS;
                    p.value = 0;
                    return;
                }
            }
            let old = binding.jobs.lock().unwrap().remove(&p.job);
            let Some(old) = old else { return };
            let token = old.wake.token;
            let op = old.op;
            drop(old);
            self.polls.fetch_add(1, Ordering::Relaxed);
            self.advance_leased(binding, op, lease, p, image, token);
            return;
        }
        let old = binding.jobs.lock().unwrap().remove(&p.job);
        let Some(old) = old else { return };
        let token = old.wake.token;
        let op = old.op;
        drop(old);
        self.polls.fetch_add(1, Ordering::Relaxed);
        self.advance(binding, op, p, image, token);
    }
    fn subscribe_job(&self, token: u64, route: Option<JobRoute>) -> (Arc<IoSignal>, Arc<JobWake>) {
        let wake = Arc::new(JobWake {
            events: self.events.clone(),
            token,
            state: AtomicU8::new(0),
            route,
        });
        let target: Arc<dyn IoWake> = wake.clone();
        (IoSignal::new(0, Arc::downgrade(&target)), wake)
    }
    fn advance(
        &self,
        binding: &Arc<Binding>,
        op: u64,
        p: &mut Packet,
        image: &mut Image<'_>,
        token: u64,
    ) {
        let call = binding.context.prepare_job(p.job);
        let lease = call.lock();
        self.advance_leased(binding, op, lease, p, image, token);
    }
    fn advance_leased(
        &self,
        binding: &Arc<Binding>,
        op: u64,
        mut lease: crate::context::Lease<'_>,
        p: &mut Packet,
        image: &mut Image<'_>,
        token: u64,
    ) {
        let route = JobRoute {
            binding: Arc::downgrade(binding),
            job: p.job,
            op,
        };
        let (signal, wake) = self.subscribe_job(token, Some(route));
        let subscription = lease.subscribe_compile(p.job, &signal);
        match lease.poll(image, p.job) {
            Ok(Some(value)) => {
                p.deadline_ns = lease.clean_device();
                p.finish(value);
            }
            Ok(None) => {
                let Some(subscription) = subscription else {
                    drop(lease);
                    binding.context.abandon(p.job);
                    return;
                };
                if let Some(end) = lease.job_deadline(p.job) {
                    p.deadline_ns = end
                        .saturating_duration_since(Instant::now())
                        .as_nanos()
                        .min(u128::from(u64::MAX - 1)) as u64;
                }
                let is_compile = u64::from(lease.is_compile(p.job));
                let displaced = binding.jobs.lock().unwrap().insert(
                    p.job,
                    PendingJob {
                        op,
                        wake: wake.clone(),
                        _signal: signal,
                        _subscription: subscription,
                    },
                );
                // Release the graph lease before arming JobWake so an immediate
                // inline completion never contends with or deadlocks this thread.
                drop(lease);
                drop(displaced);
                wake.arrive(JobWake::ARMED);
                p.status = PENDING;
                p.value = is_compile;
            }
            Err(_) => p.finish(INVALID),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn device() -> Service {
        Service::new(Budget::for_guest_memory(4096), Arc::new(Queue::default()))
    }
    fn packet(action: u64, context: u64) -> Packet {
        Packet {
            version: VERSION,
            action,
            context,
            ..Default::default()
        }
    }
    fn open(service: &Service) -> u64 {
        let mut p = packet(OPEN, 0);
        service.submit(&mut Lane::default(), &mut p, &mut [0; 8]);
        assert_eq!((p.status, p.value), (DONE, 0));
        assert_ne!(p.context, 0);
        p.context
    }

    #[derive(Default)]
    struct Queue(Mutex<Vec<u64>>);
    impl trames_wayland::device::Events for Queue {
        fn post(&self, item: WakeItem) {
            self.0.lock().unwrap().push(item.token);
        }
        fn overflow(&self, out: &mut Vec<u8>) -> trames_shared::io::Result<()> {
            for token in self.0.lock().unwrap().drain(..) {
                out.extend_from_slice(&WakeItem::wake(token).to_le_bytes());
            }
            Ok(())
        }
    }

    #[test]
    fn mismatched_wire_version_cannot_open_or_renegotiate() {
        let service = device();
        let mut open = packet(OPEN, 0);
        open.version ^= 1;
        let mut calls = 0;
        let result = open.transfer(&[], 4096, &mut [0; 8], |p, data| {
            calls += 1;
            service.submit(&mut Lane::default(), p, data);
        });
        assert_eq!(result, Err(-4));
        assert_eq!((calls, open.value, open.context), (1, LOST, 0));
        assert!(service.bindings.lock().unwrap().is_empty());
    }

    #[test]
    fn queue_admission_owns_input_and_finishes_once_before_close() {
        #[derive(Default)]
        struct Completions(Mutex<Vec<(u64, u64)>>);
        impl trames_wayland::device::Events for Completions {
            fn post(&self, item: WakeItem) {
                assert_eq!(item.flags, trames_shared::display_wire::WAKE_FLAG_DONE);
                self.0.lock().unwrap().push((item.token, item.value));
            }
            fn overflow(&self, _: &mut Vec<u8>) -> trames_shared::io::Result<()> {
                Ok(())
            }
        }
        extern "C" fn kick() {}
        let events = Arc::new(Completions::default());
        let mut s = device();
        s.events = events.clone();
        s.queue_kick = Some(kick);
        for op in [52, 56, 120, 271] {
            let id = open(&s);
            let mut p = packet(CALL, id);
            p.operation = op;
            p.job = op;
            let mut input = [0u8; 24];
            input[8] = 8;
            p.input = input.len() as u64;
            let allocation = if op == 120 {
                let mut owned = Vec::with_capacity(64);
                owned.extend_from_slice(&input);
                let allocation = (owned.as_ptr(), owned.capacity());
                s.dispatch(&mut p, Cow::Owned(owned), &mut Vec::new());
                Some(allocation)
            } else {
                s.submit(&mut Lane::default(), &mut p, &mut input);
                None
            };
            assert_eq!(p.status, PENDING);
            input.fill(255);
            let retained = s.queued.lock().unwrap()[&id].clone();
            assert_eq!(retained.input[8], 8);
            if let Some((ptr, capacity)) = allocation {
                assert_eq!(retained.input.as_ptr(), ptr);
                assert_eq!(s.budget.used(), capacity as u64);
            }
            assert!(events.0.lock().unwrap().is_empty());
            if op % 2 == 0 {
                s.service_submissions();
            }
            let mut close = packet(CLOSE, id);
            s.submit(&mut Lane::default(), &mut close, &mut []);
            assert_eq!(close.status, DONE);
            s.finish_submission(retained);
            s.service_submissions();
            let mut results = events.0.lock().unwrap();
            assert_eq!(results.len(), 1);
            let (token, value) = results.pop().unwrap();
            assert_eq!(token, op);
            assert_ne!(value, 0); // no device was created
            assert_eq!(s.budget.used(), 0);
        }
    }
    #[test]
    fn job_wake_requires_both_a_pending_reply_and_a_callback() {
        let queue = Arc::new(Queue::default());
        let mut service = device();
        service.events = queue.clone();
        let (early, first) = service.subscribe_job(11, None);
        let (late, second) = service.subscribe_job(12, None);
        let (done, inline) = service.subscribe_job(13, None);
        let (cancelled, removed) = service.subscribe_job(14, None);
        early.notify();
        done.notify();
        drop(inline);
        drop(removed);
        cancelled.notify();
        second.arrive(JobWake::ARMED);
        assert!(queue.0.lock().unwrap().is_empty());
        first.arrive(JobWake::ARMED);
        late.notify();
        late.notify();
        second.arrive(JobWake::FIRED);
        assert_eq!(*queue.0.lock().unwrap(), [11, 12]);
    }

    #[test]
    fn old_callback_cannot_consume_or_wake_a_rearmed_job() {
        let queue = Arc::new(Queue::default());
        let mut service = device();
        service.events = queue.clone();
        let id = open(&service);
        let binding = service.bindings.lock().unwrap()[&id].clone();
        let install = |token| {
            let (signal, wake) = service.subscribe_job(
                token,
                Some(JobRoute {
                    binding: Arc::downgrade(&binding),
                    job: 7,
                    op: 9,
                }),
            );
            let source = Arc::new(trames_shared::Readiness::default());
            let old = binding.jobs.lock().unwrap().insert(
                7,
                PendingJob {
                    op: 9,
                    wake: wake.clone(),
                    _subscription: (source.subscribe(&signal), None),
                    _signal: signal,
                },
            );
            drop(old);
            wake.arrive(JobWake::ARMED);
            wake
        };
        let old = install(10);
        let fresh = install(11);
        old.arrive(JobWake::FIRED);
        assert!(queue.0.lock().unwrap().is_empty());
        fresh.arrive(JobWake::FIRED);
        assert_eq!(*queue.0.lock().unwrap(), [11]);
        let late = install(12);
        drop(binding.jobs.lock().unwrap().remove(&7));
        late.arrive(JobWake::FIRED);
        assert_eq!(*queue.0.lock().unwrap(), [11]);
    }

    #[test]
    fn compute_only_overflow_can_fragment_without_granting_a_display() {
        let mut service = device();
        service.events = Arc::new(Queue(Mutex::new(vec![10, 15, 18])));
        let mut p = packet(DISPLAY, 0);
        p.operation = trames_shared::display_wire::OVERFLOW;
        let mut lane = Lane::default();
        let mut read = || {
            p.input = 0;
            p.offset = 0;
            p.transfer(&[], 4096, &mut [0; 7], |p, window| {
                service.submit(&mut lane, p, window)
            })
            .unwrap()
        };
        assert_eq!(
            read(),
            [10u64, 15, 18]
                .map(|t| WakeItem::wake(t).to_le_bytes())
                .concat()
        );
        assert!(read().is_empty());
        p.operation = trames_shared::display_wire::CONNECT;
        service.submit(&mut lane, &mut p, &mut [0; 8]);
        assert_eq!(p.value as i64, -19);
    }

    #[test]
    fn video_discovery_does_not_grant_vulkan_or_open_a_disabled_decoder() {
        let mut service = device();
        for graphics in [true, false] {
            if !graphics {
                service.restrict_to_display();
            }
            let mut p = packet(VIDEO, 0);
            service.submit(&mut Lane::default(), &mut p, &mut [0; 8]);
            assert_eq!((p.status, p.value), (DONE, u64::from(graphics) << 32));
            let mut p = packet(VIDEO, 0);
            p.operation = 1;
            service.submit(&mut Lane::default(), &mut p, &mut [0; 8]);
            assert_eq!(p.value as i64, -19);
        }
        assert!(service.bindings.lock().unwrap().is_empty());
    }

    #[test]
    fn display_only_grant_never_opens_a_driver_context() {
        let mut service = device();
        service.restrict_to_display();
        let mut p = packet(OPEN, 0);
        service.submit(&mut Lane::default(), &mut p, &mut [0; 8]);
        assert_eq!((p.status, p.value, p.context), (DONE, UNSUPPORTED, 0));
        assert!(service.bindings.lock().unwrap().is_empty());
        let mut p = packet(DISPLAY, 0);
        service.submit(&mut Lane::default(), &mut p, &mut [0; 8]);
        assert_eq!(p.value, (-19i64) as u64);
    }

    #[test]
    fn fragments_are_admitted_once_and_never_replace_an_in_flight_owner() {
        let service = device();
        let context = open(&service);
        let mut lane = Lane::default();
        let mut window = [0; 7];
        let mut p = packet(CALL, context);
        p.operation = 110; // must reject a fabricated display capability before driver entry
        let mut request = Vec::new();
        append(&mut request, 128, 3, 11).unwrap().fill(8);
        p.input = request.len() as u64;
        p.transfer(&request, 4096, &mut window, |p, data| {
            service.submit(&mut lane, p, data)
        })
        .unwrap();
        assert_eq!((p.status, p.value), (DONE, UNSUPPORTED));
        assert_eq!(service.calls.load(Ordering::Relaxed), 5);
        assert_eq!(service.uploads.load(Ordering::Relaxed), 27);
        assert!(lane.bytes.is_empty());

        let mut first = packet(CALL, context);
        first.input = 19;
        service.submit(&mut lane, &mut first, &mut window);
        assert_eq!(first.status, RECEIVING);
        let mut other = first;
        other.offset = 7;
        other.context += 1;
        service.submit(&mut lane, &mut other, &mut window);
        assert_eq!(other.value, LOST);
        first.offset = 8;
        service.submit(&mut lane, &mut first, &mut window);
        assert_eq!(first.value, LOST);
        assert_eq!(lane.bytes.len(), 7);
        let mut close = packet(CLOSE, context);
        service.submit(&mut lane, &mut close, &mut window);
        assert_eq!(close.value, 0);
        assert!(lane.bytes.is_empty());
        assert!(service.bindings.lock().unwrap().is_empty());
    }

    #[test]
    fn drain_wraps_only_after_consumption_and_never_replays_submission() {
        let service = device();
        let mut p = packet(CALL, 7);
        let mut lane = Lane::default();
        let mut window = [0; 3];
        let mut dispatched = 0;
        let bytes = p
            .transfer(&[], 4096, &mut window, |p, data| {
                if p.action == DRAIN {
                    service.submit(&mut lane, p, data);
                } else {
                    dispatched += 1;
                    p.finish(0);
                    lane.owner = 7;
                    lane.bytes = (0..19).collect();
                    lane.copy_reply(p, data);
                    let mut wrong = packet(DRAIN, 8);
                    wrong.offset = 3;
                    service.submit(&mut lane, &mut wrong, data);
                    assert_eq!(wrong.value, LOST);
                    assert_eq!(lane.sent, 3);
                }
            })
            .unwrap();
        assert_eq!(bytes, (0..19).collect::<Vec<_>>());
        assert_eq!(dispatched, 1);
        assert!(lane.bytes.is_empty());
        let mut replay = packet(DRAIN, 7);
        replay.offset = 18;
        service.submit(&mut lane, &mut replay, &mut window);
        assert_eq!(replay.value, LOST);
    }

    #[test]
    fn reset_and_close_do_not_resurrect_tickets_or_reuse_context_ids() {
        let service = device();
        let id = open(&service);
        let mut lane = Lane::default();
        let mut window = [0; 16];
        let mut close = packet(CLOSE, id);
        service.submit(&mut lane, &mut close, &mut window);
        assert_eq!(close.value, 0);
        let next = open(&service);
        assert_ne!(next, id);
        for action in [POLL, CANCEL, CALL, CLOSE] {
            let mut stale = packet(action, id);
            stale.job = 33;
            service.submit(&mut lane, &mut stale, &mut window);
            assert_eq!((stale.status, stale.value), (DONE, LOST));
        }
        let mut too_large = packet(CALL, next);
        too_large.input = 4097;
        service.submit(&mut lane, &mut too_large, &mut window);
        assert_eq!(too_large.value, OOM);
        let mut malformed = packet(CALL, next);
        window[..8].copy_from_slice(&u64::MAX.to_le_bytes());
        window[8..].copy_from_slice(&1u64.to_le_bytes());
        malformed.input = 16;
        service.submit(&mut lane, &mut malformed, &mut window);
        assert_eq!(malformed.value, INVALID);
        let mut unknown = packet(POLL, next);
        unknown.job = 33;
        service.submit(&mut lane, &mut unknown, &mut window);
        assert_eq!(unknown.value, LOST);
        assert_eq!(service.bindings.lock().unwrap().len(), 1);
    }

    #[test]
    fn read_after_write_overlays_ordered_shadow_and_checks_gaps() {
        let mut input = Vec::new();
        append(&mut input, 128, 128, 4)
            .unwrap()
            .copy_from_slice(b"abcd");
        let mut m = Image {
            input: Cow::Borrowed(&input),
            output: Vec::new(),
            capacity: 128,
        };
        m.write(130, b"efg").unwrap();
        m.write(129, b"HI").unwrap();
        let mut out = [0; 5];
        m.read(128, &mut out).unwrap();
        assert_eq!(&out, b"aHIfg");
        assert!(m.read(127, &mut out).is_err());
        assert!(m.read(u64::MAX, &mut out).is_err());
        assert!(m.write(0, b"x").is_err());
    }

    #[test]
    fn host_validates_batch_prefixes_before_dispatch() {
        let service = device();
        let mut p = packet(OPEN, 0);
        service.submit(&mut Lane::default(), &mut p, &mut [0; 8]);
        assert_eq!((p.status, p.value), (DONE, 0));
        assert_eq!(p.args[1], trames_memory::host_mapping_granule() as u64);
        assert!(p.args[2] > 0);
        let ctx = p.context;

        let mut lane = Lane::default();
        let mut window = [0; 256];
        // Empty / zero-count / truncated BATCH payloads are rejected as INVALID.
        for bad_input in [
            Vec::new(),
            0u64.to_le_bytes().to_vec(),
            (MAX_BATCH_ITEMS as u64 + 1).to_le_bytes().to_vec(),
            1u64.to_le_bytes().to_vec(),
        ] {
            let mut b = packet(BATCH, ctx);
            b.input = bad_input.len() as u64;
            b.transfer(&bad_input, 4096, &mut window, |pkt, data| {
                service.submit(&mut lane, pkt, data)
            })
            .unwrap();
            assert_eq!((b.status, b.value), (DONE, INVALID));
        }

        // Disallowed op (e.g. 110 Wayland surface) in prefix is rejected before execution.
        let mut bad_op = 1u64.to_le_bytes().to_vec();
        assert!(append_batch_item(&mut bad_op, 4096, 110, &[0; 16], &[]));
        let mut b = packet(BATCH, ctx);
        b.input = bad_op.len() as u64;
        b.transfer(&bad_op, 4096, &mut window, |pkt, data| {
            service.submit(&mut lane, pkt, data)
        })
        .unwrap();
        assert_eq!((b.status, b.value), (DONE, INVALID));

        // Extra trailing bytes on prefix-only BATCH are rejected.
        let mut trailing = 1u64.to_le_bytes().to_vec();
        assert!(append_batch_item(&mut trailing, 4096, 49, &[0; 16], &[]));
        trailing.extend_from_slice(&[1, 2, 3, 4]);
        let mut b = packet(BATCH, ctx);
        b.input = trailing.len() as u64;
        b.transfer(&trailing, 4096, &mut window, |pkt, data| {
            service.submit(&mut lane, pkt, data)
        })
        .unwrap();
        assert_eq!((b.status, b.value), (DONE, INVALID));

        // CALL_PLAN on unsupported op falls through to normal error in 1 exit.
        let mut cp = packet(CALL_PLAN, ctx);
        cp.operation = 240;
        let before = service.calls.load(Ordering::Relaxed);
        service.submit(&mut lane, &mut cp, &mut window);
        assert_eq!((cp.status, cp.value), (DONE, UNSUPPORTED));
        assert_eq!(service.calls.load(Ordering::Relaxed), before + 1);

        // POLL_PLAN on unknown job returns LOST.
        let mut pp = packet(POLL_PLAN, ctx);
        pp.job = 999;
        service.submit(&mut lane, &mut pp, &mut window);
        assert_eq!((pp.status, pp.value), (DONE, LOST));
    }

    #[test]
    fn packet_transfer_accepts_need_mappings_with_fragmented_plan() {
        let mut p = packet(CALL_PLAN, 1);
        let plan: Vec<u8> = (0u8..64).collect();
        let mut window = [0u8; 16];
        let mut lane = Lane::default();
        let out = p
            .transfer(&[], 4096, &mut window, |pkt, data| {
                if pkt.action == DRAIN {
                    pkt.output = lane.bytes.len() as u64;
                    let n = data.len().min(lane.bytes.len() - lane.sent);
                    data[..n].copy_from_slice(&lane.bytes[lane.sent..lane.sent + n]);
                    lane.sent += n;
                    pkt.finish(0);
                } else {
                    lane.bytes = plan.clone();
                    lane.sent = 0;
                    pkt.status = NEED_MAPPINGS;
                    pkt.value = 0;
                    pkt.output = lane.bytes.len() as u64;
                    let n = data.len().min(lane.bytes.len());
                    data[..n].copy_from_slice(&lane.bytes[..n]);
                    lane.sent = n;
                }
            })
            .unwrap();
        assert_eq!((p.status, p.value), (NEED_MAPPINGS, 0));
        assert_eq!(out, plan);
    }

    struct MockRam {
        base: usize,
        size: usize,
        floor: usize,
    }
    impl GuestRam for MockRam {
        fn read_range(&self, offset: u64, dst: &mut [u8]) -> bool {
            let Ok(start) = usize::try_from(offset) else {
                return false;
            };
            if start < self.floor || start.checked_add(dst.len()).is_none_or(|e| e > self.size) {
                return false;
            }
            unsafe {
                core::ptr::copy_nonoverlapping(
                    core::ptr::with_exposed_provenance::<u8>(self.base + start),
                    dst.as_mut_ptr(),
                    dst.len(),
                );
            }
            true
        }
        fn write_range(&self, offset: u64, src: &[u8]) -> bool {
            let Ok(start) = usize::try_from(offset) else {
                return false;
            };
            if start < self.floor || start.checked_add(src.len()).is_none_or(|e| e > self.size) {
                return false;
            }
            unsafe {
                core::ptr::copy_nonoverlapping(
                    src.as_ptr(),
                    core::ptr::with_exposed_provenance_mut::<u8>(self.base + start),
                    src.len(),
                );
            }
            true
        }
    }

    #[test]
    fn dma_rejects_oversize_ack_and_falls_back_when_not_mappable() {
        let mut window = [0; 64];
        let mut p = packet(CALL, 1);
        // SAFETY: no output is read for a rejected length. The endpoint
        // initializes the whole advertised range before reporting excess.
        let result = unsafe {
            p.transfer_dma(
                &[],
                65,
                128,
                &mut window,
                |ptr, _| Some(ptr.expose_provenance() as u64),
                |pkt, win| {
                    let desc = DmaDesc::read_from(win).unwrap();
                    assert_eq!(desc.out_cap, 65);
                    core::ptr::write_bytes(
                        core::ptr::with_exposed_provenance_mut::<u8>(desc.out_offset as usize),
                        7,
                        65,
                    );
                    pkt.offset = DMA_OUT_WRITTEN;
                    pkt.output = 66;
                    pkt.finish(0);
                },
            )
        };
        assert_eq!(result, Err(-4));
        let mut p = packet(CALL, 1);
        // SAFETY: no DMA buffer is offered, including for the final drain.
        let result = unsafe {
            p.transfer_dma(
                &[],
                80,
                128,
                &mut window,
                |_, _| None,
                |pkt, win| {
                    win.fill(if pkt.action == DRAIN { 5 } else { 3 });
                    pkt.output = 80;
                    pkt.finish(0);
                },
            )
        };
        assert_eq!(result.unwrap(), [&[3; 64][..], &[5; 16]].concat());
    }

    #[test]
    fn direct_dma_transfers_large_uploads_and_downloads_without_fragmentation() {
        let mut backing = vec![0u8; 512 * 1024];
        let base = backing.as_mut_ptr().expose_provenance();
        let ram = Arc::new(MockRam {
            base,
            size: backing.len(),
            floor: 4096,
        });

        // Direct DMA works independently of long-lived buffer imports.
        let mut service = device();
        service.ram = Some(ram.clone());
        let mut open = packet(OPEN, 0);
        service.submit(&mut Lane::default(), &mut open, &mut [0; 64]);
        assert_eq!((open.status, open.value), (DONE, 0));
        assert_eq!(open.args[0] & RETAINED_RAM, 0);
        assert!(open.args[2] > 0);
        let ctx = open.context;

        // 2. Out-of-bounds DMA upload offset is rejected with INVALID in 1 call.
        let mut lane = Lane::default();
        let mut window = [0u8; 64];
        let mut bad = packet(CALL | DMA_FLAG, ctx);
        bad.input = 4096;
        DmaDesc {
            in_offset: 1024, // below floor
            in_len: 4096,
            out_offset: 0,
            out_cap: 0,
        }
        .write_to(&mut window);
        service.submit(&mut lane, &mut bad, &mut window);
        assert_eq!((bad.status, bad.value), (DONE, INVALID));

        // 3. Large upload (> window) + unpredicted large download (> window) in 2 exits.
        let input_len = 80 * 1024;
        let reply_len = 96 * 1024;
        for (i, b) in backing[8192..8192 + input_len].iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(7);
        }
        let expected_in = backing[8192..8192 + input_len].to_vec();
        let expected_out: Vec<u8> = (0..reply_len).map(|i| (i as u8).wrapping_mul(13)).collect();
        let mut exits = 0usize;
        let mut p2 = packet(CALL, ctx);
        p2.input = input_len as u64;
        // SAFETY: this test writes exactly the descriptor range before acknowledging.
        let got = unsafe {
            p2.transfer_dma(
                &expected_in,
                0,
                BATCH_BYTE_LIMIT,
                &mut window,
                |ptr, len| {
                    if ptr == expected_in.as_ptr() && len == expected_in.len() {
                        Some(8192)
                    } else {
                        Some(ptr.expose_provenance() as u64)
                    }
                },
                |pkt, win| {
                    exits += 1;
                    if pkt.action == CALL | DMA_FLAG {
                        let desc = DmaDesc::read_from(win).unwrap();
                        assert_eq!(desc.in_len as usize, input_len);
                        let mut read_in = vec![0u8; input_len];
                        assert!(ram.read_range(desc.in_offset, &mut read_in));
                        assert_eq!(read_in, expected_in);
                        lane.bytes = expected_out.clone();
                        lane.sent = 0;
                        pkt.output = expected_out.len() as u64;
                        let n = win.len().min(lane.bytes.len());
                        win[..n].copy_from_slice(&lane.bytes[..n]);
                        lane.sent = n;
                        pkt.finish(0);
                    } else if pkt.action == DRAIN | DMA_FLAG {
                        let desc = DmaDesc::read_from(win).unwrap();
                        let rem = &lane.bytes[lane.sent..];
                        assert_eq!(desc.out_cap as usize, rem.len());
                        {
                            core::ptr::copy_nonoverlapping(
                                rem.as_ptr(),
                                core::ptr::with_exposed_provenance_mut::<u8>(
                                    desc.out_offset as usize,
                                ),
                                rem.len(),
                            );
                        }
                        lane.sent = lane.bytes.len();
                        pkt.offset = DMA_OUT_WRITTEN;
                        pkt.output = lane.bytes.len() as u64;
                        pkt.finish(0);
                    } else {
                        panic!("unexpected action {:#x}", pkt.action);
                    }
                },
            )
        }
        .unwrap();
        assert_eq!(exits, 2);
        assert_eq!(got, expected_out);

        // 4. Pre-sized large download completes in 1 exit (DMA_OUT_WRITTEN).
        let mut exits = 0usize;
        let mut p3 = packet(CALL, ctx);
        p3.input = 0;
        // SAFETY: this test writes exactly the descriptor range before acknowledging.
        let got_single = unsafe {
            p3.transfer_dma(
                &[],
                reply_len,
                BATCH_BYTE_LIMIT,
                &mut window,
                |ptr, _len| Some(ptr.expose_provenance() as u64),
                |pkt, win| {
                    exits += 1;
                    assert_eq!(pkt.action, CALL | DMA_FLAG);
                    let desc = DmaDesc::read_from(win).unwrap();
                    assert_eq!(desc.out_cap as usize, reply_len);
                    {
                        core::ptr::copy_nonoverlapping(
                            expected_out.as_ptr(),
                            core::ptr::with_exposed_provenance_mut::<u8>(desc.out_offset as usize),
                            reply_len,
                        );
                    }
                    pkt.offset = DMA_OUT_WRITTEN;
                    pkt.output = reply_len as u64;
                    pkt.finish(0);
                },
            )
        }
        .unwrap();
        assert_eq!(exits, 1);
        assert_eq!(got_single, expected_out);
    }
}
