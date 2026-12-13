// SPDX-License-Identifier: GPL-3.0-or-later
//! Native hooks for the shared ARM address space.
use crate::{
    deadline::Interrupt,
    storage::{ControlPage, Vm},
    Error,
};
use std::sync::Arc;
use trames_aarch64::space::Transport;
use trames_memory::{HardwareStorage, MemoryError};

pub(crate) type SharedSpace = trames_aarch64::space::SharedSpace<Vm>;
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Metrics {
    pub inspections: std::sync::atomic::AtomicUsize,
    pub changes: std::sync::atomic::AtomicUsize,
    pub write_queries: std::sync::atomic::AtomicUsize,
}

impl Transport for Vm {
    type Page = ControlPage;
    type Error = Error;
    type Interrupt = Interrupt;
    #[cfg(test)]
    type Metrics = Metrics;
    #[cfg(not(test))]
    type Metrics = ();

    fn shared_vm() -> Result<Arc<Self>, Error> {
        Self::shared()
    }
    fn allocate_table(self: &Arc<Self>) -> Result<Self::Page, Error> {
        self.control_page()
    }
    fn publish_executable(&self, owner: &dyn HardwareStorage) -> Result<(), Error> {
        self.publish_code(owner.physical_address(), owner.pointer())
    }
    fn failure(message: &'static str) -> Error {
        Error(message.into())
    }
    fn memory_error(context: &'static str, error: MemoryError) -> Error {
        Error::context(context, error)
    }
    #[cfg(test)]
    fn observe(
        metrics: &Self::Metrics,
        _: Option<usize>,
        stats: &trames_aarch64::shared_tables::SyncStats,
        queries: usize,
    ) {
        use std::sync::atomic::Ordering::Relaxed;
        metrics.inspections.fetch_add(stats.examined, Relaxed);
        metrics.changes.fetch_add(stats.changed, Relaxed);
        metrics.write_queries.fetch_add(queries, Relaxed);
    }
}
