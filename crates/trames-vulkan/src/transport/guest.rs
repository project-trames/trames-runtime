// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    batch::Batch,
    reply::Reply,
    snapshot::{Mapping, Snapshot},
    *,
};
use crate::resident::{Device, DisplaySession, Graph, Job, Request, Submission, SurfaceLease};
use crate::{Budget, Buffers, JobSubscription, TransferMetrics};
use alloc::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use core::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use trames_memory::MemoryError;
use trames_shared::collections::CatalogMap;
use trames_shared::state::{Catalog, Slot};
use trames_shared::sync::Mutex;
use trames_shared::{time::Instant, IoSignal, Readiness};

pub trait Channel: Send + Sync {
    /// A successful offer transfers an independent reference to the board
    /// until retirement, including after Linux closes the last descriptor.
    fn offer(&self, _len: usize) -> Option<(u64, u64, trames_memory::SharedMapping)> {
        None
    }
    fn retire(&self, _token: u64) {}
    fn capacity(&self) -> usize;
    fn exchange(&self, p: &mut Packet, input: &[u8]) -> Result<Vec<u8>, i32>;
    fn exchange_dma(
        &self,
        p: &mut Packet,
        input: &[u8],
        _expected_out: usize,
    ) -> Result<Vec<u8>, i32> {
        self.exchange(p, input)
    }
}
use super::events::Bell;

#[cfg(test)]
#[path = "guest_tests.rs"]
mod tests;

#[derive(Clone)]
pub struct Connector {
    channel: Arc<dyn Channel>,
    bells: Arc<[Bell; 64]>,
    events: Arc<Events>,
    job_events: bool,
    display: Arc<trames_shared::Published<alloc::sync::Weak<dyn Send + Sync>>>,
}
impl Connector {
    pub fn new(channel: Arc<dyn Channel>, job_events: bool) -> Self {
        Self {
            channel,
            job_events,
            events: Arc::default(),
            display: Default::default(),
            bells: Arc::new(core::array::from_fn(|_| Bell::default())),
        }
    }
    pub fn retire_ram(&self, token: u64) {
        self.channel.retire(token);
    }
    pub fn events(&self) -> &Arc<Events> {
        &self.events
    }
    pub fn bind_display(&self, session: DisplaySession) -> bool {
        self.display.set(Arc::downgrade(&session)).is_ok()
    }
    pub fn video(
        &self,
        operation: u64,
        id: u64,
        args: [u64; 16],
        input: &[u8],
        expected: usize,
    ) -> Result<(u64, Vec<u8>), i64> {
        let mut p = Packet::new(VIDEO, id, 0);
        p.operation = operation;
        p.args = args;
        p.input = input.len() as u64;
        let bytes = self
            .channel
            .exchange_dma(&mut p, input, expected)
            .map_err(|_| -5i64)?;
        if p.status != DONE {
            return Err(-5);
        }
        if (p.value as i64) < 0 {
            return Err(p.value as i64);
        }
        Ok((p.value, bytes))
    }
    pub fn display(
        &self,
        operation: u64,
        id: u64,
        args: &mut [u64; 16],
        input: &[u8],
    ) -> trames_shared::io::Result<(u64, Vec<u8>)> {
        use trames_shared::io::Error;
        let mut p = Packet::new(DISPLAY, id, 0);
        p.operation = operation;
        p.args = *args;
        p.input = input.len() as u64;
        let reply = self
            .channel
            .exchange(&mut p, input)
            .map_err(|_| Error::from_raw_os_error(5))?;
        if p.status != DONE || (p.value as i64) < 0 {
            return Err(Error::from_raw_os_error(
                (p.value as i32)
                    .checked_neg()
                    .filter(|n| *n > 0)
                    .unwrap_or(5),
            ));
        }
        *args = p.args;
        Ok((p.value, reply))
    }
    pub fn changes(&self, slot: usize) -> &Arc<Readiness> {
        &self.bells[slot].ready
    }
    pub fn generation(&self, slot: usize) -> u64 {
        self.bells[slot].generation()
    }
    pub fn interrupt(&self, mut bits: u64) {
        while bits != 0 {
            let slot = bits.trailing_zeros();
            bits &= bits - 1;
            self.bells[slot as usize].signal();
        }
    }
}
impl Packet {
    fn new(action: u64, context: u64, job: u64) -> Self {
        Self {
            version: VERSION,
            action,
            context,
            job,
            ..Default::default()
        }
    }
}
impl Device for Connector {
    fn open(&self, _: Budget) -> Result<Arc<dyn Graph>, i32> {
        let mut p = Packet::new(OPEN, 0, 0);
        p.args[0] = RETAINED_RAM;
        self.channel.exchange(&mut p, &[])?;
        if p.status != DONE || p.context == 0 || p.value != 0 {
            return Err(-4);
        }
        Ok(Arc::new(Remote(Arc::new(Session {
            fences: fences::Facts::new(p.args[1]),
            device: self.clone(),
            id: p.context,
            plans: p.args[0] & MAPPING_PLAN != 0,
            batching: p.args[0] & CALL_BATCH != 0,
            queue_events: p.args[0] & QUEUE_EVENTS != 0,
            direct_dma: p.args[0] & DIRECT_DMA != 0,
            retained_ram: p.args[0] & RETAINED_RAM != 0,
            client_ids: p.args[0] & CLIENT_IDS != 0,
            max_alloc: p.args[2],
            next_client_id: AtomicU64::new(1),
            batch: Slot::default(),
            devices: Catalog::new(Default::default()),
            local: Mutex::new(LocalState::default()),
        }))))
    }
}
const BASE_BUFFER_USAGE: u32 = 0x1ff;
const BUFFER_USAGE_TEXEL: u32 = 0x4 | 0x8;
const BUFFER_USAGE_BDA: u32 = 0x20000;

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}
#[derive(Clone, Copy)]
struct MemMeta {
    size: u64,
    mem_type: u8,
    alloc_flags: u32,
    external: bool,
}
#[derive(Clone, Copy)]
struct BufMeta {
    size: u64,
    usage: u32,
    bound: bool,
}
#[derive(Clone, Copy)]
struct ImgMeta {
    bound: bool,
    req: Option<(u64, u64, u32)>,
}
#[derive(Clone, Copy)]
struct TexelMeta {
    elem_gcd: u64,
    max_range: u64,
}
/// Only layouts that allow updates while bound or pending need a set
/// index. A set keeps that property after its layout is destroyed.
#[derive(Default)]
struct DescriptorSets {
    layouts: BTreeSet<u64>,
    pending_capable: BTreeSet<u64>,
    pools: BTreeMap<u64, BTreeSet<u64>>,
}

impl DescriptorSets {
    fn array(data: &[u8], at: u64, count: u64, stride: u64) -> Option<&[u8]> {
        if count == 0 {
            return Some(&[]);
        }
        let (address, bytes, _) = record(data)?;
        (address == at && count.checked_mul(stride)? == bytes.len() as u64).then_some(bytes)
    }

    // Inputs are the same frozen bytes used by the driver, including when
    // command capture was followed by staging or a guest writeback fault.
    fn commit(&mut self, op: u64, a: &[u64; 16], input: &[u8], reply: &[u8]) -> Option<()> {
        match op {
            23 => {
                let id = word(Self::array(reply, a[3], 1, 8)?, 0)?;
                let flags = match a[5] {
                    0 => false,
                    6 => Self::array(input, a[1], a[2], 48)?
                        .chunks_exact(48)
                        .any(|r| word(r, 32).unwrap() & 3 != 0),
                    _ => return None,
                };
                if a[4] & 2 != 0 || flags {
                    self.layouts.insert(id);
                }
            }
            24 => {
                self.layouts.remove(&a[1]);
            }
            31 if !self.layouts.is_empty() => {
                let layouts = Self::array(input, a[2], a[3], 8)?;
                let mut rest = reply;
                for (index, layout) in layouts.chunks_exact(8).enumerate() {
                    let (at, bytes, tail) = record(rest)?;
                    if bytes.len() != 8 || at != a[4].checked_add(index as u64 * 8)? {
                        return None;
                    }
                    if self.layouts.contains(&word(layout, 0)?) {
                        let id = word(bytes, 0)?;
                        self.pending_capable.insert(id);
                        self.pools.entry(a[1]).or_default().insert(id);
                    }
                    rest = tail;
                }
            }
            32 => {
                if let Some(pool) = self.pools.get_mut(&a[1]) {
                    for bytes in Self::array(input, a[2], a[3], 8)?.chunks_exact(8) {
                        let id = word(bytes, 0)?;
                        if pool.remove(&id) {
                            self.pending_capable.remove(&id);
                        }
                    }
                    if pool.is_empty() {
                        self.pools.remove(&a[1]);
                    }
                }
            }
            30 | 129 => {
                if let Some(pool) = self.pools.remove(&a[1]) {
                    for id in pool {
                        self.pending_capable.remove(&id);
                    }
                }
            }
            _ => (),
        }
        Some(())
    }
    fn ordinary(&self, op: u64, a: &[u64; 16], rows: &[u8]) -> bool {
        if self.pending_capable.is_empty() {
            return true;
        }
        let ordinary = |id| !self.pending_capable.contains(&id);
        match op {
            33 => ordinary(a[1]),
            216 => ordinary(a[4]),
            250 => rows.chunks_exact(72).all(|row| {
                let offset = if word(row, 0) == Some(33) { 16 } else { 40 };
                ordinary(word(row, offset).unwrap())
            }),
            _ => false,
        }
    }
}

struct DeviceCache {
    mems: BTreeMap<u64, MemMeta>,
    buffers: BTreeMap<u64, BufMeta>,
    images: BTreeMap<u64, ImgMeta>,
    buf_reqs: BTreeMap<u32, (u64, u32)>,
    texel_formats: BTreeMap<(u64, u32), TexelMeta>,
    texel_offset_gcd: u64,
    // None means the monitor returned an unrecognised layout or set list.
    descriptors: Option<DescriptorSets>,
    submitted: bool,
    allowed_buffer_usage: u32,
}
impl Default for DeviceCache {
    fn default() -> Self {
        Self {
            mems: BTreeMap::new(),
            buffers: BTreeMap::new(),
            images: BTreeMap::new(),
            buf_reqs: BTreeMap::new(),
            texel_formats: BTreeMap::new(),
            texel_offset_gcd: 0,
            descriptors: Some(DescriptorSets::default()),
            submitted: false,
            allowed_buffer_usage: BASE_BUFFER_USAGE,
        }
    }
}
#[derive(Default)]
struct LocalState {
    devices: BTreeMap<u64, DeviceCache>,
    format_props: BTreeMap<(u64, u64), [u8; 12]>,
    image_format_props: BTreeMap<(u64, u64, u64, u64, u64, u64), (u64, [u8; 32])>,
}
#[derive(Clone, Default)]
struct Memory {
    sizes: CatalogMap<u64, u64>,
    shared: CatalogMap<u64, Retained>,
    active: CatalogMap<u64, Mapping>,
}
#[derive(Clone)]
struct Retained {
    token: u64,
    mapping: trames_memory::SharedMapping,
    mapped: bool,
}
struct Session {
    plans: bool,
    batching: bool,
    queue_events: bool,
    direct_dma: bool,
    retained_ram: bool,
    client_ids: bool,
    max_alloc: u64,
    next_client_id: AtomicU64,
    batch: Slot<Batch>,
    devices: Catalog<CatalogMap<u64, Memory>>,
    local: Mutex<LocalState>,
    device: Connector,
    fences: fences::Facts,
    id: u64,
}
impl Session {
    fn alloc_client_id(&self) -> Option<u64> {
        let seq = self.next_client_id.fetch_add(1, Ordering::Relaxed);
        (seq > 0 && seq < CLIENT_ID_BIT).then_some(CLIENT_ID_BIT | seq)
    }
    fn can_batch_update(&self, op: u64, a: &[u64; 16], input: &[u8]) -> bool {
        // Check the same wire shape as Backend::read_updates. A bad row
        // must fail on this call, not on the next submission.
        let rows = if op == 250 {
            let Some(rows) = DescriptorSets::array(input, a[1], a[2], 72) else {
                return false;
            };
            if a[2] > 128
                || !rows
                    .chunks_exact(72)
                    .all(|r| matches!(word(r, 0), Some(33 | 216)) && word(r, 8) == Some(a[0]))
            {
                return false;
            }
            rows
        } else {
            &[]
        };
        let submitted = {
            let local = self.local.lock().unwrap();
            let Some(dev) = local.devices.get(&a[0]) else {
                return false;
            };
            let Some(sets) = dev.descriptors.as_ref() else {
                return false;
            };
            if sets.ordinary(op, a, rows) {
                return true;
            }
            dev.submitted
        };
        // A coherent-clean token says nothing about a read-only submission
        // still using a set. Only rely on it before the first queue handoff.
        !self.has_active_mappings(a[0]) || (!submitted && self.fences.is_clean(a[0]))
    }
    fn push_batch_item(
        &self,
        op: u64,
        args: &[u64; 16],
        data: &[u8],
        metrics: &mut TransferMetrics,
    ) -> Result<bool, u64> {
        let limit = self.batch_limit();
        if !Batch::item_fits(data.len(), limit) {
            return Ok(false);
        }
        let mut batch = self.take_batch();
        if !batch.fits(data.len(), limit) {
            self.store_batch(batch);
            self.flush_prefix(metrics)?;
            batch = self.take_batch();
        }
        let pushed = batch.push(op, args, data, limit);
        self.store_batch(batch);
        Ok(pushed)
    }
    fn try_local_query(
        &self,
        op: u64,
        a: &[u64; 16],
        m: &mut dyn Buffers,
    ) -> Result<Option<u64>, MemoryError> {
        match op {
            58 => {
                let cached = self
                    .local
                    .lock()
                    .unwrap()
                    .format_props
                    .get(&(a[0], a[1]))
                    .copied();
                if let Some(bytes) = cached {
                    m.write(a[2], &bytes)?;
                    return Ok(Some(0));
                }
            }
            59 if a[7] == 0 && a[8] == 0 => {
                let key = (a[0], a[1], a[2], a[3], a[4], a[5]);
                let cached = self
                    .local
                    .lock()
                    .unwrap()
                    .image_format_props
                    .get(&key)
                    .copied();
                if let Some((res, bytes)) = cached {
                    m.check(a[6], 32, trames_memory::Access::Write)?;
                    if res == 0 {
                        m.write(a[6], &bytes)?;
                    }
                    return Ok(Some(res));
                }
            }
            13 if a[0] != 0 => {
                let req = {
                    let local = self.local.lock().unwrap();
                    local.devices.get(&a[0]).and_then(|dev| {
                        let buf = dev.buffers.get(&a[1])?;
                        let &(align, type_bits) = dev.buf_reqs.get(&buf.usage)?;
                        let size = buf.size.checked_next_multiple_of(align)?;
                        Some((size, align, type_bits))
                    })
                };
                if let Some((size, align, type_bits)) = req {
                    let mut bytes = [0u8; 24];
                    bytes[..8].copy_from_slice(&size.to_le_bytes());
                    bytes[8..16].copy_from_slice(&align.to_le_bytes());
                    bytes[16..20].copy_from_slice(&type_bits.to_le_bytes());
                    m.write(a[2], &bytes)?;
                    return Ok(Some(0));
                }
            }
            _ => (),
        }
        Ok(None)
    }
    fn try_defer_client_create(
        &self,
        op: u64,
        a: &[u64; 16],
        m: &mut dyn Buffers,
        metrics: &mut TransferMetrics,
    ) -> Result<Option<u64>, MemoryError> {
        if !self.client_ids || !self.batching || a[0] == 0 || a[15] != 0 {
            return Ok(None);
        }
        match op {
            11 => {
                if a[4] != 0 || a[1] == 0 || a[1] > self.max_alloc || a[2] == 0 {
                    return Ok(None);
                }
                let allowed = {
                    let local = self.local.lock().unwrap();
                    local
                        .devices
                        .get(&a[0])
                        .map_or(BASE_BUFFER_USAGE, |d| d.allowed_buffer_usage)
                };
                if a[2] & !u64::from(allowed) != 0 {
                    return Ok(None);
                }
                m.check(a[3], 8, trames_memory::Access::Write)?;
                let Some(id) = self.alloc_client_id() else {
                    return Ok(None);
                };
                let mut batch_args = *a;
                batch_args[3] = 0;
                batch_args[15] = id;
                match self.push_batch_item(11, &batch_args, &[], metrics) {
                    Ok(true) => (),
                    Ok(false) => return Ok(None),
                    Err(err) => {
                        if err == LOST {
                            self.fences.forget(a[0]);
                        }
                        return Ok(Some(err));
                    }
                }
                m.write(a[3], &id.to_le_bytes())?;
                self.local
                    .lock()
                    .unwrap()
                    .devices
                    .entry(a[0])
                    .or_default()
                    .buffers
                    .insert(
                        id,
                        BufMeta {
                            size: a[1],
                            usage: a[2] as u32,
                            bound: false,
                        },
                    );
                Ok(Some(0))
            }
            127 => {
                let eligible = {
                    let local = self.local.lock().unwrap();
                    local.devices.get(&a[0]).is_some_and(|dev| {
                        let Some(buf) = dev.buffers.get(&a[1]) else {
                            return false;
                        };
                        if !buf.bound || buf.usage & BUFFER_USAGE_TEXEL == 0 {
                            return false;
                        }
                        let Some(tm) = dev.texel_formats.get(&(a[2], buf.usage)) else {
                            return false;
                        };
                        let offset_align = if dev.texel_offset_gcd == 0 {
                            256
                        } else {
                            dev.texel_offset_gcd
                        };
                        let range = if a[4] == u64::MAX {
                            buf.size.saturating_sub(a[3])
                        } else {
                            a[4]
                        };
                        range > 0
                            && range <= tm.max_range
                            && a[3].is_multiple_of(offset_align)
                            && range.is_multiple_of(tm.elem_gcd)
                            && a[3].checked_add(range).is_some_and(|end| end <= buf.size)
                    })
                };
                if !eligible {
                    return Ok(None);
                }
                m.check(a[5], 8, trames_memory::Access::Write)?;
                let Some(id) = self.alloc_client_id() else {
                    return Ok(None);
                };
                let mut batch_args = *a;
                batch_args[5] = 0;
                batch_args[15] = id;
                match self.push_batch_item(127, &batch_args, &[], metrics) {
                    Ok(true) => (),
                    Ok(false) => return Ok(None),
                    Err(err) => {
                        if err == LOST {
                            self.fences.forget(a[0]);
                        }
                        return Ok(Some(err));
                    }
                }
                m.write(a[5], &id.to_le_bytes())?;
                Ok(Some(0))
            }
            _ => Ok(None),
        }
    }
    fn bell(&self) -> &Bell {
        &self.device.bells[self.id as usize % 64]
    }
    fn batch_limit(&self) -> usize {
        self.device.channel.capacity().min(if self.direct_dma {
            DMA_BATCH_BYTE_LIMIT
        } else {
            BATCH_BYTE_LIMIT
        })
    }
    fn exchange(&self, p: &mut Packet, input: &[u8], expected_out: usize) -> Result<Vec<u8>, i32> {
        if self.direct_dma {
            self.device.channel.exchange_dma(p, input, expected_out)
        } else {
            self.device.channel.exchange(p, input)
        }
    }
    fn expected_output(&self, op: u64, a: &[u64; 16]) -> usize {
        if !self.direct_dma || op != 17 {
            return 0;
        }
        self.devices
            .with_snapshot(|devices| {
                let size = devices.get(&a[0])?.sizes.get(&a[1]).copied()?;
                let len = a[3].min(size.saturating_sub(a[2]));
                usize::try_from(len.saturating_add(16)).ok()
            })
            .unwrap_or(0)
    }
    fn has_active_mappings(&self, device: u64) -> bool {
        self.devices
            .with_snapshot(|devices| devices.get(&device).is_some_and(|m| !m.active.is_empty()))
    }
    fn apply_plan(
        &self,
        s: &mut Snapshot<'_>,
        op: u64,
        a: &[u64; 16],
        plan: &[u8],
    ) -> Result<(), MemoryError> {
        self.devices.with_snapshot(|devices| {
            let memory = devices.get(&a[0]);
            s.planned(op, a, plan, |id| memory?.active.get(&id).copied())
        })
    }
    fn mappings_explicit(
        &self,
        s: &mut Snapshot<'_>,
        op: u64,
        a: &[u64; 16],
    ) -> Result<(), MemoryError> {
        self.devices.with_snapshot(|devices| {
            let Some(mem) = devices.get(&a[0]) else {
                return Ok(());
            };
            if op == 17 {
                if let Some(&size) = mem.sizes.get(&a[1]) {
                    let len = a[3].min(size.saturating_sub(a[2]));
                    s.memory
                        .check(a[4], len as usize, trames_memory::Access::Write)?;
                    s.array(a[4], len, 1)?;
                }
            } else if matches!(op, 18..=20) {
                if let Some(map) = mem.active.get(&a[1]) {
                    s.mapped_range(*map, op, a)?;
                }
            }
            Ok(())
        })
    }
    fn take_batch(&self) -> Batch {
        self.batch.with(core::mem::take)
    }
    fn store_batch(&self, batch: Batch) {
        let old = self.batch.with(|b| core::mem::replace(b, batch));
        drop(old);
    }
    fn flush_prefix(&self, metrics: &mut TransferMetrics) -> Result<(), u64> {
        let mut batch = self.take_batch();
        let payload = batch.take_prefix();
        if payload.is_empty() {
            return Ok(());
        }
        let mut p = Packet::new(BATCH, self.id, 0);
        p.input = payload.len() as u64;
        metrics.upload_bytes += p.input;
        let Ok(_) = self.exchange(&mut p, &payload, 0) else {
            return Err(LOST);
        };
        if p.status != DONE {
            return Err(LOST);
        }
        if p.value != 0 {
            return Err(p.value);
        }
        Ok(())
    }
    fn prepare_terminal<'a>(
        &self,
        single_action: u64,
        batch_action: u64,
        tail: &'a [u8],
        metrics: &mut TransferMetrics,
    ) -> Result<(u64, Cow<'a, [u8]>), u64> {
        let capacity = self.device.channel.capacity();
        let mut batch = self.take_batch();
        if batch.is_empty() {
            return Ok((single_action, Cow::Borrowed(tail)));
        }
        if let Some(combined) = batch.take_with_tail(tail, capacity) {
            return Ok((batch_action, Cow::Owned(combined)));
        }
        self.store_batch(batch);
        self.flush_prefix(metrics)?;
        Ok((single_action, Cow::Borrowed(tail)))
    }
    fn try_defer(
        &self,
        op: u64,
        a: &[u64; 16],
        snapshot: &mut Snapshot<'_>,
        metrics: &mut TransferMetrics,
    ) -> Result<Option<u64>, MemoryError> {
        if self.batching && queue_call(op) {
            self.local
                .lock()
                .unwrap()
                .devices
                .entry(a[0])
                .or_default()
                .submitted = true;
        }
        if !self.batching || !batchable_prefix(op) || a[0] == 0 {
            return Ok(None);
        }
        let limit = self.batch_limit();
        let eligible = match op {
            15 => self
                .devices
                .with_snapshot(|d| d.get(&a[0]).is_some_and(|m| m.sizes.contains_key(&a[1]))),
            16 => {
                let local = self.local.lock().unwrap();
                local.devices.get(&a[0]).is_some_and(|dev| {
                    let Some(mem) = dev.mems.get(&a[2]) else {
                        return false;
                    };
                    let Some(buf) = dev.buffers.get(&a[1]) else {
                        return false;
                    };
                    let Some(&(align, type_bits)) = dev.buf_reqs.get(&buf.usage) else {
                        return false;
                    };
                    !mem.external
                        && !buf.bound
                        && a[3].is_multiple_of(align)
                        && (type_bits & (1u32 << mem.mem_type)) != 0
                        && buf
                            .size
                            .checked_next_multiple_of(align)
                            .and_then(|s| a[3].checked_add(s))
                            .is_some_and(|end| end <= mem.size)
                        && (buf.usage & BUFFER_USAGE_BDA == 0 || mem.alloc_flags & 2 != 0)
                })
            }
            18 => {
                let (map, coherent) = self.devices.with_snapshot(|d| {
                    let mem = d.get(&a[0]);
                    (
                        mem.and_then(|m| m.active.get(&a[1]).copied()),
                        mem.and_then(|m| m.shared.get(&a[1]))
                            .is_some_and(|r| r.mapped),
                    )
                });
                // An accepted direct map has no staging payload. Keep the
                // unmap ordered with the next call, including re-map/free.
                if let Some(map) = map {
                    let est = map.len.saturating_add(16);
                    if usize::try_from(est)
                        .ok()
                        .is_none_or(|n| !Batch::item_fits(n, limit))
                    {
                        return Ok(None);
                    }
                    snapshot.mapped_range(map, op, a)?;
                    true
                } else {
                    coherent
                }
            }
            33 | 216 | 250 => self.can_batch_update(op, a, &snapshot.data),
            63 => {
                let local = self.local.lock().unwrap();
                local.devices.get(&a[0]).is_some_and(|dev| {
                    let Some(mem) = dev.mems.get(&a[2]) else {
                        return false;
                    };
                    let Some(img) = dev.images.get(&a[1]) else {
                        return false;
                    };
                    let Some((size, align, type_bits)) = img.req else {
                        return false;
                    };
                    !mem.external
                        && !img.bound
                        && a[3].is_multiple_of(align)
                        && (type_bits & (1u32 << mem.mem_type)) != 0
                        && a[3].checked_add(size).is_some_and(|end| end <= mem.size)
                })
            }
            38 => a[2] & !7 == 0,
            40 | 53 => a[2] & !1 == 0,
            49 => self.fences.can_batch_destroy(a[0], a[1]),
            50 => self.fences.can_batch_reset(a, &snapshot.data),
            276 => a[3] > 0 && a[3] <= 64 && a[5] >= 8 && a[5] <= 16384,
            277 => a[3] > 0 && a[3] <= 8192,
            _ => true,
        };
        if !eligible || !Batch::item_fits(snapshot.data.len(), limit) {
            return Ok(None);
        }
        let mut batch = self.take_batch();
        if !batch.fits(snapshot.data.len(), limit) {
            self.store_batch(batch);
            if let Err(err) = self.flush_prefix(metrics) {
                if err == LOST {
                    self.fences.forget(a[0]);
                }
                return Ok(Some(err));
            }
            batch = self.take_batch();
        }
        if !batch.push(op, a, &snapshot.data, limit) {
            self.store_batch(batch);
            return Ok(Some(OOM));
        }
        self.store_batch(batch);
        match op {
            12 => {
                if let Some(dev) = self.local.lock().unwrap().devices.get_mut(&a[0]) {
                    dev.buffers.remove(&a[1]);
                }
            }
            15 | 18 | 24 | 30 => self.committed(op, a, &snapshot.data, &[]),
            16 => {
                if let Some(buf) = self
                    .local
                    .lock()
                    .unwrap()
                    .devices
                    .get_mut(&a[0])
                    .and_then(|dev| dev.buffers.get_mut(&a[1]))
                {
                    buf.bound = true;
                }
            }
            61 => {
                if let Some(dev) = self.local.lock().unwrap().devices.get_mut(&a[0]) {
                    dev.images.remove(&a[1]);
                }
            }
            63 => {
                if let Some(img) = self
                    .local
                    .lock()
                    .unwrap()
                    .devices
                    .get_mut(&a[0])
                    .and_then(|dev| dev.images.get_mut(&a[1]))
                {
                    img.bound = true;
                }
            }
            49 => self.fences.defer_destroy(a[0], a[1]),
            50 => self.fences.defer_reset(a, &snapshot.data),
            _ => (),
        }
        Ok(Some(0))
    }
    fn mappings(
        &self,
        s: &mut Snapshot<'_>,
        op: u64,
        a: &[u64; 16],
        metrics: &mut TransferMetrics,
    ) -> Result<(), MemoryError> {
        if !Snapshot::uses_mappings(op) {
            return Ok(());
        }
        if matches!(op, 51 | 118 | 119 | 201 | 202 | 222 | 223) && self.fences.is_clean(a[0]) {
            return Ok(());
        }
        self.devices.with_snapshot(|devices| {
            let memory = devices.get(&a[0]);
            if self.plans
                && !matches!(op, 17..=20)
                && (op == 259 || memory.is_some_and(|mem| !mem.active.is_empty()))
            {
                let mut p = Packet::new(PLAN, self.id, 0);
                p.operation = op;
                p.args = *a;
                p.input = s.data.len() as u64;
                metrics.upload_bytes += p.input;
                let plan = self
                    .device
                    .channel
                    .exchange(&mut p, &s.data)
                    .map_err(|_| MemoryError::InvalidRange)?;
                metrics.download_bytes += plan.len() as u64;
                if p.status == DONE && p.value == 0 {
                    return s.planned(op, a, &plan, |id| memory?.active.get(&id).copied());
                }
                // Query has no side effects. Malformed commands and monitors
                // without a usable plan retain normal driver error handling.
            }
            let Some(mem) = memory else {
                return Ok(());
            };
            if op == 17 {
                if let Some(&size) = mem.sizes.get(&a[1]) {
                    let len = a[3].min(size.saturating_sub(a[2]));
                    s.memory
                        .check(a[4], len as usize, trames_memory::Access::Write)?;
                    s.array(a[4], len, 1)?;
                }
            } else if matches!(op, 18..=20) {
                if let Some(map) = mem.active.get(&a[1]) {
                    s.mapped_range(*map, op, a)?;
                }
            } else if !matches!(op, 33 | 216 | 250) || self.plans {
                for (_, map) in &mem.active {
                    s.mapped_range(*map, op, a)?;
                }
            }
            Ok(())
        })
    }
    fn committed(&self, op: u64, a: &[u64; 16], input: &[u8], reply: &[u8]) {
        if matches!(op, 9 | 14 | 15 | 17 | 18) {
            self.devices.edit(|devices| {
                if op == 9 {
                    devices.remove(&a[0]);
                    return;
                }
                if op == 14 && devices.get(&a[0]).is_none() {
                    devices.insert(a[0], Memory::default());
                }
                let Some(mem) = devices.get_mut(&a[0]) else {
                    return;
                };
                match op {
                    14 => {
                        if let Some(id) = record(reply).and_then(|(_, b, _)| word(b, 0)) {
                            mem.sizes.insert(id, a[1]);
                        }
                    }
                    15 | 18 => {
                        mem.active.remove(&a[1]);
                        if op == 15 {
                            mem.sizes.remove(&a[1]);
                            mem.shared.remove(&a[1]);
                        } else if let Some(r) = mem.shared.get_mut(&a[1]) {
                            r.mapped = false;
                        }
                    }
                    17 => {
                        if let Some(r) = mem.shared.get_mut(&a[1]) {
                            r.mapped = a[8] != 0 && r.token == a[8];
                            if r.mapped {
                                mem.active.remove(&a[1]);
                                return;
                            }
                        }
                        if let Some(&size) = mem.sizes.get(&a[1]) {
                            mem.active.insert(
                                a[1],
                                Mapping {
                                    address: a[4],
                                    offset: a[2],
                                    len: a[3].min(size.saturating_sub(a[2])),
                                },
                            );
                        }
                    }
                    _ => (),
                }
            });
        }
        let mut local = self.local.lock().unwrap();
        match op {
            9 => {
                local.devices.remove(&a[0]);
            }
            11 if a[4] == 0 => {
                if let Some(id) = record(reply).and_then(|(_, b, _)| word(b, 0)) {
                    let dev = local.devices.entry(a[0]).or_default();
                    dev.allowed_buffer_usage |= a[2] as u32;
                    dev.buffers.insert(
                        id,
                        BufMeta {
                            size: a[1],
                            usage: a[2] as u32,
                            bound: false,
                        },
                    );
                }
            }
            12 => {
                if let Some(dev) = local.devices.get_mut(&a[0]) {
                    dev.buffers.remove(&a[1]);
                }
            }
            13 => {
                if let Some(bytes) = record(reply).map(|(_, b, _)| b).filter(|b| b.len() == 24) {
                    let r_size = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                    let r_align = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
                    let r_bits = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
                    if r_align > 0 && r_align.is_power_of_two() && r_align <= 4096 {
                        if let Some(dev) = local.devices.get_mut(&a[0]) {
                            if let Some(&buf) = dev.buffers.get(&a[1]) {
                                if buf.size.checked_next_multiple_of(r_align) == Some(r_size) {
                                    dev.buf_reqs.insert(buf.usage, (r_align, r_bits));
                                }
                            }
                        }
                    }
                }
            }
            14 => {
                if let Some(id) = record(reply).and_then(|(_, b, _)| word(b, 0)) {
                    local.devices.entry(a[0]).or_default().mems.insert(
                        id,
                        MemMeta {
                            size: a[1],
                            mem_type: a[2] as u8,
                            alloc_flags: a[4] as u32,
                            external: a[7] != 0,
                        },
                    );
                }
            }
            15 => {
                if let Some(dev) = local.devices.get_mut(&a[0]) {
                    dev.mems.remove(&a[1]);
                }
            }
            16 => {
                if let Some(buf) = local
                    .devices
                    .get_mut(&a[0])
                    .and_then(|dev| dev.buffers.get_mut(&a[1]))
                {
                    buf.bound = true;
                }
            }
            23 | 24 | 30 | 31 | 32 | 129 if self.batching => {
                let dev = local.devices.entry(a[0]).or_default();
                if let Some(sets) = &mut dev.descriptors {
                    if sets.commit(op, a, input, reply).is_none() {
                        dev.descriptors = None;
                    }
                }
            }
            58 => {
                if let Some(bytes) = record(reply).map(|(_, b, _)| b).filter(|b| b.len() == 12) {
                    if local.format_props.len() < 512 {
                        let mut arr = [0u8; 12];
                        arr.copy_from_slice(bytes);
                        local.format_props.insert((a[0], a[1]), arr);
                    }
                }
            }
            59 if a[7] == 0 && a[8] == 0 => {
                if let Some(bytes) = record(reply).map(|(_, b, _)| b).filter(|b| b.len() == 32) {
                    if local.image_format_props.len() < 1024 {
                        let mut arr = [0u8; 32];
                        arr.copy_from_slice(bytes);
                        local
                            .image_format_props
                            .insert((a[0], a[1], a[2], a[3], a[4], a[5]), (0, arr));
                    }
                }
            }
            60 if a[8] != u64::MAX - 1 && a[8] != u64::MAX - 2 => {
                if let Some(id) = record(reply).and_then(|(_, b, _)| word(b, 0)) {
                    local.devices.entry(a[0]).or_default().images.insert(
                        id,
                        ImgMeta {
                            bound: false,
                            req: None,
                        },
                    );
                }
            }
            61 => {
                if let Some(dev) = local.devices.get_mut(&a[0]) {
                    dev.images.remove(&a[1]);
                }
            }
            62 => {
                if let Some(bytes) = record(reply).map(|(_, b, _)| b).filter(|b| b.len() == 24) {
                    let r_size = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                    let r_align = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
                    let r_bits = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
                    if r_align > 0 && r_align.is_power_of_two() {
                        if let Some(img) = local
                            .devices
                            .get_mut(&a[0])
                            .and_then(|dev| dev.images.get_mut(&a[1]))
                        {
                            img.req = Some((r_size, r_align, r_bits));
                        }
                    }
                }
            }
            63 => {
                if let Some(img) = local
                    .devices
                    .get_mut(&a[0])
                    .and_then(|dev| dev.images.get_mut(&a[1]))
                {
                    img.bound = true;
                }
            }
            127 => {
                if let Some(dev) = local.devices.get_mut(&a[0]) {
                    if let Some(&buf) = dev.buffers.get(&a[1]) {
                        let range = if a[4] == u64::MAX {
                            buf.size.saturating_sub(a[3])
                        } else {
                            a[4]
                        };
                        if range > 0 {
                            dev.texel_offset_gcd = if a[3] != 0 {
                                let base = if dev.texel_offset_gcd == 0 {
                                    256
                                } else {
                                    dev.texel_offset_gcd
                                };
                                gcd(base, a[3])
                            } else if dev.texel_offset_gcd == 0 {
                                256
                            } else {
                                dev.texel_offset_gcd
                            };
                            dev.texel_formats
                                .entry((a[2], buf.usage))
                                .and_modify(|tm| {
                                    tm.elem_gcd = gcd(tm.elem_gcd, range);
                                    tm.max_range = tm.max_range.max(range);
                                })
                                .or_insert(TexelMeta {
                                    elem_gcd: range,
                                    max_range: range.max(65536),
                                });
                        }
                    }
                }
            }
            _ => (),
        }
    }
    fn release(&self, action: u64, job: u64) {
        let _ = self
            .device
            .channel
            .exchange(&mut Packet::new(action, self.id, job), &[]);
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        drop(self.take_batch());
        self.release(CLOSE, 0)
    }
}
struct Remote(Arc<Session>);

impl Graph for Remote {
    fn surface(&self, _: u64) -> SurfaceLease {
        None
    }
    fn invoke(&self, r: &mut Request<'_>, m: &mut dyn Buffers) -> Result<Submission, MemoryError> {
        if let Some(value) = self.0.try_local_query(r.operation, &r.args, m)? {
            return Ok(Submission::Complete(value));
        }
        if let Some(value) = self
            .0
            .try_defer_client_create(r.operation, &r.args, m, r.metrics)?
        {
            return Ok(Submission::Complete(value));
        }
        let channel = &self.0.device.channel;
        // The monitor never chooses a virtual address or follows user
        // arguments as RAM offsets. Only this graph can attach an offer.
        let a = &r.args;
        let direct = if r.operation == 17 && a[5] == MAP_SHARED {
            self.0.devices.with_snapshot(|devices| {
                let mem = devices.get(&a[0])?;
                let retained = mem.shared.get(&a[1])?;
                let size = *mem.sizes.get(&a[1])?;
                let len = if a[3] == u64::MAX {
                    size.checked_sub(a[2])?
                } else {
                    a[3]
                };
                let page = trames_memory::PAGE_SIZE;
                let pad = a[2] % page;
                if len == 0 || a[2].checked_add(len)? > size || a[4] % page != pad {
                    return None;
                }
                let span = len.checked_add(pad)?.checked_next_multiple_of(page)?;
                let view = retained.mapping.with_offset((a[2] - pad) as usize)?;
                Some((retained.token, a[4] - pad, span, view))
            })
        } else {
            None
        };
        if let Some((_, address, len, _)) = &direct {
            if !m.can_import() {
                return Ok(Submission::Checkpoint);
            }
            m.check(*address, *len as usize, trames_memory::Access::Read)?;
            m.check(*address, *len as usize, trames_memory::Access::Write)?;
        }
        let mut snapshot = Snapshot {
            data: Vec::new(),
            limit: channel.capacity(),
            memory: m,
        };
        match snapshot.capture(r.operation, &r.args) {
            Err(MemoryError::InvalidRange) => return Ok(Submission::Complete(OOM)),
            result => result?,
        }
        if let Some(value) = self.0.fences.local(r.operation, &r.args, &snapshot.data) {
            return Ok(Submission::Complete(value));
        }
        match self
            .0
            .try_defer(r.operation, &r.args, &mut snapshot, r.metrics)
        {
            Ok(Some(value)) => return Ok(Submission::Complete(value)),
            Ok(None) => (),
            Err(MemoryError::InvalidRange) => return Ok(Submission::Complete(OOM)),
            Err(error) => return Err(error),
        }
        let command_len = snapshot.data.len();
        let inline_plan = if direct.is_none() && Snapshot::uses_mappings(r.operation) {
            if matches!(r.operation, 17..=20) {
                match self
                    .0
                    .mappings_explicit(&mut snapshot, r.operation, &r.args)
                {
                    Err(MemoryError::InvalidRange) => return Ok(Submission::Complete(OOM)),
                    result => result?,
                }
                false
            } else if matches!(r.operation, 51 | 118 | 119 | 201 | 202 | 222 | 223)
                && self.0.fences.is_clean(r.args[0])
            {
                false
            } else if r.operation != 259 && !self.0.has_active_mappings(r.args[0]) {
                false
            } else if self.0.batching {
                true
            } else {
                match self
                    .0
                    .mappings(&mut snapshot, r.operation, &r.args, r.metrics)
                {
                    Err(MemoryError::InvalidRange) => return Ok(Submission::Complete(OOM)),
                    result => result?,
                }
                false
            }
        } else {
            false
        };
        let mut p = Packet::new(CALL, self.0.id, 0);
        p.operation = r.operation;
        p.args = r.args;
        if matches!(r.operation, 110 | 111) {
            // Consume the grant resolved from the original OFD. Never use
            // a Linux fd, a user argument or a different display's token.
            p.args[1] = 0;
            if let Some((owner, token)) = &r.authenticated {
                if self
                    .0
                    .device
                    .display
                    .get()
                    .and_then(|weak| weak.upgrade())
                    .is_some_and(|registered| Arc::ptr_eq(&registered, owner))
                {
                    p.job = *token;
                }
            }
        }
        // Pin the actual open file across the synchronous request. Replace the
        // Linux descriptor with a single-entry monitor view. Only a successful
        // vkAllocateMemory consumes the caller's descriptor.
        let import = if r.operation == 241 || (r.operation == 14 && a[7] != 0) {
            let fd = if r.operation == 241 { a[1] } else { a[7] - 1 };
            let resolve = || {
                let fd = u32::try_from(fd).ok()?;
                let files = r.images?;
                let image = files.lookup(fd).ok()?;
                let (token, plane) = image.video_plane()?;
                Some((files, fd, image, token, plane))
            };
            let Some((files, fd, image, token, plane)) = resolve() else {
                return Ok(Submission::Complete((-1000072003i64) as u64));
            };
            p.job = token;
            p.args[15] = u64::from(plane);
            if r.operation == 241 {
                p.args[1] = 0;
            } else {
                p.args[7] = 1;
            }
            Some((files, fd, image))
        } else {
            None
        };
        // Capture before dispatch. A callback may already have fired by
        // the time Session subscribes and performs its deciding poll.
        // CALL.job is otherwise reserved for authenticated surfaces on
        // 110/111. Only operations that can suspend need a subscription.
        let route = if self.0.device.job_events
            && (matches!(r.operation, 2 | 9 | 27 | 70 | 201 | 202 | 251)
                || self.0.queue_events && queue_call(r.operation))
        {
            let Ok(route) = self.0.device.events.register::<1>() else {
                return Ok(Submission::Complete(OOM));
            };
            p.job = route.first();
            Some(route)
        } else {
            None
        };
        let route_token = p.job;
        let observed = route
            .as_ref()
            .map_or_else(|| self.0.bell(), Routes::bell)
            .generation();
        let (action, payload) = match self.0.prepare_terminal(
            if inline_plan { CALL_PLAN } else { CALL },
            if inline_plan {
                BATCH_CALL_PLAN
            } else {
                BATCH_CALL
            },
            &snapshot.data,
            r.metrics,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                if err == LOST {
                    self.0.fences.forget(r.args[0]);
                }
                return Ok(Submission::Complete(err));
            }
        };
        p.action = action;
        p.input = payload.len() as u64;
        r.metrics.upload_bytes += p.input;
        let mut offer = None;
        if r.operation == 14 && import.is_none() {
            p.args[8..10].fill(0);
            if self.0.retained_ram
                && a[5] == 1
                && a[7] == 0
                && a[1] != 0
                && a[1] <= self.0.max_alloc
                && a[1].is_multiple_of(trames_memory::PAGE_SIZE)
            {
                offer = channel.offer(a[1] as usize);
                if let Some((token, offset, _)) = &offer {
                    p.args[8] = *token;
                    p.args[9] = *offset;
                }
            }
        } else if r.operation == 17 {
            p.args[8] = direct.as_ref().map_or(0, |d| d.0);
            if direct.is_none() && p.args[5] == MAP_SHARED {
                p.args[5] = 0;
            }
        }
        let expected_out = if direct.is_some() {
            0
        } else {
            self.0.expected_output(r.operation, &r.args)
        };
        let mut reply = match self.0.exchange(&mut p, &payload, expected_out) {
            Ok(data) => data,
            Err(e) => {
                self.0.fences.forget(r.args[0]);
                return Ok(Submission::Complete(e as i64 as u64));
            }
        };
        if p.status == NEED_MAPPINGS {
            // Prefix items (if any) have already committed on the host.
            // Stage only the requested mapping ranges and issue the plain CALL.
            r.metrics.download_bytes += reply.len() as u64;
            match self
                .0
                .apply_plan(&mut snapshot, r.operation, &r.args, &reply)
            {
                Err(MemoryError::InvalidRange) => return Ok(Submission::Complete(OOM)),
                result => result?,
            }
            p = Packet::new(CALL, self.0.id, route_token);
            p.operation = r.operation;
            p.args = r.args;
            if matches!(r.operation, 110 | 111) {
                p.args[1] = 0;
            }
            p.input = snapshot.data.len() as u64;
            r.metrics.upload_bytes += p.input;
            reply = match self.0.exchange(&mut p, &snapshot.data, expected_out) {
                Ok(data) => data,
                Err(e) => {
                    self.0.fences.forget(r.args[0]);
                    return Ok(Submission::Complete(e as i64 as u64));
                }
            };
        }
        let captured = snapshot.data;
        if let Some((token, _, allocation)) = offer {
            if p.status == DONE && p.value == 0 && p.args[8] == token {
                let Some(id) = record(&reply).and_then(|(_, b, _)| word(b, 0)) else {
                    return Ok(Submission::Complete(LOST));
                };
                self.0.devices.edit(|devices| {
                    if devices.get(&a[0]).is_none() {
                        devices.insert(a[0], Memory::default());
                    }
                    devices.get_mut(&a[0]).unwrap().shared.insert(
                        id,
                        Retained {
                            token,
                            mapping: allocation.clone(),
                            mapped: false,
                        },
                    );
                });
            } else if p.status == DONE && p.args[8] == 0 {
                // Only a confirmed rejection permits immediate reclamation.
                // A lost reply must leave the driver reference intact.
                channel.retire(token);
            }
        }
        if let Some((_, address, len, view)) = direct {
            if p.status == DONE && p.value == 0 {
                if let Err(error) = m.import(address, len, view) {
                    // Roll back the driver map before allowing a page wait
                    // or a retry. No second vkMapMemory on a live mapping.
                    let mut undo = Packet::new(CALL, self.0.id, 0);
                    undo.operation = 18;
                    undo.args[..2].copy_from_slice(&a[..2]);
                    if channel.exchange(&mut undo, &[]).is_err()
                        || undo.status != DONE
                        || undo.value != 0
                    {
                        return Ok(Submission::Complete(LOST));
                    }
                    return Err(error);
                }
            }
        }
        let command_slice = if captured.len() == command_len {
            &captured[..]
        } else {
            &captured[captured.len() - command_len..]
        };
        let targets = self.0.fences.begin(r.operation, &r.args, command_slice);
        let pending = p.status == PENDING && p.job != 0;
        if p.status == DONE && p.value == 0 {
            if let Some((files, fd, _)) = &import {
                if r.operation == 14 {
                    files.close(*fd);
                }
            }
            self.0
                .committed(p.operation, &p.args, command_slice, &reply);
        } else if p.status == DONE
            && p.operation == 59
            && p.args[7] == 0
            && p.args[8] == 0
            && p.value != LOST
            && p.value != OOM
        {
            let mut local = self.0.local.lock().unwrap();
            if local.image_format_props.len() < 1024 {
                local.image_format_props.insert(
                    (
                        p.args[0], p.args[1], p.args[2], p.args[3], p.args[4], p.args[5],
                    ),
                    (p.value, [0u8; 32]),
                );
            }
        }
        let result = if pending {
            None
        } else if p.status == DONE {
            Some(p.value)
        } else {
            Some(LOST)
        };
        let mut output = Reply::new(reply, result, r.metrics);
        let copied = output.copy(m);
        self.0.fences.response(
            (r.operation, &r.args),
            &p,
            command_slice,
            output.bytes(),
            &targets,
            copied.is_ok(),
        );
        let deferred = match copied {
            Ok(Some(value)) => return Ok(Submission::Complete(value)),
            Ok(None) => None,
            Err(MemoryError::Pending(_)) => {
                output.suspend(&self.0.fences, r.args[0]);
                Some(output)
            }
            Err(error) => {
                if pending && !queue_call(p.operation) {
                    self.0.release(CANCEL, p.job);
                }
                return Err(error);
            }
        };
        Ok(Submission::Pending(Arc::new(Ticket {
            targets,
            wake: match route {
                Some(route) if pending => Wake::Job(route),
                None if pending => Wake::Legacy,
                _ => Wake::Writeback(Bell::default()),
            },
            session: self.0.clone(),
            op: p.operation,
            args: p.args,
            compile: pending && p.value != 0,
            progress: Slot::new(Some(Progress {
                id: if pending { p.job } else { 0 },
                observed,
                deadline: if pending {
                    deadline(p.deadline_ns)
                } else {
                    None
                },
                output: deferred,
            })),
        })))
    }
}
enum Wake {
    Job(Routes<1>),
    // A completed call may still be waiting for a guest output page.
    Writeback(Bell),
    Legacy,
}
struct Ticket {
    targets: Vec<fences::Generation>,
    wake: Wake,
    op: u64,
    args: [u64; 16],
    session: Arc<Session>,
    compile: bool,
    progress: Slot<Option<Progress>>,
}

// Only the context lease can poll. It takes the entire operation, including
// responsibility for cancelling a rearmed host job. Closing the slot is final.
#[derive(Default)]
struct Progress {
    id: u64,
    observed: u64,
    deadline: Option<Instant>,
    output: Option<Reply>,
}
fn deadline(ns: u64) -> Option<Instant> {
    if ns == u64::MAX {
        return None;
    }
    Instant::now().checked_add(Duration::from_nanos(ns))
}
impl Ticket {
    fn bell(&self) -> &Bell {
        match &self.wake {
            Wake::Job(route) => route.bell(),
            Wake::Writeback(local) => local,
            Wake::Legacy => self.session.bell(),
        }
    }
    fn publish(
        &self,
        current: &mut Progress,
        mut output: Reply,
        m: &mut dyn Buffers,
    ) -> Result<Option<u64>, MemoryError> {
        // Only the context lease may poll. Take ownership before accessing
        // user memory, so cancellation never waits on a page under the gate.
        let result = output.copy(m);
        if matches!(result, Err(MemoryError::Pending(_))) {
            output.suspend(&self.session.fences, self.args[0]);
            current.output = Some(output);
        }
        result
    }
    fn advance(
        &self,
        current: &mut Progress,
        m: &mut dyn Buffers,
        metrics: &mut TransferMetrics,
    ) -> Result<Option<u64>, MemoryError> {
        if let Some(output) = current.output.take() {
            if let Some(value) = self.publish(current, output, m)? {
                return Ok(Some(value));
            }
        }
        let id = current.id;
        if id == 0 {
            return Ok(Some(LOST));
        }
        // If the shared wakeup ring already delivered a zero-output completion,
        // retire the ticket locally without an extra POLL VM exit.
        if let Some((value, clean_device)) = self.bell().take_completion() {
            current.id = 0;
            if self.progress.with(|slot| slot.is_none()) {
                return Ok(Some(LOST));
            }
            let mut p = Packet::new(POLL, self.session.id, 0);
            p.status = DONE;
            p.value = value;
            p.deadline_ns = clean_device;
            self.session
                .fences
                .response((self.op, &self.args), &p, &[], &[], &self.targets, true);
            return Ok(Some(value));
        }
        // Ring-only replies carry the complete result. A racing wake
        // cannot be converted to a POLL against a driver job with that id.
        if queue_call(self.op) {
            return Ok(None);
        }
        // The host subscribed before its own deciding poll. Until this
        // job is signalled or its timer expires no new exit is needed.
        let generation = self.bell().generation();
        if generation == current.observed && current.deadline.is_none_or(|end| Instant::now() < end)
        {
            return Ok(None);
        }
        let mut snapshot = Snapshot {
            memory: m,
            limit: self.session.device.channel.capacity(),
            data: Vec::new(),
        };
        let inline_plan = if Snapshot::uses_mappings(self.op) {
            if matches!(self.op, 51 | 118 | 119 | 201 | 202 | 222 | 223)
                && self.session.fences.is_clean(self.args[0])
            {
                false
            } else if !self.session.has_active_mappings(self.args[0]) {
                false
            } else if self.session.batching {
                true
            } else {
                self.session
                    .mappings(&mut snapshot, self.op, &self.args, metrics)?;
                false
            }
        } else {
            false
        };
        let (action, payload) = match self.session.prepare_terminal(
            if inline_plan { POLL_PLAN } else { POLL },
            if inline_plan {
                BATCH_POLL_PLAN
            } else {
                BATCH_POLL
            },
            &snapshot.data,
            metrics,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                if err == LOST {
                    self.session.fences.forget(self.args[0]);
                }
                return Ok(Some(err));
            }
        };
        let mut p = Packet::new(action, self.session.id, id);
        if inline_plan {
            p.operation = self.op;
            p.args = self.args;
        }
        p.input = payload.len() as u64;
        metrics.upload_bytes += p.input;
        let Ok(mut reply) = self.session.exchange(&mut p, &payload, 0) else {
            self.session.fences.forget(self.args[0]);
            return Ok(Some(LOST));
        };
        if p.status == NEED_MAPPINGS {
            // An input page fault must not consume the only completion wake.
            metrics.download_bytes += reply.len() as u64;
            self.session
                .apply_plan(&mut snapshot, self.op, &self.args, &reply)?;
            p = Packet::new(POLL, self.session.id, id);
            p.input = snapshot.data.len() as u64;
            metrics.upload_bytes += p.input;
            let Ok(data) = self.session.exchange(&mut p, &snapshot.data, 0) else {
                self.session.fences.forget(self.args[0]);
                return Ok(Some(LOST));
            };
            reply = data;
        }
        current.observed = generation;
        if p.status != PENDING {
            current.id = 0;
        }
        if self.progress.with(|slot| slot.is_none()) || !matches!(p.status, PENDING | DONE) {
            self.session.fences.forget(self.args[0]);
            return Ok(Some(LOST));
        }
        if p.status == PENDING {
            current.deadline = deadline(p.deadline_ns);
            return self.publish(current, Reply::new(reply, None, metrics), m);
        }
        current.deadline = None;
        if p.value == 0 {
            self.session.committed(self.op, &self.args, &[], &reply)
        }
        let result = self.publish(current, Reply::new(reply, Some(p.value), metrics), m);
        self.session.fences.response(
            (self.op, &self.args),
            &p,
            &[],
            &[],
            &self.targets,
            result.is_ok(),
        );
        result
    }
    fn release(&self, current: Progress) {
        // An accepted queue submission owns its resources even when the
        // caller goes away. Dropping the route retires only the listener.
        if current.id != 0 && !queue_call(self.op) {
            self.session.release(CANCEL, current.id);
        }
    }
}
impl Job for Ticket {
    fn subscribe(&self, signal: &Arc<IoSignal>) -> JobSubscription {
        (self.bell().ready.subscribe(signal), None)
    }
    fn poll(
        &self,
        m: &mut dyn Buffers,
        metrics: &mut TransferMetrics,
    ) -> Result<Option<u64>, MemoryError> {
        let Some(mut current) = self
            .progress
            .with(|slot| slot.as_mut().map(core::mem::take))
        else {
            return Ok(Some(LOST));
        };
        let result = self.advance(&mut current, m, metrics);
        // No user access, exchange, notification or reply destructor under the
        // gate. Cancellation while polling must also win against a page wait.
        let waiting = matches!(result, Ok(None) | Err(MemoryError::Pending(_)));
        let active = self.progress.with(|slot| {
            if slot.is_none() {
                return false;
            }
            *slot = waiting.then(|| core::mem::take(&mut current));
            true
        });
        self.release(current);
        if waiting && !active {
            Ok(Some(LOST))
        } else {
            result
        }
    }
    fn cancel(&self) {
        if let Some(current) = self.progress.take() {
            self.bell().signal();
            self.release(current);
        }
    }
    fn deadline(&self) -> Option<Instant> {
        self.progress.with(|slot| slot.as_ref()?.deadline)
    }
    fn is_compile(&self) -> bool {
        self.compile
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        if let Some(current) = self.progress.get_mut().take() {
            self.release(current);
        }
    }
}
