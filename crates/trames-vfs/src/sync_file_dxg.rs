// SPDX-License-Identifier: GPL-3.0-or-later
//! Native GPU points use the existing idle executor's actual event hub.
use super::*;
#[cfg(not(target_os = "none"))]
use std::sync::Mutex;
use trames_platform::dxg::{Completion, SharedObject};

#[derive(Clone)]
pub(crate) struct DxgFence {
    pub shared: Arc<dyn SharedObject>,
    pub value: u64,
}
pub(super) struct NativePoint {
    point: Weak<Point>,
    completion: Arc<dyn Completion>,
    pub fence: DxgFence,
    signal: Arc<IoSignal>,
    #[cfg(not(target_os = "none"))]
    attached: Mutex<Vec<(Arc<HostEvents>, HostSubscription)>>,
    #[cfg(target_os = "none")]
    registration: Published<Box<dyn Send + Sync>>,
}
impl NativePoint {
    pub(super) fn refresh_status(&self) {
        let Some(point) = self.point.upgrade() else {
            return;
        };
        if point.finished.get().is_some() {
            return;
        }
        match self.completion.ready() {
            Ok(true) => point.finish(1),
            Ok(false) => {}
            Err(error) => point.finish(-(error as i32)),
        }
    }
}
impl ReadinessDriver for NativePoint {
    #[cfg(not(target_os = "none"))]
    fn attach(&self, events: Arc<HostEvents>) -> trames_shared::io::Result<()> {
        self.refresh_status();
        if self
            .point
            .upgrade()
            .is_none_or(|point| point.finished.get().is_some())
        {
            return Ok(());
        }
        let mut attached = self.attached.lock().unwrap();
        if attached.iter().any(|(hub, _)| Arc::ptr_eq(hub, &events)) {
            return Ok(());
        }
        let fd = HostFd::retained(
            self.completion.descriptor()?,
            Arc::new(self.completion.clone()),
        );
        attached.push((events.clone(), events.subscribe(fd, false, &self.signal)?));
        Ok(())
    }
}
impl IoWake for NativePoint {
    fn wake_io(&self, _: &Arc<IoSignal>) {
        self.refresh_status();
    }
}
impl ReadinessDriver for File {
    fn external(&self) -> bool {
        matches!(&self.kind, Kind::Fence(points) if points.iter().any(|point| point.native.is_some()))
    }
    fn refresh(&self) -> trames_shared::io::Result<()> {
        self.status();
        Ok(())
    }
    #[cfg(not(target_os = "none"))]
    fn attach(&self, events: Arc<HostEvents>) -> trames_shared::io::Result<()> {
        if let Kind::Fence(points) = &self.kind {
            for point in points {
                if let Some(native) = &point.native {
                    native.attach(events.clone())?;
                }
            }
        }
        Ok(())
    }
}
impl File {
    pub(crate) fn dxg(
        origin: trames_shared::time::Instant,
        completion: Arc<dyn Completion>,
        shared: Arc<dyn SharedObject>,
        value: u64,
    ) -> Arc<Self> {
        let point = Arc::new_cyclic(|weak: &Weak<Point>| Point {
            context: trames_memory::new_backing_identity(),
            origin,
            value: 0, // Native points have distinct dma_fence contexts, as dxgkrnl does.
            finished: Published::new(),
            ready: Arc::default(),
            native: Some(Arc::new_cyclic(|native: &Weak<NativePoint>| {
                let target: Weak<dyn IoWake> = native.clone();
                NativePoint {
                    point: weak.clone(),
                    completion,
                    fence: DxgFence { shared, value },
                    signal: IoSignal::new(0, target),
                    #[cfg(not(target_os = "none"))]
                    attached: Mutex::default(),
                    #[cfg(target_os = "none")]
                    registration: Published::new(),
                }
            })),
        });
        #[cfg(target_os = "none")]
        {
            // Construct both cyclic owners before the provider can wake us.
            let native = point.native.as_ref().unwrap();
            let registration =
                crate::dxg::resident_subscription(&*native.completion, &native.signal);
            let _ = native.registration.set(registration);
            native.refresh_status();
        }
        Self::fence([0; 32], vec![point])
    }
    pub(crate) fn dxg_fence(&self) -> Option<DxgFence> {
        let Kind::Fence(points) = &self.kind else {
            return None;
        };
        if points.len() != 1 {
            return None;
        }
        points[0].native.as_ref().map(|point| point.fence.clone())
    }
}
