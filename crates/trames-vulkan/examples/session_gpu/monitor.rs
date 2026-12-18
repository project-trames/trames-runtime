// SPDX-License-Identifier: GPL-3.0-or-later
//! Opt-in monitor adapter. Device addresses are chosen by the monitor.
use std::sync::{atomic::Ordering, Arc, Mutex};
use trames_shared::{IoSignal, IoWake};
use trames_vulkan::{
    transport::{Lane, Packet, Service, HEADER, VERSION},
    Budget,
};

struct Interrupt(Mutex<Option<extern "C" fn(u32)>>);
pub struct Monitor {
    pub(super) service: Service,
    ram: Option<Arc<Ram>>,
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
        ram: None,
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
        self.service.display = Some(trames_wayland::device::Device::new(
            server.clone(),
            ram.clone(),
            self.irq.clone(),
        ));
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
