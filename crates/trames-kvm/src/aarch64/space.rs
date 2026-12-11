// SPDX-License-Identifier: GPL-3.0-or-later
//! One TTBR0 and one common native acknowledgement domain per original mm.
use crate::{
    deadline::Interrupt,
    storage::{ControlPage, Vm},
    Error,
};
use parking_lot::{Mutex, RwLock};
use std::sync::{
    atomic::{
        AtomicBool, AtomicU64,
        Ordering::{Acquire, Relaxed, Release},
    },
    Arc,
};
use trames_aarch64::shared_tables::Tables;
use trames_execution::{Aarch64Abi, GuestAbi};
use trames_memory::{
    parallel::{Registry, View},
    ExecutionState, HardwareWriteFrame, HardwareWrites, Memory, MemoryError, TlbDomain,
};
pub(crate) struct SharedSpace {
    pub tables: Tables<ControlPage>,
    pub vm: Arc<Vm>,
    pub tlb: TlbDomain<Interrupt>,
    prepared: Mutex<()>,
    pub(super) version: AtomicU64,
    publication: [AtomicU64; 2],
    ranges_enabled: AtomicBool,
    writes: RwLock<HardwareWrites>,
    has_writes: AtomicBool,
    poisoned: AtomicBool,
    #[cfg(test)]
    pub inspections: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub changes: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub write_queries: std::sync::atomic::AtomicUsize,
}
impl SharedSpace {
    pub fn prepare(memory: &mut Memory, registry: &mut Registry) -> Result<(), MemoryError> {
        registry.use_hardware();
        memory.prepare_hardware()?;
        let space = memory.get_or_init_execution_state(|| {
            let vm = Vm::shared().map_err(|_| MemoryError::BackingIo(5))?;
            let tables =
                Tables::new(|| vm.control_page()).map_err(|_| MemoryError::BackingIo(5))?;
            Ok::<_, MemoryError>(Arc::new(Self {
                tables,
                vm,
                tlb: Default::default(),
                prepared: Mutex::new(()),
                version: AtomicU64::new(u64::MAX),
                publication: std::array::from_fn(|_| AtomicU64::new(u64::MAX)),
                ranges_enabled: AtomicBool::new(false),
                writes: RwLock::new(HardwareWrites::default()),
                has_writes: AtomicBool::new(false),
                poisoned: AtomicBool::new(false),
                #[cfg(test)]
                inspections: Default::default(),
                #[cfg(test)]
                changes: Default::default(),
                #[cfg(test)]
                write_queries: Default::default(),
            }))
        })?;
        if let Some(mut view) = memory.parallel_view(registry) {
            view.enable_hardware();
            view.with_mapping_read(|view| space.ensure_prepared(view))
                .map_err(|_| MemoryError::BackingIo(5))?;
        }
        Ok(())
    }
    pub fn check(&self) -> Result<(), Error> {
        if self.poisoned.load(Acquire) {
            Err(Error("failed concurrent ARM KVM mapping edit".into()))
        } else {
            Ok(())
        }
    }
    pub fn poison(&self) {
        self.poisoned.store(true, Release);
        let _ = self.tlb.request_peers(usize::MAX, u64::MAX);
    }
    fn current(&self, memory: &View) -> bool {
        let publication = memory.hardware_publication().identity();
        self.version.load(Acquire) == memory.hardware_view_version().0
            && self.publication[0].load(Relaxed) == publication.0
            && self.publication[1].load(Relaxed) == publication.1
            && self.ranges_enabled.load(Relaxed) == memory.hardware_ranges_enabled()
    }
    pub fn ensure_prepared(&self, memory: &View) -> Result<(), Error> {
        self.check()?;
        if self.current(memory) {
            return Ok(());
        }
        let _prepare = self.prepared.lock();
        if self.current(memory) {
            return Ok(());
        }
        let since = self.version.load(Relaxed);
        let mut changes = (since != u64::MAX)
            .then(|| {
                memory
                    .hardware_mapping_ranges(since)
                    .map(|r| r.collect::<Vec<_>>())
            })
            .flatten();
        if self.ranges_enabled.load(Relaxed) != memory.hardware_ranges_enabled() {
            changes = Some(std::iter::once(0..Aarch64Abi::ADDRESS_LIMIT).collect());
        }
        let stats = self
            .tables
            .synchronize(memory, changes.as_deref(), || self.vm.control_page())
            .map_err(|_| Error("ARM shared table preparation".into()))?;
        for owner in stats.code {
            self.vm
                .publish_code(owner.physical_address(), owner.pointer())?;
        }
        #[cfg(test)]
        {
            self.inspections.fetch_add(stats.examined, Relaxed);
            self.changes.fetch_add(stats.changed, Relaxed);
        }
        let addresses: Vec<_> = self.writes.read().addresses().collect();
        for address in addresses {
            #[cfg(test)]
            self.write_queries.fetch_add(1, Relaxed);
            let token = if self
                .tables
                .lock(address)
                .permits(address, trames_memory::Access::Write)
            {
                Some(
                    memory
                        .hardware_write_frame(address)
                        .map_err(|e| Error::context("ARM write token", e))?,
                )
            } else {
                None
            };
            self.record_write(address, token);
        }
        // The original joined preparation runs before the new cohort. Latch
        // preentry barriers for dormant roots as well; only hardware walker
        // acknowledgement authorizes BBM make and physical/control retirement.
        self.complete(self.tables.generation())?;
        let publication = memory.hardware_publication().identity();
        self.publication[0].store(publication.0, Relaxed);
        self.publication[1].store(publication.1, Relaxed);
        self.ranges_enabled
            .store(memory.hardware_ranges_enabled(), Relaxed);
        self.version
            .store(memory.hardware_view_version().0, Release);
        Ok(())
    }
    pub fn complete(&self, generation: u64) -> Result<(), Error> {
        if generation == 0 || generation <= self.tables.completed() {
            return Ok(());
        }
        let peers = self.tlb.request_peers(usize::MAX, generation)?;
        self.tlb.wait_peers(&peers, generation, || Ok(()))?;
        // SAFETY: all active readers acknowledged; stopped readers retain the
        // entry barrier, and detached leases no longer name this root.
        unsafe { self.tables.reclaim(generation) };
        Ok(())
    }
    pub fn record_write(&self, address: u64, token: Option<HardwareWriteFrame>) {
        if !self.has_writes.load(Relaxed) && token.as_ref().is_none_or(|w| !w.needs_publication()) {
            return;
        }
        let mut writes = self.writes.write();
        writes.replace(address, token);
        self.has_writes.store(!writes.is_empty(), Relaxed);
    }
    pub fn publish(&self, memory: &View) -> Result<(), Error> {
        if !self.has_writes.load(Relaxed) {
            memory.mark_hardware_private_writes();
            return Ok(());
        }
        self.writes
            .read()
            .publish(memory)
            .map_err(|e| Error::context("ARM hardware publication", e))
    }
    #[cfg(test)]
    pub fn has_writes(&self) -> bool {
        self.has_writes.load(Relaxed)
    }
}
impl ExecutionState for SharedSpace {
    fn invalidate_instructions(&self) {
        // Actual host code producers publish their bounded range through
        // HardwareStorage::publish_host_write. Guest stores use native IC/DC.
        // A global instruction identity change must not scan every code page.
    }
    fn concurrent_mappings(&self) -> bool {
        true
    }
    fn invalidate_mappings(&self, range: std::ops::Range<u64>) -> Result<u64, MemoryError> {
        self.check().map_err(|_| MemoryError::BackingIo(5))?;
        let generation = self
            .tables
            .invalidate(range.clone(), || self.vm.control_page())
            .map_err(|_| {
                self.poison();
                MemoryError::BackingIo(5)
            })?;
        if self.has_writes.load(Relaxed) {
            let mut writes = self.writes.write();
            let addresses: Vec<_> = writes.addresses().filter(|a| range.contains(a)).collect();
            for a in addresses {
                writes.replace(a, None);
            }
            self.has_writes.store(!writes.is_empty(), Relaxed);
        }
        Ok(generation)
    }
    fn complete_mapping_edit(&self, generation: u64) -> Result<(), MemoryError> {
        self.complete(generation).map_err(|_| {
            self.poison();
            MemoryError::BackingIo(5)
        })
    }
}
