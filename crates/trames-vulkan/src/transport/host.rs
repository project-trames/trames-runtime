// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::{Backend, Budget, Context, Invocation, JobSubscription};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};
use trames_memory::{Access, CpuMemory, MemoryError, ADDRESS_LIMIT};
use trames_shared::time::Instant;
use trames_shared::{IoSignal, IoWake};

/// The backend gets an immutable input image and an ordered write log. Even
/// a malformed list cannot access RAM outside the stopped CPU's window.
struct Image<'a> {
    input: &'a [u8],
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
            for mut data in [self.input, self.output.as_slice()] {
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
    fn check_translation(&self, address: u64) -> std::result::Result<(), MemoryError> {
        Err(MemoryError::Unmapped(address))
    }
    fn fetch_u32(&self, _: u64) -> std::result::Result<u32, MemoryError> {
        Err(MemoryError::InvalidRange)
    }
    fn instruction_identity(&self) -> (u64, u64, u64) {
        (0, 0, 0)
    }
    fn instruction_page_identity(
        &self,
        _: u64,
    ) -> std::result::Result<(u64, u64, u64), MemoryError> {
        Err(MemoryError::InvalidRange)
    }
    fn atomic_update<T>(
        &mut self,
        _: u64,
        _: usize,
        _: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> std::result::Result<T, MemoryError> {
        Err(MemoryError::InvalidRange)
    }
    fn exclusive_read(&mut self, _: u64, _: &mut [u8]) -> std::result::Result<u128, MemoryError> {
        Err(MemoryError::InvalidRange)
    }
    fn exclusive_write(
        &mut self,
        _: u64,
        _: &[u8],
        _: Option<u128>,
    ) -> std::result::Result<bool, MemoryError> {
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

struct Binding {
    context: Context,
    // A subscription owns its signal through completion. Only table edits
    // are serialized. Never call the driver with the table locked.
    jobs: Mutex<BTreeMap<u64, (Arc<IoSignal>, JobSubscription)>>,
}
impl Drop for Binding {
    fn drop(&mut self) {
        self.jobs.get_mut().unwrap().clear();
        self.context.retire();
    }
}
pub struct Service {
    pub display: Option<trames_wayland::device::Device>,
    budget: Budget,
    graphics: bool,
    next: AtomicU64,
    bindings: Mutex<BTreeMap<u64, Arc<Binding>>>,
    irq: Arc<dyn IoWake>,
    pub calls: AtomicU64,
    pub uploads: AtomicU64,
    pub downloads: AtomicU64,
    pub submissions: AtomicU64,
    pub recordings: AtomicU64,
    pub polls: AtomicU64,
    pub lost: AtomicU64,
}
impl Service {
    pub fn new(budget: Budget, irq: Arc<dyn IoWake>) -> Self {
        Self {
            budget,
            graphics: true,
            display: None,
            irq,
            next: AtomicU64::new(1),
            bindings: Default::default(),
            calls: Default::default(),
            uploads: Default::default(),
            downloads: Default::default(),
            submissions: Default::default(),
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
            let input = std::mem::take(&mut lane.bytes);
            lane.header = None;
            self.dispatch(p, &input, &mut output);
        } else {
            self.dispatch(p, &data[..n], &mut output);
        }
        lane.bytes = output;
        lane.owner = p.context;
        lane.copy_reply(p, data);
    }
    fn dispatch(&self, p: &mut Packet, input: &[u8], out: &mut Vec<u8>) {
        if p.action == DISPLAY {
            let value = match &self.display {
                Some(device) => device.request(p.operation, p.context, &mut p.args, input, out),
                None => Err(19),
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
            let entry = Arc::new(Binding {
                context: Context::new(
                    Backend::staged(self.budget.clone())
                        .with_wayland(self.display.as_ref().map(|d| d.server().clone())),
                ),
                jobs: Default::default(),
            });
            self.bindings.lock().unwrap().insert(id, entry);
            p.context = id;
            p.finish(0);
            return;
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
        let mut image = Image {
            input,
            output: Vec::new(),
            capacity: self.budget.limit() as usize,
        };
        let mut tail = image.input;
        while !tail.is_empty() {
            let Some((_, _, rest)) = record(tail) else {
                p.finish(INVALID);
                return;
            };
            tail = rest;
        }
        self.uploads.fetch_add(p.input, Ordering::Relaxed);
        match p.action {
            CALL => {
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
                if matches!(op,240..=242|272..=275) || (op == 14 && p.args[7] != 0) {
                    p.finish(UNSUPPORTED);
                    return;
                }
                let call = binding.context.prepare_arguments(op, Some(p.args));
                let result = match call.try_recording(&mut image) {
                    crate::RecordingAdmission::Complete((result, _)) => result,
                    _ => {
                        let mut lease = call.lock();
                        call.invoke(&mut lease, &mut image, authenticated, None).0
                    }
                };
                match result {
                    Ok(Invocation::Pending(id)) => {
                        p.job = id;
                        self.advance(&binding, p, &mut image);
                    }
                    Ok(Invocation::Complete(value)) => {
                        if value == 0 {
                            if matches!(op, 52 | 56 | 120 | 271) {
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
            POLL | CANCEL => {
                let old = binding.jobs.lock().unwrap().remove(&p.job);
                if old.is_none() {
                    return;
                }
                drop(old);
                if p.action == CANCEL {
                    binding.context.abandon(p.job);
                    p.finish(0);
                } else {
                    self.polls.fetch_add(1, Ordering::Relaxed);
                    self.advance(&binding, p, &mut image);
                }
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
    fn advance(&self, binding: &Binding, p: &mut Packet, image: &mut Image<'_>) {
        let call = binding.context.prepare_job(p.job);
        let mut lease = call.lock();
        let signal = IoSignal::new((p.context % 64) as u32, Arc::downgrade(&self.irq));
        let subscription = lease.subscribe_compile(p.job, &signal);
        match lease.poll(image, p.job) {
            Ok(Some(value)) => p.finish(value),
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
                binding
                    .jobs
                    .lock()
                    .unwrap()
                    .insert(p.job, (signal, subscription));
                p.status = PENDING;
                p.value = u64::from(lease.is_compile(p.job));
            }
            Err(_) => p.finish(INVALID),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Quiet;
    impl IoWake for Quiet {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            panic!("no native work was submitted");
        }
    }
    fn device() -> Service {
        Service::new(Budget::for_guest_memory(4096), Arc::new(Quiet))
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
            input: &input,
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
}
