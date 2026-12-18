// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    reply::Reply,
    snapshot::{Mapping, Snapshot},
    *,
};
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
use super::events::Bell;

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
    pub fn events(&self) -> &Arc<Events> {
        &self.events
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
            fences: fences::Facts::new(p.args[1]),
            device: self.clone(),
            id: p.context,
            plans: p.args[0] & MAPPING_PLAN != 0,
            devices: Catalog::new(Default::default()),
        }))))
    }
}
#[derive(Clone, Default)]
struct Memory {
    sizes: CatalogMap<u64, u64>,
    active: CatalogMap<u64, Mapping>,
}
struct Session {
    plans: bool,
    devices: Catalog<CatalogMap<u64, Memory>>,
    device: Connector,
    fences: fences::Facts,
    id: u64,
}
impl Session {
    fn bell(&self) -> &Bell {
        &self.device.bells[self.id as usize % 64]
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
        match snapshot.capture(r.operation, &r.args) {
            Err(MemoryError::InvalidRange) => return Ok(Submission::Complete(OOM)),
            result => result?,
        }
        if let Some(value) = self.0.fences.local(r.operation, &r.args, &snapshot.data) {
            return Ok(Submission::Complete(value));
        }
        match self.0.mappings(&mut snapshot, r.operation, &r.args, r.metrics) {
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
        // CALL.job is otherwise reserved for authenticated surfaces on
        // 110/111. Only operations that can suspend need a subscription.
        let route = if self.0.device.job_events
            && matches!(r.operation, 2 | 9 | 27 | 70 | 201 | 202 | 251)
        {
            let Ok(route) = self.0.device.events.register::<1>() else {
                return Ok(Submission::Complete(OOM));
            };
            p.job = route.first();
            Some(route)
        } else {
            None
        };
        let observed = route
            .as_ref()
            .map_or_else(|| self.0.bell(), Routes::bell)
            .generation();
        let targets = self.0.fences.begin(r.operation, &r.args, &snapshot.data);
        let reply = match channel.exchange(&mut p, &snapshot.data) {
            Ok(data) => data,
            Err(e) => {
                self.0.fences.forget(r.args[0]);
                return Ok(Submission::Complete(e as i64 as u64));
            }
        };
        let pending = p.status == PENDING && p.job != 0;
        if p.status == DONE && p.value == 0 {
            self.0.committed(p.operation, &p.args, &reply)
        }
        let result = if pending {
            None
        } else if p.status == DONE {
            Some(p.value)
        } else {
            Some(LOST)
        };
        let mut output = Reply::new(reply, result, r.metrics);
        let input = snapshot.data;
        let copied = output.copy(m);
        self.0.fences.response(
            (r.operation, &r.args),
            &p,
            &input,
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
                if pending {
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
            observed: AtomicU64::new(observed),
            session: self.0.clone(),
            op: p.operation,
            args: p.args,
            id: AtomicU64::new(if pending { p.job } else { 0 }),
            compile: pending && p.value != 0,
            started: Instant::now(),
            delay: AtomicU64::new(if pending { p.deadline_ns } else { u64::MAX }),
            output: deferred.into(),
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
    observed: AtomicU64,
    op: u64,
    args: [u64; 16],
    session: Arc<Session>,
    id: AtomicU64,
    compile: bool,
    started: Instant,
    delay: AtomicU64,
    output: trames_shared::state::Slot<Option<Reply>>,
}
impl Ticket {
    fn bell(&self) -> &Bell {
        match &self.wake {
            Wake::Job(route) => route.bell(),
            Wake::Writeback(local) => local,
            Wake::Legacy => self.session.bell(),
        }
    }
    fn publish(&self, mut output: Reply, m: &mut dyn Buffers) -> Result<Option<u64>, MemoryError> {
        // Only the context lease may poll. Take ownership before accessing
        // user memory, so cancellation never waits on a page under the gate.
        let result = output.copy(m);
        if matches!(result, Err(MemoryError::Pending(_))) {
            output.suspend(&self.session.fences, self.args[0]);
            drop(self.output.replace(Some(output)));
        }
        result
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
        if let Some(output) = self.output.take() {
            if let Some(value) = self.publish(output, m)? {
                return Ok(Some(value));
            }
        }
        let id = self.id.load(Ordering::Acquire);
        if id == 0 {
            return Ok(Some(LOST));
        }
        // The host subscribed before its own deciding poll. Until this
        // job is signalled or its timer expires no new exit is needed.
        let generation = self.bell().generation();
        if generation == self.observed.load(Ordering::Acquire)
            && self.deadline().is_none_or(|end| Instant::now() < end)
        {
            return Ok(None);
        }
        let mut p = Packet::new(POLL, self.session.id, id);
        let mut snapshot = Snapshot {
            memory: m,
            limit: self.session.device.channel.capacity(),
            data: Vec::new(),
        };
        self.session
            .mappings(&mut snapshot, self.op, &self.args, metrics)?;
        // An input page fault must not consume the only completion wake.
        self.observed.store(generation, Ordering::Release);
        p.input = snapshot.data.len() as u64;
        metrics.upload_bytes += p.input;
        let Ok(reply) = self.session.device.channel.exchange(&mut p, &snapshot.data) else {
            self.session.fences.forget(self.args[0]);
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
            return self.publish(Reply::new(reply, None, metrics), m);
        }
        if self.id.swap(0, Ordering::AcqRel) == 0 || p.status != DONE {
            self.session.fences.forget(self.args[0]);
            return Ok(Some(LOST));
        }
        if p.value == 0 {
            self.session.committed(self.op, &self.args, &reply)
        }
        let result = self.publish(Reply::new(reply, Some(p.value), metrics), m);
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
    fn cancel(&self) {
        let id = self.id.swap(0, Ordering::AcqRel);
        if id != 0 {
            self.session.release(CANCEL, id);
        }
        // The last device reply can be in a poller's hands (id already
        // zero). Wake that subscriber even when the slot is empty.
        drop(self.output.take());
        self.bell().signal();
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
        // An ordinary completed job has no remote id or live subscribers.
        let id = *self.id.get_mut();
        if id != 0 {
            self.session.release(CANCEL, id);
        }
    }
}
