// SPDX-License-Identifier: GPL-3.0-or-later
//! Native completions use the existing event hub and retained guest eventfd.
use super::*;
use core::sync::atomic::AtomicBool;
use trames_shared::{HostEvents, HostFd, HostSubscription, IoSignal, IoWake, ReadinessDriver};

pub(super) struct Notification {
    id: usize,
    owner: Weak<File>,
    completion: Arc<dyn Completion>,
    event: NativeEvent,
    delivered: AtomicBool,
    signal: Arc<IoSignal>,
    attached: Mutex<Vec<(Arc<HostEvents>, HostSubscription)>>,
}
impl ReadinessDriver for Notification {
    fn refresh(&self) -> trames_shared::io::Result<()> {
        if self.delivered.load(Ordering::Relaxed) {
            return Ok(());
        }
        if self
            .completion
            .ready()
            .map_err(|e| trames_shared::io::Error::from_raw_os_error(e as i32))?
            && !self.delivered.swap(true, Ordering::AcqRel)
        {
            self.event.notify();
            let removed = self
                .owner
                .upgrade()
                .and_then(|owner| owner.notifications.lock().unwrap().remove(&self.id));
            drop(removed);
        }
        Ok(())
    }
    fn attach(&self, events: Arc<HostEvents>) -> trames_shared::io::Result<()> {
        self.refresh()?;
        if self.delivered.load(Ordering::Relaxed) {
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
        let subscription = events.subscribe(fd, false, &self.signal)?;
        attached.push((events, subscription));
        Ok(())
    }
}
impl IoWake for Notification {
    fn wake_io(&self, _: &Arc<IoSignal>) {
        let _ = self.refresh();
    }
}
pub(super) fn attach(
    owner: &Arc<File>,
    completion: Arc<dyn Completion>,
    event: NativeEvent,
) -> Result<()> {
    let source: Arc<Notification> = Arc::new_cyclic(|weak: &Weak<Notification>| {
        let target: Weak<dyn IoWake> = weak.clone();
        Notification {
            id: weak.as_ptr() as usize,
            owner: Arc::downgrade(owner),
            completion,
            event,
            delivered: AtomicBool::new(false),
            signal: IoSignal::new(0, target),
            attached: Mutex::default(),
        }
    });
    owner
        .notifications
        .lock()
        .unwrap()
        .insert(source.id, source.clone());
    let driver: Arc<dyn ReadinessDriver> = source.clone();
    source.event.attach_source(Arc::downgrade(&driver));
    source.refresh().map_err(|_| Errno(5))
}
