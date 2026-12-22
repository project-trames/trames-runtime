// SPDX-License-Identifier: GPL-3.0-or-later
//! Reserve existing execution slots. The platform queues an owned turn;
//! CPU, View and pending syscall handling live in the common runner.
use super::*;
use crate::run_queue::Epoch;
use trames_shared::{io, state::Slot, Executors};

pub(super) struct Slots<C: Cpu> {
    driver: Option<Arc<dyn Executors>>,
    active: Vec<Slot<Option<Arc<Epoch<C>>>>>,
}
impl<C: Cpu> Slots<C> {
    pub(super) fn new(count: usize) -> Self {
        Self {
            driver: trames_shared::executors(),
            active: (0..count).map(|_| Slot::default()).collect(),
        }
    }
    pub(super) fn len(&self) -> usize {
        self.active.len()
    }
    fn driver(&self) -> io::Result<&Arc<dyn Executors>> {
        self.driver
            .as_ref()
            .ok_or_else(|| io::Error::from_raw_os_error(19))
    }
}
pub(crate) struct Prepared<'a, C: Cpu>(&'a Starter<C>, usize);
impl<C: Cpu> Prepared<'_, C> {
    pub(crate) fn start(self, epoch: Arc<Epoch<C>>) -> io::Result<()> {
        let Self(starter, index) = self;
        let slots = &starter.workers;
        let driver = slots.driver()?;
        let slot = &slots.active[index];
        slot.with(|active| {
            if starter.closed.load(Ordering::Acquire) || active.is_some() {
                return Err(io::Error::from_raw_os_error(16));
            }
            *active = Some(epoch.clone());
            Ok(())
        })?;
        let mut command = Some(Command::Epoch(epoch));
        let turn = starter.runner(index, move || command.take());
        let done = starter.send.clone();
        // Receiving EpochStopped releases this CPU slot and can let the
        // session finish. A resident turn still owns its hardware root,
        // retired tables and the worker's final epoch reference until the
        // closure and its locals have been destroyed on this CPU.
        let retire = move || {
            turn();
            let _ = done.send(Event::<C>::EpochStopped(index));
        };
        if let Err(error) = driver.dispatch(index, Box::new(retire)) {
            drop(slot.take());
            return Err(error);
        }
        Ok(())
    }
}
impl<C: Cpu> Starter<C> {
    pub(crate) fn prepare(&self, index: usize) -> io::Result<Prepared<'_, C>> {
        self.workers.driver()?;
        if index >= self.capacity() || self.closed.load(Ordering::Acquire) {
            return Err(io::Error::from_raw_os_error(22));
        }
        Ok(Prepared(self, index))
    }
}
impl<C: Cpu> Pool<C> {
    pub(super) fn received(&mut self, event: Event<C>) -> Event<C> {
        let index = match &event {
            Event::EpochStopped(index) => *index,
            Event::Done(done) => done.stats.worker,
        };
        drop(self.workers.active[index].take());
        event
    }
    pub(crate) fn finish_closed(&mut self, epoch: Arc<Epoch<C>>) -> Result<(), ()> {
        let (send, receive) = mpsc::channel();
        let mut command = Some(Command::Complete(epoch, send));
        let turn = self.starter().runner(0, move || command.take());
        self.workers
            .driver()
            .map_err(|_| ())?
            .dispatch(0, Box::new(turn))
            .map_err(|_| ())?;
        receive.recv().map_err(|_| ())
    }
}
impl<C: Cpu> Drop for Pool<C> {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        for slot in &self.workers.active {
            if let Some(epoch) = slot.load() {
                epoch.cancel();
            }
        }
        while self.workers.active.iter().any(|s| s.load().is_some()) {
            let Ok(event) = self.receive.recv() else {
                break;
            };
            self.received(event);
        }
        self.disk.shutdown();
    }
}
