// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::{
    Budget, Buffers, Device, Graph, Job, JobSubscription, Request, Submission, SurfaceLease,
    TransferMetrics,
};
use alloc::sync::Arc;
use core::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use trames_memory::MemoryError;
use trames_shared::collections::CatalogMap;
use trames_shared::state::Catalog;
use trames_shared::{time::Instant, IoSignal, Readiness};

pub trait Channel: Send + Sync {
    fn capacity(&self) -> usize;
    fn exchange(&self, p: &mut Packet, input: &[u8]) -> Result<Vec<u8>, i32>;
}
// Slots are notification hints only. Sharing a bit may cause an extra
// recheck; it imposes no limit on contexts, pending jobs or CPU topology.
#[derive(Default)]
struct Bell {
    epoch: AtomicU64,
    ready: Arc<Readiness>,
}
impl Bell {
    fn signal(&self) {
        self.epoch.fetch_add(1, Ordering::Release);
        self.ready.notify_atomic();
    }
    fn generation(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }
}
#[derive(Clone)]
pub struct Connector {
    channel: Arc<dyn Channel>,
    bells: Arc<[Bell; 64]>,
    display: Arc<trames_shared::Published<alloc::sync::Weak<dyn Send + Sync>>>,
}
impl Connector {
    pub fn new(channel: Arc<dyn Channel>) -> Self {
        Self {
            channel,
            display: Default::default(),
            bells: Arc::new(core::array::from_fn(|_| Bell::default())),
        }
    }
    pub fn bind_display(&self, session: crate::DisplaySession) -> bool {
        self.display.set(Arc::downgrade(&session)).is_ok()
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
        self.channel.exchange(&mut p, &[])?;
        if p.status != DONE || p.context == 0 || p.value != 0 {
            return Err(-4);
        }
        Ok(Arc::new(Remote(Arc::new(Session {
            device: self.clone(),
            id: p.context,
            devices: Catalog::new(Default::default()),
        }))))
    }
}
#[derive(Clone, Default)]
struct Memory {
    sizes: CatalogMap<u64, u64>,
    active: CatalogMap<u64, (u64, u64)>,
}
struct Session {
    devices: Catalog<CatalogMap<u64, Memory>>,
    device: Connector,
    id: u64,
}
impl Session {
    fn bell(&self) -> &Bell {
        &self.device.bells[self.id as usize % 64]
    }
    fn mappings(&self, s: &mut Snapshot<'_>, op: u64, a: &[u64; 16]) -> Result<(), MemoryError> {
        if !matches!(
            op,
            17..=20 | 51 | 52 | 56 | 120 | 201 | 202 | 222 | 223 | 271
        ) {
            return Ok(());
        }
        self.devices.with_snapshot(|devices| {
            let Some(mem) = devices.get(&a[0]) else {
                return Ok(());
            };
            match op {
                17 => {
                    let Some(size) = mem.sizes.get(&a[1]) else {
                        return Ok(());
                    };
                    let size = a[3].min(size.saturating_sub(a[2]));
                    s.memory
                        .check(a[4], size as usize, trames_memory::Access::Write)?;
                    s.array(a[4], size, 1)?;
                }
                18..=20 => {
                    if let Some(&(address, len)) = mem.active.get(&a[1]) {
                        s.array(address, len, 1)?
                    }
                }
                _ => {
                    for (_, &(address, len)) in &mem.active {
                        s.array(address, len, 1)?
                    }
                }
            }
            Ok(())
        })
    }
    fn committed(&self, op: u64, a: &[u64; 16], reply: &[u8]) {
        if !matches!(op, 9 | 14 | 15 | 17 | 18) {
            return;
        }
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
                    }
                }
                17 => {
                    if let Some(&size) = mem.sizes.get(&a[1]) {
                        mem.active
                            .insert(a[1], (a[4], a[3].min(size.saturating_sub(a[2]))));
                    }
                }
                _ => (),
            }
        });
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
        self.release(CLOSE, 0)
    }
}
struct Remote(Arc<Session>);

/// Snapshot arrays before following any nested pointer. In particular the
/// submission header cannot be changed between validation and marshalling.
struct Snapshot<'a> {
    data: Vec<u8>,
    limit: usize,
    memory: &'a dyn Buffers,
}
impl Snapshot<'_> {
    fn array(&mut self, addr: u64, count: u64, stride: u64) -> Result<(), MemoryError> {
        if count == 0 {
            return Ok(());
        }
        let len = count.checked_mul(stride).ok_or(MemoryError::InvalidRange)?;
        let bytes = append(&mut self.data, self.limit, addr, len as usize)
            .ok_or(MemoryError::InvalidRange)?;
        self.memory.read(addr, bytes)
    }
    fn capture(&mut self, op: u64, a: &[u64; 16]) -> Result<(), MemoryError> {
        match op {
            6 if a[2] != 0 => self.array(a[1], 1, 4)?,
            8 => self.array(a[9], a[10], 24)?,
            11 if a[4] == 1 => self.array(a[5], a[6], 4)?,
            21 => self.array(a[1], a[2], 1)?,
            23 | 212 => {
                let first = self.data.len() + 16;
                self.array(a[1], a[2], if a[5] == 6 { 48 } else { 32 })?;
                if a[5] == 6 {
                    for i in 0..a[2] as usize {
                        let row = first + i * 48;
                        let addr = word(&self.data, row + 40).ok_or(MemoryError::InvalidRange)?;
                        if addr != 0 {
                            self.array(
                                addr,
                                word(&self.data, row + 16).ok_or(MemoryError::InvalidRange)?,
                                8,
                            )?
                        }
                    }
                }
            }
            25 => {
                self.array(a[1], a[2], 8)?;
                self.array(a[3], a[4], 24)?;
            }
            27 => {
                let start = a[3] & 0x00ff_ffff_ffff_ffff;
                let mut n = 0;
                while n < 256 {
                    let at = start + n;
                    let len =
                        (256 - n).min(trames_memory::PAGE_SIZE - at % trames_memory::PAGE_SIZE);
                    self.array(at, len, 1)?;
                    if self.data[self.data.len() - len as usize..].contains(&0) {
                        break;
                    }
                    n += len;
                }
                self.array(a[5], a[6], 24)?;
                self.array(a[7], a[8], 1)?;
            }
            29 => self.array(a[1], a[2], 16)?,
            31 | 32 => {
                self.array(a[2], a[3], 8)?;
                if op == 31 && a[5] != 0 {
                    self.array(a[5], a[3], 4)?
                }
            }
            33 => self.array(a[6], a[4], 24)?,
            42 => {
                self.array(a[4], a[5], 8)?;
                self.array(a[7], a[8], 4)?
            }
            45 => self.array(a[4], a[5], 24)?,
            47 => self.array(a[5], a[4], 1)?,
            250 => {
                let first = self.data.len() + 16;
                self.array(a[1], a[2], 72)?;
                for i in 0..a[2] as usize {
                    let row = first + i * 72;
                    if word(&self.data, row) == Some(33) {
                        let addr = word(&self.data, row + 56).ok_or(MemoryError::InvalidRange)?;
                        let count = word(&self.data, row + 40).ok_or(MemoryError::InvalidRange)?;
                        self.array(addr, count, 24)?;
                    }
                }
            }
            38 if a[3] != 0 => self.array(a[3], 6, 8)?,
            85 | 86 | 89 if a[3] != 0 => self.array(a[2], 1, 4)?,
            91 => self.array(a[4], a[5], 8)?,
            112 => self.array(a[2], a[3], 1)?,
            219 => self.array(a[2], a[3], 8)?,
            50 | 201 => self.array(a[1], a[2], 8)?,
            52 => self.array(a[2], a[3], 8)?,
            56 | 120 | 271 => {
                let stride = if op == 120 { 9 } else { 7 };
                let first = self.data.len() + 16;
                self.array(a[2], a[3], stride * 8)?;
                for i in 0..a[3] {
                    let mut r = [0; 9];
                    for (j, v) in r[..stride as usize].iter_mut().enumerate() {
                        *v = word(&self.data, first + 8 * ((i * stride) as usize + j))
                            .ok_or(MemoryError::InvalidRange)?;
                    }
                    if op == 271 {
                        self.array(r[1], r[2], 32)?;
                        self.array(r[3], r[4], 16)?;
                        self.array(r[5], r[6], 32)?;
                    } else {
                        self.array(r[0], r[1], 8)?;
                        self.array(r[2], r[1], 4)?;
                        self.array(r[3], r[4], 8)?;
                        self.array(r[5], r[6], 8)?;
                        if op == 120 {
                            self.array(r[7], r[1], 8)?;
                            self.array(r[8], r[6], 8)?
                        }
                    }
                }
            }
            202 => {
                self.array(a[1], a[3], 8)?;
                self.array(a[2], a[3], 8)?;
            }
            276 => {
                self.array(a[2], a[3], 136)?;
                self.array(a[4], a[5], 1)?;
            }
            277 => self.array(a[2], a[3], 8)?,
            _ => (),
        }
        Ok(())
    }
}

fn apply(
    memory: &mut dyn Buffers,
    mut data: &[u8],
    metrics: &mut TransferMetrics,
) -> Result<(), MemoryError> {
    metrics.download_bytes += data.len() as u64;
    while !data.is_empty() {
        let (addr, bytes, rest) = record(data).ok_or(MemoryError::InvalidRange)?;
        memory.write(addr, bytes)?;
        data = rest;
    }
    Ok(())
}
impl Graph for Remote {
    fn surface(&self, _: u64) -> SurfaceLease {
        None
    }
    fn invoke(&self, r: &mut Request<'_>, m: &mut dyn Buffers) -> Result<Submission, MemoryError> {
        let channel = &self.0.device.channel;
        let mut snapshot = Snapshot {
            data: Vec::new(),
            limit: channel.capacity(),
            memory: m,
        };
        match snapshot
            .capture(r.operation, &r.args)
            .and_then(|()| self.0.mappings(&mut snapshot, r.operation, &r.args))
        {
            Err(MemoryError::InvalidRange) => return Ok(Submission::Complete(OOM)),
            result => result?,
        }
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
        p.input = snapshot.data.len() as u64;
        r.metrics.upload_bytes += p.input;
        // Capture before dispatch. A callback may already have fired by
        // the time Session subscribes and performs its deciding poll.
        let observed = self.0.bell().generation();
        let reply = match channel.exchange(&mut p, &snapshot.data) {
            Ok(data) => data,
            Err(e) => return Ok(Submission::Complete(e as i64 as u64)),
        };
        let job = if p.status == PENDING && p.job != 0 {
            Some(Arc::new(Ticket {
                observed: AtomicU64::new(observed),
                session: self.0.clone(),
                op: p.operation,
                args: p.args,
                id: AtomicU64::new(p.job),
                compile: p.value != 0,
                started: Instant::now(),
                delay: AtomicU64::new(p.deadline_ns),
            }))
        } else {
            None
        };
        if p.status == DONE && p.value == 0 {
            self.0.committed(p.operation, &p.args, &reply)
        }
        apply(m, &reply, r.metrics)?;
        Ok(match job {
            Some(ticket) => Submission::Pending(ticket),
            None if p.status == DONE => Submission::Complete(p.value),
            _ => Submission::Complete(LOST),
        })
    }
}
struct Ticket {
    observed: AtomicU64,
    op: u64,
    args: [u64; 16],
    session: Arc<Session>,
    id: AtomicU64,
    compile: bool,
    started: Instant,
    delay: AtomicU64,
}
impl Job for Ticket {
    fn subscribe(&self, signal: &Arc<IoSignal>) -> JobSubscription {
        (self.session.bell().ready.subscribe(signal), None)
    }
    fn poll(
        &self,
        m: &mut dyn Buffers,
        metrics: &mut TransferMetrics,
    ) -> Result<Option<u64>, MemoryError> {
        let id = self.id.load(Ordering::Acquire);
        if id == 0 {
            return Ok(Some(LOST));
        }
        // The host subscribed before its own deciding poll. Until this
        // context is signalled or its timer expires no new exit is needed.
        let generation = self.session.bell().generation();
        if generation == self.observed.load(Ordering::Acquire)
            && self.deadline().is_none_or(|end| Instant::now() < end)
        {
            return Ok(None);
        }
        self.observed.store(generation, Ordering::Release);
        let mut p = Packet::new(POLL, self.session.id, id);
        let mut snapshot = Snapshot {
            memory: m,
            limit: self.session.device.channel.capacity(),
            data: Vec::new(),
        };
        self.session.mappings(&mut snapshot, self.op, &self.args)?;
        p.input = snapshot.data.len() as u64;
        metrics.upload_bytes += p.input;
        let Ok(reply) = self.session.device.channel.exchange(&mut p, &snapshot.data) else {
            return Ok(Some(LOST));
        };
        if p.status == PENDING {
            // Cancellation may have overtaken the rearm on another CPU.
            if self.id.load(Ordering::Acquire) == 0 {
                self.session.release(CANCEL, id);
                return Ok(Some(LOST));
            }
            let elapsed = Instant::now()
                .saturating_duration_since(self.started)
                .as_nanos() as u64;
            self.delay
                .store(elapsed.saturating_add(p.deadline_ns), Ordering::Release);
            apply(m, &reply, metrics)?;
            return Ok(None);
        }
        if self.id.swap(0, Ordering::AcqRel) == 0 || p.status != DONE {
            return Ok(Some(LOST));
        }
        if p.value == 0 {
            self.session.committed(self.op, &self.args, &reply)
        }
        apply(m, &reply, metrics)?;
        Ok(Some(p.value))
    }
    fn cancel(&self) {
        let id = self.id.swap(0, Ordering::AcqRel);
        if id != 0 {
            self.session.release(CANCEL, id);
            self.session.bell().signal();
        }
    }
    fn deadline(&self) -> Option<Instant> {
        let delay = self.delay.load(Ordering::Acquire);
        if delay == u64::MAX {
            return None;
        }
        self.started.checked_add(Duration::from_nanos(delay))
    }
    fn is_compile(&self) -> bool {
        self.compile
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        self.cancel()
    }
}
