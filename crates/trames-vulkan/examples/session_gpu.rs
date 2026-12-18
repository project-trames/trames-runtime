// SPDX-License-Identifier: GPL-3.0-or-later
//! Opt-in monitor adapter. Device addresses are chosen by the monitor.
use std::sync::{
    atomic::{AtomicU32, AtomicU64, Ordering},
    Arc, Mutex,
};
use trames_shared::{IoSignal, IoWake};
#[path = "session_gpu/monitor.rs"]
mod monitor;
use monitor::Monitor;

// Boot and teardown run on the same monitor owner thread. No presenter
// state is exposed to the CPU threads or linked into the product.
thread_local! {
    static DISPLAY: std::cell::RefCell<Option<Display>> = const { std::cell::RefCell::new(None) };
}
fn detach() {
    if let Some(display) = DISPLAY.take() {
        eprintln!(
            "DISPLAY frames={} first={:08x} last={:08x} gpu={} checksum={}",
            display.presenter.frames.load(Ordering::Relaxed),
            display.presenter.first.load(Ordering::Relaxed),
            display.presenter.last.load(Ordering::Relaxed),
            display.presenter.gpu.load(Ordering::Relaxed),
            display.presenter.checksum.load(Ordering::Relaxed)
        );
    }
}
// This monitor consumes the real composited scene offscreen. Desktop
// embeddings use the same Server with their own platform presenter.
struct Display {
    presenter: Arc<Presenter>,
    _subscription: trames_shared::IoSubscription,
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
    // SAFETY: the monitor retains RAM through session_gpu_close.
    let Ok(server) = (unsafe { monitor.attach(ram, size) }) else {
        return 0;
    };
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
    DISPLAY.set(Some(Display {
        presenter,
        _subscription: subscription,
    }));
    trames_shared::display_wire::VERSION
}
