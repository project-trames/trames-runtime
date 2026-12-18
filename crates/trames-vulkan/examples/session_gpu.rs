// SPDX-License-Identifier: GPL-3.0-or-later
//! Opt-in monitor adapter. Device addresses are chosen by the monitor.
use std::sync::{
    atomic::{AtomicU32, AtomicU64, Ordering},
    Arc, Mutex,
};
use trames_shared::{IoSignal, IoWake};
use trames_vulkan::{
    transport::{Lane, Packet, Service, HEADER, VERSION},
    Budget,
};

struct Interrupt(Mutex<Option<extern "C" fn(u32)>>);
pub struct Monitor {
    service: Service,
    display: Option<Display>,
    irq: Arc<Interrupt>,
}
impl IoWake for Interrupt {
    fn wake_io(&self, signal: &Arc<IoSignal>) {
        if let Some(notify) = *self.0.lock().unwrap() {
            notify(signal.pid)
        }
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn session_gpu_version() -> u64 {
    VERSION
}
#[unsafe(no_mangle)]
pub extern "C" fn session_gpu_open(bytes: usize, notify: extern "C" fn(u32)) -> *mut Monitor {
    let irq = Arc::new(Interrupt(Mutex::new(Some(notify))));
    Box::into_raw(Box::new(Monitor {
        display: None,
        service: Service::new(Budget::for_guest_memory(bytes), irq.clone()),
        irq,
    }))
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
/// # Safety
/// Called once after joining all vCPUs, before tearing down interrupts.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_gpu_close(device: *mut Monitor) {
    // SAFETY: the monitor owns the Box returned by session_gpu_open.
    let monitor = unsafe { Box::from_raw(device) };
    // Wait for an in-flight IRQ and prevent a late producer using a dead VM.
    *monitor.irq.0.lock().unwrap() = None;
    if let Some(display) = &monitor.display {
        *display.ram.base.write().unwrap() = None;
        eprintln!(
            "DISPLAY frames={} first={:08x} last={:08x} gpu={} checksum={}",
            display.presenter.frames.load(Ordering::Relaxed),
            display.presenter.first.load(Ordering::Relaxed),
            display.presenter.last.load(Ordering::Relaxed),
            display.presenter.gpu.load(Ordering::Relaxed),
            display.presenter.checksum.load(Ordering::Relaxed)
        );
    }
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

// This monitor consumes the real composited scene offscreen. Desktop
// embeddings use the same Server with their own platform presenter.
struct Display {
    ram: Arc<Ram>,
    presenter: Arc<Presenter>,
    _subscription: trames_shared::IoSubscription,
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
struct Presenter {
    server: trames_wayland::Server,
    start: std::time::Instant,
    frames: AtomicU32,
    gpu: AtomicU32,
    checksum: AtomicU64,
    verify: bool,
    first: AtomicU32,
    last: AtomicU32,
    seen: Mutex<std::collections::BTreeMap<u64, u64>>,
}
impl IoWake for Presenter {
    fn wake_io(&self, signal: &Arc<IoSignal>) {
        signal.reset();
        let snapshot = self.server.snapshot();
        let mut seen = self.seen.lock().unwrap();
        seen.retain(|id, _| snapshot.windows.iter().any(|w| w.id == *id));
        for w in &snapshot.windows {
            if seen.insert(w.id, w.revision) == Some(w.revision) {
                continue;
            }
            if w.scene
                .iter()
                .any(|image| matches!(image.buffer, trames_wayland::ImageBuffer::Gpu(_)))
            {
                self.gpu.fetch_add(1, Ordering::Relaxed);
            }
            if let Some(pixels) = w.scene.iter().find_map(|image| image.buffer.shm()) {
                if pixels.mapping.len() >= 4 {
                    // SAFETY: only this monitor's private, completed SHM
                    // snapshot is read and the scene retains its mapping.
                    let pixel = unsafe {
                        pixels
                            .mapping
                            .with_read(0, 4, |b| u32::from_le_bytes(b.try_into().unwrap()))
                    };
                    if self.frames.fetch_add(1, Ordering::Relaxed) == 0 {
                        self.first.store(pixel, Ordering::Relaxed);
                    }
                    self.last.store(pixel, Ordering::Relaxed);
                    if self.verify {
                        // SAFETY: same immutable, completed snapshot as above.
                        let sum = unsafe {
                            pixels.mapping.with_read(0, pixels.mapping.len(), |bytes| {
                                bytes
                                    .chunks_exact(4)
                                    .map(|b| u64::from(u32::from_le_bytes(b.try_into().unwrap())))
                                    .sum::<u64>()
                            })
                        };
                        self.checksum.fetch_add(sum, Ordering::Relaxed);
                    }
                }
            }
            let _ =
                self.server
                    .presented(w.id, w.revision, self.start.elapsed().as_millis() as u32);
        }
    }
}
/// # Safety
/// The monitor exclusively owns this device until boot. The contiguous RAM
/// buffer remains mapped until session_gpu_close has revoked all DMA reads.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_gpu_display(
    monitor: &mut Monitor,
    ram: *mut u8,
    size: usize,
) -> u64 {
    if ram.is_null() || monitor.display.is_some() {
        return 0;
    }
    let Ok(server) = trames_wayland::Server::new() else {
        return 0;
    };
    let ram = Arc::new(Ram {
        base: std::sync::RwLock::new(Some(ram.expose_provenance())),
        size,
    });
    let presenter = Arc::new(Presenter {
        server: server.clone(),
        start: std::time::Instant::now(),
        frames: Default::default(),
        gpu: Default::default(),
        checksum: Default::default(),
        verify: std::env::var_os("TRAMES_SESSION_DISPLAY_VERIFY").is_some(),
        first: Default::default(),
        last: Default::default(),
        seen: Default::default(),
    });
    let target: Arc<dyn IoWake> = presenter.clone();
    let signal = IoSignal::new(0, Arc::downgrade(&target));
    let subscription = server.subscribe(&signal).retain_signal(signal);
    monitor.service.display = Some(trames_wayland::device::Device::new(
        server,
        ram.clone(),
        monitor.irq.clone(),
    ));
    monitor.display = Some(Display {
        ram,
        presenter,
        _subscription: subscription,
    });
    trames_shared::display_wire::VERSION
}
