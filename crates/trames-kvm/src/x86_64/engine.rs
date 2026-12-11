// SPDX-License-Identifier: GPL-3.0-or-later
//! Original Runtime memory admission/publication, with a worker-local amd64 CPU.
use super::machine::{AddressSpace as Root, Event, Machine};
use crate::{
    deadline::{Deadline, Interrupt, Timer},
    storage::{Vm, PAGE},
    writes::Writes,
    Error, Result,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};
use trames_engine::{CpuFault, SliceOutcome};
use trames_execution::{GuestAbi, X86_64Abi, X86_64Exception, X86_64UserState};
use trames_kernel::signal::x86_64::{classify_exception, Exception};
use trames_memory::{
    parallel::View, Access, CpuMemory, HardwarePageInfo, HardwareStorage, HardwareWait, MemoryError,
};
use trames_x86_64::checkpoint::{self, Location};
type Fault = CpuFault<X86_64Abi>;
type Outcome = SliceOutcome<X86_64Abi>;
struct Page {
    owner: Weak<dyn HardwareStorage>,
    info: HardwarePageInfo,
}
// Match the existing ARM worker cache bounds; these retain weak RAM references.
const CACHED_SPACES: usize = 32;
const CACHED_PAGES: usize = 131072;
struct AddressSpace {
    root: Root,
    pages: BTreeMap<u64, Page>,
    writes: Writes,
    version: Option<(u64, u64)>,
    used: u64,
}
pub(crate) struct Executor {
    machine: Machine,
    vm: Arc<Vm>,
    timer: Timer,
    interrupt: Arc<Interrupt>,
    assignment: bool,
    budget: Option<(Instant, Deadline)>,
    deadline: Option<Instant>,
    pages: BTreeMap<u64, Page>,
    writes: Writes,
    memory_id: u64,
    spaces: BTreeMap<u64, AddressSpace>,
    clock: u64,
    #[cfg(test)]
    shadow_faults: usize,
    version: Option<(u64, u64)>,
    wait: Option<Arc<HardwareWait>>,
}
impl Executor {
    pub fn new() -> Result<Self> {
        let vm = Vm::shared()?;
        let machine = Machine::new(vm.clone())?;
        let timer = Timer::new()?;
        let interrupt = Interrupt::new()?;
        Ok(Self {
            machine,
            vm,
            timer,
            interrupt,
            assignment: false,
            budget: None,
            deadline: None,
            pages: BTreeMap::new(),
            writes: Writes::default(),
            memory_id: 0,
            spaces: BTreeMap::new(),
            clock: 0,
            #[cfg(test)]
            shadow_faults: 0,
            version: None,
            wait: None,
        })
    }
    pub fn begin_assignment(&mut self) -> Result<()> {
        if self.assignment {
            return Err(Error("nested amd64 worker assignment".into()));
        }
        self.assignment = true;
        Ok(())
    }
    pub fn finish_assignment(&mut self) {
        drop(self.budget.take());
        self.assignment = false;
        self.deadline = None;
    }
    pub fn interrupt(&self) -> Arc<dyn trames_execution::ExecutionInterrupt> {
        self.interrupt.clone()
    }
    pub fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }
    pub fn take_wait(&mut self) -> Option<Arc<HardwareWait>> {
        self.wait.take()
    }
    pub fn mapped_bytes(&self) -> usize {
        self.pages
            .values()
            .chain(self.spaces.values().flat_map(|space| space.pages.values()))
            .filter(|p| p.owner.strong_count() != 0)
            .count()
            * PAGE
    }
    pub fn slot_count(&self) -> usize {
        self.vm.slot_count()
    }
    fn host(error: impl std::fmt::Display) -> Fault {
        Fault::Host(error.to_string())
    }
    fn memory(state: &X86_64UserState, error: MemoryError) -> Fault {
        match error {
            MemoryError::BackingIo(95) | MemoryError::InvalidRange => {
                Self::host(format!("amd64 memory admission: {error}"))
            }
            _ => Fault::Memory {
                pc: state.regs.rip,
                error,
            },
        }
    }
    fn synchronize(&mut self, memory: &View) -> std::result::Result<(), Fault> {
        let id = memory.instruction_identity().0;
        let version = memory.hardware_view_version();
        if self.memory_id != id {
            if self.memory_id != 0 {
                let next = match self.spaces.remove(&id) {
                    Some(space) => space,
                    None => AddressSpace {
                        root: self.machine.new_address_space().map_err(Self::host)?,
                        pages: BTreeMap::new(),
                        writes: Writes::default(),
                        version: None,
                        used: 0,
                    },
                };
                let root = self
                    .machine
                    .switch_address_space(next.root)
                    .map_err(Self::host)?;
                self.clock = self.clock.wrapping_add(1);
                let old = AddressSpace {
                    root,
                    pages: std::mem::replace(&mut self.pages, next.pages),
                    writes: std::mem::replace(&mut self.writes, next.writes),
                    version: std::mem::replace(&mut self.version, next.version),
                    used: self.clock,
                };
                self.spaces.insert(self.memory_id, old);
            }
            self.memory_id = id;
            // Reconcile the original mapping journal below before reentry.
            // Unchanged cached roots keep their canonical bindings and version.
            while self.spaces.len() + 1 > CACHED_SPACES
                || self.pages.len()
                    + self
                        .spaces
                        .values()
                        .map(|space| space.pages.len())
                        .sum::<usize>()
                    > CACHED_PAGES
            {
                let Some((&oldest, _)) = self.spaces.iter().min_by_key(|(_, space)| space.used)
                else {
                    break;
                };
                let old = self.spaces.remove(&oldest).unwrap();
                self.machine.retire_address_space(old.root);
            }
        }
        if self.version.map(|v| v.0) != Some(version.0) {
            let addresses: Vec<_> = if let Some(ranges) = self
                .version
                .and_then(|v| memory.hardware_mapping_ranges(v.0))
            {
                let mut selected = std::collections::BTreeSet::new();
                for range in ranges {
                    selected.extend(self.pages.range(range.start..range.end).map(|(&va, _)| va));
                }
                selected.into_iter().collect()
            } else {
                self.pages.keys().copied().collect()
            };
            for va in addresses {
                let page = &self.pages[&va];
                if let Some((owner, info)) = page
                    .owner
                    .upgrade()
                    .filter(|owner| owner.is_live())
                    .zip(memory.hardware_page_info(va).ok())
                {
                    if info == page.info {
                        continue;
                    }
                    // Mapping-only changes can keep the original canonical
                    // physical page. Reuse requires Memory's exact nonzero
                    // storage identity and backing version, not just a VMA or
                    // GPA. This never faults in/charges an unaccessed page.
                    if info.storage_id != 0
                        && info.storage_id == page.info.storage_id
                        && info.backing_version == page.info.backing_version
                        && info.permissions.read
                    {
                        let write = info
                            .writable
                            .then(|| memory.hardware_write_frame(va))
                            .transpose()
                            .map_err(Self::host)?;
                        if info.permissions.execute {
                            self.vm
                                .publish_code(owner.physical_address(), owner.pointer())
                                .map_err(Self::host)?;
                        }
                        self.machine
                            .map(
                                va,
                                Some((
                                    owner.physical_address(),
                                    info.writable,
                                    info.permissions.execute,
                                )),
                            )
                            .map_err(Self::host)?;
                        self.writes.replace(va, write);
                        self.pages.get_mut(&va).unwrap().info = info;
                        continue;
                    }
                }
                self.machine.map(va, None).map_err(Self::host)?;
                self.pages.remove(&va);
                self.writes.replace(va, None);
            }
        }
        if self.version != Some(version) {
            // Joined publication epochs changed. Re-acquire only the original
            // Runtime write tokens; they retain metadata, not old guest RAM.
            let mut writes = Writes::default();
            for (&va, page) in &self.pages {
                if page.info.writable {
                    writes.replace(
                        va,
                        Some(memory.hardware_write_frame(va).map_err(Self::host)?),
                    );
                }
            }
            self.writes = writes;
            self.writes.publish(memory).map_err(Self::host)?;
        }
        self.version = Some(version);
        Ok(())
    }
    fn map_page(
        &mut self,
        memory: &View,
        address: u64,
        access: Access,
        state: &X86_64UserState,
    ) -> std::result::Result<(), Fault> {
        #[cfg(test)]
        {
            self.shadow_faults += 1;
        }
        let va = address & !4095;
        memory
            .check(address, 1, access)
            .map_err(|error| Self::memory(state, error))?;
        let vm = &self.vm;
        // SAFETY: caller owns the original hardware View. Canonical backing,
        // COW, providers and all host leases remain Runtime/storage-owned.
        let (owner, info) = unsafe {
            memory.export_hardware_page_with_mapping(
                va,
                access,
                |bytes| vm.page(bytes),
                |mapping| vm.import(mapping),
            )
        }
        .map_err(|error| Self::memory(state, error))?;
        if !info.permissions.read {
            return Err(Self::host(
                "amd64 cannot map a Runtime page without read permission",
            ));
        }
        let permitted = match access {
            Access::Read => true,
            Access::Write => info.writable,
            Access::Execute => info.permissions.execute,
        };
        if permitted
            && self.pages.get(&va).is_some_and(|page| {
                page.info == info
                    && page.owner.upgrade().is_some_and(|previous| {
                        previous.physical_address() == owner.physical_address()
                    })
            })
        {
            return Err(Self::host(
                "amd64 fault on an already current hardware mapping",
            ));
        }
        if info.permissions.execute {
            vm.publish_code(owner.physical_address(), owner.pointer())
                .map_err(Self::host)?;
        }
        let write = info
            .writable
            .then(|| memory.hardware_write_frame(va))
            .transpose()
            .map_err(|error| Self::memory(state, error))?;
        self.machine
            .map(
                va,
                Some((
                    owner.physical_address(),
                    info.writable,
                    info.permissions.execute,
                )),
            )
            .map_err(Self::host)?;
        self.writes.replace(va, write);
        self.pages.insert(
            va,
            Page {
                owner: Arc::downgrade(&owner),
                info,
            },
        );
        Ok(())
    }
    fn immediate(&mut self, value: u8) {
        unsafe {
            (&raw mut (*self.machine.run).immediate_exit).write_volatile(value);
        }
    }
    fn finish_save(&mut self) -> Result<u8> {
        // A visible pending hard exception enters the monitor before resuming
        // the current user instruction. A partial save is trusted straight-line
        // code. Retain the original View/bindings until this boundary completes.
        let begin = Instant::now();
        let _guard = unsafe {
            self.timer.arm(
                &raw mut (*self.machine.run).immediate_exit,
                Duration::from_millis(50),
            )
        }?;
        for _ in 0..64 {
            match self.machine.event()? {
                Event::Doorbell(value) => return Ok(value),
                Event::Interrupted if begin.elapsed() < Duration::from_millis(50) => {
                    self.immediate(0)
                }
                _ => break,
            }
        }
        Err(Error(
            "amd64 event/save did not reach its bounded user checkpoint".into(),
        ))
    }
    fn checkpoint(&mut self, state: &mut X86_64UserState) -> Result<Option<u8>> {
        let events = self.machine.events()?;
        if Machine::unsupported_events(&events) {
            return Err(Error(
                "unsupported pending amd64 IRQ/NMI/SMI or interrupt shadow".into(),
            ));
        }
        let pending = events.exception.injected != 0 || events.exception.pending != 0;
        let mut location = self
            .machine
            .location()?
            .ok_or_else(|| Error("interrupted outside user/monitor profile".into()))?;
        let event = if pending || location == Location::Saving {
            let event = self.finish_save()?;
            location = if event == 1 {
                Location::Restoring
            } else {
                Location::Exception
            };
            Some(event)
        } else if location == Location::Exception {
            Some(2)
        } else {
            None
        };
        *state = self.machine.capture(location)?;
        Ok(event)
    }
    #[cfg(any(test, feature = "guest-amd64"))]
    pub fn run(
        &mut self,
        state: &mut X86_64UserState,
        memory: &mut View,
        quantum: Duration,
    ) -> Outcome {
        self.run_with_media(state, memory, quantum, Default::default())
    }
    pub fn run_with_media(
        &mut self,
        state: &mut X86_64UserState,
        memory: &mut View,
        quantum: Duration,
        media: trames_x86_64::native::MediaCalls,
    ) -> Outcome {
        self.wait = None;
        let logical_fault = (
            state.trap,
            state.error_code,
            state.fault_address,
            state.orig_rax,
        );
        let result = (|| -> std::result::Result<Outcome, Fault> {
            let retained = self.budget.take();
            let now = Instant::now();
            if quantum.is_zero()
                || retained.as_ref().is_some_and(|(end, _)| now >= *end)
                || self.deadline.is_some_and(|end| now >= end)
                || self.interrupt.take_request()
            {
                return Ok(Outcome::Yield { instructions: 0 });
            }
            // A guest may install a noncanonical RIP/RSP through ptrace or
            // signal delivery. Model the user return exception before entering
            // the trusted monitor; its kernel-mode IRET must never see those
            // values. Other invalid/incomplete transport state remains a host error.
            if state.regs.rip >= trames_execution::X86_64Abi::ADDRESS_LIMIT
                || state.regs.rsp >= trames_execution::X86_64Abi::ADDRESS_LIMIT
            {
                let mut checked = state.clone();
                checked.regs.rip = 0;
                checked.regs.rsp = 0;
                if checkpoint::restorable(&checked) {
                    let bad_ip = state.regs.rip >= trames_execution::X86_64Abi::ADDRESS_LIMIT;
                    state.trap = if bad_ip { 13 } else { 12 };
                    state.error_code = 0;
                    state.fault_address = 0;
                    state.orig_rax = u64::MAX;
                    return Err(Fault::Exception(X86_64Exception {
                        pc: state.regs.rip,
                        vector: state.trap as u32,
                        error_code: 0,
                        address: Some(0),
                        signal: if bad_ip { 11 } else { 7 },
                        code: if bad_ip { 128 } else { 2 },
                    }));
                }
            }
            self.machine.restore(state).map_err(Self::host)?;
            self.synchronize(memory)?;
            // Match ARM: fresh user time starts after cold transport setup.
            // A retained short-syscall budget still includes all host work;
            // explicit wall deadlines can never be renewed by preparation.
            let begin = Instant::now();
            let requested_end = self
                .deadline
                .map_or(begin + quantum, |end| end.min(begin + quantum));
            let (end, mut guard) = match retained {
                Some((end, guard)) if end <= requested_end => (end, Some(guard)),
                Some((_, guard)) => {
                    drop(guard);
                    (requested_end, None)
                }
                None => (requested_end, None),
            };
            if begin >= end {
                return Ok(Outcome::Yield { instructions: 0 });
            }
            if guard.is_none() {
                guard = Some(
                    unsafe {
                        self.timer.arm(
                            &raw mut (*self.machine.run).immediate_exit,
                            end.saturating_duration_since(Instant::now())
                                .max(Duration::from_nanos(1)),
                        )
                    }
                    .map_err(Self::host)?,
                );
            }
            let mut lease_retry = None;
            loop {
                if self.interrupt.take_request() {
                    self.immediate(1);
                }
                let event = self.machine.event();
                // Publish all stores even on a subsequent CPU/transport error.
                self.writes.publish(memory).map_err(Self::host)?;
                let event = event.map_err(Self::host)?;
                let mailbox = match event {
                    Event::Doorbell(value) => {
                        *state = self
                            .machine
                            .capture(if value == 1 {
                                Location::Restoring
                            } else {
                                Location::Exception
                            })
                            .map_err(Self::host)?;
                        Some(value)
                    }
                    Event::Interrupted | Event::Lease => {
                        drop(guard.take());
                        let mailbox = self.checkpoint(state).map_err(Self::host)?;
                        if mailbox.is_none() {
                            // The stopped entry fulfilled kicks received through
                            // checkpointing; coalesce their signal and flag.
                            let requested = self.interrupt.take_request();
                            if event == Event::Lease && !requested {
                                let (wait, generation) = self.vm.wait_for_lease();
                                if let Some(wait) = wait {
                                    self.wait = Some(wait);
                                } else if lease_retry != Some(generation) && Instant::now() < end {
                                    lease_retry = Some(generation);
                                    self.machine.restore(state).map_err(Self::host)?;
                                    guard = Some(
                                        unsafe {
                                            self.timer.arm(
                                                &raw mut (*self.machine.run).immediate_exit,
                                                end.saturating_duration_since(Instant::now())
                                                    .max(Duration::from_nanos(1)),
                                            )
                                        }
                                        .map_err(Self::host)?,
                                    );
                                    continue;
                                } else if lease_retry == Some(generation) {
                                    return Err(Self::host(
                                        "amd64 EFAULT without an active byte lease",
                                    ));
                                }
                            }
                            return Ok(Outcome::Yield { instructions: 0 });
                        }
                        mailbox
                    }
                };
                if mailbox == Some(1) {
                    if self.assignment {
                        self.budget = guard.take().map(|guard| (end, guard));
                    }
                    return Ok(Outcome::Syscall { instructions: 0 });
                }
                // Only an enabled media selector and the exact UD2/TR slot
                // become a native call. Resource/stub authorization is still
                // owned by Runtime before effects; ordinary UD2 remains #UD.
                if state.trap == 6
                    && media.accepts(&state.regs)
                    && trames_x86_64::native::matches_bytes(
                        state.regs.rip,
                        &trames_x86_64::native::INSTRUCTION.to_le_bytes(),
                        |at| memory.fetch_u32(at),
                    )
                {
                    (
                        state.trap,
                        state.error_code,
                        state.fault_address,
                        state.orig_rax,
                    ) = logical_fault;
                    if self.assignment {
                        self.budget = guard.take().map(|guard| (end, guard));
                    }
                    return Ok(Outcome::NativeCall {
                        instructions: 0,
                        pc: state.regs.rip,
                        module: state.regs.r10,
                        function: state.regs.r11,
                    });
                }
                match classify_exception(state, self.machine.debug_status()) {
                    Some(Exception::PageFault { address, access }) => {
                        // Only shadow mapping misses are repaired here. Original
                        // Memory admission decides COW/waits and permanent faults.
                        self.map_page(memory, address, access, state)?;
                        // A repaired shadow #PF is internal to entry: retain
                        // the task's accepted syscall and Linux last trap.
                        (
                            state.trap,
                            state.error_code,
                            state.fault_address,
                            state.orig_rax,
                        ) = logical_fault;
                    }
                    Some(Exception::Signal(fault)) => {
                        return Err(Fault::Exception(X86_64Exception {
                            pc: state.regs.rip,
                            vector: state.trap as u32,
                            error_code: state.error_code,
                            address: Some(fault.address),
                            signal: fault.signal,
                            code: fault.code,
                        }))
                    }
                    None => {
                        return Err(Self::host(format!(
                            "unsupported amd64 user exception {} error {:#x}",
                            state.trap, state.error_code
                        )))
                    }
                }
                if Instant::now() >= end {
                    return Ok(Outcome::Yield { instructions: 0 });
                }
                self.machine.restore(state).map_err(Self::host)?;
                self.synchronize(memory)?;
                if guard.is_none() {
                    guard = Some(
                        unsafe {
                            self.timer.arm(
                                &raw mut (*self.machine.run).immediate_exit,
                                end.saturating_duration_since(Instant::now())
                                    .max(Duration::from_nanos(1)),
                            )
                        }
                        .map_err(Self::host)?,
                    );
                }
            }
        })();
        match result {
            Ok(outcome) => outcome,
            Err(error) => {
                drop(self.budget.take());
                Outcome::Fault(error)
            }
        }
    }
}
impl Drop for Executor {
    fn drop(&mut self) {
        self.finish_assignment();
        self.interrupt.retire();
    }
}

#[cfg(feature = "guest-amd64")]
pub(crate) mod probe;
#[cfg(test)]
mod tests;
