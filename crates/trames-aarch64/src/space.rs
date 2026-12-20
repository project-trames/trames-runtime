// SPDX-License-Identifier: GPL-3.0-or-later
//! One TTBR0 and one common native acknowledgement domain per original mm.
use crate::shared_tables::{SyncStats, TablePage, Tables};
use parking_lot::{Mutex, RwLock};
use std::sync::{
    atomic::{
        AtomicBool, AtomicU64,
        Ordering::{Acquire, Relaxed, Release},
    },
    Arc,
};

use trames_memory::{
    parallel::{Registry, View},
    ExecutionState, HardwareStorage, HardwareWriteFrame, HardwareWrites, Memory, MemoryError, Mm,
    TlbDomain, TlbInterrupt,
};

/// The transport supplies the original VM, its native TLB cancellation and
/// instruction-cache maintenance. Policy and write ownership stay per mm.
/// Implementations must use the same VM for control pages and user frames.
/// A stopped CPU must perform the pending EL1 invalidation before re-entry.
pub trait Transport: Send + Sync + Sized + 'static {
    type Page: TablePage + 'static;
    type Error;
    type Interrupt: TlbInterrupt<Error = Self::Error> + 'static;
    type Metrics: Default + Send + Sync + 'static;

    fn shared_vm() -> Result<Arc<Self>, Self::Error>;
    fn allocate_table(self: &Arc<Self>) -> Result<Self::Page, Self::Error>;
    fn publish_executable(&self, owner: &dyn HardwareStorage) -> Result<(), Self::Error>;
    fn failure(message: &'static str) -> Self::Error;
    fn memory_error(context: &'static str, error: MemoryError) -> Self::Error;

    /// Only the thread which actually reconciles the tables starts a sample.
    fn begin_sync() -> impl FnOnce() {
        || {}
    }
    fn observe(
        _metrics: &Self::Metrics,
        _ranges: Option<usize>,
        _stats: &SyncStats,
        _queries: usize,
    ) {
    }
}

pub struct SharedSpace<V: Transport> {
    pub tables: Tables<V::Page>,
    pub vm: Arc<V>,
    pub tlb: TlbDomain<V::Interrupt>,
    prepared: Mutex<()>,
    version: AtomicU64,
    publication: [AtomicU64; 2],
    ranges_enabled: AtomicBool,
    writes: RwLock<HardwareWrites>,
    has_writes: AtomicBool,
    poisoned: AtomicBool,
    pub metrics: V::Metrics,
}
impl<V: Transport> SharedSpace<V> {
    pub fn version(&self) -> u64 {
        self.version.load(Relaxed)
    }
    pub fn prepare(memory: &mut Memory, registry: &mut Registry) -> Result<(), MemoryError> {
        registry.use_hardware();
        memory.prepare_hardware()?;
        let space = memory.get_or_init_execution_state(|| {
            let vm = V::shared_vm().map_err(|_| MemoryError::BackingIo(5))?;
            let tables =
                Tables::new(|| vm.allocate_table()).map_err(|_| MemoryError::BackingIo(5))?;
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
                metrics: Default::default(),
            }))
        })?;
        if let Some(mut view) = memory.parallel_view(registry) {
            view.enable_hardware();
            view.with_mapping_read(|view| space.ensure_prepared(view))
                .map_err(|_| MemoryError::BackingIo(5))?;
        }
        Ok(())
    }
    pub fn check(&self) -> Result<(), V::Error> {
        if self.poisoned.load(Acquire) {
            Err(V::failure("failed concurrent ARM mapping edit"))
        } else {
            Ok(())
        }
    }
    pub fn poison(&self) {
        self.poisoned.store(true, Release);
        let _ = self.tlb.request_peers(None, u64::MAX);
    }
    fn current(&self, mm: &Mm) -> bool {
        let publication = mm.hardware_publication().identity();
        self.version.load(Acquire) == mm.hardware_generation()
            && self.publication[0].load(Relaxed) == publication.0
            && self.publication[1].load(Relaxed) == publication.1
            && self.ranges_enabled.load(Relaxed) == mm.hardware_ranges_enabled()
    }
    pub fn ensure_prepared(&self, memory: &View) -> Result<(), V::Error> {
        self.check()?;
        if self.current(memory.mm()) {
            return Ok(());
        }
        let _prepare = self.prepared.lock();
        if self.current(memory.mm()) {
            return Ok(());
        }
        let finish_sample = V::begin_sync();
        let since = self.version();
        let refresh = memory.mm().hardware_table_refresh(
            self,
            since,
            self.publication[0].load(Relaxed),
            self.ranges_enabled.load(Relaxed),
        );
        let changes = refresh.ranges();
        let stats = self
            .tables
            .synchronize(memory, &refresh, || self.vm.allocate_table())
            .map_err(|_| V::failure("ARM shared table preparation"))?;
        for owner in &stats.code {
            self.vm.publish_executable(owner.as_ref())?;
        }
        // Drop any extra storage owners before TLB retirement. No write
        // lock may span a table shard lookup (faults take the reverse order).
        let addresses = self.writes.read().refresh_addresses(changes);
        V::observe(
            &self.metrics,
            changes.map(<[_]>::len),
            &stats,
            addresses.len(),
        );
        drop(stats);
        for address in addresses {
            let token = if self
                .tables
                .lock(address)
                .permits(address, trames_memory::Access::Write)
            {
                Some(
                    memory
                        .hardware_write_frame(address)
                        .map_err(|e| V::memory_error("ARM write token", e))?,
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
        let publication = memory.mm().hardware_publication().identity();
        self.publication[0].store(publication.0, Relaxed);
        self.publication[1].store(publication.1, Relaxed);
        self.ranges_enabled
            .store(memory.mm().hardware_ranges_enabled(), Relaxed);
        self.version
            .store(memory.mm().hardware_generation(), Release);
        finish_sample();
        Ok(())
    }
    pub fn complete(&self, generation: u64) -> Result<(), V::Error> {
        if generation == 0 || generation <= self.tables.completed() {
            return Ok(());
        }
        let peers = self.tlb.request_peers(None, generation)?;
        self.tlb.wait_peers(&peers, || Ok(()))?;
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
    pub fn publish(&self, memory: &View) -> Result<(), V::Error> {
        if !self.has_writes.load(Relaxed) {
            memory.mm().mark_private_writes();
            return Ok(());
        }
        self.writes
            .read()
            .publish(memory)
            .map_err(|e| V::memory_error("ARM hardware publication", e))
    }
    pub fn has_writes(&self) -> bool {
        self.has_writes.load(Relaxed)
    }
}
impl<V: Transport> ExecutionState for SharedSpace<V> {
    fn note_joined_mappings(&self, generation: u64, ranges: &[core::ops::Range<u64>]) {
        self.tables.note_joined_mappings(generation, ranges);
    }
    fn invalidate_instructions(&self) {
        // Actual host code producers publish their bounded range through
        // HardwareStorage::publish_host_write. Guest stores use native IC/DC.
        // A global instruction identity change must not scan every code page.
    }
    fn concurrent_mappings(&self) -> bool {
        true
    }
    fn invalidate_mappings(
        &self,
        ranges: &[std::ops::Range<u64>],
    ) -> Result<trames_memory::MappingWithdrawal, MemoryError> {
        self.check().map_err(|_| MemoryError::BackingIo(5))?;
        // The highest generation covers every earlier withdrawal on this root.
        let mut generation = 0;
        for range in ranges {
            let changed = self
                .tables
                .invalidate(range.clone(), || self.vm.allocate_table())
                .map_err(|_| {
                    self.poison();
                    MemoryError::BackingIo(5)
                })?;
            generation = generation.max(changed);
        }
        if self.has_writes.load(Relaxed) {
            let mut writes = self.writes.write();
            for range in ranges {
                writes.remove_range(range.clone());
            }
            self.has_writes.store(!writes.is_empty(), Relaxed);
        }
        Ok(generation.into())
    }
    fn complete_mapping_edit(&self, generation: u64) -> Result<(), MemoryError> {
        self.complete(generation).map_err(|_| {
            self.poison();
            MemoryError::BackingIo(5)
        })
    }
}
