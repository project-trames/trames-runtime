// SPDX-License-Identifier: GPL-3.0-or-later
//! One hardware owner and architectural TLB acknowledgement domain per mm.
use crate::{
    deadline::Interrupt,
    storage::{ControlPage, Vm},
};
use crate::{Error, Result};
use parking_lot::Mutex;
use std::sync::{
    atomic::{
        AtomicBool, AtomicU64,
        Ordering::{Acquire, Relaxed, Release},
    },
    Arc,
};
use trames_memory::{
    parallel::{Registry, View},
    Memory, MemoryError, Mm,
};
use trames_x86_64::shared_paging::SharedTables;

pub(super) struct SharedSpace {
    pub tables: SharedTables<ControlPage>,
    vm: Arc<Vm>,
    #[cfg(test)]
    pub inspections: [std::sync::atomic::AtomicUsize; 2],
    #[cfg(test)]
    pub tlb_measurements: [AtomicU64; 2],
    prepared: Mutex<()>,
    version: AtomicU64,
    publication: [AtomicU64; 2],
    ranges_enabled: AtomicBool,
    poisoned: AtomicBool,
    // Leases are registered on mm switches only, not per fault or instruction.
    // Existing Requests' single-byte RUNNING/TLB handshake orders cancellation
    // against native entry; stopped leases keep their pending TLB bit latched.
    tlb: trames_memory::TlbDomain<Interrupt>,
}
impl trames_memory::ExecutionState for SharedSpace {
    fn note_joined_mappings(&self, generation: u64, ranges: &[core::ops::Range<u64>]) {
        self.tables.note_joined_mappings(generation, ranges);
    }
    fn invalidate_instructions(&self) { /* amd64 coherent instruction fetch */
    }
    fn harvest_hardware_writes(&self, mark: &mut dyn FnMut(u64)) -> bool {
        self.tables.harvest_writes(mark)
    }
    fn concurrent_mappings(&self) -> bool {
        true
    }
    fn invalidate_mappings(
        &self,
        ranges: &[std::ops::Range<u64>],
    ) -> std::result::Result<trames_memory::MappingWithdrawal, MemoryError> {
        let removed = ranges.iter().try_fold(0, |count, range| {
            self.tables
                .invalidate_range(range.clone(), || self.vm.control_page())
                .map(|n| count + n)
        });
        match removed {
            Ok(0) => Ok(0.into()),
            Ok(_) => Ok(self.tables.tlb_generation().into()),
            Err(_) => {
                self.poison();
                Err(MemoryError::BackingIo(5))
            }
        }
    }
    fn complete_mapping_edit(&self, generation: u64) -> std::result::Result<(), MemoryError> {
        if generation == 0 {
            return Ok(());
        }
        let result = (|| -> Result<()> {
            #[cfg(test)]
            let begin = std::time::Instant::now();
            let peers = self.request_peers(None, generation)?;
            self.wait_peers(&peers, || Ok(()))?;
            #[cfg(test)]
            {
                self.tlb_measurements[0].fetch_add(begin.elapsed().as_nanos() as u64, Relaxed);
                self.tlb_measurements[1].fetch_add(1, Relaxed);
            }
            // Every possible native reader has flushed or is stopped behind a
            // latched mandatory flush. Software Frame owners retire separately.
            unsafe {
                self.tables.reclaim_up_to(generation);
            }
            Ok(())
        })();
        if result.is_err() {
            self.poison();
        }
        result.map_err(|_| MemoryError::BackingIo(5))
    }
}
impl SharedSpace {
    fn poison(&self) {
        self.poisoned.store(true, Release);
        // Latch reentry barriers even if a host cancellation failed. Existing
        // timers still stop admitted runs; no quarantined table owner is freed.
        let _ = self.request_peers(None, u64::MAX);
    }
    pub fn check(&self) -> Result<()> {
        if self.poisoned.load(Acquire) {
            Err(Error("failed concurrent KVM mapping edit".into()))
        } else {
            Ok(())
        }
    }
    pub fn prepare(
        memory: &mut Memory,
        registry: &mut Registry,
    ) -> std::result::Result<(), MemoryError> {
        registry.use_hardware();
        memory.prepare_hardware()?;
        let space = memory.get_or_init_execution_state(|| {
            let vm = Vm::shared().map_err(|_| MemoryError::BackingIo(5))?;
            let tables = SharedTables::new(36).map_err(|_| MemoryError::InvalidRange)?;
            Ok::<_, MemoryError>(Arc::new(Self {
                tables,
                vm,
                #[cfg(test)]
                inspections: Default::default(),
                #[cfg(test)]
                tlb_measurements: Default::default(),
                prepared: Mutex::new(()),
                version: AtomicU64::new(u64::MAX),
                publication: std::array::from_fn(|_| AtomicU64::new(u64::MAX)),
                ranges_enabled: AtomicBool::new(false),
                poisoned: AtomicBool::new(false),
                tlb: Default::default(),
            }))
        })?;
        // Freeze/reconcile once under the original joined Memory custody. A
        // backing wait can decline the view; preserve its normal dispatch retry
        // behavior. Executor also checks the published token before native entry.
        if let Some(mut view) = memory.parallel_view(registry) {
            view.enable_hardware();
            space
                .ensure_prepared(&view)
                .map_err(|_| MemoryError::BackingIo(5))?;
        }
        Ok(())
    }
    fn current(&self, mm: &Mm) -> bool {
        let version = mm.hardware_generation();
        let publication = mm.hardware_publication().identity();
        self.ranges_enabled.load(Relaxed) == mm.hardware_ranges_enabled()
            && self.version.load(Acquire) == version
            && self.publication[0].load(Relaxed) == publication.0
            && self.publication[1].load(Relaxed) == publication.1
    }
    pub fn ensure_prepared(&self, memory: &View) -> Result<()> {
        self.check()?;
        if self.current(memory.mm()) {
            return Ok(());
        }
        let _prepare = self.prepared.lock();
        if self.current(memory.mm()) {
            return Ok(());
        }
        let since = self.version.load(Relaxed);
        let refresh = memory.mm().hardware_table_refresh(
            self,
            since,
            self.publication[0].load(Relaxed),
            self.ranges_enabled.load(Relaxed),
        );
        let changes = refresh.ranges();
        let _stats = self
            .tables
            .sync_changes(memory, &refresh, || self.vm.control_page())
            .map_err(|e| Error(e.to_string()))?;
        #[cfg(test)]
        {
            self.inspections[0].fetch_add(_stats.examined, Relaxed);
            self.inspections[1].fetch_add(_stats.chunks, Relaxed);
        }
        self.tables
            .refresh_writes(memory, changes)
            .map_err(|e| Error(e.to_string()))?;
        // Mapping/cow/schema edits are still behind Runtime's original joined
        // boundary. No old execution View can run. Every CPU compares the new
        // table generation and flushes before reentry, including inactive roots.
        unsafe {
            self.tables.reclaim_up_to(self.tables.tlb_generation());
        }
        let publication = memory.mm().hardware_publication().identity();
        self.publication[0].store(publication.0, Relaxed);
        self.publication[1].store(publication.1, Relaxed);
        self.ranges_enabled
            .store(memory.mm().hardware_ranges_enabled(), Relaxed);
        self.version
            .store(memory.mm().hardware_generation(), Release);
        Ok(())
    }
    pub fn publish(&self, memory: &View) -> Result<()> {
        self.tables
            .publish_writes(memory)
            .map_err(|e| Error(e.to_string()))
    }
    pub fn register(
        &self,
        slot: usize,
        interrupt: &Arc<Interrupt>,
    ) -> trames_memory::TlbLease<Interrupt> {
        self.tlb.register(slot, interrupt)
    }
    pub fn notify(&self) {
        self.tlb.notify();
    }
    pub fn request_peers(
        &self,
        slot: Option<usize>,
        generation: u64,
    ) -> Result<trames_memory::TlbPending<Interrupt>> {
        self.tlb.request_peers(slot, generation)
    }
    pub fn wait_peers(
        &self,
        peers: &trames_memory::TlbPending<Interrupt>,
        service: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        self.tlb.wait_peers(peers, service)
    }
}
