// SPDX-License-Identifier: GPL-3.0-or-later
//! Original Runtime memory admission/publication, with a worker-local amd64 CPU.
use super::{
    machine::{Event, Machine},
    space::SharedSpace,
};
use crate::{
    deadline::{Deadline, Interrupt, Timer},
    storage::{Vm, PAGE},
    Error, Result,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use trames_engine::{CpuFault, SliceOutcome};
use trames_execution::{GuestAbi, X86_64Abi, X86_64Exception, X86_64UserState};
use trames_kernel::signal::x86_64::{classify_exception, Exception};
use trames_memory::{Access, CpuMemory, HardwareAdmission, HardwareWait, MemoryError, TaskMemory};
use trames_x86_64::checkpoint::{self, Location};
type Fault = CpuFault<X86_64Abi>;
type Outcome = SliceOutcome<X86_64Abi>;
pub(crate) struct Executor {
    machine: Machine,
    vm: Arc<Vm>,
    timer: Timer,
    interrupt: Arc<Interrupt>,
    assignment: bool,
    budget: Option<(Instant, Deadline)>,
    deadline: Option<Instant>,
    current_space: Option<Arc<SharedSpace>>,
    synced_pml4_version: u64,
    tlb_lease: Option<trames_memory::TlbLease<Interrupt>>,
    acked_tlb_gen: u64,
    #[cfg(test)]
    shadow_faults: usize,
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
            current_space: None,
            synced_pml4_version: 0,
            tlb_lease: None,
            acked_tlb_gen: 0,
            #[cfg(test)]
            shadow_faults: 0,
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
        self.current_space
            .as_ref()
            .map_or(0, |s| s.tables.mapped_pages() * PAGE)
    }
    pub fn slot_count(&self) -> usize {
        self.vm.slot_count()
    }
    fn host(error: impl std::fmt::Display) -> Fault {
        Fault::Host(error.to_string())
    }
    fn memory(pc: u64, error: MemoryError) -> Fault {
        match error {
            MemoryError::BackingIo(95) | MemoryError::InvalidRange => {
                Self::host(format!("amd64 memory admission: {error}"))
            }
            _ => Fault::Memory { pc, error },
        }
    }
    fn space(&self) -> &Arc<SharedSpace> {
        self.current_space.as_ref().expect("prepared hardware mm")
    }
    fn synchronize(&mut self, memory: &TaskMemory) -> std::result::Result<(), Fault> {
        self.machine.check_root().map_err(Self::host)?;
        let space = memory
            .mm()
            .execution_state::<SharedSpace>()
            .ok_or_else(|| Self::host("missing prepared KVM SharedSpace"))?;
        space.ensure_prepared(memory.mm()).map_err(Self::host)?;
        let slot = self.machine.id as usize;
        if self
            .current_space
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, &space))
        {
            self.machine.detach_shared().map_err(Self::host)?;
            self.tlb_lease.take();
            self.current_space.take();
            self.synced_pml4_version = 0;
            self.tlb_lease = Some(space.register(memory.mm(), slot, &self.interrupt));
            self.current_space = Some(space.clone());
            self.machine
                .sync_shared_root(&space.tables, &mut self.synced_pml4_version)
                .map_err(Self::host)?;
            // A generation published during the barrier needs another flush.
            let generation = space.tables.tlb_generation();
            self.machine.invalidate_shared().map_err(Self::host)?;
            self.acked_tlb_gen = generation;
            self.tlb_lease.as_ref().unwrap().acknowledge(generation);
        } else {
            if self
                .machine
                .sync_shared_root(&space.tables, &mut self.synced_pml4_version)
                .map_err(Self::host)?
            {
                self.machine.invalidate_shared().map_err(Self::host)?;
            }
            self.service_shared().map_err(Self::host)?;
        }
        Ok(())
    }
    fn service_shared(&mut self) -> Result<()> {
        let requested = self.interrupt.requests.take_tlb();
        let Some(space) = self.current_space.as_ref() else {
            return Ok(());
        };
        space.check()?;
        let generation = space.tables.tlb_generation();
        if requested || generation != self.acked_tlb_gen {
            self.machine.invalidate_shared()?;
            self.acked_tlb_gen = generation;
            self.tlb_lease.as_ref().unwrap().acknowledge(generation);
        }
        Ok(())
    }
    fn finish_mapping(&mut self, before: u64) -> std::result::Result<(), Fault> {
        let space = self.space().clone();
        self.machine
            .sync_shared_root(&space.tables, &mut self.synced_pml4_version)
            .map_err(Self::host)?;
        let generation = space.tables.tlb_generation();
        if generation != before {
            let peers = space
                .request_peers(Some(self.machine.id as usize), generation)
                .map_err(Self::host)?;
            space
                .wait_peers(&peers, || self.service_shared())
                .map_err(Self::host)?;
            // All registered peers acknowledged or stopped behind their latched
            // TLB request. Native reentry must flush before using this root.
            unsafe {
                space.tables.reclaim_up_to(generation);
            }
        }
        self.service_shared().map_err(Self::host)
    }
    fn map_page(
        &mut self,
        memory: &mut TaskMemory,
        address: u64,
        access: Access,
        state: &X86_64UserState,
    ) -> std::result::Result<(), Fault> {
        let space = self.space().clone();
        let task = memory.fault();
        let mut retried = false;
        let before = loop {
            let mut before = 0;
            let result = task.mm().with_hosted_root(|memory| {
                before = space.tables.tlb_generation();
                self.install_page(memory, &task, address, access, state.regs.rip)
            });
            if let Err(Fault::Memory { error, .. }) = &result {
                if !retried {
                    // SAFETY: this stopped vCPU is registered on this mm.
                    // Every user services the shared TLB before native entry.
                    let retry = unsafe {
                        self.tlb_lease.as_ref().unwrap().retry_private_write(
                            &task,
                            error,
                            |bytes| self.vm.page(Some(bytes)),
                        )
                    }
                    .map_err(|error| Self::memory(state.regs.rip, error))?;
                    if retry {
                        retried = true;
                        continue;
                    }
                }
            }
            result?;
            break before;
        };
        // Never hold the reader while waiting for another CPU's acknowledgement.
        self.finish_mapping(before)
    }
    fn install_page(
        &mut self,
        memory: &trames_memory::RootRead<'_>,
        task: &trames_memory::HardwareFault<'_>,
        address: u64,
        access: Access,
        pc: u64,
    ) -> std::result::Result<(), Fault> {
        #[cfg(test)]
        {
            self.shadow_faults += 1;
        }
        let va = address & !4095;
        let space = self.space().clone();
        if self
            .machine
            .sync_shared_root(&space.tables, &mut self.synced_pml4_version)
            .map_err(Self::host)?
        {
            self.machine.invalidate_shared().map_err(Self::host)?;
            return Ok(());
        }
        let mut chunk = space.tables.lock(va);
        if chunk.satisfies(va, access) {
            return Ok(());
        }
        let vm = &self.vm;
        // Range admission precedes single-page materialization: otherwise check
        // would populate a 4KiB backing and permanently defeat 2MiB eligibility.
        if memory.mm().hardware_ranges_enabled() && !matches!(access, Access::Execute) {
            if let Some(range) = unsafe { memory.export_hardware_range(va, || vm.range()) }
                .map_err(|error| Self::memory(pc, error))?
            {
                chunk
                    .map_2m(
                        va & !(trames_memory::HARDWARE_MAPPING_CHUNK_SIZE - 1),
                        range,
                        || vm.control_page(),
                    )
                    .map_err(Self::host)?;
                memory.mm().mark_private_writes();
                return Ok(());
            }
        }
        let HardwareAdmission { owner, info, write } = unsafe {
            memory.resolve_hosted(
                task,
                address,
                access,
                |bytes| vm.page(bytes),
                |mapping| vm.import(mapping),
            )
        }
        .map_err(|error| Self::memory(pc, error))?;
        if !info.permissions.read {
            return Err(Self::host("amd64 mapping requires read permission"));
        }
        if info.permissions.execute {
            vm.publish_code(owner.physical_address(), owner.pointer())
                .map_err(Self::host)?;
        }
        chunk
            .map_4k(va, HardwareAdmission { owner, info, write }, || {
                vm.control_page()
            })
            .map_err(Self::host)?;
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
        // code. Retain the original TaskMemory/bindings until this boundary completes.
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
        memory: &mut TaskMemory,
        quantum: Duration,
    ) -> Outcome {
        self.run_with_media(state, memory, quantum, Default::default())
    }
    pub fn run_with_media(
        &mut self,
        state: &mut X86_64UserState,
        memory: &mut TaskMemory,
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
            let interrupt = self.interrupt.clone();
            loop {
                // Clear before admission, never after a request could have
                // observed RUNNING and delivered its signal.
                self.immediate(0);
                self.service_shared().map_err(Self::host)?;
                let cancelled = interrupt.take_request() || Instant::now() >= end;
                let event = if cancelled {
                    Ok(Event::Interrupted)
                } else if let Some(running) = interrupt.requests.enter() {
                    let event = self.machine.event();
                    drop(running);
                    self.space().notify();
                    event
                } else {
                    continue;
                };
                self.immediate(0);
                if matches!(event, Ok(Event::Interrupted))
                    && !cancelled
                    && Instant::now() < end
                    && interrupt.requests.peek() == trames_execution::run_request::TLB
                {
                    self.service_shared().map_err(Self::host)?;
                    continue;
                }
                // Publish all stores even on a subsequent CPU/transport error.
                self.space().publish(memory.mm()).map_err(Self::host)?;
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
                if let Some(call) =
                    trames_engine::x86_64_media_trap(state, logical_fault, media, |at| {
                        memory.fetch_u32(at)
                    })?
                {
                    if self.assignment {
                        self.budget = guard.take().map(|guard| (end, guard));
                    }
                    return Ok(call);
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
        // No TaskMemory is retained here. Detach the private root before the mm's
        // final strong owner can disappear or this stopped fd can be reused.
        let _ = self.machine.detach_shared();
        self.tlb_lease.take();
        self.current_space.take();
        self.interrupt.retire();
    }
}

#[cfg(feature = "guest-amd64")]
pub(crate) mod probe;
#[cfg(test)]
mod tests;
