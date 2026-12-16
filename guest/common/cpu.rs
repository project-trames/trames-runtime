// SPDX-License-Identifier: GPL-3.0-or-later
//! One resident root per execution CPU and address space. The Memory execution state owns its page tables,
//! leases and publication journal. ISA code only supplies descriptors,
//! address-space activation and the user register/exception boundary.
use super::{
    arch,
    session::{self, direct, Page, CPUS},
};
use trames_execution::{ArchitecturalState, ExecutionArchitecture};
use trames_kernel::GuestAbi as Abi;
type State = <Abi as ExecutionArchitecture>::State;
type CpuFault = trames_engine::CpuFault<Abi>;
type SliceOutcome = trames_engine::SliceOutcome<Abi>;
use alloc::{sync::Arc, vec::Vec};
use trames_engine::{Cpu, DecodeStats};
use trames_memory::{
    parallel::{Registry, View},
    Access, ExecutionState, HardwarePublication, HardwareStorage, HardwareWrites, Memory,
    MemoryError,
};
use trames_shared::state::Slot;

use super::{session::deadline_ticks, time};
use trames_shared::time::Instant;
#[derive(Default)]
pub struct Timer {
    assigned: bool,
    quantum: Option<Instant>,
    deadline: Option<Instant>,
}
impl Timer {
    fn arm(&mut self) {
        let quantum = *self.quantum.get_or_insert_with(|| {
            Instant::now()
                + core::time::Duration::from_nanos(trames_kernel::placement::FAIR_QUANTUM_NS)
        });
        time::arm(deadline_ticks(
            self.deadline.map_or(quantum, |at| at.min(quantum)),
        ));
    }
}
#[derive(Default, Clone)]
pub struct User(pub(crate) State);
// Memory owns its table and hardware pins. Fork creates a new Space,
// CLONE_VM reuses the original. Never carry a guard into user mode or allocation.
// Only the corresponding CPU may install or activate a root. The mm
// retains it while detached. Mapping changes still join all workers;
// do not opt into live edits without a remote invalidation protocol.
struct Space([Slot<Option<Tables>>; CPUS]);
impl ExecutionState for Space {
    fn invalidate_instructions(&self) {
        arch::sync_code();
    }
}
pub(crate) struct Tables {
    pub(crate) pages: Vec<Page>,
    loans: Vec<Arc<dyn HardwareStorage>>,
    writes: HardwareWrites,
    version: u64,
    publication: HardwarePublication,
}
impl Tables {
    fn new(view: &View) -> Result<Self, MemoryError> {
        let root = Page::new()?;
        arch::init_root(&root);
        Ok(Self {
            pages: alloc::vec![root],
            loans: Vec::new(),
            writes: HardwareWrites::default(),
            version: view.hardware_view_version().0,
            publication: view.hardware_publication(),
        })
    }
    fn current(&self, view: &View) -> bool {
        self.version == view.hardware_view_version().0
            && view.hardware_publication_matches(&self.publication)
    }
    pub(crate) fn fault(
        &mut self,
        view: &View,
        va: u64,
        access: Access,
    ) -> Result<(), MemoryError> {
        // SAFETY: try_with_mapping_read covers installation and execution.
        // Imported leases retain the same resident bytes and byte domain.
        let grant = unsafe { view.admit_hardware_page(va, access, Page::export, Page::import) }?;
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
        self.loans.try_reserve(1).map_err(|_| MemoryError::Limit)?;
        self.pages.try_reserve(3).map_err(|_| MemoryError::Limit)?;
        let mut table = self.pages[0].pointer().cast::<u64>();
        // SAFETY: all descriptors come from this owner. User code cannot map a
        // translation table. Break before making a writable replacement.
        unsafe {
            for shift in [39, 30, 21] {
                let slot = table.add(((va >> shift) & 511) as usize);
                let mut descriptor = slot.read_volatile();
                if descriptor == 0 {
                    let page = Page::new()?;
                    descriptor = page.physical_address() | arch::BRANCH;
                    self.pages.push(page);
                    slot.write_volatile(descriptor);
                }
                table = direct(descriptor & !4095) as *mut u64;
            }
            let slot = table.add(((va >> 12) & 511) as usize);
            self.writes.replace(va & !4095, grant.write);
            self.loans.push(grant.owner);
            Self::install(slot, va, leaf, p.execute);
        }
        Ok(())
    }
}
impl User {
    fn enter(&mut self, view: &View) -> Result<SliceOutcome, MemoryError> {
        let space = view
            .execution_state::<Space>()
            .ok_or(MemoryError::InvalidRange)?;
        let cache = &space.0[session::trames_guest_cpu()];
        let saved = cache.take();
        let mut tables = match saved.filter(|old| old.current(view)) {
            Some(saved) => saved,
            None => Tables::new(view)?,
        };
        tables.writes.publish(view)?;
        tables.activate();
        session::entered();
        let result = self.execute(view, &mut tables);
        arch::detach();
        assert!(cache.replace(Some(tables)).is_none());
        result
    }
    fn failed(&self, error: MemoryError) -> SliceOutcome {
        SliceOutcome::Fault(CpuFault::Memory {
            pc: self.0.program_counter(),
            error,
        })
    }
}
impl Cpu<Abi> for User {
    type Engine = Timer;
    fn begin_execution(
        engine: &mut Timer,
    ) -> Result<Option<Arc<dyn trames_engine::ExecutionInterrupt>>, CpuFault> {
        engine.assigned = true;
        Ok(None)
    }
    fn finish_execution(engine: &mut Timer) {
        time::arm(0);
        *engine = Timer::default();
    }
    fn set_execution_deadline(engine: &mut Timer, at: Option<Instant>) {
        engine.deadline = at;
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
    const EXACT_INSTRUCTIONS: bool = false;
    const NATIVE_POINTER_IMPORTS: bool = arch::POINTER_IMPORTS;
    // Memory takes a power-of-two translation window. ELF and UserAbi
    // separately exclude the final guard page of the amd64 Linux range.
    const VA_LIMIT: u64 = <Abi as trames_execution::GuestAbi>::ADDRESS_LIMIT.next_power_of_two();
    fn new(pc: u64, sp: u64) -> Self {
        Self(Abi::initial_state(pc, sp))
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
    fn set_vulkan_calls(&mut self, _: bool) {}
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
        registry.use_hardware();
        memory.prepare_hardware()?;
        memory.get_or_init_execution_state(|| {
            Ok::<_, MemoryError>(Arc::new(Space(core::array::from_fn(|_| Slot::default()))))
        })?;
        Ok(())
    }
    fn prepare_hardware_view(view: &mut View) {
        view.enable_hardware()
    }
    fn run(&mut self, engine: &mut Timer, memory: &mut Memory, budget: u64) -> SliceOutcome {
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
    fn run_parallel(&mut self, engine: &mut Timer, view: &mut View, _: u64) -> SliceOutcome {
        engine.arm();
        let result = view.try_with_mapping_read(|view| self.enter(view));
        if !engine.assigned {
            Self::finish_execution(engine);
        }
        match result {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => self.failed(error),
            Err(wait) => self.failed(MemoryError::Pending(trames_memory::PageFault {
                address: self.0.program_counter(),
                wait,
            })),
        }
    }
}
