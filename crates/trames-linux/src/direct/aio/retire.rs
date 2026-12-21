// SPDX-License-Identifier: GPL-3.0-or-later
//! Last-mm AIO teardown participates in existing memory close completions.
use super::*;
use trames_memory::{MemoryError, SyncCompletion, SyncResource};
#[cfg(test)]
#[path = "retire_tests.rs"]
mod tests;

pub(super) struct FinalClose {
    aio: Aio,
    waits: ControlMutex<Waits>,
}
#[derive(Default)]
struct Waits {
    failed: Option<MemoryError>,
    live: Vec<Weak<CloseWait>>,
}
impl FinalClose {
    pub(super) fn new(aio: Aio) -> Self {
        Self {
            aio,
            waits: Default::default(),
        }
    }
}
pub(super) struct CloseWait {
    state: trames_shared::state::Slot<(usize, Option<Box<dyn SyncCompletion>>)>,
}
impl CloseWait {
    fn failed(&self, error: MemoryError) {
        let completion = self.state.with(|s| s.1.take());
        if let Some(completion) = completion {
            completion.complete(Err(error));
        }
    }
    fn add(&self) {
        self.state.with(|s| s.0 += 1);
    }
    pub(super) fn done(&self) {
        let completion = self.state.with(|s| {
            s.0 -= 1;
            (s.0 == 0).then(|| s.1.take()).flatten()
        });
        if let Some(completion) = completion {
            completion.complete(Ok(()));
        }
    }
}
impl Context {
    fn drained(&self, state: &State) -> bool {
        state.active.is_empty()
            && state.users == 0
            && state.destroyers == 0
            && !state.reaping
            && self
                .mapping_close
                .get()
                .is_none_or(|close| close.finished())
    }
    pub(super) fn notify(&self) {
        let closing = {
            let mut state = self.state.lock().unwrap();
            if self.drained(&state) {
                core::mem::take(&mut state.closing)
            } else {
                Vec::new()
            }
        };
        self.readiness.notify_locked();
        for closing in closing {
            closing.done();
        }
    }
}
impl SyncResource for FinalClose {
    fn failed(&self, error: MemoryError) {
        let waits = {
            let mut state = self.waits.lock().unwrap();
            state.failed = Some(error.clone());
            core::mem::take(&mut state.live)
        };
        for wait in waits.into_iter().filter_map(|wait| wait.upgrade()) {
            wait.failed(error.clone());
        }
    }
    fn layout(&self) -> Option<Arc<trames_memory::layout::Layout>> {
        None
    }
    fn sync(&self) -> Result<(), MemoryError> {
        Err(MemoryError::BackingIo(95))
    }
    fn sync_async(
        &self,
        completion: Box<dyn SyncCompletion>,
    ) -> Result<(), Box<dyn SyncCompletion>> {
        let wait = Arc::new(CloseWait {
            state: trames_shared::state::Slot::new((1, Some(completion))),
        });
        let error = {
            let mut waits = self.waits.lock().unwrap();
            if waits.failed.is_none() {
                waits.live.retain(|wait| wait.strong_count() != 0);
                waits.live.push(Arc::downgrade(&wait));
            }
            waits.failed.clone()
        };
        if let Some(error) = error {
            wait.failed(error);
            return Ok(());
        }
        let contexts = {
            let mut index = self.aio.0.contexts.lock().unwrap();
            index.closed = true;
            let registered = core::mem::take(&mut index.live);
            index.retiring.retain(|context| context.strong_count() != 0);
            let mut active = index
                .retiring
                .iter()
                .filter_map(Weak::upgrade)
                .collect::<Vec<_>>();
            for context in registered.into_values().flatten() {
                index.retiring.push(Arc::downgrade(&context));
                active.push(context);
            }
            active
        };
        for context in contexts {
            {
                let mut state = context.state.lock().unwrap();
                state.dead = true;
                state.reservation.take();
                if !context.drained(&state) {
                    wait.add();
                    state.closing.push(wait.clone());
                }
            }
            // Wake original pipe/layout/copy users to cancel their own calls.
            // An abandoned native request keeps its Context until FileResult
            // completion; notification below never waits on a CPU slot.
            context.notify();
        }
        wait.done();
        Ok(())
    }
}
