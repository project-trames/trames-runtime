// SPDX-License-Identifier: GPL-3.0-or-later
//! Stable identity and execution domain of the original address space.
//!
//! Memory owns the mapping policy and the only mutable reference at admission.
//! An active user pins the domain directly. A cached translation generation
//! cannot keep a hardware root alive or choose a backend for the next user.

use super::{ExecutionState, Memory, MemoryError};
use alloc::sync::Arc;
use core::{
    any::Any,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

pub struct Mm {
    pub(super) identity: u64,
    pub(super) ic_epoch: AtomicU64,
    // Private bytes are already canonical. A change in any actor survives
    // retirement of that actor and replacement of its translation caches.
    private_dirty: AtomicBool,
    pub(super) admission: Arc<trames_shared::access::Gate<false>>,
    pub(super) state: Option<Arc<dyn ExecutionState>>,
}

impl Mm {
    pub(super) fn new(identity: u64) -> Self {
        Self {
            identity,
            ic_epoch: AtomicU64::new(0),
            private_dirty: AtomicBool::new(false),
            admission: Arc::default(),
            state: None,
        }
    }

    pub fn execution_state<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        let state: Arc<dyn Any + Send + Sync> = self.state.as_ref()?.clone();
        state.downcast().ok()
    }

    pub fn uses_execution_state<T: Any + Send + Sync>(&self, state: &T) -> bool {
        self.state.as_deref().is_some_and(|current| {
            let current: &dyn Any = current;
            current
                .downcast_ref::<T>()
                .is_some_and(|domain| core::ptr::eq(domain, state))
        })
    }

    /// One dirty indication covers all canonical private pages of this mm.
    /// Byte accesses retain their own ordering. The existing actor handoff
    /// orders publication, and readers need not take ownership of a hot line.
    #[inline]
    pub fn mark_private_writes(&self) {
        if !self.private_writes_pending() {
            self.private_dirty.store(true, Ordering::Relaxed);
        }
    }
    #[inline]
    pub(super) fn private_writes_pending(&self) -> bool {
        self.private_dirty.load(Ordering::Relaxed)
    }
    pub(super) fn invalidate_instructions(&self) {
        self.ic_epoch.fetch_add(1, Ordering::Release);
        if let Some(state) = &self.state {
            state.invalidate_instructions();
        }
    }
}

impl Memory {
    pub(super) fn publish_private_writes(&mut self) {
        if self.mm.private_writes_pending() && self.mm.private_dirty.swap(false, Ordering::Relaxed)
        {
            self.revision = self.revision.wrapping_add(1);
        }
    }
    pub fn execution_state<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        if let Some(shared) = &self.shared {
            return shared.borrow().execution_state();
        }
        self.mm.execution_state()
    }

    /// CLONE_VM must perform both lookup and creation under the same custody.
    /// Reusing an installed backend is valid with running peers. Changing one
    /// requires a joined mm, including service users from older generations.
    pub fn get_or_init_execution_state<T: ExecutionState>(
        &mut self,
        init: impl FnOnce() -> Result<Arc<T>, MemoryError>,
    ) -> Result<Arc<T>, MemoryError> {
        if let Some(shared) = &self.shared {
            return shared.borrow_mut().get_or_init_execution_state(init);
        }
        if let Some(state) = self.mm.execution_state() {
            return Ok(state);
        }
        if self.has_parallel_users() || Arc::get_mut(&mut self.mm).is_none() {
            return Err(MemoryError::BackingIo(95));
        }
        // Complete the previous backend's writes before replacing its root.
        // Failure preserves the owner and any still-journaled work.
        if self.parallel_cache.is_some() {
            self.commit_parallel()?;
        }
        let state = init()?;
        // No new user can enter through this exclusive Memory.
        Arc::get_mut(&mut self.mm).expect("joined mm").state = Some(state.clone());
        self.parallel_cache = None;
        Ok(state)
    }
}
