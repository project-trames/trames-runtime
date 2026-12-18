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
    service: Service,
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
