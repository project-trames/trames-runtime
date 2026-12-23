// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest memory barriers over original execution leases, never guest bytes.
use crate::{completion::Events, sync::try_or_wait};
use alloc::sync::Arc;
use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicUsize, Ordering};
use trames_shared::queue::{Record, Records};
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
const QUERY: u32 = 0;
const GLOBAL: u32 = 1;
const GLOBAL_EXPEDITED: u32 = 2;
pub const REGISTER_GLOBAL: u32 = 4;
const PRIVATE: u32 = 8;
pub const REGISTER_PRIVATE: u32 = 16;
const SYNC_CORE: u32 = 32;
const REGISTER_SYNC_CORE: u32 = 64;
const RSEQ: u32 = 128;
const REGISTER_RSEQ: u32 = 256;
const GET_REGISTRATIONS: u32 = 512;
const FLAG_CPU: u32 = 1;
const BASE: u32 =
    GLOBAL | GLOBAL_EXPEDITED | REGISTER_GLOBAL | PRIVATE | REGISTER_PRIVATE | GET_REGISTRATIONS;
const EXTENDED: u32 = SYNC_CORE | REGISTER_SYNC_CORE | RSEQ | REGISTER_RSEQ;

pub fn prepare(registered: &AtomicU32, command: u64, flags: u64) -> Result<Action, u32> {
    if flags as u32 != 0 {
        return Err(22);
    }
    match command as u32 {
        QUERY => Ok(Action::Complete(BASE.into())),
        command @ (REGISTER_GLOBAL | REGISTER_PRIVATE) => {
            registered.fetch_or(command, Ordering::Relaxed);
            Ok(Action::Complete(0))
        }
        GET_REGISTRATIONS => {
            let mut bits = registered.load(Ordering::Relaxed);
            // Linux reports the shared private state as well as its special
            // registrations. That bit alone does not grant PRIVATE access.
            if bits & (REGISTER_SYNC_CORE | REGISTER_RSEQ) != 0 {
                bits |= REGISTER_PRIVATE;
            }
            Ok(Action::Complete(bits.into()))
        }
        PRIVATE if registered.load(Ordering::Relaxed) & REGISTER_PRIVATE == 0 => Err(1),
        PRIVATE => Ok(Action::Fence(Scope::Private)),
        GLOBAL_EXPEDITED => Ok(Action::Fence(Scope::RegisteredGlobal)),
        GLOBAL => Ok(Action::Fence(Scope::Global)),
        _ => Err(22),
    }
}

/// Registrations belong to the mm. Only for an executor with a single
/// online CPU (CPU 0), rseq preemption on every handoff and a real
/// architecture-specific local core synchronization operation.
#[derive(Default)]
pub struct SingleCpu {
    registered: AtomicU32,
}

impl SingleCpu {
    /// A private fork snapshots the ready flags. CLONE_VM keeps the same
    /// object and a successful exec starts with the default empty state.
    pub fn fork(&self) -> Self {
        Self {
            registered: AtomicU32::new(self.registered.load(Ordering::Relaxed)),
        }
    }

    pub fn call(&self, args: [u64; 6], sync_core: impl FnOnce()) -> Result<u64, u32> {
        let (command, flags, cpu) = (args[0] as u32, args[1] as u32, args[2] as i32);
        if flags != 0 && !(command == RSEQ && flags == FLAG_CPU) {
            return Err(22);
        }
        match command {
            QUERY => Ok((BASE | EXTENDED).into()),
            REGISTER_SYNC_CORE | REGISTER_RSEQ => {
                self.registered.fetch_or(command, Ordering::Relaxed);
                Ok(0)
            }
            SYNC_CORE | RSEQ => {
                let required = if command == SYNC_CORE {
                    REGISTER_SYNC_CORE
                } else {
                    REGISTER_RSEQ
                };
                if self.registered.load(Ordering::Relaxed) & required == 0 {
                    return Err(1);
                }
                if command == SYNC_CORE {
                    // Even the calling CPU participates in SYNC_CORE.
                    sync_core();
                } else if flags == 0 || cpu <= 0 {
                    // Negative IDs target all CPUs. No peer can be executing
                    // a critical section here. A switched-out peer already
                    // has a pending rseq resume check. Do not abort the caller.
                    joined();
                }
                // A targeted offline/nonexistent CPU is a successful no-op.
                Ok(0)
            }
            _ => match prepare(&self.registered, args[0], args[1])? {
                Action::Complete(value) => Ok(value),
                Action::Fence(_) => {
                    joined();
                    Ok(0)
                }
            },
        }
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
    /// Prepare outside the execution slot. The borrow keeps registration
    /// open until the caller has either linked the participant or skipped it.
    pub fn participant(&self, slot: usize, caller: usize) -> Participant<'_, E> {
        Participant {
            dispatch: self,
            node: (slot != caller).then(|| Record::new(self.0.clone())),
        }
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

pub struct Participant<'a, E: Events> {
    dispatch: &'a Dispatch<E>,
    node: Option<Arc<Record<Arc<Request<E>>>>>,
}

/// One list per original execution lease. A caller adding participants
/// serializes with CPU binding and retirement in the owning domain.
pub struct Participants<E: Events>(Records<Arc<Request<E>>>);
impl<E: Events> Default for Participants<E> {
    fn default() -> Self {
        Self(Records::default())
    }
}
impl<E: Events> Participants<E> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// Return whether the caller should retain the bound interrupt target.
    #[must_use]
    pub fn enlist(&mut self, participant: &mut Participant<'_, E>, pending: &AtomicBool) -> bool {
        let Some(node) = participant.node.take() else {
            return false;
        };
        participant
            .dispatch
            .0
            .remaining
            .fetch_add(1, Ordering::Relaxed);
        self.0.push(node);
        pending.store(true, Ordering::Relaxed);
        true
    }
    /// Execute on the returning actor, after unlocking. Only actual Linux
    /// barrier requests order guest CPU and synchronous native accesses.
    pub fn retire(mut self) {
        if self.0.is_empty() {
            return;
        }
        fence(Ordering::SeqCst);
        while let Some(node) = self.0.pop() {
            node.target.acknowledge();
        }
    }
}
#[cfg(test)]
mod tests;
