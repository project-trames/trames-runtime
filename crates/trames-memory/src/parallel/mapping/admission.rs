// SPDX-License-Identifier: GPL-3.0-or-later
//! Scope admission for page lookup/install versus a live mapping change.
//! A Guest writer that loses admission declines before the first mm effect.
//! Readers can wait on the original gate without retaining a lock guard.
use alloc::{sync::Arc, vec, vec::Vec};
#[cfg(target_os = "none")]
use trames_shared::state::Slot;
use trames_shared::{IoSignal, IoSubscription, Readiness, ResourceWait};

#[derive(Default)]
pub(crate) struct Gate {
    #[cfg(not(target_os = "none"))]
    scopes: parking_lot::RwLock<()>,
    #[cfg(target_os = "none")]
    scopes: Slot<usize>,
    changed: Arc<Readiness>,
}

#[cfg(target_os = "none")]
const WRITER: usize = usize::MAX;
#[cfg(target_os = "none")]
struct Reader<'a>(&'a Gate);
#[cfg(target_os = "none")]
impl Drop for Reader<'_> {
    fn drop(&mut self) {
        self.0.scopes.with(|n| *n -= 1);
    }
}
pub(crate) struct Writer<'a> {
    gate: &'a Gate,
    #[cfg(not(target_os = "none"))]
    guard: Option<parking_lot::RwLockWriteGuard<'a, ()>>,
}
impl Drop for Writer<'_> {
    fn drop(&mut self) {
        #[cfg(not(target_os = "none"))]
        drop(self.guard.take());
        #[cfg(target_os = "none")]
        self.gate.scopes.with(|n| *n = 0);
        self.gate.changed.notify_atomic();
    }
}
impl Gate {
    // Software and hardware installers can call back into metadata lookup.
    // Hosted recursive reads cannot queue behind a writer awaiting that scope.
    #[cfg(not(target_os = "none"))]
    pub(crate) fn read(&self) -> parking_lot::RwLockReadGuard<'_, ()> {
        self.scopes.read_recursive()
    }
    pub(crate) fn try_read(&self) -> Option<impl Drop + '_> {
        #[cfg(not(target_os = "none"))]
        {
            self.scopes.try_read_recursive()
        }
        #[cfg(target_os = "none")]
        {
            self.scopes.with(|n| {
                if *n == WRITER {
                    return None;
                }
                *n += 1;
                Some(Reader(self))
            })
        }
    }
    pub(crate) fn enter(&self) -> Option<impl Drop + '_> {
        #[cfg(not(target_os = "none"))]
        {
            Some(self.read())
        }
        #[cfg(target_os = "none")]
        {
            self.try_read()
        }
    }
    pub(crate) fn write(&self) -> Option<Writer<'_>> {
        #[cfg(not(target_os = "none"))]
        {
            Some(Writer {
                gate: self,
                guard: Some(self.scopes.write()),
            })
        }
        #[cfg(target_os = "none")]
        {
            self.scopes.with(|n| {
                if *n != 0 {
                    return None;
                }
                *n = WRITER;
                Some(Writer { gate: self })
            })
        }
    }
}
impl ResourceWait for Gate {
    fn ready(&self) -> bool {
        self.try_read().is_some()
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        vec![self.changed.subscribe(signal)]
    }
}
