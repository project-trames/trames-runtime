// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest memory barriers over original execution leases, never guest bytes.
use crate::{completion::Events, sync::try_or_wait};
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicUsize, Ordering};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Private,
    Global,
    RegisteredGlobal,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Complete(u64),
    Fence(Scope),
}
pub const REGISTER_GLOBAL: u32 = 4;
pub const REGISTER_PRIVATE: u32 = 16;

pub fn prepare(registered: &AtomicU32, command: u64, flags: u64) -> Result<Action, u32> {
    if flags as u32 != 0 {
        return Err(22);
    }
    match command as u32 {
        0 => Ok(Action::Complete(1 | 2 | 4 | 8 | 16 | 512)),
        command @ (REGISTER_GLOBAL | REGISTER_PRIVATE) => {
            registered.fetch_or(command, Ordering::Relaxed);
            Ok(Action::Complete(0))
        }
        512 => Ok(Action::Complete(registered.load(Ordering::Relaxed).into())),
        8 if registered.load(Ordering::Relaxed) & REGISTER_PRIVATE == 0 => Err(1),
        8 => Ok(Action::Fence(Scope::Private)),
        2 => Ok(Action::Fence(Scope::RegisteredGlobal)),
        1 => Ok(Action::Fence(Scope::Global)),
        _ => Err(22),
    }
}

impl Scope {
    /// The private path can look up one domain directly.
    pub fn includes(self, original: u64, id: u64, registered: Option<&AtomicU32>) -> bool {
        match self {
            Self::Private => id == original,
            Self::Global => true,
            Self::RegisteredGlobal => {
                registered.is_some_and(|r| r.load(Ordering::Relaxed) & REGISTER_GLOBAL != 0)
            }
        }
    }
}

/// A joined caller already owns all participating executions.
pub fn joined() {
    fence(Ordering::SeqCst);
}

/// A seed keeps the request open while visiting execution domains. Consuming
/// the dispatch closes registration, even when every early peer already left.
#[must_use]
pub struct Dispatch<E: Events>(Arc<Request<E>>);

pub struct Request<E: Events> {
    remaining: AtomicUsize,
    events: E,
}

impl<E: Events> Dispatch<E> {
    pub fn begin() -> Self {
        fence(Ordering::SeqCst);
        Self(Arc::new(Request {
            remaining: AtomicUsize::new(1),
            events: E::default(),
        }))
    }
    pub fn publish(self) -> Arc<Request<E>> {
        self.0.acknowledge();
        self.0
    }
}

impl<E: Events> Request<E> {
    fn acknowledge(&self) {
        if self.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.events.broadcast();
        }
    }
    pub fn ready(&self) -> bool {
        self.remaining.load(Ordering::Acquire) == 0
    }
    pub fn finish(&self) -> Option<u64> {
        if !self.ready() {
            return None;
        }
        fence(Ordering::SeqCst);
        Some(0)
    }
    /// Cancelling a subscription cannot remove outstanding acknowledgements.
    #[must_use]
    pub fn listen(&self, target: &E::Target) -> Option<E::Subscription> {
        try_or_wait(
            || self.ready().then_some(()),
            || self.events.register(target),
        )
        .err()
    }
}

/// One list per original execution lease. A caller adding participants
/// serializes with CPU binding and retirement in the owning domain.
pub struct Participants<E: Events>(Vec<Arc<Request<E>>>);
impl<E: Events> Default for Participants<E> {
    fn default() -> Self {
        Self(Vec::new())
    }
}
impl<E: Events> Participants<E> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// Return whether the caller should retain the bound interrupt target.
    #[must_use]
    pub fn enlist(
        &mut self,
        request: &Dispatch<E>,
        slot: usize,
        caller: usize,
        pending: &AtomicBool,
    ) -> bool {
        if slot == caller {
            return false;
        }
        self.0.push(request.0.clone());
        request.0.remaining.fetch_add(1, Ordering::Relaxed);
        pending.store(true, Ordering::Relaxed);
        true
    }
    /// Execute on the returning actor, after unlocking. Only actual Linux
    /// barrier requests order guest CPU and synchronous native accesses.
    pub fn retire(self) {
        if self.0.is_empty() {
            return;
        }
        fence(Ordering::SeqCst);
        for request in self.0 {
            request.acknowledge();
        }
    }
}
#[cfg(test)]
mod tests;
