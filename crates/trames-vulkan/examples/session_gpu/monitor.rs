// SPDX-License-Identifier: GPL-3.0-or-later
//! Opt-in monitor adapter. Device addresses are chosen by the monitor.
use std::sync::{atomic::Ordering, Arc, Mutex};
use trames_shared::{display_wire as wire, IoSignal, IoWake};
use trames_vulkan::{
    transport::{Lane, Packet, Service, HEADER, VERSION},
    Budget,
};

struct Interrupt(Mutex<Option<Delivery>>);
struct Delivery {
    notify: extern "C" fn(u32),
    page: Option<usize>,
    cursor: usize,
    spill: Vec<u8>,
}

impl trames_wayland::device::Events for Interrupt {
    fn post(&self, token: u64) {
        let mut state = self.0.lock().unwrap();
        let Some(target) = state.as_mut() else { return };
        let Some(address) = target.page else { return };
        // SAFETY: the board reserved this page before CPU release. The
        // existing callback lease serializes publication and revocation.
        let page = unsafe { &*std::ptr::with_exposed_provenance::<wire::EventPage>(address) };
        let group = page.publish(token, &mut target.cursor);
        if group == wire::SPILL {
            let pending = !target.spill.is_empty();
            target.spill.extend_from_slice(&token.to_le_bytes());
            if pending {
                return;
            }
        }
        (target.notify)(64 + group);
    }
    fn overflow(&self, out: &mut Vec<u8>) -> std::io::Result<()> {
        let mut state = self.0.lock().unwrap();
        let target = state.as_mut().ok_or(std::io::ErrorKind::BrokenPipe)?;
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
        if let Some(target) = self.0.lock().unwrap().as_ref() {
            (target.notify)(signal.pid)
        }
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn session_gpu_version() -> u64 {
    VERSION
}
#[unsafe(no_mangle)]
pub extern "C" fn session_gpu_open(bytes: usize, notify: extern "C" fn(u32)) -> *mut Monitor {
    let irq = Arc::new(Interrupt(Mutex::new(Some(Delivery {
        notify,
        page: None,
        cursor: 0,
        spill: Vec::new(),
    }))));
    Box::into_raw(Box::new(Monitor {
        ram: None,
        service: Service::new(Budget::for_guest_memory(bytes), irq.clone()),
        irq,
    }))
}
/// # Safety
/// Called by the board before attaching the display. The zeroed, aligned
/// page remains exclusively reserved for events through session_gpu_close.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_gpu_events(device: &mut Monitor, page: *mut wire::EventPage) {
    device.service.events = Some(device.irq.clone());
    device.irq.0.lock().unwrap().as_mut().unwrap().page = Some(page.expose_provenance());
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
        if ram.is_null() || self.ram.is_some() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let server = trames_wayland::Server::new()?;
        let ram = Arc::new(Ram {
            base: std::sync::RwLock::new(Some(ram.expose_provenance())),
            size,
        });
        let mut display =
            trames_wayland::device::Device::new(server.clone(), ram.clone(), self.irq.clone());
        if self
            .irq
            .0
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|d| d.page.is_some())
        {
            display = display.with_events(self.irq.clone());
        }
        self.service.display = Some(display);
        self.ram = Some(ram);
        Ok(server)
    }
}
/// # Safety
/// Called once after joining all vCPUs, before tearing down interrupts.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_gpu_close(device: *mut Monitor) {
    // SAFETY: the monitor owns the Box returned by session_gpu_open.
    let monitor = unsafe { Box::from_raw(device) };
    *monitor.irq.0.lock().unwrap() = None;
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
}

struct Ram {
    base: std::sync::RwLock<Option<usize>>,
    size: usize,
}
impl trames_wayland::device::Memory for Ram {
    fn capacity(&self) -> usize {
        self.size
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
            if start.checked_add(n).is_none_or(|end| end > self.size) {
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
        let irq = Interrupt(Mutex::new(Some(Delivery {
            notify,
            page: Some(std::ptr::from_ref(&*page).expose_provenance()),
            cursor: 0,
            spill: Vec::new(),
        })));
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
        *irq.0.lock().unwrap() = None;
        drop(page);
        irq.post(1);
        assert_eq!(GROUPS.load(Ordering::Relaxed), 0);
    }
}
