// SPDX-License-Identifier: GPL-3.0-or-later
//! Native image capabilities: no guest pointer, Vk handle, coordinator Rc, byte
//! borrow or pixel readback crosses into the compositor/UI.
use crate::State;
use std::{collections::VecDeque, io, sync::Arc};

/// # Safety
/// Implementors own the native image, memory and completion primitive through
/// final GPU/UI use. Native handles retain their actual platform type; native
/// storage remains live until the final scene/UI lease is released. ready() is nonblocking and safe on the compositor thread;
/// it proves producer writes complete before the UI submits any texture reads.
/// Dropping a queued capability must not destroy in-flight native resources.
pub unsafe trait GpuImage: Send + Sync {
    fn dimensions(&self) -> (u32, u32);
    fn native_handle(&self) -> trames_graphics::NativeHandle;
    /// Borrowed Windows external-memory capability, retained by this frame.
    #[cfg(windows)]
    fn win32_image(&self) -> Option<trames_graphics::Win32Image> {
        None
    }
    fn ready(&self) -> io::Result<bool>;
    /// Native image and queue retain separate leases: retaining a device must
    /// not pin a swapchain slot after the presenter's own GPU reads finish.
    fn vulkan_queue(&self) -> Option<trames_graphics::VulkanQueue> {
        None
    }

    /// Whether the native plane carries premultiplied alpha. RGBX producers
    /// remain opaque even when their native texture has an unused alpha lane.
    fn has_alpha(&self) -> bool {
        false
    }
    /// Mailbox replaces queued frames; producer/UI leases still retain their
    /// resources until native writes/reads complete. FIFO remains the default.
    fn mailbox(&self) -> bool {
        false
    }
}
// Keep the timestamp on the queue entry. Mailbox selection can skip
// earlier submissions, even when the underlying image has been reused.
pub(crate) struct Pending {
    pub image: Arc<dyn GpuImage>,
    pub submitted_us: u64,
}
impl std::ops::Deref for Pending {
    type Target = dyn GpuImage;
    fn deref(&self) -> &Self::Target {
        self.image.as_ref()
    }
}
fn enqueue_pending(queue: &mut VecDeque<Pending>, image: Pending) {
    if image.mailbox() {
        // Keep a completed candidate, or the oldest pending fence if none has
        // completed. Replacing every candidate with the newest unfinished frame
        // starves presentation under continuous fast production (e.g. vkmark).
        // Queue cancellation releases no independent producer or UI leases.
        let keep = queue
            .iter()
            .rposition(|old| old.mailbox() && matches!(old.ready(), Ok(true)))
            .or_else(|| queue.iter().position(|old| old.mailbox()));
        let mut index = 0;
        queue.retain(|old| {
            let retain = !old.mailbox() || Some(index) == keep;
            index += 1;
            retain
        });
    }
    if queue.len() < 64 {
        queue.push_back(image);
    }
}

fn take_ready(queue: &mut VecDeque<Pending>) -> io::Result<Option<Pending>> {
    let Some(image) = queue.front() else {
        return Ok(None);
    };
    if image.mailbox() {
        // Prefer the newest completed mailbox image, but never overtake FIFO
        // entries belonging to an earlier swapchain generation.
        if let Some(index) = queue
            .iter()
            .take_while(|image| image.mailbox())
            .enumerate()
            .filter(|(_, image)| matches!(image.ready(), Ok(true)))
            .map(|(index, _)| index)
            .last()
        {
            queue.drain(..index);
            return Ok(queue.pop_front());
        }
    }
    match image.ready() {
        Ok(true) => Ok(queue.pop_front()),
        Ok(false) => Ok(None),
        Err(error) => {
            queue.pop_front();
            Err(error)
        }
    }
}

impl State {
    pub(crate) fn enqueue_gpu(&mut self, id: u64, image: Pending) {
        let (w, h) = image.dimensions();
        if w == 0 || h == 0 || w > 4096 || h > 4096 {
            return;
        }
        if let Some(s) = self.surfaces.get_mut(&id) {
            // Cancellation drops only the queue lease, never a producer/UI
            // lease. Retain FIFO entries from a preceding swapchain generation.
            enqueue_pending(&mut s.gpu_pending, image);
        }
    }
    /// True only while an eligible producer fence is still pending. FIFO
    /// backpressure waits for the UI wakeup and must not spin on a timer.
    pub(crate) fn poll_gpu(&mut self) -> bool {
        let mut waiting_for_gpu = false;
        for s in self.surfaces.values_mut() {
            if s.xdg.is_some() && !s.acknowledged {
                continue;
            }
            let Some(image) = s.gpu_pending.front() else {
                continue;
            };
            if matches!(s.current, Some(crate::scene::ImageBuffer::Gpu(_)))
                && !s.gpu_presented
                && !image.mailbox()
            {
                continue;
            }
            let image = match take_ready(&mut s.gpu_pending) {
                Ok(Some(image)) => image,
                Ok(None) => {
                    waiting_for_gpu = true;
                    continue;
                }
                Err(_) => continue,
            };
            let (w, h) = image.dimensions();
            let (w, h) = if s.transform & 1 != 0 { (h, w) } else { (w, h) };
            if !w.is_multiple_of(s.scale as u32) || !h.is_multiple_of(s.scale as u32) {
                continue;
            }
            if !s.update_size(image.dimensions()) {
                continue;
            }
            s.current = Some(crate::scene::ImageBuffer::Gpu(image.image));
            s.gpu_presented = false;
            self.revision = self.revision.wrapping_add(1);
            s.revision = self.revision;
            s.timing = crate::SceneTiming::ready(s.revision, image.submitted_us, true);
        }
        waiting_for_gpu
    }
}

/// Queue/current/UI leases share this per-surface bound across swapchain
/// replacement. The producer reserves before consuming Vulkan wait semaphores.
#[derive(Default)]
struct BudgetState {
    count: std::sync::atomic::AtomicUsize,
    closed: std::sync::atomic::AtomicBool,
    changed: std::sync::Arc<trames_shared::Readiness>,
    lost: std::sync::Arc<trames_shared::Readiness>,
}
#[derive(Clone, Default)]
pub struct GpuBudget(std::sync::Arc<BudgetState>);
impl std::fmt::Debug for GpuBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuBudget").finish_non_exhaustive()
    }
}
pub struct GpuPermit(GpuBudget);
impl GpuBudget {
    pub fn is_live(&self) -> bool {
        !self.0.closed.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub(crate) fn close(&self) {
        self.0
            .closed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.0.lost.notify_atomic();
        self.notify();
    }
    /// Image acquisition waits for its own pool plus surface loss. A
    /// permit returned by another pool only changes the shared budget.
    pub fn subscribe_closed(
        &self,
        signal: &std::sync::Arc<trames_shared::IoSignal>,
    ) -> trames_shared::IoSubscription {
        self.0.lost.subscribe(signal)
    }
    pub fn notify(&self) {
        self.0.changed.notify_atomic();
    }
    pub fn subscribe(
        &self,
        signal: &std::sync::Arc<trames_shared::IoSignal>,
    ) -> trames_shared::IoSubscription {
        self.0.changed.subscribe(signal)
    }
    pub fn reserve(&self) -> Option<GpuPermit> {
        self.0
            .count
            .try_update(
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
                |n| (n < 64).then_some(n + 1),
            )
            .ok()?;
        Some(GpuPermit(self.clone()))
    }
}
impl Drop for GpuPermit {
    fn drop(&mut self) {
        self.0
             .0
            .count
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        self.0.notify();
    }
}

#[cfg(test)]
mod acquisition_tests {
    use super::*;
    use std::sync::{mpsc, Arc};
    struct Wake(mpsc::Sender<()>);
    impl trames_shared::IoWake for Wake {
        fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {
            self.0.send(()).unwrap();
        }
    }
    #[test]
    fn original_surface_release_and_destruction_wake_acquisition_waiters() {
        let budget = GpuBudget::default();
        let other = GpuBudget::default();
        let permit = budget.reserve().unwrap();
        let (send, recv) = mpsc::channel();
        let target: Arc<dyn trames_shared::IoWake> = Arc::new(Wake(send));
        let signal = trames_shared::IoSignal::new(7, Arc::downgrade(&target));
        let subscription = budget.subscribe(&signal);
        let (closed, loss) = mpsc::channel();
        let lost: Arc<dyn trames_shared::IoWake> = Arc::new(Wake(closed));
        let close_signal = trames_shared::IoSignal::new(8, Arc::downgrade(&lost));
        let _watch = budget.subscribe_closed(&close_signal);
        drop(other.reserve());
        assert!(recv.try_recv().is_err());
        drop(permit);
        recv.recv().unwrap();
        signal.reset();
        assert!(budget.is_live());
        assert!(loss.try_recv().is_err());
        budget.close();
        loss.try_recv().unwrap();
        recv.recv().unwrap();
        assert!(!budget.is_live());
        assert!(other.is_live());
        drop(subscription);
        signal.reset();
        budget.notify();
        assert!(recv.try_recv().is_err());
    }
}

#[cfg(test)]
mod mailbox_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn enqueue_pending(queue: &mut VecDeque<Pending>, image: Arc<Image>) {
        super::enqueue_pending(
            queue,
            Pending {
                submitted_us: image.sequence.into(),
                image,
            },
        );
    }
    struct Image {
        sequence: u32,
        ready: AtomicBool,
        mailbox: bool,
    }
    // SAFETY: diagnostic images have no native resources; ready models a producer fence.
    unsafe impl GpuImage for Image {
        fn dimensions(&self) -> (u32, u32) {
            (self.sequence, 64)
        }
        fn native_handle(&self) -> trames_graphics::NativeHandle {
            trames_graphics::NativeHandle::Empty
        }
        fn ready(&self) -> io::Result<bool> {
            Ok(self.ready.load(Ordering::Acquire))
        }
        fn mailbox(&self) -> bool {
            self.mailbox
        }
    }
    fn frame(sequence: u32, ready: bool, mailbox: bool) -> Arc<Image> {
        Arc::new(Image {
            sequence,
            ready: AtomicBool::new(ready),
            mailbox,
        })
    }
    #[test]
    fn continuous_mailbox_production_does_not_starve_completed_frames() {
        let mut queue = VecDeque::new();
        for sequence in 1..=100 {
            let completing = frame(sequence, false, true);
            enqueue_pending(&mut queue, completing.clone());
            assert!(take_ready(&mut queue).unwrap().is_none());
            for offset in 1..=10 {
                enqueue_pending(&mut queue, frame(sequence + offset, false, true));
                assert!(queue.len() <= 2);
            }
            completing.ready.store(true, Ordering::Release);
            enqueue_pending(&mut queue, frame(sequence + 11, false, true));
            let displayed = take_ready(&mut queue)
                .unwrap()
                .expect("a completed frame must survive continuous production");
            assert_eq!(displayed.dimensions().0, sequence);
            assert_eq!(displayed.submitted_us, u64::from(sequence));
            // The next iteration starts with a fresh producer/fence interval.
            queue.clear();
        }
    }
    #[test]
    fn newest_ready_mailbox_frame_wins_without_crossing_fifo() {
        let mut queue = VecDeque::new();
        enqueue_pending(&mut queue, frame(1, false, true));
        enqueue_pending(&mut queue, frame(2, true, true));
        assert_eq!(take_ready(&mut queue).unwrap().unwrap().dimensions().0, 2);
        let fifo = frame(3, false, false);
        enqueue_pending(&mut queue, fifo.clone());
        enqueue_pending(&mut queue, frame(4, true, true));
        assert!(take_ready(&mut queue).unwrap().is_none());
        fifo.ready.store(true, Ordering::Release);
        assert_eq!(take_ready(&mut queue).unwrap().unwrap().dimensions().0, 3);
        assert_eq!(take_ready(&mut queue).unwrap().unwrap().dimensions().0, 4);
    }
}
