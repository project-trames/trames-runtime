// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold device work is owned by its completion, never a guest CPU stack.
//! Shutdown rejects further submissions and drains accepted operations.
use alloc::{boxed::Box, sync::Arc};
use trames_shared::{state::Slot, EmbeddingWait, Executors, Readiness};
pub(crate) trait Work: Send + 'static {
    fn run(self);
    fn fail(self);
    fn may_run_inline(&self) -> bool;
}
#[derive(Default)]
struct Pending {
    state: Slot<(bool, usize)>,
    drained: Arc<Readiness>,
}
struct Accepted<J: Work>(Option<J>, Arc<Pending>);
impl<J: Work> Drop for Accepted<J> {
    fn drop(&mut self) {
        if let Some(job) = self.0.take() {
            job.fail();
        }
        if self.1.state.with(|(closed, count)| {
            *count -= 1;
            *closed && *count == 0
        }) {
            self.1.drained.notify_atomic();
        }
    }
}
pub(crate) struct Queue<J: Work> {
    driver: Option<Arc<dyn Executors>>,
    pending: Arc<Pending>,
    kind: core::marker::PhantomData<fn(J)>,
}
impl<J: Work> Queue<J> {
    pub(crate) fn new() -> Self {
        Self {
            driver: trames_shared::executors(),
            pending: Arc::default(),
            kind: core::marker::PhantomData,
        }
    }
    pub(crate) fn submit(&self, job: J) {
        if !self.pending.state.with(|(closed, n)| {
            if *closed {
                return false;
            }
            *n += 1;
            true
        }) {
            job.fail();
            return;
        }
        let mut accepted = Accepted(Some(job), self.pending.clone());
        if let Some(driver) = &self.driver {
            let _ = driver.submit(Box::new(move || {
                accepted.0.take().unwrap().run();
                drop(accepted);
            }));
        } else if accepted.0.as_ref().unwrap().may_run_inline() {
            accepted.0.take().unwrap().run();
        }
    }
    pub(crate) fn shutdown(&self) {
        if self.pending.state.with(|(closed, n)| {
            *closed = true;
            *n == 0
        }) {
            return;
        }
        // The last completion owns the counter even if embedding teardown
        // removes the event driver before the drain can finish.
        let Ok(mut wait) = EmbeddingWait::new() else {
            return;
        };
        loop {
            wait.begin();
            wait.retain([self.pending.drained.subscribe(wait.signal())]);
            if self.pending.state.get().1 == 0 || wait.wait().is_err() {
                return;
            }
        }
    }
}
