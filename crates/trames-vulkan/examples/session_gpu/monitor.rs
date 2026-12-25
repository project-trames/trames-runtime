// SPDX-License-Identifier: GPL-3.0-or-later
//! Opt-in monitor adapter. Device addresses are chosen by the monitor.
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use trames_shared::{display_wire as wire, IoSignal, IoWake};
use trames_vulkan::{
    transport::{GuestRam, Lane, Packet, Service, HEADER, VERSION},
    Budget,
};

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
    fn publish(&self, post: impl FnOnce(&mut Delivery) -> Option<u32>) {
        let (notify, slot) = {
            let mut state = self.state.lock().unwrap();
            let Some(target) = &mut state.delivery else {
                return;
            };
            let Some(slot) = post(target) else { return };
            let notify = target.notify;
            state.active += 1;
            (notify, slot)
        };
        notify(slot);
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
    notify: extern "C" fn(u32),
    page: Option<usize>,
    ring: Option<usize>,
    cursor: usize,
    spill: Vec<u8>,
}

const WAKE_RING_SLOT: u32 = 128;

impl Delivery {
    fn active_ring(&self) -> Option<&wire::WakeRing> {
        let address = self.ring?;
        // SAFETY: the board reserved this 2-page ring before CPU release. The
        // delivery lock serializes publication and teardown revocation.
        let ring = unsafe { &*std::ptr::with_exposed_provenance::<wire::WakeRing>(address) };
        ring.is_active().then_some(ring)
    }
    fn post_ring(&mut self, item: wire::WakeItem) -> Result<Option<u32>, ()> {
        let Some(address) = self.ring else {
            return Err(());
        };
        // SAFETY: the board reserved this 2-page ring before CPU release. The
        // delivery lock serializes publication and teardown revocation.
        let ring = unsafe { &*std::ptr::with_exposed_provenance::<wire::WakeRing>(address) };
        if !ring.is_active() {
            return Err(());
        }
        let notify = match ring.push(item) {
            Ok(notify) => notify,
            Err(_) => {
                self.spill.extend_from_slice(&item.to_le_bytes());
                ring.mark_spilled()
            }
        };
        Ok(notify.then_some(WAKE_RING_SLOT))
    }
    fn post(&mut self, item: wire::WakeItem) -> Option<u32> {
        if let Ok(slot) = self.post_ring(item) {
            return slot;
        }
        let address = self.page?;
        // SAFETY: the delivery gate serializes page access with revocation.
        let page = unsafe { &*std::ptr::with_exposed_provenance::<wire::EventPage>(address) };
        let group = page.publish(item.token, &mut self.cursor);
        if group == wire::SPILL {
            let pending = !self.spill.is_empty();
            self.spill.extend_from_slice(&item.token.to_le_bytes());
            if pending {
                return None;
            }
        }
        Some(64 + group)
    }
}

impl trames_wayland::device::Events for Interrupt {
    fn supports_completion(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .delivery
            .as_ref()
            .and_then(Delivery::active_ring)
            .is_some()
    }
    fn post(&self, token: u64) {
        self.publish(|target| target.post(wire::WakeItem::wake(token)));
    }
    fn post_done(&self, token: u64, value: u64, clean_device: u64) {
        self.publish(|target| target.post(wire::WakeItem::done(token, value, clean_device)));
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
    ram: Option<Arc<Ram>>,
    irq: Arc<Interrupt>,
}
impl IoWake for Interrupt {
    fn wake_io(&self, signal: &Arc<IoSignal>) {
        self.publish(|_| Some(signal.pid));
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn session_gpu_version() -> u64 {
    VERSION
}
#[unsafe(no_mangle)]
pub extern "C" fn session_gpu_open(bytes: usize, notify: extern "C" fn(u32)) -> *mut Monitor {
    let irq = Arc::new(Interrupt::new(Delivery {
        notify,
        page: None,
        ring: None,
        cursor: 0,
        spill: Vec::new(),
    }));
    let mut service = Service::new(Budget::for_guest_memory(bytes), irq.clone());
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
    Box::into_raw(Box::new(Monitor {
        ram: None,
        service,
        irq,
    }))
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
/// Called by the board before attaching the display. The zeroed, aligned
/// page remains exclusively reserved for events through session_gpu_close.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_gpu_events(device: &mut Monitor, page: *mut wire::EventPage) {
    device.service.events = Some(device.irq.clone());
    device
        .irq
        .state
        .lock()
        .unwrap()
        .delivery
        .as_mut()
        .unwrap()
        .page = Some(page.expose_provenance());
}
/// # Safety
/// Called by the board before starting vCPUs. The zeroed, page-aligned 2-page
/// WakeRing remains exclusively reserved for events through session_gpu_close.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_gpu_ring(device: &mut Monitor, ring: *mut wire::WakeRing) {
    device.service.events = Some(device.irq.clone());
    device
        .irq
        .state
        .lock()
        .unwrap()
        .delivery
        .as_mut()
        .unwrap()
        .ring = Some(ring.expose_provenance());
}
/// # Safety
/// Called by the board before starting vCPUs. The contiguous guest RAM buffer
/// remains mapped until session_gpu_close revokes all DMA leases.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_gpu_memory(
    device: &mut Monitor,
    ram: *mut u8,
    size: usize,
    floor: usize,
) -> u64 {
    if ram.is_null() || floor > size || device.ram.is_some() {
        return 0;
    }
    let mem = Arc::new(Ram {
        pins: Some(Arc::new(Pins {
            irq: device.irq.clone(),
            active: Default::default(),
            drained: Default::default(),
        })),
        base: std::sync::RwLock::new(Some(ram.expose_provenance())),
        size: AtomicUsize::new(size),
        floor,
    });
    device.service.ram = Some(mem.clone());
    device.ram = Some(mem);
    1
}
/// # Safety
/// The monitor has already extended the same contiguous host reservation
/// through this offset. All earlier pages and DMA leases remain valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_gpu_extend(device: &Monitor, end: usize) {
    if let Some(memory) = &device.ram {
        memory.size.fetch_max(end, Ordering::Release);
    }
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
    /// Called before starting vCPUs. RAM remains mapped until close revokes
    /// the last in-flight read. The embedding owns presentation and input.
    pub(super) unsafe fn attach(
        &mut self,
        ram: *mut u8,
        size: usize,
    ) -> std::io::Result<trames_wayland::Server> {
        if ram.is_null() || self.service.display.is_some() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let server = trames_wayland::Server::new()?;
        let base_addr = ram.expose_provenance();
        let ram = if let Some(existing) = &self.ram {
            if existing.size.load(Ordering::Acquire) != size
                || *existing.base.read().unwrap() != Some(base_addr)
            {
                return Err(std::io::ErrorKind::InvalidInput.into());
            }
            existing.clone()
        } else {
            let mem = Arc::new(Ram {
                pins: None,
                base: std::sync::RwLock::new(Some(base_addr)),
                size: AtomicUsize::new(size),
                floor: 0,
            });
            self.ram = Some(mem.clone());
            mem
        };
        let mut display =
            trames_wayland::device::Device::new(server.clone(), ram, self.irq.clone());
        if self
            .irq
            .state
            .lock()
            .unwrap()
            .delivery
            .as_ref()
            .is_some_and(|d| d.page.is_some() || d.ring.is_some())
        {
            display = display.with_events(self.irq.clone());
        }
        self.service.display = Some(display);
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
    if let Some(ram) = &monitor.ram {
        *ram.base.write().unwrap() = None;
    }
    super::detach();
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
    // Stop admission before dropping contexts. Driver callbacks may retire
    // resources on another executor. Keep the VM reservation until then.
    let pins = monitor.ram.as_ref().and_then(|r| r.pins.clone());
    drop(monitor);
    if let Some(pins) = pins {
        pins.drain();
    }
}

struct Pins {
    irq: Arc<Interrupt>,
    active: Mutex<std::collections::BTreeMap<u64, std::ops::Range<usize>>>,
    drained: std::sync::Condvar,
}
impl Pins {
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
        self.0.irq.publish(|target| {
            target
                .post_ring(wire::WakeItem {
                    token: self.1,
                    flags: wire::WAKE_FLAG_RETIRE_RAM,
                    ..Default::default()
                })
                .ok()
                .flatten()
        });
    }
}

struct Ram {
    pins: Option<Arc<Pins>>,
    base: std::sync::RwLock<Option<usize>>,
    size: AtomicUsize,
    floor: usize,
}
impl GuestRam for Ram {
    fn supports_import(&self) -> bool {
        self.pins.as_ref().is_some_and(|pins| {
            pins.irq
                .state
                .lock()
                .unwrap()
                .delivery
                .as_ref()
                .and_then(Delivery::active_ring)
                .is_some()
        })
    }
    fn retained(&self, token: u64) -> bool {
        self.pins
            .as_ref()
            .is_some_and(|pins| pins.active.lock().unwrap().contains_key(&token))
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
            || !self.supports_import()
        {
            return None;
        }
        let pins = self.pins.as_ref()?;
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
    use trames_wayland::device::Events;

    #[test]
    fn exact_tokens_survive_wrap_overflow_concurrent_drain_and_revocation() {
        static GROUPS: AtomicU64 = AtomicU64::new(0);
        static SPILLS: AtomicU64 = AtomicU64::new(0);
        extern "C" fn notify(slot: u32) {
            let group = slot - 64;
            if group == wire::SPILL {
                SPILLS.fetch_add(1, Ordering::Relaxed);
            }
            GROUPS.fetch_or(1 << group, Ordering::Release);
        }
        // SAFETY: every field is an AtomicU64 with a valid zero value.
        let page = unsafe { Box::<wire::EventPage>::new_zeroed().assume_init() };
        let irq = Interrupt::new(Delivery {
            notify,
            page: Some(std::ptr::from_ref(&*page).expose_provenance()),
            ring: None,
            cursor: 0,
            spill: Vec::new(),
        });
        let drain = |ids: &mut Vec<u64>| {
            let groups = GROUPS.swap(0, Ordering::Acquire);
            page.take(groups, |id| ids.push(id));
            if groups & (1 << wire::SPILL) != 0 {
                let mut bytes = Vec::new();
                irq.overflow(&mut bytes).unwrap();
                ids.extend(
                    bytes
                        .chunks_exact(8)
                        .map(|b| u64::from_le_bytes(b.try_into().unwrap())),
                );
            }
        };
        let mut ids = Vec::new();
        for round in 0..2 {
            for i in 1..=2048 {
                irq.post(round * 2048 + i);
            }
            drain(&mut ids);
            assert_eq!(SPILLS.load(Ordering::Relaxed), round + 1);
        }
        std::thread::scope(|threads| {
            let workers = (0..4)
                .map(|worker| {
                    let irq = &irq;
                    let drain = &drain;
                    threads.spawn(move || {
                        let mut batch = Vec::new();
                        for i in 1..=8192 {
                            irq.post(4096 + worker * 8192 + i);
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
        drop(page);
        irq.post(1);
        assert_eq!(GROUPS.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn wake_ring_delivers_completions_coalesces_irqs_spills_and_revokes() {
        static RING_IRQS: AtomicU64 = AtomicU64::new(0);
        static PAGE_IRQS: AtomicU64 = AtomicU64::new(0);
        extern "C" fn notify(slot: u32) {
            if slot == WAKE_RING_SLOT {
                RING_IRQS.fetch_add(1, Ordering::Relaxed);
            } else {
                PAGE_IRQS.fetch_add(1, Ordering::Relaxed);
            }
        }
        // SAFETY: every field is atomic or zero-valid padding.
        let page = unsafe { Box::<wire::EventPage>::new_zeroed().assume_init() };
        let ring = unsafe { Box::<wire::WakeRing>::new_zeroed().assume_init() };
        let irq = Interrupt::new(Delivery {
            notify,
            page: Some(std::ptr::from_ref(&*page).expose_provenance()),
            ring: Some(std::ptr::from_ref(&*ring).expose_provenance()),
            cursor: 0,
            spill: Vec::new(),
        });
        // Inactive ring falls back to legacy EventPage.
        assert!(!irq.supports_completion());
        irq.post_done(7, 0, 42);
        assert_eq!(PAGE_IRQS.load(Ordering::Relaxed), 1);
        assert_eq!(RING_IRQS.load(Ordering::Relaxed), 0);

        // Once Guest activates WakeRing, events and completions flow via slot 128.
        ring.activate();
        assert!(irq.supports_completion());
        for i in 1..=300u64 {
            if i % 2 == 0 {
                irq.post_done(i, i * 10, i * 100);
            } else {
                irq.post(i);
            }
        }
        // All 300 posts (252 ring + 48 spill) coalesced into a single physical IRQ!
        assert_eq!(RING_IRQS.load(Ordering::Relaxed), 1);
        assert_eq!(PAGE_IRQS.load(Ordering::Relaxed), 1);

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
        irq.post(999);
        assert_eq!(RING_IRQS.load(Ordering::Relaxed), 2);
        irq.revoke();
        drop(ring);
        drop(page);
        assert!(!irq.supports_completion());
        irq.post_done(1000, 0, 0);
        assert_eq!(RING_IRQS.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn revoke_excludes_late_events_and_waits_for_accepted_notifications() {
        use std::sync::{Barrier, OnceLock};
        static ENTER: OnceLock<Barrier> = OnceLock::new();
        static LEAVE: OnceLock<Barrier> = OnceLock::new();
        static COUNT: AtomicU64 = AtomicU64::new(0);
        extern "C" fn notify(_: u32) {
            if COUNT.fetch_add(1, Ordering::Relaxed) == 0 {
                ENTER.get().unwrap().wait();
                LEAVE.get().unwrap().wait();
            }
        }
        let entered = ENTER.get_or_init(|| Barrier::new(2));
        let release = LEAVE.get_or_init(|| Barrier::new(2));
        let irq = Interrupt::new(Delivery {
            notify,
            page: None,
            ring: None,
            cursor: 0,
            spill: vec![7, 8],
        });
        std::thread::scope(|workers| {
            workers.spawn(|| irq.publish(|_| Some(4)));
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
            irq.publish(|_| Some(5));
            irq.post_done(10, 0, 0);
            assert!(irq.overflow(&mut bytes).is_err());
            release.wait();
            closing.join().unwrap();
        });
        irq.revoke();
        assert_eq!(COUNT.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn buffer_owner_survives_revocation_and_releases_once() {
        extern "C" fn notify(_: u32) {}
        // SAFETY: all ring fields are zero-valid atomics or padding.
        let ring = unsafe { Box::<wire::WakeRing>::new_zeroed().assume_init() };
        let pins = Arc::new(Pins {
            irq: Arc::new(Interrupt::new(Delivery {
                notify,
                page: None,
                ring: Some(std::ptr::from_ref(&*ring).expose_provenance()),
                cursor: 0,
                spill: Vec::new(),
            })),
            active: Default::default(),
            drained: Default::default(),
        });
        let n = trames_memory::host_mapping_granule();
        let mut backing = vec![0u8; n * 5];
        let address = backing.as_mut_ptr().expose_provenance().next_multiple_of(n);
        let ram = Ram {
            base: std::sync::RwLock::new(Some(address)),
            floor: n,
            size: AtomicUsize::new(n * 4),
            pins: Some(pins.clone()),
        };
        assert!(ram.pin_buffer(1, n as u64, n).is_none());
        ring.activate();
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
        let mut storage = vec![0u8; 8192];
        let ram = Ram {
            pins: None,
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
