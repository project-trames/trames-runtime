// SPDX-License-Identifier: GPL-3.0-or-later
//! A namespace map and its setgroups policy have one publication point.
//! An empty slot can transition to denied, then to a final immutable record.
//! Only the empty -> denied edge can require a publisher to retry.
use super::{Map, Result};
use alloc::boxed::Box;
use core::{
    ptr,
    sync::atomic::{AtomicPtr, Ordering},
};

struct Record {
    allowed: bool,
    map: Map,
}

// Null means empty/allow. This shared immutable record means empty/deny.
// Published maps are nonempty, individually allocated, never replaced.
static DENIED: Record = Record {
    allowed: false,
    map: Map::empty(),
};
fn denied() -> *mut Record {
    ptr::from_ref(&DENIED).cast_mut()
}

pub(super) struct Slot(AtomicPtr<Record>);

impl Slot {
    pub(super) fn new(allowed: bool) -> Self {
        Self(AtomicPtr::new(if allowed {
            ptr::null_mut()
        } else {
            denied()
        }))
    }

    fn load(&self) -> Option<&Record> {
        // SAFETY: null, a static, or a fully initialized Box published by
        // release CAS. No published allocation is mutated or freed until
        // exclusive Drop, so this reference cannot outlive its owner.
        unsafe { self.0.load(Ordering::Acquire).as_ref() }
    }
    pub(super) fn get(&self) -> Option<&Map> {
        self.load()
            .filter(|r| !r.map.forward.is_empty())
            .map(|r| &r.map)
    }
    pub(super) fn allowed(&self) -> bool {
        self.load().is_none_or(|r| r.allowed)
    }
    pub(super) fn may_setgroups(&self) -> bool {
        self.load().is_some_and(|r| r.allowed)
    }
    pub(super) fn deny(&self) -> Result<()> {
        // No payload is transferred for this static marker.
        match self.0.compare_exchange(
            ptr::null_mut(),
            denied(),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => Ok(()),
            Err(p) if p == denied() => Ok(()),
            Err(_) => Err(1),
        }
    }

    pub(super) fn publish(&self, map: Map, requires_deny: bool) -> Result<()> {
        debug_assert!(!map.forward.is_empty());
        let record = Box::new(Record {
            allowed: !requires_deny,
            map,
        });
        if requires_deny {
            return self.install(denied(), record).map_err(|_| 1);
        }
        match self.install(ptr::null_mut(), record) {
            Ok(()) => Ok(()),
            Err((p, mut record)) if p == denied() => {
                // A privileged writer may still commit, but never re-enable
                // groups. A competing map publication is final.
                record.allowed = false;
                self.install(denied(), record).map_err(|_| 1)
            }
            Err(_) => Err(1),
        }
    }

    fn install(
        &self,
        expected: *mut Record,
        record: Box<Record>,
    ) -> core::result::Result<(), (*mut Record, Box<Record>)> {
        let raw = Box::into_raw(record);
        self.0
            .compare_exchange(expected, raw, Ordering::Release, Ordering::Relaxed)
            .map(|_| ())
            .map_err(|p| {
                // SAFETY: on failure no reader can have seen our candidate.
                (p, unsafe { Box::from_raw(raw) })
            })
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        let raw = *self.0.get_mut();
        if !raw.is_null() && raw != denied() {
            // SAFETY: the only other state is a successful install. This
            // slot has exclusive access and reclaims that Box exactly once.
            unsafe { drop(Box::from_raw(raw)) }
        }
    }
}
