// SPDX-License-Identifier: GPL-3.0-or-later
//! The address space owns a pool of user roots with local affinity,
//! leases and publication journal. ISA code only supplies descriptors,
//! address-space activation and the user register/exception boundary.
use super::{
    arch,
    session::{self, Page, CPUS},
};
use trames_execution::{ArchitecturalState, ExecutionArchitecture};
use trames_kernel::GuestAbi as Abi;
type State = <Abi as ExecutionArchitecture>::State;
type CpuFault = trames_engine::CpuFault<Abi>;
type SliceOutcome = trames_engine::SliceOutcome<Abi>;
use alloc::{boxed::Box, collections::BTreeMap, sync::Arc};
use core::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
};
use trames_engine::{Cpu, DecodeStats};
use trames_memory::{
    parallel::{MappingLease, MappingRead, Registry, View},
    Access, ExecutionState, HardwarePublication, HardwareStorage, HardwareWrites, Memory,
    MemoryError,
};
use trames_shared::state::Slot;

use super::{session::deadline_ticks, time};
use core::time::Duration;
use trames_shared::time::Instant;

const QUANTUM: Duration = Duration::from_nanos(trames_kernel::placement::FAIR_QUANTUM_NS);
// As in Hosted WHPX, return to the full worker for accounting at least
// every 16 ms even if all local scheduling checks permit continuation.
const RESIDENCY: Duration = Duration::from_millis(16);

#[derive(Default)]
pub struct Timer {
    assigned: bool,
    // The original execution lease owns this bit. Only the scheduler
    // clears it when admitting the next job on this resident worker.
    pending: Option<Arc<AtomicBool>>,
    quantum: Option<Instant>,
    deadline: Option<Instant>,
    end: Option<Instant>,
    expired: bool,
}
impl Timer {
    pub(crate) fn exit_requested(&self) -> bool {
        self.assigned && self.pending.as_ref().is_some_and(|bit| bit.load(Relaxed))
    }
    fn arm(&mut self) {
        self.expired = false;
        let quantum = *self.quantum.get_or_insert_with(|| {
            let now = Instant::now();
            self.end = Some(now + RESIDENCY);
            now + QUANTUM
        });
        time::arm(deadline_ticks(
            self.deadline.map_or(quantum, |at| at.min(quantum)),
        ));
    }

    pub(crate) fn expired(&mut self) {
        self.expired = true;
        session::preempted();
    }

    fn renew(&mut self, pause: &dyn trames_engine::MemoryPause) -> bool {
        // A latched interrupt can yield before the next arm(). Consume
        // this expiry exactly once so that yield cannot renew it again.
        if !self.assigned
            || !core::mem::take(&mut self.expired)
            || self.exit_requested()
            || self.deadline.is_some()
            || trames_shared::io_pending()
            || !pause.can_extend_slice()
        {
            return false;
        }
        let now = Instant::now();
        let end = self.end.expect("armed execution timer");
        if now >= end {
            session::residency_ended();
            return false;
        }
        self.quantum = Some((now + QUANTUM).min(end));
        session::renewed();
        true
    }
}
#[derive(Default, Clone)]
pub struct User(pub(crate) State, pub(crate) bool);
// Memory owns its tables and hardware pins. Fork creates a new Space,
// CLONE_VM reuses the original. Never carry a guard into user mode or allocation.
// Each CPU returns to its own empty slot after detaching. A peer can
// only withdraw a detached root. Concurrent users still have exclusive
// page tables. The mm mapping gate covers acquire through detach.
struct Space([Slot<Option<Tables>>; CPUS]);
impl Space {
    fn acquire(&self, cpu: usize) -> Option<Tables> {
        self.0[cpu].take().or_else(|| {
            // A migrating task can keep its leaf pins and dirty journal.
            // Never wait for a peer or take another address space's root.
            self.0[cpu + 1..]
                .iter()
                .chain(&self.0[..cpu])
                .find_map(Slot::try_take)
        })
    }
    fn joined(&self, mut visit: impl FnMut(&mut Tables)) {
        // Memory has joined *this mm*, including migrated tasks. Never
        // retain the slot guard across a walk or the release of a byte pin.
        for slot in &self.0 {
            let Some(mut tables) = slot.take() else {
                continue;
            };
            visit(&mut tables);
            assert!(slot.replace(Some(tables)).is_none());
        }
    }
}
impl ExecutionState for Space {
    fn concurrent_mappings(&self) -> bool {
        true
    }
    fn invalidate_mappings(&self, range: Range<u64>) -> Result<u64, MemoryError> {
        // edit_anonymous_live holds the exclusive mapping gate. Every
        // reader returned its root *after* local TLB retirement. If a
        // reader was still active, the nonblocking writer declined the
        // edit and the scheduler requests exits from that mm instead.
        // Only private anonymous leaves are eligible. Other ranges can
        // still have unharvested file writes, so retain their journals.
        #[cfg(session_write_probe)]
        session::local().mapping_edits.fetch_add(1, Relaxed);
        self.joined(|tables| tables.withdraw(core::iter::once(range.clone())));
        Ok(0)
    }
    fn complete_mapping_edit(&self, generation: u64) -> Result<(), MemoryError> {
        // Withdrawal is synchronous, including the single-CPU ASID flush.
        debug_assert_eq!(generation, 0);
        Ok(())
    }
    fn invalidate_instructions(&self) {
        arch::sync_code();
    }
    fn harvest_hardware_writes(&self, mark: &mut dyn FnMut(u64)) {
        self.joined(|tables| {
            // A dormant root may still describe an older mapping generation.
            if core::mem::take(&mut tables.pending) {
                tables.harvest(mark);
            }
        });
    }
    fn reclaim_joined_translations(&self) -> bool {
        // Each CPU detached its root before releasing the mapping scope.
        // Destruction performs the same ASID retirement as a failed sync.
        // Drop outside the slot guard. Reentry starts with an empty root.
        for slot in &self.0 {
            if let Some(tables) = slot.take() {
                assert!(!tables.pending);
                drop(tables);
            }
        }
        true
    }
    fn release_joined_mappings(&self, range: Range<u64>) {
        self.joined(|tables| {
            // Sleeping CPUs may not reenter for a long time. Return their
            // pins now, but leave version and publication validation intact.
            assert!(!tables.pending);
            tables.withdraw(core::iter::once(range.clone()));
        });
    }
}
// Mirror just the populated descriptors. Keys are full virtual prefixes,
// not truncated indices, so a single journal interval can cross every
// level of the tree. No walk or allocation proportional to a VMA hole.
struct Level<T, const SHIFT: u32> {
    page: Page,
    children: BTreeMap<u64, T>,
}
impl<T, const SHIFT: u32> Level<T, SHIFT> {
    fn new() -> Result<Self, MemoryError> {
        Ok(Self {
            page: Page::new()?,
            children: BTreeMap::new(),
        })
    }
    fn slot(&self, va: u64) -> *mut u64 {
        self.page
            .pointer()
            .cast::<u64>()
            .wrapping_add(((va >> SHIFT) & 511) as usize)
    }
}
impl<T, const SHIFT: u32, const NEXT: u32> Level<Level<T, NEXT>, SHIFT> {
    fn descend(&mut self, va: u64) -> Result<&mut Level<T, NEXT>, MemoryError> {
        use alloc::collections::btree_map::Entry;
        let slot = self.slot(va);
        match self.children.entry(va >> SHIFT) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let next = entry.insert(Level::new()?);
                // SAFETY: the current CPU owns the sole walker. A freshly
                // allocated zero page is pinned before publishing its branch.
                unsafe { slot.write_volatile(next.page.physical_address() | arch::BRANCH) };
                Ok(next)
            }
        }
    }
}
trait Revoke {
    /// Called only while detached. True releases the descriptor and its pin.
    fn revoke(&mut self, range: &Range<u64>) -> bool;
}
impl Revoke for Arc<dyn HardwareStorage> {
    fn revoke(&mut self, _: &Range<u64>) -> bool {
        true
    }
}
impl<T: Revoke, const SHIFT: u32> Revoke for Level<T, SHIFT> {
    fn revoke(&mut self, range: &Range<u64>) -> bool {
        debug_assert!(!range.is_empty());
        let keys = (range.start >> SHIFT)..=((range.end - 1) >> SHIFT);
        let page = self.page.pointer().cast::<u64>();
        for (key, child) in self
            .children
            .extract_if(keys, |_, child| child.revoke(range))
        {
            // SAFETY: this CPU has detached and quiesced its translation
            // cache. No other CPU can install or walk this private root.
            unsafe { page.add((key & 511) as usize).write_volatile(0) };
            drop(child);
        }
        self.children.is_empty()
    }
}
type Leaves = Level<Arc<dyn HardwareStorage>, 12>;
type Root = Level<Level<Level<Leaves, 21>, 30>, 39>;

pub(crate) struct Tables {
    root: Root,
    writes: HardwareWrites,
    pending: bool,
    version: u64,
    publication: HardwarePublication,
}
impl Tables {
    pub(crate) fn root_address(&self) -> u64 {
        self.root.page.physical_address()
    }
    fn new(view: &View) -> Result<Self, MemoryError> {
        let root = Root::new()?;
        arch::init_root(&root.page);
        Ok(Self {
            root,
            writes: HardwareWrites::with_dirty_tracking(),
            pending: false,
            version: view.hardware_view_version().0,
            publication: view.hardware_publication(),
        })
    }
    fn harvest(&self, mark: &mut dyn FnMut(u64)) {
        use core::sync::atomic::AtomicU64;
        let mut chunks = self.writes.tracked_chunks().peekable();
        if chunks.peek().is_none() {
            return;
        }
        // amd64 already switched CR3. On ARM a single CPU may still cache
        // this detached ASID. Flush it before rearming any write faults.
        self.quiesce();
        for (base, mask) in chunks {
            #[cfg(session_write_probe)]
            let mark = &mut {
                session::local().write_candidates.fetch_add(
                    mask.iter().map(|w| w.count_ones() as usize).sum(),
                    core::sync::atomic::Ordering::Relaxed,
                );
                |va| {
                    session::local()
                        .write_marks
                        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    mark(va)
                }
            };
            let leaves = self
                .root
                .children
                .get(&(base >> 39))
                .and_then(|l| l.children.get(&(base >> 30)))
                .and_then(|l| l.children.get(&(base >> 21)))
                .expect("tracked writer has a retained leaf table");
            let page = leaves.page.pointer().cast::<AtomicU64>();
            trames_execution::memory::dirty::harvest_chunk(
                base,
                mask,
                |index| {
                    // SAFETY: this detached, pinned 4 KiB table contains 512
                    // aligned descriptors. No installers or walkers remain.
                    arch::take_dirty(unsafe { &*page.add(index) })
                },
                mark,
            );
        }
    }
    fn withdraw(&mut self, ranges: impl IntoIterator<Item = Range<u64>>) {
        self.quiesce();
        for range in ranges {
            self.writes.remove_range(range.clone());
            self.root.revoke(&range);
        }
    }
    fn synchronize(&mut self, view: &View) -> bool {
        let version = view.hardware_view_version().0;
        if self.version == version && view.hardware_publication_matches(&self.publication) {
            return true;
        }
        // Same joined journal as Hosted. COW, replaced publication domains
        // and expired histories require dropping the entire detached root.
        let Some(ranges) = view.hardware_sync_ranges(self.version, self.publication.identity().0)
        else {
            return false;
        };
        if !ranges.is_empty() {
            self.withdraw(ranges);
        }
        self.version = version;
        self.publication = view.hardware_publication();
        true
    }
    pub(crate) fn fault(
        &mut self,
        view: &MappingRead<'_>,
        va: u64,
        access: Access,
    ) -> Result<(), MemoryError> {
        let split = if access == Access::Write {
            // SAFETY: all roots are held under mapping readers through
            // detach. This CPU has the faulting root, all others must be
            // quiescent before the callback can run.
            unsafe {
                view.split_hardware_fork(va, Page::export, |base| {
                    let space = view
                        .execution_state::<Space>()
                        .expect("resident address space");
                    space.joined(|tables| tables.withdraw(core::iter::once(base..base + 4096)));
                })
            }?
        } else {
            None
        };
        let grant = if let Some(grant) = split {
            #[cfg(session_write_probe)]
            session::local().cow_splits.fetch_add(1, Relaxed);
            grant
        } else {
            // SAFETY: the active mapping lease covers installation and execution.
            // Imported leases retain the same resident bytes and byte domain.
            unsafe { view.admit_hardware_page(va, access, Page::export, Page::import) }?
        };
        let p = grant.info.permissions;
        if (!p.read && !p.execute) || (access == Access::Write && !grant.info.writable) {
            return Err(MemoryError::Permission {
                address: va,
                access,
            });
        }
        let leaf = Self::leaf(
            grant.owner.physical_address(),
            p.read,
            grant.info.writable,
            p.execute,
        );
        let leaves = self.root.descend(va)?.descend(va)?.descend(va)?;
        let slot = leaves.slot(va);
        if !arch::HARDWARE_DIRTY && grant.write.as_ref().is_some_and(|w| w.needs_publication()) {
            self.pending = true;
        }
        self.writes.replace(va & !4095, grant.write);
        let previous = leaves.children.insert(va >> 12, grant.owner);
        // SAFETY: retain both byte owners until the local break-before-make
        // or INVLPG has completed, including read-to-write promotion.
        unsafe { Self::install(slot, va, leaf, p.execute) };
        drop(previous);
        Ok(())
    }
}
// The worker owns an installed root only between immediate returns of
// the same assignment. No reference into the job, View or stack survives
// an entry. The ordinary dispatcher still sees the complete user state.
#[derive(Default)]
pub struct Engine {
    timer: Timer,
    active: Option<Active>,
}

struct Active {
    cpu: usize,
    space: Arc<Space>,
    tables: Option<Tables>,
    lease: MappingLease,
}

impl Drop for Active {
    fn drop(&mut self) {
        // Detach before publishing the root to another CPU. The mapping
        // permit is released only after both TLB retirement and publication.
        debug_assert_eq!(self.cpu, session::trames_guest_cpu());
        arch::detach();
        let tables = self.tables.take().expect("installed tables");
        assert!(self.space.0[self.cpu].replace(Some(tables)).is_none());
    }
}

impl Active {
    fn matches(&self, view: &View) -> bool {
        let tables = self.tables.as_ref().unwrap();
        self.lease.covers(view)
            && tables.version == view.hardware_view_version().0
            && view.hardware_publication_matches(&tables.publication)
    }

    fn install(view: &mut View, pc: u64) -> Result<Self, MemoryError> {
        let lease = MappingLease::acquire(view)
            .map_err(|wait| MemoryError::Pending(trames_memory::PageFault { address: pc, wait }))?;
        view.refresh_mappings();
        let space = view
            .execution_state::<Space>()
            .ok_or(MemoryError::InvalidRange)?;
        let cpu = session::trames_guest_cpu();
        let mut saved = space.acquire(cpu);
        let mut tables = match saved.take_if(|old| old.synchronize(view)) {
            Some(saved) => saved,
            None => {
                drop(saved);
                Tables::new(view)?
            }
        };
        // A retained writable x86 PTE can change without faulting. On
        // write-fault backends only a new grant can create a dirty leaf.
        tables.pending |= arch::HARDWARE_DIRTY;
        tables.activate();
        #[cfg(session_write_probe)]
        session::local().installs.fetch_add(1, Relaxed);
        Ok(Self {
            cpu,
            space,
            tables: Some(tables),
            lease,
        })
    }
}
impl User {
    fn enter(&mut self, view: &mut View, engine: &mut Engine) -> Result<SliceOutcome, MemoryError> {
        if !engine.active.as_ref().is_some_and(|a| a.matches(view)) {
            engine.active = None;
            engine.active = Some(Active::install(view, self.0.program_counter())?);
        } else {
            #[cfg(session_write_probe)]
            session::local().returns.fetch_add(1, Relaxed);
        }
        let active = engine.active.as_mut().unwrap();
        let view = active.lease.read(view);
        let tables = active.tables.as_mut().unwrap();
        // Cross-mm observers and executable aliases still require their
        // ordinary entry publication even with an unchanged local root.
        tables.writes.publish(&view)?;
        session::entered();
        self.execute(&view, tables, &mut engine.timer)
    }
    // The original Session checks the complete executable stub before
    // resolving authority. Consume the trap before changing signal state.
    pub(crate) fn media_call(state: &State, view: &MappingRead<'_>) -> Result<Option<SliceOutcome>, MemoryError> {
        let (module, function) = arch::media_selectors(state);
        let pc = state.program_counter();
        if module == trames_vulkan::PROFILE && function == 1 && arch::media_slot(view, pc)? {
            return Ok(Some(SliceOutcome::NativeCall { instructions: 0, pc, module, function }));
        }
        Ok(None)
    }
    fn failed(&self, error: MemoryError) -> SliceOutcome {
        SliceOutcome::Fault(CpuFault::Memory {
            pc: self.0.program_counter(),
            error,
        })
    }
}
fn mapping_ipi(cpu: usize) {
    // Resident::dispatch uses the scheduler slot as the hardware CPU.
    if cpu != session::trames_guest_cpu() {
        #[cfg(session_write_probe)]
        session::local().mapping_kicks.fetch_add(1, Relaxed);
        time::interrupt(cpu);
    }
}

impl Cpu<Abi> for User {
    type Engine = Engine;
    const MAPPING_IPI: Option<fn(usize)> = if CPUS == 1 { None } else { Some(mapping_ipi) };
    fn bind_worker_pending(engine: &mut Engine, pending: &Arc<AtomicBool>) {
        engine.timer.pending = Some(pending.clone());
    }
    fn begin_execution(
        engine: &mut Engine,
    ) -> Result<Option<Arc<dyn trames_engine::ExecutionInterrupt>>, CpuFault> {
        engine.timer.assigned = true;
        Ok(None)
    }
    fn finish_execution(engine: &mut Engine) {
        time::arm(0);
        engine.active = None;
        engine.timer = Timer {
            pending: engine.timer.pending.take(),
            ..Timer::default()
        };
    }
    fn detach_user_mappings(engine: &mut Engine) {
        engine.active = None;
    }
    fn set_execution_deadline(engine: &mut Engine, at: Option<Instant>) {
        engine.timer.deadline = at;
    }
    fn clock_sample() -> Option<trames_engine::ClockSample> {
        // Session's wall, monotonic and boot samples use this same hardware counter
        // epoch, with no independent host suspend adjustments.
        Some(trames_engine::ClockSample {
            ticks: time::counter(),
            frequency: time::frequency(),
            includes_suspend: true,
        })
    }
    fn counter_frequency() -> u64 {
        time::frequency()
    }
    const FEATURES: <Abi as ExecutionArchitecture>::Features = arch::FEATURES;
    const FEATURE_NAMES: &'static str = arch::NAMES;
    fn feature_names() -> &'static str {
        arch::names()
    }
    const EXACT_INSTRUCTIONS: bool = false;
    const NATIVE_POINTER_IMPORTS: bool = arch::POINTER_IMPORTS;
    // Memory takes a power-of-two translation window. ELF and UserAbi
    // separately exclude the final guard page of the amd64 Linux range.
    const VA_LIMIT: u64 = <Abi as trames_execution::GuestAbi>::ADDRESS_LIMIT.next_power_of_two();
    fn new(pc: u64, sp: u64) -> Self {
        Self(arch::initial_state(pc, sp), false)
    }
    fn sp(&self) -> u64 {
        self.0.stack_pointer()
    }
    fn set_sp(&mut self, v: u64) {
        self.0.set_stack_pointer(v)
    }
    fn set_pc(&mut self, v: u64) {
        self.0.set_program_counter(v)
    }
    fn set_tls(&mut self, v: u64) {
        self.0.set_thread_pointer(v)
    }
    fn architectural_state(&self) -> State {
        self.0.clone()
    }
    fn restore_architectural_state(&mut self, state: &State) {
        self.0.clone_from(state)
    }
    fn set_native_calls(&mut self, _: bool) {}
    fn set_vulkan_calls(&mut self, enabled: bool) {
        self.1 = enabled;
    }
    fn clear_exclusive(&mut self) {}
    fn fault_retired(&self) -> u64 {
        0
    }
    fn decode_stats(&self) -> DecodeStats {
        Default::default()
    }
    fn prepare_hardware_memory(
        memory: &mut Memory,
        registry: &mut Registry,
    ) -> Result<(), MemoryError> {
        registry.use_hardware_cow();
        memory.prepare_hardware()?;
        memory.get_or_init_execution_state(|| {
            Ok::<_, MemoryError>(Arc::new(Space(core::array::from_fn(|_| Slot::default()))))
        })?;
        Ok(())
    }
    fn prepare_hardware_view(view: &mut View) {
        view.enable_hardware()
    }
    fn run(&mut self, engine: &mut Engine, memory: &mut Memory, budget: u64) -> SliceOutcome {
        let mut registry = Registry::default();
        if let Err(error) = Self::prepare_hardware_memory(memory, &mut registry) {
            return self.failed(error);
        }
        let Some(mut view) = memory.parallel_view(&mut registry) else {
            return SliceOutcome::Fault(CpuFault::Host("no resident execution view".into()));
        };
        Self::prepare_hardware_view(&mut view);
        let outcome = self.run_parallel(engine, &mut view, budget);
        drop(view);
        match memory.commit_parallel() {
            Ok(()) => outcome,
            Err(e) => self.failed(e),
        }
    }
    fn run_scheduled_memory_pause(
        &mut self,
        engine: &mut Engine,
        memory: &mut Option<Box<View>>,
        budget: u64,
        precise: bool,
        pause: &mut dyn trames_engine::MemoryPause,
    ) -> SliceOutcome {
        loop {
            let outcome =
                self.run_parallel(engine, memory.as_deref_mut().expect("active view"), budget);
            // A timer yield has already detached the root before renew()
            // consults the scheduler. A syscall instead returns to the
            // regular worker with complete registers and no View borrow.
            if precise
                || !matches!(outcome, SliceOutcome::Yield { instructions: 0 })
                || !engine.timer.renew(pause)
            {
                return outcome;
            }
        }
    }
    fn run_parallel(&mut self, engine: &mut Engine, view: &mut View, _: u64) -> SliceOutcome {
        // IRQs remain masked until user entry. An earlier request is
        // latched here. A later one either interrupts user mode or is
        // observed by the worker on its ordinary return to the kernel.
        if engine.timer.exit_requested() {
            engine.active = None;
            return SliceOutcome::Yield { instructions: 0 };
        }
        // Test images only. Select one transfer boundary, never a Linux
        // syscall number. A fresh assignment at the post-sleep PC excludes
        // immediate returns, including the internal quantum renewal loop.
        #[cfg(session_register_probe)]
        if session::word(108) == 3
            && engine.timer.quantum.is_none()
            && self.0.program_counter() == session::word(109)
        {
            self.damage_vector();
        }
        engine.timer.arm();
        let result = self.enter(view, engine);
        #[cfg(session_register_probe)]
        if matches!(
            (session::word(108), &result),
            (1, Ok(SliceOutcome::Syscall { .. }))
        ) || (session::word(108) == 2 && engine.timer.expired)
        {
            self.damage_vector();
        }
        // Only a synchronous syscall may reuse the root. The worker
        // always calls finish_execution before a checkpoint, blocked IO,
        // exit or migration, including failed or interrupted dispatch.
        if !engine.timer.assigned {
            Self::finish_execution(engine);
        } else if !matches!(result, Ok(SliceOutcome::Syscall { .. })) {
            engine.active = None;
        }
        result.unwrap_or_else(|error| self.failed(error))
    }
}
