// SPDX-License-Identifier: GPL-3.0-or-later
//! Opt-in monitor adapter. Device addresses are chosen by the monitor.
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use trames_shared::display_wire as wire;
use trames_vulkan::{
    transport::{GuestRam, Lane, Packet, Service, HEADER, VERSION},
    Budget,
};
use trames_wayland::device::Events;

struct Interrupt {
    state: Mutex<Notification>,
    drained: std::sync::Condvar,
}
struct Notification {
    delivery: Option<Delivery>,
    active: usize,
}
impl Interrupt {
    fn new(delivery: Delivery) -> Self {
        Self {
            state: Mutex::new(Notification {
                delivery: Some(delivery),
                active: 0,
            }),
            drained: Default::default(),
        }
    }
    // Reserve the interrupt while publishing to the live board. A monitor
    // callback may synchronously drain events, so invoke it outside the gate.
    fn publish(&self, item: wire::WakeItem) {
        let notify = {
            let mut state = self.state.lock().unwrap();
            let Some(target) = &mut state.delivery else {
                return;
            };
            if !target.push(item) {
                return;
            }
            let notify = target.notify;
            state.active += 1;
            notify
        };
        notify();
        let mut state = self.state.lock().unwrap();
        state.active -= 1;
        if state.active == 0 && state.delivery.is_none() {
            self.drained.notify_all();
        }
    }
    fn revoke(&self) {
        let mut state = self.state.lock().unwrap();
        let delivery = state.delivery.take();
        drop(self.drained.wait_while(state, |s| s.active != 0).unwrap());
        drop(delivery);
    }
}
struct Delivery {
    notify: extern "C" fn(),
    ring: usize,
    spill: Vec<u8>,
}

impl Delivery {
    fn push(&mut self, item: wire::WakeItem) -> bool {
        // SAFETY: the board reserves this ring before starting vCPUs.
        // The delivery gate serializes producers and excludes revocation.
        let ring = unsafe { &*std::ptr::with_exposed_provenance::<wire::WakeRing>(self.ring) };
        match ring.push(item) {
            Ok(notify) => notify,
            Err(_) => {
                self.spill.extend_from_slice(&item.to_le_bytes());
                ring.mark_spilled()
            }
        }
    }
}

impl Events for Interrupt {
    fn post(&self, item: wire::WakeItem) {
        self.publish(item);
    }
    fn overflow(&self, out: &mut Vec<u8>) -> std::io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let target = state
            .delivery
            .as_mut()
            .ok_or(std::io::ErrorKind::BrokenPipe)?;
        // Transfer the whole batch. A producer racing after the swap
        // owns the next notification even if this reply is fragmented.
        *out = std::mem::take(&mut target.spill);
        Ok(())
    }
}
pub struct Monitor {
    pub(super) service: Service,
    ram: Arc<Ram>,
    irq: Arc<Interrupt>,
}
#[unsafe(no_mangle)]
pub extern "C" fn session_gpu_version() -> u64 {
    VERSION
}
/// # Safety
/// The board owns a zeroed, page-aligned ring at the given offset.
/// RAM and the interrupt target remain live through session_gpu_close.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_gpu_open(
    base: *mut u8,
    bytes: usize,
    ring_offset: usize,
    notify: extern "C" fn(),
) -> *mut Monitor {
    let Some(floor) = ring_offset.checked_add(wire::WAKE_RING_BYTES) else {
        return std::ptr::null_mut();
    };
    if base.is_null()
        || floor > bytes
        || !ring_offset.is_multiple_of(4096)
        || !base.addr().is_multiple_of(4096)
    {
        return std::ptr::null_mut();
    }
    let irq = Arc::new(Interrupt::new(Delivery {
        notify,
        ring: base.wrapping_add(ring_offset).expose_provenance(),
        spill: Vec::new(),
    }));
    let ram = Arc::new(Ram {
        pins: Arc::new(Pins::new(irq.clone())),
        base: std::sync::RwLock::new(Some(base.expose_provenance())),
        size: AtomicUsize::new(bytes),
        floor,
    });
    let mut service = Service::new(Budget::for_guest_memory(bytes), irq.clone());
    service.ram = Some(ram.clone());
    if let Ok(caps) = std::env::var("TRAMES_SESSION_AUDIO") {
        service.audio = trames_vulkan::transport::AudioBridge::new(caps.parse().unwrap_or(0));
    }
    if std::env::var("TRAMES_SESSION_VIDEO").as_deref() == Ok("1") {
        #[cfg(windows)]
        if std::env::var("TRAMES_SESSION_VULKAN").as_deref() != Ok("0") {
            trames_vulkan::enable_video_interop();
        }
        service.video = Some(Default::default());
    }
    if std::env::var("TRAMES_SESSION_VULKAN").as_deref() == Ok("0") {
        service.restrict_to_display();
    }
    Box::into_raw(Box::new(Monitor { ram, service, irq }))
}
/// # Safety
/// Called once before the event owner and vCPUs start.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_gpu_enable_queue(device: &mut Monitor, kick: extern "C" fn()) {
    device.service.queue_kick = Some(kick);
}
/// # Safety
/// The event owner is joined before the board revokes the monitor.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_gpu_service(device: &Monitor) {
    device.service.service_submissions();
}
/// # Safety
/// The monitor has already extended the same contiguous host reservation
/// through this offset. All earlier pages and DMA leases remain valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_gpu_extend(device: &Monitor, end: usize) {
    device.ram.size.fetch_max(end, Ordering::Release);
}
#[unsafe(no_mangle)]
pub extern "C" fn session_gpu_lane() -> *mut Lane {
    Box::into_raw(Box::default())
}
/// # Safety
/// Destroy a lane once its owning CPU has joined.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_gpu_free(lane: *mut Lane) {
    // SAFETY: monitor returns the unique allocation exactly once.
    drop(unsafe { Box::from_raw(lane) })
}
/// # Safety
/// Exactly one stopped CPU owns this lane. The mapping and device outlive
/// this call, and size comes from the monitor's private allocation record.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_gpu_submit(
    device: &Monitor,
    lane: &mut Lane,
    base: *mut Packet,
    size: usize,
) {
    assert!(size >= HEADER);
    // SAFETY: the stopped CPU relinquished this grant. Only the returned
    // owned snapshots may outlive the synchronous dispatch.
    unsafe {
        let mut packet = base.read_volatile();
        let data = std::slice::from_raw_parts_mut(base.add(1).cast(), size - HEADER);
        device.service.submit(lane, &mut packet, data);
        base.write_volatile(packet);
    }
}
impl Monitor {
    #[cfg(windows)]
    pub(super) fn interrupts(&self) -> Arc<dyn Events> {
        self.irq.clone()
    }

    /// Called before starting vCPUs. RAM remains mapped until close revokes
    /// the last in-flight read. The embedding owns presentation and input.
    pub(super) unsafe fn attach(
        &mut self,
        ram: *mut u8,
        size: usize,
    ) -> std::io::Result<trames_wayland::Server> {
        if self.service.display.is_some()
            || self.ram.size.load(Ordering::Acquire) != size
            || *self.ram.base.read().unwrap() != Some(ram.expose_provenance())
        {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let server = trames_wayland::Server::new()?;
        self.service.display = Some(trames_wayland::device::Device::new(
            server.clone(),
            self.ram.clone(),
            self.irq.clone(),
        ));
        Ok(server)
    }
}
/// # Safety
/// Called once after joining all vCPUs, before tearing down interrupts.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_gpu_close(device: *mut Monitor) {
    // SAFETY: the monitor owns the Box returned by session_gpu_open.
    let monitor = unsafe { Box::from_raw(device) };
    monitor.service.service_submissions();
    monitor.irq.revoke();
    *monitor.ram.base.write().unwrap() = None;
    super::detach();
    if std::env::var("TRAMES_SESSION_GPU_STATS").as_deref() != Ok("0") {
        let d = &monitor.service;
        let n = |v: &std::sync::atomic::AtomicU64| v.load(Ordering::Relaxed);
        eprintln!(
            "GPU exits={} submit={} tapes={} polls={} upload={} download={} lost={}",
            n(&d.calls),
            n(&d.submissions),
            n(&d.recordings),
            n(&d.polls),
            n(&d.uploads),
            n(&d.downloads),
            n(&d.lost)
        );
        if d.queue_kick.is_some() {
            eprintln!("GPU queued={}", n(&d.queued_submissions));
        }
    }
    // Stop admission before dropping contexts. Driver callbacks may retire
    // resources on another executor. Keep the VM reservation until then.
    let pins = monitor.ram.pins.clone();
    drop(monitor);
    pins.drain();
}

struct Pins {
    irq: Arc<Interrupt>,
    active: Mutex<std::collections::BTreeMap<u64, std::ops::Range<usize>>>,
    drained: std::sync::Condvar,
}
impl Pins {
    fn new(irq: Arc<Interrupt>) -> Self {
        Self {
            irq,
            active: Default::default(),
            drained: Default::default(),
        }
    }
    fn drain(&self) {
        let _all_returned = self
            .drained
            .wait_while(self.active.lock().unwrap(), |p| !p.is_empty())
            .unwrap();
    }
}
struct Pin(Arc<Pins>, u64);
impl Drop for Pin {
    fn drop(&mut self) {
        let mut pins = self.0.active.lock().unwrap();
        pins.remove(&self.1);
        if pins.is_empty() {
            self.0.drained.notify_all();
        }
        drop(pins);
        self.0.irq.post(wire::WakeItem {
            token: self.1,
            flags: wire::WAKE_FLAG_RETIRE_RAM,
            ..Default::default()
        });
    }
}

struct Ram {
    pins: Arc<Pins>,
    base: std::sync::RwLock<Option<usize>>,
    size: AtomicUsize,
    floor: usize,
}
impl GuestRam for Ram {
    fn supports_import(&self) -> bool {
        true
    }
    fn retained(&self, token: u64) -> bool {
        self.pins.active.lock().unwrap().contains_key(&token)
    }
    fn pin_buffer(
        &self,
        token: u64,
        offset: u64,
        len: usize,
    ) -> Option<trames_memory::SharedMapping> {
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(len)?;
        let base = self.base.read().unwrap();
        let address = (*base)?.checked_add(start)?;
        let granule = trames_memory::host_mapping_granule();
        if token == 0
            || start < self.floor
            || end > self.size.load(Ordering::Acquire)
            || len == 0
            || !address.is_multiple_of(granule)
            || !len.is_multiple_of(granule)
        {
            return None;
        }
        let pins = &self.pins;
        let mut active = pins.active.lock().unwrap();
        if active.contains_key(&token)
            || active
                .values()
                .any(|old| start < old.end && old.start < end)
        {
            return None;
        }
        active.insert(token, start..end);
        drop(active);
        // SAFETY: the supervisor offers exclusively allocated, initialized
        // whole pages. Admission holds base.read through insertion. Close
        // revokes base under write exclusion and drains the final pins.
        Some(unsafe {
            trames_memory::SharedMapping::from_allocation(
                std::ptr::with_exposed_provenance_mut(address),
                len,
                Pin(pins.clone(), token),
            )
        })
    }
    fn read_range(&self, offset: u64, dst: &mut [u8]) -> bool {
        let Ok(start) = usize::try_from(offset) else {
            return false;
        };
        if start < self.floor
            || start
                .checked_add(dst.len())
                .is_none_or(|end| end > self.size.load(Ordering::Acquire))
        {
            return false;
        }
        let guard = self.base.read().unwrap();
        let Some(base) = *guard else { return false };
        // SAFETY: the read lease prevents VM teardown and the calling vCPU is
        // stopped at the synchronous doorbell while its supervisor DMA slice is read.
        unsafe {
            std::ptr::copy_nonoverlapping(
                std::ptr::with_exposed_provenance::<u8>(base + start),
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
        if start < self.floor
            || start
                .checked_add(src.len())
                .is_none_or(|end| end > self.size.load(Ordering::Acquire))
        {
            return false;
        }
        let guard = self.base.read().unwrap();
        let Some(base) = *guard else { return false };
        // SAFETY: the read lease prevents VM teardown and the calling vCPU is
        // stopped at the synchronous doorbell while its exclusive DMA reply slice is written.
        unsafe {
            std::ptr::copy_nonoverlapping(
                src.as_ptr(),
                std::ptr::with_exposed_provenance_mut::<u8>(base + start),
                src.len(),
            );
        }
        true
    }
}
impl trames_wayland::device::Memory for Ram {
    fn capacity(&self) -> usize {
        self.size.load(Ordering::Acquire)
    }
    fn read_pages(
        &self,
        pages: &[usize],
        mut offset: usize,
        mut dst: &mut [u8],
    ) -> std::io::Result<()> {
        // One revocation lease for the complete frame, including fragmented pools.
        let guard = self.base.read().unwrap();
        let base = guard.ok_or(std::io::ErrorKind::BrokenPipe)?;
        while !dst.is_empty() {
            let index = offset / 4096;
            let page = *pages.get(index).ok_or(std::io::ErrorKind::InvalidData)?;
            let start = page
                .checked_add(offset % 4096)
                .ok_or(std::io::ErrorKind::InvalidData)?;
            let mut n = (4096 - offset % 4096).min(dst.len());
            while n < dst.len() && pages.get((offset + n) / 4096).copied() == start.checked_add(n) {
                n += 4096.min(dst.len() - n);
            }
            if start
                .checked_add(n)
                .is_none_or(|end| end > self.size.load(Ordering::Acquire))
            {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            // SAFETY: the read lease prevents VM teardown. The guest retains
            // these DMA pages. No Rust reference into VM memory is formed,
            // and the output belongs to one unpublished native frame.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    std::ptr::with_exposed_provenance::<u8>(base + start),
                    dst.as_mut_ptr(),
                    n,
                );
            }
            dst = &mut dst[n..];
            offset += n;
        }
        Ok(())
    }
}

#[cfg(test)]
mod event_tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    fn fixture(notify: extern "C" fn()) -> (Box<wire::WakeRing>, Interrupt) {
        // SAFETY: ring fields are zero-valid atomics or padding. Tests
        // revoke the board or stop all producers before releasing the ring.
        let ring = unsafe { Box::<wire::WakeRing>::new_zeroed().assume_init() };
        let irq = Interrupt::new(Delivery {
            notify,
            ring: std::ptr::from_ref(&*ring).expose_provenance(),
            spill: Vec::new(),
        });
        (ring, irq)
    }

    #[test]
    fn exact_tokens_survive_wrap_overflow_concurrent_drain_and_revocation() {
        extern "C" fn notify() {}
        let (ring, irq) = fixture(notify);
        let consumer = wire::WakeConsumer::new();
        let drain = |ids: &mut Vec<u64>| {
            consumer.service(&ring, |items, spill| {
                ids.extend(items.iter().map(|item| item.token));
                if spill {
                    let mut bytes = Vec::new();
                    irq.overflow(&mut bytes).unwrap();
                    ids.extend(
                        bytes
                            .chunks_exact(wire::WAKE_RECORD_BYTES)
                            .map(|b| wire::WakeItem::from_le_bytes(b).unwrap().token),
                    );
                }
            });
        };
        let mut ids = Vec::new();
        for round in 0..2 {
            for i in 1..=2048 {
                irq.post(wire::WakeItem::wake(round * 2048 + i));
            }
            drain(&mut ids);
            assert_eq!(ids.len() as u64, 2048 * (round + 1));
        }
        std::thread::scope(|threads| {
            let workers = (0..4)
                .map(|worker| {
                    let irq = &irq;
                    let drain = &drain;
                    threads.spawn(move || {
                        let mut batch = Vec::new();
                        for i in 1..=8192 {
                            irq.post(wire::WakeItem::wake(4096 + worker * 8192 + i));
                            if i % 17 == 0 {
                                drain(&mut batch);
                            }
                        }
                        batch
                    })
                })
                .collect::<Vec<_>>();
            for worker in workers {
                ids.extend(worker.join().unwrap());
            }
        });
        drain(&mut ids);
        ids.sort_unstable();
        assert!(ids.into_iter().eq(1..=4096 + 4 * 8192));
        irq.revoke();
        drop(ring);
        irq.post(wire::WakeItem::wake(1));
    }

    #[test]
    fn wake_ring_delivers_completions_coalesces_irqs_spills_and_revokes() {
        static RING_IRQS: AtomicU64 = AtomicU64::new(0);
        extern "C" fn notify() {
            RING_IRQS.fetch_add(1, Ordering::Relaxed);
        }
        let (ring, irq) = fixture(notify);
        for i in 1..=300u64 {
            if i % 2 == 0 {
                irq.post(wire::WakeItem::done(i, i * 10, i * 100));
            } else {
                irq.post(wire::WakeItem::wake(i));
            }
        }
        // All 300 posts (252 ring + 48 spill) coalesced into a single physical IRQ!
        assert_eq!(RING_IRQS.load(Ordering::Relaxed), 1);

        let mut received = Vec::new();
        let mut batch = [wire::WakeItem::default(); 16];
        loop {
            let (n, more) = ring.drain_batch(&mut batch);
            received.extend_from_slice(&batch[..n]);
            match more {
                None => break,
                Some(false) => continue,
                Some(true) => {
                    let mut raw = Vec::new();
                    irq.overflow(&mut raw).unwrap();
                    for chunk in raw.chunks_exact(wire::WAKE_RECORD_BYTES) {
                        received.push(wire::WakeItem::from_le_bytes(chunk).unwrap());
                    }
                }
            }
        }
        assert_eq!(received.len(), 300);
        received.sort_unstable_by_key(|item| item.token);
        for (idx, item) in received.into_iter().enumerate() {
            let i = idx as u64 + 1;
            if i % 2 == 0 {
                assert_eq!(item, wire::WakeItem::done(i, i * 10, i * 100));
            } else {
                assert_eq!(item, wire::WakeItem::wake(i));
            }
        }

        // Next post after clean drain raises a fresh IRQ; revocation drops posts.
        irq.post(wire::WakeItem::wake(999));
        assert_eq!(RING_IRQS.load(Ordering::Relaxed), 2);
        irq.revoke();
        drop(ring);
        irq.post(wire::WakeItem::done(1000, 0, 0));
        assert_eq!(RING_IRQS.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn revoke_excludes_late_events_and_waits_for_accepted_notifications() {
        use std::sync::{Barrier, OnceLock};
        static ENTER: OnceLock<Barrier> = OnceLock::new();
        static LEAVE: OnceLock<Barrier> = OnceLock::new();
        static COUNT: AtomicU64 = AtomicU64::new(0);
        extern "C" fn notify() {
            if COUNT.fetch_add(1, Ordering::Relaxed) == 0 {
                ENTER.get().unwrap().wait();
                LEAVE.get().unwrap().wait();
            }
        }
        let entered = ENTER.get_or_init(|| Barrier::new(2));
        let release = LEAVE.get_or_init(|| Barrier::new(2));
        let (_ring, irq) = fixture(notify);
        irq.state.lock().unwrap().delivery.as_mut().unwrap().spill = vec![7, 8];
        std::thread::scope(|workers| {
            workers.spawn(|| irq.post(wire::WakeItem::wake(4)));
            entered.wait();
            // A monitor can drain the spill synchronously in an interrupt.
            let mut bytes = Vec::new();
            irq.overflow(&mut bytes).unwrap();
            assert_eq!(bytes, [7, 8]);
            let closing = workers.spawn(|| irq.revoke());
            while irq.state.lock().unwrap().delivery.is_some() {
                std::thread::yield_now();
            }
            assert!(!closing.is_finished());
            irq.post(wire::WakeItem::wake(5));
            irq.post(wire::WakeItem::done(10, 0, 0));
            assert!(irq.overflow(&mut bytes).is_err());
            release.wait();
            closing.join().unwrap();
        });
        irq.revoke();
        assert_eq!(COUNT.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn buffer_owner_survives_revocation_and_releases_once() {
        extern "C" fn notify() {}
        let (ring, irq) = fixture(notify);
        let pins = Arc::new(Pins::new(Arc::new(irq)));
        let n = trames_memory::host_mapping_granule();
        let mut backing = vec![0u8; n * 5];
        let address = backing.as_mut_ptr().expose_provenance().next_multiple_of(n);
        let ram = Ram {
            base: std::sync::RwLock::new(Some(address)),
            floor: n,
            size: AtomicUsize::new(n * 4),
            pins: pins.clone(),
        };
        assert!(ram.pin_buffer(0, n as u64, n).is_none());
        assert!(ram.pin_buffer(1, 0, n).is_none());
        assert!(ram.pin_buffer(1, n as u64 + 1, n).is_none());
        assert!(ram.pin_buffer(1, n as u64, n * 4).is_none());
        let allocation = ram.pin_buffer(1, n as u64, n * 2).unwrap();
        assert!(ram.pin_buffer(1, (3 * n) as u64, n).is_none());
        assert!(ram.pin_buffer(2, (2 * n) as u64, n).is_none());
        let device = allocation.clone();
        drop(allocation);
        *ram.base.write().unwrap() = None;
        assert!(ram.pin_buffer(3, (3 * n) as u64, n).is_none());
        assert!(ram.retained(1));
        // SAFETY: independent driver ownership is still live after detach.
        unsafe { device.pointer().add(n).write_volatile(74) }
        assert_eq!(backing[address - backing.as_ptr() as usize + 2 * n], 74);
        drop(device);
        pins.drain();
        assert!(!ram.retained(1));
        let mut notes = [wire::WakeItem::default(); 2];
        assert_eq!(ring.drain_batch(&mut notes).0, 1);
        assert_eq!(notes[0].token, 1);
        assert_eq!(notes[0].flags, wire::WAKE_FLAG_RETIRE_RAM);
    }
    #[test]
    fn guest_ram_enforces_floor_bounds_and_revocation() {
        extern "C" fn notify() {}
        let (_ring, irq) = fixture(notify);
        let mut storage = vec![0u8; 8192];
        let ram = Ram {
            pins: Arc::new(Pins::new(Arc::new(irq))),
            base: std::sync::RwLock::new(Some(storage.as_mut_ptr().expose_provenance())),
            size: AtomicUsize::new(storage.len()),
            floor: 4096,
        };
        assert!(!ram.write_range(0, b"nope"));
        assert!(!ram.read_range(4095, &mut [0; 2]));
        assert!(!ram.write_range(8190, &[1, 2, 3]));
        assert!(ram.write_range(4096, b"direct-dma"));
        let mut out = [0u8; 10];
        assert!(ram.read_range(4096, &mut out));
        assert_eq!(&out, b"direct-dma");

        *ram.base.write().unwrap() = None;
        assert!(!ram.read_range(4096, &mut out));
        assert!(!ram.write_range(4096, b"after"));
    }
}
