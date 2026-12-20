// SPDX-License-Identifier: GPL-3.0-or-later
//! Bind the common blocked queue to the original job and host clock.
use super::{Cpu, Job};
use trames_kernel::parked::{Interest, Wait};
use trames_shared::prelude::*;

pub(super) type Parked<C> = trames_kernel::parked::Parked<Box<Job<C>>>;

impl<C: Cpu> Wait for Box<Job<C>> {
    type Time = trames_shared::time::Instant;

    fn deadline(&self) -> Option<Self::Time> {
        self.wake_deadline()
    }

    fn interest(&self) -> Interest {
        // Producer changes notify the original job signal and rearm the
        // registration. No native fd or backend handle is copied here.
        let external = self.io.waiting().is_some_and(|io| io.external_wait())
            || self.uring.as_ref().is_some_and(|ring| ring.external())
            || matches!(self.waiting, Some(super::WaitState::Page(..)))
            || matches!(&self.waiting, Some(super::WaitState::Signal(wait)) if wait.external())
            || matches!(&self.waiting, Some(super::WaitState::Child(wait)) if wait.external())
            || matches!(&self.waiting, Some(super::WaitState::Delivery(wait)) if wait.external());
        Interest {
            external,
            device: self.gpu_pending.is_some(),
            compiling: self
                .gpu_pending
                .as_ref()
                .is_some_and(|gpu| gpu.compile.is_some()),
        }
    }

    fn registration(&mut self) -> &mut Interest {
        &mut self.parked_interest
    }
}

#[cfg(all(test, trames_interpreter_conformance))]
pub(super) fn update<C: Cpu>(queue: &mut Parked<C>, pid: u32, operation: impl FnOnce(&mut Job<C>)) {
    let mut job = queue.remove(&pid).unwrap();
    operation(&mut job);
    queue.insert(pid, job);
}
