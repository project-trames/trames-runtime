// SPDX-License-Identifier: GPL-3.0-or-later
//! A perf event points at an accepted ring, never at another event/OFD graph.
use super::*;
use alloc::sync::Weak;

pub(super) struct Output {
    // Only mapping and redirection need preemptible admission. Samplers
    // retain the current ring without waiting on page allocation.
    pub(super) mapping: resource_io::Data<()>,
    ring: Slot<Weak<ring::Ring>>,
    pub(super) buffer: AtomicU64,
    pub(super) changed: Arc<Readiness>,
    pending_hup: core::sync::atomic::AtomicBool,
    epoch: AtomicU64,
}
impl Output {
    pub(super) fn new(changed: Arc<Readiness>) -> Arc<Self> {
        Arc::new(Self {
            ring: Default::default(),
            buffer: Default::default(),
            mapping: resource_io::Data::new(()),
            changed,
            pending_hup: Default::default(),
            epoch: Default::default(),
        })
    }
    pub(super) fn capture(&self) -> Option<Arc<ring::Ring>> {
        if self.buffer.load(Ordering::Relaxed) == 0 {
            return None;
        }
        self.ring
            .with(|current| current.upgrade())
            .filter(|ring| self.buffer.load(Ordering::Relaxed) == ring.identity && ring.mapped())
    }
    pub(super) fn capture_owned(&self) -> Option<Arc<ring::Ring>> {
        let ring = self.capture()?;
        (core::ptr::eq(self, ring.event.output.as_ref())).then_some(ring)
    }
    pub(super) fn hangup(&self) {
        self.pending_hup.store(true, Ordering::Relaxed);
        self.epoch.fetch_add(1, Ordering::Relaxed);
    }
    pub(super) fn poll(&self, events: u16, consume: bool) -> (u16, [u64; 2]) {
        let mut result = self
            .capture()
            .map_or((16, [0; 2]), |ring| ring.poll(events, consume));
        let hup = if consume {
            self.pending_hup.swap(false, Ordering::Relaxed)
        } else {
            self.pending_hup.load(Ordering::Relaxed)
        };
        if hup {
            result.0 |= 16;
        }
        result.1[0] = result.1[0].wrapping_add(self.epoch.load(Ordering::Relaxed));
        result
    }
    pub(super) fn attach(self: &Arc<Self>, ring: &Arc<ring::Ring>) -> Result<()> {
        // Subscribe before testing liveness. Either unmap takes our weak
        // route, or it has already zeroed maps and this install must fail.
        ring.subscribe(self);
        let weak = Arc::downgrade(ring);
        let old = self.ring.with(|current| {
            if !ring.mapped() {
                return None;
            }
            self.buffer.store(ring.identity, Ordering::Relaxed);
            Some(core::mem::replace(current, weak.clone()))
        });
        old.map(drop).ok_or(Errno(22))
    }
    pub(super) fn detach(&self, identity: u64) -> bool {
        let retired = self.ring.with(|current| {
            if self.buffer.load(Ordering::Relaxed) != identity {
                return None;
            }
            self.buffer.store(0, Ordering::Relaxed);
            Some(core::mem::take(current))
        });
        retired.is_some()
    }
    /// Order the two original outputs by stable identity. A failed second
    /// admission unwinds the first before the requester yields.
    pub(super) fn redirect(self: &Arc<Self>, target: Option<&Arc<Self>>) -> Result<()> {
        let Some(target) = target else {
            let _own = self.mapping.write()?;
            if self.capture_owned().is_some() {
                return Err(Errno(22));
            }
            let retired = self.ring.with(|current| {
                self.buffer.store(0, Ordering::Relaxed);
                self.epoch.fetch_add(1, Ordering::Relaxed);
                core::mem::take(current)
            });
            drop(retired);
            return Ok(());
        };
        if Arc::ptr_eq(self, target) {
            return Err(Errno(22));
        }
        let (_own, _into) = if Arc::as_ptr(self) < Arc::as_ptr(target) {
            (self.mapping.write()?, target.mapping.read()?)
        } else {
            let into = target.mapping.read()?;
            (self.mapping.write()?, into)
        };
        if self.capture_owned().is_some() {
            return Err(Errno(22));
        }
        self.attach(&target.capture().ok_or(Errno(22))?)
    }
}
impl Event {
    pub fn set_output(&self, target: Option<&Arc<Event>>) -> Result<u64> {
        if target.is_some_and(|target| {
            self.id == target.id || !self.clock.output_compatible(&target.clock)
        }) {
            return Err(Errno(22));
        }
        self.output.redirect(target.map(|target| &target.output))?;
        self.changed.notify_atomic();
        Ok(0)
    }
}
