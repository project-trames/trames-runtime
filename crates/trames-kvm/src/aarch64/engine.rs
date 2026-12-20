// SPDX-License-Identifier: GPL-3.0-or-later
//! Worker-local vCPU and sparse stage-1 tables, with canonical runtime RAM.
use super::machine::{core_register, set, system_register};
use super::space::SharedSpace;
use crate::{
    deadline::{Deadline, Timer},
    mailbox::Mailbox,
    storage::{Allocation, ControlPage, NativeCpu, Vm, PAGE},
    Aarch64State, Error, Result,
};
use kvm_bindings::*;
use kvm_ioctls::VcpuFd;
use std::{
    collections::BTreeMap,
    marker::PhantomData,
    os::fd::AsRawFd,
    ptr,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use trames_aarch64::shared_tables::{Map, TablePage};
use trames_execution::{ExecutionExit, ExitReason, InstructionCount};
use trames_memory::{
    parallel::{HardwareAdmission, View},
    Access, CpuMemory, HardwareStorage, HardwareWait, MemoryError,
};

const BLOCK: u64 = trames_memory::HARDWARE_MAPPING_CHUNK_SIZE;
const VECTOR: u64 = 0xffff_ffff_ffff_8000;
const MAILBOX: u64 = 0xffff_ffff_ffff_a000;
const DOORBELL: u64 = 0xffff_ffff_ffff_d000;
const DOORBELL_GPA: u64 = 0x1000_0000;
const FUNCTION: u64 = 0x8600_5452;
const PXN: u64 = 1 << 53;
const UXN: u64 = 1 << 54;
// Both EL0 mappings and each executor's private EL1 controls are non-global.
// Cached address spaces must never observe another root's translations.
const NORMAL: u64 = (1 << 10) | (3 << 8) | (1 << 11);
unsafe extern "C" {
    static trames_engine_vectors_start: u8;
    static trames_engine_vectors_end: u8;
    static trames_engine_resume: u8;
    static trames_engine_step_resume: u8;
    static trames_engine_saving: u8;
    static trames_engine_hvc_return: u8;
    static trames_engine_mmio_return: u8;
    static trames_engine_flush_begin: u8;
    static trames_engine_flush_hvc_return: u8;
    static trames_engine_flush_mmio_return: u8;
}
// Architecture-owned VM profile; generic RAM ownership contains no ARM
// register/SMCCC constants. Future guest architectures supply their own setup.
pub(crate) fn configure_vm(
    fd: &kvm_ioctls::VmFd,
    requested: crate::Transport,
) -> Result<(bool, u64)> {
    if requested == crate::Transport::Out {
        return Err(Error("OUT transport requires amd64".into()));
    }
    super::clock::configure(fd)?;
    let attr = kvm_device_attr {
        group: KVM_ARM_VM_SMCCC_CTRL,
        attr: KVM_ARM_VM_SMCCC_FILTER as u64,
        ..Default::default()
    };
    let available = fd.has_device_attr(&attr).is_ok();
    if requested == crate::Transport::Smccc && !available {
        return Err(Error("requested SMCCC transport is unavailable".into()));
    }
    let smccc = available && requested != crate::Transport::Mmio;
    if smccc {
        let filter = kvm_smccc_filter {
            base: FUNCTION as u32,
            nr_functions: 1,
            action: kvm_smccc_filter_action_KVM_SMCCC_FILTER_FWD_TO_USER as u8,
            pad: [0; 15],
        };
        fd.set_device_attr(&kvm_device_attr {
            addr: &raw const filter as u64,
            ..attr
        })
        .map_err(|e| Error::context("SMCCC filter", e))?;
    }
    Ok((smccc, 1 << 40))
}
fn offset(symbol: *const u8) -> u64 {
    symbol as u64 - &raw const trames_engine_vectors_start as u64
}
fn read<T>(a: &Allocation, offset: usize) -> T {
    assert!(offset + size_of::<T>() <= trames_memory::HardwareRange::len(a));
    // SAFETY: private control storage and stopped creator-thread vCPU. Callers
    // only use plain initialized integer/mailbox values, with no escaping ref.
    unsafe { a.pointer().add(offset).cast::<T>().read() }
}
fn write<T>(a: &Allocation, offset: usize, value: T) {
    assert!(offset + size_of::<T>() <= trames_memory::HardwareRange::len(a));
    unsafe {
        a.pointer().add(offset).cast::<T>().write(value);
    }
}
fn get(cpu: &VcpuFd, id: u64) -> Result<u64> {
    let mut bytes = [0; 8];
    cpu.get_one_reg(id, &mut bytes)
        .map_err(|e| Error::context("read stopped KVM state", e))?;
    Ok(u64::from_ne_bytes(bytes))
}
/// Immutable private upper controls, retained with the actual native FD.
/// They have no Arc<Vm>; the VM pool therefore cannot own itself cyclically.
pub(crate) struct PrivateControls {
    upper: UpperTables,
    mailbox: Arc<Allocation>,
    _vectors: Arc<Allocation>,
    empty: ControlPage,
}
struct UpperTables {
    root: Arc<Allocation>,
    children: BTreeMap<(u8, u64), Arc<Allocation>>,
}
impl UpperTables {
    fn new(vm: &Arc<Vm>) -> Result<Self> {
        Ok(Self {
            root: vm.allocate(PAGE)?,
            children: BTreeMap::new(),
        })
    }
    fn map(&mut self, vm: &Arc<Vm>, va: u64, descriptor: u64) -> Result<()> {
        let mut table = self.root.clone();
        for (level, shift) in [39, 30, 21].into_iter().enumerate() {
            let key = (level as u8, va >> shift);
            let child = if let Some(page) = self.children.get(&key) {
                page.clone()
            } else {
                let page = vm.allocate(PAGE)?;
                write(&table, ((va >> shift) & 511) as usize * 8, page.gpa() | 3);
                self.children.insert(key, page.clone());
                page
            };
            table = child;
        }
        write(&table, ((va >> 12) & 511) as usize * 8, descriptor);
        Ok(())
    }
}
impl PrivateControls {
    fn new(vm: &Arc<Vm>) -> Result<Self> {
        let mut upper = UpperTables::new(vm)?;
        let vectors = vm.allocate(PAGE)?;
        let mailbox = vm.allocate(PAGE)?;
        write(&mailbox, 840, u64::from(vm.smccc));
        let length = offset(&raw const trames_engine_vectors_end) as usize;
        if length > PAGE {
            return Err(Error("EL1 adapter exceeds 4KiB".into()));
        }
        unsafe {
            ptr::copy_nonoverlapping(
                &raw const trames_engine_vectors_start,
                vectors.pointer(),
                length,
            );
        }
        vectors.publish();
        upper.map(vm, VECTOR, vectors.gpa() | NORMAL | (2 << 6) | UXN | 3)?;
        upper.map(vm, MAILBOX, mailbox.gpa() | NORMAL | PXN | UXN | 3)?;
        upper.map(
            vm,
            DOORBELL,
            DOORBELL_GPA | (1 << 10) | (1 << 11) | (1 << 2) | PXN | UXN | 3,
        )?;
        Ok(Self {
            upper,
            mailbox,
            _vectors: vectors,
            empty: vm.control_page()?,
        })
    }
}
#[derive(Clone, Copy)]
pub(crate) enum Event {
    Mailbox,
    Interrupted,
    Lease,
}

pub(crate) struct Executor {
    // Field order closes vCPU before private controls/canonical owners and VM.
    pub(crate) cpu: std::mem::ManuallyDrop<VcpuFd>,
    controls: Option<PrivateControls>,
    current_space: Option<Arc<SharedSpace>>,
    tlb_lease: Option<trames_memory::TlbLease<crate::deadline::Interrupt>>,
    acked_tlb_gen: u64,
    instruction_identity: Option<(u64, u64, u64)>,
    healthy: bool,
    pending_mmio: bool,
    vm: Arc<Vm>,
    id: u64,
    run: *mut kvm_run,
    interrupt: Arc<crate::deadline::Interrupt>,
    timer: Timer,
    assignment: bool,
    budget: Option<(Instant, Deadline)>,
    asid: u16,
    invalidate: u64,
    wait: Option<Arc<HardwareWait>>,
    ready: bool,
    stepping: bool,
    #[cfg(test)]
    mapping_inspections: usize,
    #[cfg(test)]
    write_frame_inspections: usize,
    #[cfg(test)]
    captures: std::cell::Cell<usize>,
    run_calls: u64,
    resume_resets: u64,
    _local: PhantomData<Rc<()>>,
}
impl std::ops::Deref for Executor {
    type Target = PrivateControls;
    fn deref(&self) -> &Self::Target {
        self.controls.as_ref().expect("live private CPU controls")
    }
}
/// Only a lower-EL abort has a fault status code in ISS[5:0]. Other
/// exceptions (including a native call instruction) can leave FAR stale.
fn fault_access(m: &Mailbox) -> std::result::Result<Access, super::EngineError> {
    match ((m.syndrome >> 26) & 63, m.syndrome & 63) {
        (0x20 | 0x24, 0..=3) => Err(MemoryError::AddressRange(m.address).into()),
        (0x24, 0x21) => Err(MemoryError::Alignment(m.address).into()),
        (0x20, 4..=15) => Ok(Access::Execute),
        // Cache maintenance can report WnR for a read-only page.
        (0x24, 4..=15) if m.syndrome & (1 << 6) != 0 && m.syndrome & (1 << 8) == 0 => {
            Ok(Access::Write)
        }
        (0x24, 4..=15) => Ok(Access::Read),
        _ => Err(super::EngineError::Trap {
            syndrome: m.syndrome,
            address: m.address,
        }),
    }
}

impl Executor {
    pub fn new() -> Result<Self> {
        let vm = Vm::shared()?;
        let NativeCpu {
            id,
            mut cpu,
            fresh,
            controls,
        } = vm.acquire_cpu()?;
        let controls = match controls {
            Some(c) => c,
            None => PrivateControls::new(&vm)?,
        };
        if fresh {
            let mut target = kvm_vcpu_init::default();
            vm.fd
                .get_preferred_target(&mut target)
                .map_err(|e| Error::context("vCPU target", e))?;
            cpu.vcpu_init(&target)
                .map_err(|e| Error::context("init worker vCPU", e))?;
        }
        let result = (|| {
            super::features::validate(&cpu)?;
            let asid_bits = match (get(&cpu, system_register(3, 0, 0, 7, 0))? >> 4) & 15 {
                0 => 8,
                2 => 16,
                value => return Err(Error(format!("unsupported KVM ASID width {value}"))),
            };
            // One lifetime ASID per native CPU, not a private per-mm LRU bank.
            let asid = id + 1;
            if asid >= 1u64 << asid_bits {
                return Err(Error("KVM ASID capacity exhausted".into()));
            }
            set(
                &cpu,
                system_register(3, 0, 2, 0, 0),
                controls.empty.physical_address() | (asid << 48),
            )?;
            set(
                &cpu,
                system_register(3, 0, 2, 0, 1),
                controls.upper.root.gpa(),
            )?;
            // 48-bit lower/upper VA, independent 4KiB granules, 40-bit IPA.
            set(
                &cpu,
                system_register(3, 0, 2, 0, 2),
                16 | 1 << 8
                    | 1 << 10
                    | 3 << 12
                    | 16 << 16
                    | 1 << 24
                    | 1 << 26
                    | 3 << 28
                    | 2 << 30
                    | 2 << 32
                    | 1 << 37
                    | u64::from(asid_bits == 16) << 36,
            )?;
            set(&cpu, system_register(3, 0, 10, 2, 0), 0x04ff)?;
            set(&cpu, system_register(3, 0, 12, 0, 0), VECTOR)?;
            set(&cpu, system_register(3, 0, 1, 0, 2), 3 << 20)?;
            set(&cpu, system_register(2, 0, 0, 2, 2), 0)?;
            set(&cpu, system_register(3, 0, 14, 1, 0), 3)?; // EL0 physical/virtual count reads
            set(
                &cpu,
                core_register(std::mem::offset_of!(kvm_regs, sp_el1)),
                MAILBOX,
            )?;
            set(&cpu, system_register(3, 0, 1, 0, 0), super::USER_SCTLR)?;
            let run = cpu.get_kvm_run() as *mut kvm_run;
            Ok((run, asid as u16))
        })();
        let (run, asid) = result?;
        let interrupt = crate::deadline::Interrupt::new()?;
        let timer = Timer::new()?;
        Ok(Self {
            cpu: std::mem::ManuallyDrop::new(cpu),
            controls: Some(controls),
            current_space: None,
            tlb_lease: None,
            acked_tlb_gen: 0,
            instruction_identity: None,
            healthy: true,
            pending_mmio: false,
            vm,
            id,
            run,
            interrupt,
            timer,
            assignment: false,
            budget: None,
            asid,
            invalidate: 3,
            wait: None,
            ready: false,
            stepping: false,
            #[cfg(test)]
            mapping_inspections: 0,
            #[cfg(test)]
            write_frame_inspections: 0,
            #[cfg(test)]
            captures: Default::default(),
            run_calls: 0,
            resume_resets: 0,
            _local: PhantomData,
        })
    }
    pub fn begin_assignment(&mut self) -> Result<()> {
        if self.assignment {
            return Err(Error("nested KVM worker assignment".into()));
        }
        self.assignment = true;
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn budget_end(&self) -> Option<Instant> {
        self.budget.as_ref().map(|(end, _)| *end)
    }
    pub fn discard_budget(&mut self) {
        self.budget = None;
    }
    pub fn finish_assignment(&mut self) {
        // Release the signal target while the vCPU mapping is still live, before
        // host waits, a different task, or a caught unwind can leave this worker.
        drop(self.budget.take());
        self.assignment = false;
    }
    pub fn interrupt(&self) -> Arc<dyn trames_execution::ExecutionInterrupt> {
        self.interrupt.clone()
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
    fn raw_run(&mut self) -> std::io::Result<()> {
        self.run_calls += 1;
        let r = unsafe { libc::ioctl(self.cpu.as_raw_fd(), 0xae80 as libc::c_ulong as _, 0) };
        if r == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    pub(crate) fn event(&mut self) -> Result<Event> {
        if !self.healthy {
            return Err(Error("quarantined ARM KVM CPU".into()));
        }
        self.ready = false;
        match self.raw_run() {
            Err(e) if e.raw_os_error() == Some(libc::EINTR) => return Ok(Event::Interrupted),
            Err(e) if e.raw_os_error() == Some(libc::EFAULT) => return Ok(Event::Lease),
            Err(e) => {
                self.healthy = false;
                return Err(Error::context("worker KVM_RUN", e));
            }
            Ok(()) => {}
        }
        let reason = unsafe { (&raw const (*self.run).exit_reason).read_volatile() };
        if reason == KVM_EXIT_MMIO {
            self.pending_mmio = true;
        }
        let valid = match reason {
            KVM_EXIT_HYPERCALL if self.vm.smccc => unsafe {
                (&raw const (*self.run).__bindgen_anon_1.hypercall.nr).read_volatile() == FUNCTION
            },
            KVM_EXIT_MMIO if !self.vm.smccc => {
                let m = unsafe { (&raw const (*self.run).__bindgen_anon_1.mmio).read_volatile() };
                m.phys_addr == DOORBELL_GPA
                    && m.is_write == 1
                    && m.len == 4
                    && m.data[..4] == [1, 0, 0, 0]
            }
            KVM_EXIT_INTR => return Ok(Event::Interrupted),
            _ => false,
        };
        if !valid {
            self.healthy = false;
            return Err(Error(format!("unexpected worker KVM exit {reason}")));
        }
        let m: Mailbox = read(&self.mailbox, 0);
        if m.complete != 1 || m.event == 3 {
            self.healthy = false;
            return Err(Error(format!(
                "private EL1 fault: event={} ESR={:#x} FAR={:#x}",
                m.event, m.syndrome, m.address
            )));
        }
        // ARM64 SMCCC forwarding already completed HVC; its kernel run path
        // has no userspace hypercall completion callback. MMIO still must be
        // completed before the task can park/migrate. Keep that extra RUN only
        // on the compatibility transport, with immediate_exit preventing EL0.
        if !self.vm.smccc {
            self.pending_mmio = true;
            self.complete_mmio()?;
        }
        self.ready = true;
        Ok(Event::Mailbox)
    }
    fn complete_mmio(&mut self) -> Result<()> {
        if !self.pending_mmio {
            return Ok(());
        }
        unsafe {
            (&raw mut (*self.run).immediate_exit).write_volatile(1);
        }
        let result = self.raw_run();
        unsafe {
            (&raw mut (*self.run).immediate_exit).write_volatile(0);
        }
        match result {
            Err(e) if e.raw_os_error() == Some(libc::EINTR) => {
                self.pending_mmio = false;
                Ok(())
            }
            other => {
                self.healthy = false;
                Err(Error(format!("KVM pending MMIO completion: {other:?}")))
            }
        }
    }
    /// No user/mailbox bank is read. x0/x1 are the only assembly scratch regs;
    /// SP_EL0 is untouched and SP_EL1 is the retained private mailbox throughout
    /// this profile. Restoring exact PC/PSTATE also handles interrupted EL1 save.
    fn flush_native(&mut self) -> Result<()> {
        if !self.healthy || self.pending_mmio {
            return Err(Error(
                "ARM maintenance requires a complete stopped exit".into(),
            ));
        }
        let result = (|| {
            let pc = core_register(std::mem::offset_of!(kvm_regs, regs.pc));
            let ps = core_register(std::mem::offset_of!(kvm_regs, regs.pstate));
            let x0 = core_register(std::mem::offset_of!(kvm_regs, regs.regs));
            let x1 = core_register(std::mem::offset_of!(kvm_regs, regs.regs) + 8);
            let saved = [
                get(&self.cpu, pc)?,
                get(&self.cpu, ps)?,
                get(&self.cpu, x0)?,
                get(&self.cpu, x1)?,
            ];
            if !matches!(saved[1] & 15, 0 | 5) {
                return Err(Error("maintenance outside EL0/EL1h profile".into()));
            }
            // Cold root changes have no assignment timer. Hot TLB requests
            // retain the original arm and budget; never nest/replace its guard.
            let _cold = if self.timer.is_active() {
                None
            } else {
                Some(unsafe {
                    self.timer.arm(
                        &raw mut (*self.run).immediate_exit,
                        Duration::from_millis(50),
                    )
                }?)
            };
            set(
                &self.cpu,
                pc,
                VECTOR + offset(&raw const trames_engine_flush_begin),
            )?;
            set(&self.cpu, ps, 0x3c5)?;
            let mut complete = false;
            for _ in 0..16 {
                unsafe {
                    (&raw mut (*self.run).immediate_exit).write_volatile(0);
                }
                match self.raw_run() {
                    Err(e) if e.raw_os_error() == Some(libc::EINTR) => continue,
                    Err(e) => return Err(Error::context("ARM native TLBI", e)),
                    Ok(()) => {}
                }
                let reason = unsafe { (&raw const (*self.run).exit_reason).read_volatile() };
                if reason == KVM_EXIT_INTR {
                    continue;
                }
                let valid = if self.vm.smccc && reason == KVM_EXIT_HYPERCALL {
                    unsafe {
                        (&raw const (*self.run).__bindgen_anon_1.hypercall.nr).read_volatile()
                            == FUNCTION
                    }
                } else if !self.vm.smccc && reason == KVM_EXIT_MMIO {
                    self.pending_mmio = true;
                    let m =
                        unsafe { (&raw const (*self.run).__bindgen_anon_1.mmio).read_volatile() };
                    m.phys_addr == DOORBELL_GPA
                        && m.is_write == 1
                        && m.len == 4
                        && m.data[..4] == [1, 0, 0, 0]
                } else {
                    false
                };
                if !valid {
                    return Err(Error(format!("unexpected ARM TLBI exit {reason}")));
                }
                // Complete STR while PC still names the private continuation;
                // KVM must never advance the interrupted PC restored below.
                self.complete_mmio()?;
                let expected = VECTOR
                    + offset(if self.vm.smccc {
                        &raw const trames_engine_flush_hvc_return
                    } else {
                        &raw const trames_engine_flush_mmio_return
                    });
                if get(&self.cpu, pc)? != expected || get(&self.cpu, ps)? & 15 != 5 {
                    return Err(Error("unauthenticated ARM TLBI continuation".into()));
                }
                complete = true;
                break;
            }
            if !complete {
                return Err(Error("ARM TLBI did not reach its bounded doorbell".into()));
            }
            set(&self.cpu, x0, saved[2])?;
            set(&self.cpu, x1, saved[3])?;
            set(&self.cpu, pc, saved[0])?;
            set(&self.cpu, ps, saved[1])?;
            unsafe {
                (&raw mut (*self.run).immediate_exit).write_volatile(0);
            }
            Ok(())
        })();
        if result.is_err() {
            self.healthy = false;
        }
        result
    }
    fn start(&mut self, state: &Aarch64State) -> Result<()> {
        // Only a completed notification proves that the saved control bank is
        // still resident. KVM preserves it across host execution, including
        // native providers. Cold/asynchronous checkpoints restore both fields.
        let fp_unchanged = if self.ready {
            let saved: Mailbox = read(&self.mailbox, 0);
            u64::from(saved.state.fpcr == state.fpcr)
                | (u64::from(saved.state.fpsr == state.fpsr) << 1)
        } else {
            0
        };
        let invalidate = std::mem::take(&mut self.invalidate);
        write(
            &self.mailbox,
            0,
            Mailbox {
                state: state.clone(),
                transport: u64::from(self.vm.smccc),
                context: u64::from(self.asid) << 48,
                invalidate,
                fp_unchanged,
                ..Default::default()
            },
        );
        // A completed notification is already at the branch to full restore.
        // Updating its mailbox handles either the same task or a new assignment
        // without register ioctls on normal syscall/fault paths. An asynchronous
        // exit may leave partial restore/EL0 state and needs a cold reset.
        let stepping = state.nzcv & (1 << 21) != 0;
        if !self.ready || stepping || self.stepping {
            if self.stepping != stepping {
                // Debug admission is task-local. Change the vCPU register only
                // at the actual mode transition; ordinary SVCs add no ioctl.
                set(
                    &self.cpu,
                    system_register(2, 0, 0, 2, 2),
                    if stepping { 0x8001 } else { 0 },
                )?;
                self.stepping = stepping;
            }
            self.reset_resume(stepping)?;
        }
        Ok(())
    }
    fn reset_resume(&mut self, stepping: bool) -> Result<()> {
        self.resume_resets += 1;
        set(
            &self.cpu,
            core_register(std::mem::offset_of!(kvm_regs, regs.pc)),
            VECTOR
                + offset(if stepping {
                    &raw const trames_engine_step_resume
                } else {
                    &raw const trames_engine_resume
                }),
        )?;
        set(
            &self.cpu,
            core_register(std::mem::offset_of!(kvm_regs, regs.pstate)),
            0x3c5,
        )
    }

    fn space(&self) -> &Arc<SharedSpace> {
        self.current_space.as_ref().expect("prepared ARM mm")
    }
    fn select_root(&self, root: u64) -> Result<()> {
        set(
            &self.cpu,
            system_register(3, 0, 2, 0, 0),
            root | (u64::from(self.asid) << 48),
        )
    }
    fn synchronize(&mut self, memory: &View) -> std::result::Result<(), super::EngineError> {
        let instructions = memory.instruction_identity();
        if self.instruction_identity != Some(instructions) {
            self.invalidate |= 2; // original native IC IALLUIS before user restore
            self.instruction_identity = Some(instructions);
        }
        let space = memory
            .mm()
            .execution_state::<SharedSpace>()
            .ok_or_else(|| Error("missing prepared ARM KVM SharedSpace".into()))?;
        #[cfg(test)]
        let before = (
            space
                .metrics
                .inspections
                .load(std::sync::atomic::Ordering::Relaxed),
            space
                .metrics
                .write_queries
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        space.ensure_prepared(memory)?;
        #[cfg(test)]
        {
            self.mapping_inspections += space
                .metrics
                .inspections
                .load(std::sync::atomic::Ordering::Relaxed)
                - before.0;
            self.write_frame_inspections += space
                .metrics
                .write_queries
                .load(std::sync::atomic::Ordering::Relaxed)
                - before.1;
        }
        if !Arc::ptr_eq(&space.vm, &self.vm) {
            return Err(Error("ARM mm belongs to another VM".into()).into());
        }
        if self
            .current_space
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, &space))
        {
            self.detach_space()?;
            self.select_root(space.tables.root())?;
            self.tlb_lease = Some(space.tlb.register(self.id as usize, &self.interrupt));
            self.current_space = Some(space.clone());
            let generation = space.tables.generation();
            self.flush_native()?;
            self.acked_tlb_gen = generation;
            self.tlb_lease.as_ref().unwrap().acknowledge(generation);
        }
        self.service_shared()?;
        Ok(())
    }
    fn detach_space(&mut self) -> Result<()> {
        if self.current_space.is_none() {
            return Ok(());
        }
        self.select_root(self.empty.physical_address())?;
        self.flush_native()?;
        self.tlb_lease.take();
        self.current_space.take();
        Ok(())
    }
    fn service_shared(&mut self) -> Result<()> {
        let requested = self.interrupt.requests.take_tlb();
        let Some(space) = self.current_space.clone() else {
            return Ok(());
        };
        space.check()?;
        let generation = space.tables.generation();
        if requested || generation != self.acked_tlb_gen {
            if let Err(error) = self.flush_native() {
                space.poison();
                return Err(error);
            }
            self.acked_tlb_gen = generation;
            self.tlb_lease.as_ref().unwrap().acknowledge(generation);
        }
        Ok(())
    }
    fn finish_mapping(&mut self, generation: u64) -> Result<()> {
        if generation == 0 {
            return self.service_shared();
        }
        let space = self.space().clone();
        let peers = space
            .tlb
            .request_peers(Some(self.id as usize), generation)?;
        space.tlb.wait_peers(&peers, || self.service_shared())?;
        self.service_shared()?;
        unsafe {
            space.tables.reclaim(generation);
        }
        Ok(())
    }
    fn fault(
        &mut self,
        memory: &mut View,
        m: &Mailbox,
    ) -> std::result::Result<(), super::EngineError> {
        self.map_page(memory, m.address, fault_access(m)?)
    }
    fn map_page(
        &mut self,
        memory: &mut View,
        address: u64,
        access: Access,
    ) -> std::result::Result<(), super::EngineError> {
        if access == Access::Execute {
            self.invalidate |= 2;
        }
        // Apply user TBI0 only. Stripping bits55:48 would alias a private
        // TTBR1 fault to a populated last-user-page shard before Memory.check.
        let address = address & 0x00ff_ffff_ffff_ffff;
        if address >= <trames_execution::Aarch64Abi as trames_execution::GuestAbi>::ADDRESS_LIMIT {
            return Err(MemoryError::AddressRange(address).into());
        }
        let va = address & !4095;
        loop {
            let space = self.space().clone();
            let mapped = memory.with_mapping_read(|memory| {
                let mut chunk = space.tables.lock(va);
                if let Some(generation) = chunk.pending() {
                    return Ok(Map::Flush(generation));
                }
                if chunk.satisfies(va, access) {
                    return Ok(Map::Present);
                }
                if access != Access::Execute && memory.hardware_ranges_enabled() {
                    if let Some(range) =
                        unsafe { memory.export_hardware_range(va, || self.vm.range()) }?
                    {
                        let mapped = chunk
                            .map_2m(va & !(BLOCK - 1), range, || self.vm.control_page())
                            .map_err(|e| Error::context("ARM block admission", e))?;
                        chunk.set_version(memory.hardware_mapping_chunk_version(va));
                        memory.mark_hardware_private_writes();
                        return Ok(mapped);
                    }
                }
                let HardwareAdmission {
                    owner,
                    info,
                    write: token,
                } = unsafe {
                    memory.admit_hardware_page(
                        address,
                        access,
                        |bytes| self.vm.page(bytes),
                        |mapping| self.vm.import(mapping),
                    )
                }?;
                if info.permissions.execute {
                    self.vm
                        .publish_code(owner.physical_address(), owner.pointer())?;
                    self.invalidate |= 2;
                }
                space.record_write(va, token);
                let mapped = chunk
                    .map_4k(va, owner, info, || self.vm.control_page())
                    .map_err(|e| Error::context("ARM page admission", e))?;
                chunk.set_version(memory.hardware_mapping_chunk_version(va));
                Ok::<_, super::EngineError>(mapped)
            })?;
            match mapped {
                Map::Flush(generation) => self.finish_mapping(generation)?,
                Map::Installed | Map::Present => return self.service_shared().map_err(Into::into),
            }
        }
    }
    fn capture_el0(&self) -> Result<Aarch64State> {
        #[cfg(test)]
        self.captures.set(self.captures.get() + 1);
        let mut state = Aarch64State::default();
        for (i, r) in state.registers.iter_mut().enumerate() {
            *r = get(&self.cpu, core_register(i * 8))?;
        }
        state.pc = get(
            &self.cpu,
            core_register(std::mem::offset_of!(kvm_regs, regs.pc)),
        )?;
        state.sp = get(
            &self.cpu,
            core_register(std::mem::offset_of!(kvm_regs, regs.sp)),
        )?;
        state.nzcv = (get(
            &self.cpu,
            core_register(std::mem::offset_of!(kvm_regs, regs.pstate)),
        )? as u32)
            & 0xf0000000;
        state.tpidr_el0 = get(&self.cpu, system_register(3, 3, 13, 0, 2))?;
        for (index, vector) in state.vectors.iter_mut().enumerate() {
            let id = KVM_REG_ARM64
                | KVM_REG_SIZE_U128
                | KVM_REG_ARM_CORE as u64
                | ((std::mem::offset_of!(kvm_regs, fp_regs.vregs) + index * 16) / 4) as u64;
            let mut bytes = [0; 16];
            self.cpu
                .get_one_reg(id, &mut bytes)
                .map_err(|e| Error::context("capture SIMD", e))?;
            *vector = u128::from_ne_bytes(bytes);
        }
        for (target, off) in [
            (
                &mut state.fpcr,
                std::mem::offset_of!(kvm_regs, fp_regs.fpcr),
            ),
            (
                &mut state.fpsr,
                std::mem::offset_of!(kvm_regs, fp_regs.fpsr),
            ),
        ] {
            let id = KVM_REG_ARM64 | KVM_REG_SIZE_U32 | KVM_REG_ARM_CORE as u64 | (off / 4) as u64;
            let mut bytes = [0; 4];
            self.cpu
                .get_one_reg(id, &mut bytes)
                .map_err(|e| Error::context("capture FP control", e))?;
            *target = u32::from_ne_bytes(bytes);
        }
        Ok(state)
    }
    // A stopped EL0 bank is complete. In restore, the complete mailbox still
    // owns the original user state. In save/vector, finish bounded private code
    // until its notification so a pending SVC/fault is never lost.
    fn checkpoint(&mut self, state: &mut Aarch64State) -> Result<Option<Mailbox>> {
        let pstate = get(
            &self.cpu,
            core_register(std::mem::offset_of!(kvm_regs, regs.pstate)),
        )?;
        if pstate & 15 == 0 {
            *state = self.capture_el0()?;
            return Ok(None);
        }
        let pc = get(
            &self.cpu,
            core_register(std::mem::offset_of!(kvm_regs, regs.pc)),
        )?;
        if pc == VECTOR + offset(&raw const trames_engine_hvc_return)
            || pc == VECTOR + offset(&raw const trames_engine_mmio_return)
            || (VECTOR + offset(&raw const trames_engine_resume)
                ..VECTOR + offset(&raw const trames_engine_saving))
                .contains(&pc)
        {
            let mailbox: Mailbox = read(&self.mailbox, 0);
            if mailbox.complete == 1 && mailbox.event == 3 {
                return Err(Error(format!(
                    "private EL1 fault: event={} ESR={:#x} FAR={:#x}",
                    mailbox.event, mailbox.syndrome, mailbox.address
                )));
            }
            *state = mailbox.state.clone();
            // start() transfers maintenance ownership to this mailbox. A kick
            // may stop restore before TLBI (or before its acknowledgement).
            // Carry unacknowledged flags into the next assignment; otherwise a
            // fresh mailbox would lose a completed mprotect/unmap revocation.
            self.invalidate |= mailbox.invalidate;
            // A deadline/kick can win the userspace exit after EL1 completed
            // its notification. ELR already points past SVC: treating this as
            // an ordinary yield would silently skip the syscall. Only a host
            // acknowledgement or the restore's complete=0 retires the request.
            return Ok((mailbox.complete == 1).then_some(mailbox));
        }
        if !(VECTOR..VECTOR + PAGE as u64).contains(&pc) {
            return Err(Error(format!("unexpected privileged PC {pc:#x}")));
        }
        self.interrupt.take_request();
        let begin = Instant::now();
        let _finish = unsafe {
            self.timer.arm(
                &raw mut (*self.run).immediate_exit,
                Duration::from_millis(50),
            )
        }?;
        for _ in 0..16 {
            match self.event()? {
                Event::Mailbox => {
                    let m: Mailbox = read(&self.mailbox, 0);
                    *state = m.state.clone();
                    return Ok(Some(m));
                }
                Event::Interrupted if begin.elapsed() < Duration::from_millis(50) => unsafe {
                    (&raw mut (*self.run).immediate_exit).write_volatile(0);
                },
                _ => break,
            }
        }
        Err(Error(
            "EL1 save could not reach a bounded checkpoint".into(),
        ))
    }
    pub fn run(
        &mut self,
        state: &mut Aarch64State,
        memory: &mut View,
        quantum: Duration,
    ) -> std::result::Result<ExecutionExit, super::EngineError> {
        self.wait = None;
        if !self.healthy {
            return Err(Error("quarantined ARM KVM CPU".into()).into());
        }
        memory.refresh_mappings();
        let stepping = state.nzcv & (1 << 21) != 0;
        if state.tpidr2_el0 != 0 {
            return Err(Error("SME context is not supported by KVM baseline".into()).into());
        }
        let retained = self.budget.take();
        if retained
            .as_ref()
            .is_some_and(|(end, _)| Instant::now() >= *end)
        {
            // Kernel dispatch counts against this assignment's wall budget too.
            // A short SVC must not buy another full quantum on every return.
            drop(retained);
            return Ok(ExecutionExit {
                reason: ExitReason::Yield,
                instructions: InstructionCount::Unavailable,
            });
        }
        self.synchronize(memory)?;
        self.start(state)?;
        let begin = Instant::now();
        let requested_end = begin + quantum;
        let (end, mut deadline) = match retained {
            Some((end, guard)) if end <= requested_end => (end, Some(guard)),
            Some((_, guard)) => {
                drop(guard);
                (requested_end, None)
            }
            None => (requested_end, None),
        };
        if deadline.is_none() {
            deadline = Some(unsafe {
                self.timer.arm(
                    &raw mut (*self.run).immediate_exit,
                    end.saturating_duration_since(Instant::now())
                        .max(Duration::from_nanos(1)),
                )
            }?);
        }
        let mut lease_retry = None;
        let interrupt = self.interrupt.clone();
        let result = (|| loop {
            unsafe {
                (&raw mut (*self.run).immediate_exit).write_volatile(0);
            }
            self.service_shared()?;
            let cancelled = interrupt.take_request() || Instant::now() >= end;
            let event = if cancelled {
                Event::Interrupted
            } else if let Some(running) = interrupt.requests.enter() {
                let event = self.event();
                drop(running);
                self.space().tlb.notify();
                event?
            } else {
                continue;
            };
            unsafe {
                (&raw mut (*self.run).immediate_exit).write_volatile(0);
            }
            if matches!(event, Event::Interrupted)
                && !cancelled
                && Instant::now() < end
                && interrupt.requests.peek() == trames_execution::run_request::TLB
            {
                self.service_shared()?;
                memory.refresh_mappings();
                continue;
            }
            let mailbox = match event {
                Event::Mailbox => {
                    let m: Mailbox = read(&self.mailbox, 0);
                    *state = m.state.clone();
                    m
                }
                Event::Interrupted | Event::Lease => {
                    // Disarm the slice before a bounded save completion can
                    // arm a completion deadline; guards precede vCPU destruction.
                    drop(deadline.take());
                    let m = self.checkpoint(state)?;
                    if let Some(m) = m {
                        m
                    } else {
                        if matches!(event, Event::Lease) {
                            let (wait, generation) = self.vm.wait_for_lease();
                            if let Some(wait) = wait {
                                self.wait = Some(wait);
                            } else if lease_retry != Some(generation) && Instant::now() < end {
                                lease_retry = Some(generation);
                                self.start(state)?;
                                deadline = Some(unsafe {
                                    self.timer.arm(
                                        &raw mut (*self.run).immediate_exit,
                                        end.saturating_duration_since(Instant::now())
                                            .max(Duration::from_nanos(1)),
                                    )
                                }?);
                                continue;
                            } else if lease_retry == Some(generation) {
                                return Err(Error(
                                    "KVM EFAULT without an active byte lease".into(),
                                )
                                .into());
                            }
                        }
                        return Ok(ExecutionExit {
                            reason: ExitReason::Yield,
                            instructions: InstructionCount::Unavailable,
                        });
                    }
                }
            };
            if mailbox.event == 1 {
                return Ok(ExecutionExit {
                    reason: ExitReason::Syscall,
                    instructions: InstructionCount::Unavailable,
                });
            }
            self.fault(memory, &mailbox)?;
            if Instant::now() >= end {
                return Ok(ExecutionExit {
                    reason: ExitReason::Yield,
                    instructions: InstructionCount::Unavailable,
                });
            }
            let mut reply = mailbox;
            // The fault was handled above. An interrupt during its private
            // restore must not publish that completed notification again.
            reply.complete = 0;
            // The page-fault handler changed mappings, not the saved FP bank.
            reply.fp_unchanged = 3;
            reply.context = u64::from(self.asid) << 48;
            reply.invalidate = std::mem::take(&mut self.invalidate);
            write(&self.mailbox, 0, reply);
            if stepping {
                // A fault has not retired the original EL0 instruction. Retry
                // through the debug restore, rather than the normal HVC branch.
                self.reset_resume(true)?;
            }
            // If checkpoint had to finish an EL1 save, its original slice timer
            // was removed. Re-arm the remaining duration before fault retry.
            if deadline.is_none() {
                deadline = Some(unsafe {
                    self.timer.arm(
                        &raw mut (*self.run).immediate_exit,
                        end.saturating_duration_since(Instant::now())
                            .max(Duration::from_nanos(1)),
                    )
                }?);
            }
        })();
        self.space().publish(memory)?;
        // EC=0 includes the original native HLT. Retain provisionally until
        // Cpu classifies the instruction/profile; every other outcome discards
        // the guard before returning to Session. No guest instruction is changed.
        let handoff = matches!(&result, Ok(exit) if exit.reason == ExitReason::Syscall)
            || matches!(&result, Err(super::EngineError::Trap { syndrome, .. }) if syndrome >> 26 & 63 == 0);
        if self.assignment && handoff {
            self.budget = deadline.map(|guard| (end, guard));
        }
        result
    }
}
impl Drop for Executor {
    fn drop(&mut self) {
        self.finish_assignment();
        let reusable = self.healthy && self.detach_space().is_ok();
        self.interrupt.retire();
        // An unusable FD/id/ASID is permanently quarantined, never reentered.
        // Its kernel CPU is inactive before any old mm/control owner is freed.
        if reusable {
            let cpu = unsafe { std::mem::ManuallyDrop::take(&mut self.cpu) };
            self.vm.return_cpu(NativeCpu {
                id: self.id,
                cpu,
                fresh: false,
                controls: self.controls.take(),
            });
        } else {
            unsafe {
                std::mem::ManuallyDrop::drop(&mut self.cpu);
            }
        }
        self.tlb_lease.take();
        self.current_space.take();
    }
}

#[cfg(test)]
mod hardware_checkpoints {
    use super::*;
    #[test]
    fn only_lower_el_aborts_have_memory_fault_status() {
        use super::super::EngineError;
        let fault = |syndrome| {
            fault_access(&Mailbox {
                syndrome,
                address: 0x1234,
                ..Default::default()
            })
        };
        for ec in 0..64 {
            for status in 0..64 {
                let syndrome = (ec << 26) | status;
                match (ec, status) {
                    (0x20 | 0x24, 0..=3) => assert!(matches!(
                        fault(syndrome),
                        Err(EngineError::Memory(MemoryError::AddressRange(0x1234)))
                    )),
                    (0x24, 0x21) => assert!(matches!(
                        fault(syndrome),
                        Err(EngineError::Memory(MemoryError::Alignment(0x1234)))
                    )),
                    (0x20, 4..=15) => assert_eq!(fault(syndrome).unwrap(), Access::Execute),
                    (0x24, 4..=15) => {
                        assert_eq!(fault(syndrome).unwrap(), Access::Read);
                        assert_eq!(fault(syndrome | 64).unwrap(), Access::Write);
                        assert_eq!(fault(syndrome | 64 | 256).unwrap(), Access::Read);
                    }
                    _ => assert!(matches!(
                        fault(syndrome), Err(EngineError::Trap { syndrome: got, address: 0x1234 }) if got == syndrome
                    )),
                }
            }
        }
    }
    trait PrepareShared {
        fn prepare_shared(&mut self) -> std::result::Result<(), MemoryError>;
    }
    impl PrepareShared for trames_memory::Memory {
        fn prepare_shared(&mut self) -> std::result::Result<(), MemoryError> {
            SharedSpace::prepare(self, &mut trames_memory::parallel::Registry::default())
        }
    }
    struct IndividualBinding {
        owner: std::sync::Weak<dyn HardwareStorage>,
        info: trames_memory::HardwarePageInfo,
    }
    impl Executor {
        // A transient snapshot of explicit 4KiB metadata in the actual shared
        // mm. This is not a retained per-worker translation cache.
        fn individual_bindings(&self) -> BTreeMap<u64, IndividualBinding> {
            self.space()
                .tables
                .bindings()
                .into_iter()
                .filter_map(|(va, b)| {
                    b.info.map(|info| {
                        (
                            va,
                            IndividualBinding {
                                owner: Arc::downgrade(&b.owner),
                                info,
                            },
                        )
                    })
                })
                .collect()
        }
    }

    #[test]
    #[ignore = "requires real ARM64 KVM"]
    fn completed_mailbox_skips_only_unchanged_fp_controls() {
        use trames_memory::{parallel::Registry, Memory, Permissions};
        let mut memory = Memory::default();
        memory.map(0x10000, 4096, Permissions::RW).unwrap();
        memory
            .write_array(0x10000, 0xd4000001u32.to_le_bytes())
            .unwrap();
        memory
            .write_array(0x10004, 0x17ffffffu32.to_le_bytes())
            .unwrap();
        memory.protect(0x10000, 4096, Permissions::RX).unwrap();
        let mut registry = Registry::default();
        registry.use_hardware();
        memory.prepare_shared().unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let mut e = Executor::new().unwrap();
        let mut state = Aarch64State {
            pc: 0x10000,
            ..Default::default()
        };
        for (fpcr, fpsr, cold, expected_mask) in [
            (0x01400000, 0x0800001f, true, 0),
            (0x01400000, 0x0800001f, false, 3),
            (0, 0x0800001f, false, 2),
            (0, 0, false, 1),
            (0x01400000, 0x0800001f, false, 0),
            (0x01400000, 0x0800001f, true, 0),
        ] {
            // A cold resume models an asynchronous checkpoint. Warm translations
            // below exclude the first mapping fault from mask observations.
            state.fpcr = fpcr;
            state.fpsr = fpsr;
            if cold {
                e.ready = false;
            }
            let saved = state.clone();
            assert_eq!(
                e.run(&mut state, &mut view, Duration::from_millis(100))
                    .unwrap()
                    .reason,
                ExitReason::Syscall
            );
            assert_eq!((state.fpcr, state.fpsr), (fpcr, fpsr));
            assert_eq!(state.registers, saved.registers);
            assert_eq!(state.vectors, saved.vectors);
            // Initial faults legitimately set both unchanged bits after mapping.
            if saved.pc != 0x10000 {
                let mailbox: Mailbox = read(&e.mailbox, 0);
                assert_eq!(mailbox.fp_unchanged, expected_mask);
            }
        }
    }

    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn virtual_counter_matches_host_across_workers_and_vm_recreation() {
        use trames_memory::{Memory, Permissions};
        if super::super::clock::sample().is_none() {
            assert!(!super::super::clock::supported());
            return; // Unsupported kernels retain the existing syscall path.
        }
        let mut memory = Memory::new(trames_memory::ADDRESS_LIMIT as usize);
        memory.map(0x10000, PAGE as u64, Permissions::RW).unwrap();
        memory.map(0x20000, PAGE as u64, Permissions::RW).unwrap();
        // ISB; MRS x0,CNTVCT; MRS x1,CNTFRQ; getpid SVC. Counter reads
        // execute unchanged at EL0; the trap only captures their result.
        for (i, word) in [
            0xd5033fdfu32,
            0xd53be040,
            0xd53be001,
            0xd2801588,
            0xd4000001,
        ]
        .into_iter()
        .enumerate()
        {
            memory
                .write(0x10000 + i as u64 * 4, &word.to_le_bytes())
                .unwrap();
        }
        memory
            .protect(0x10000, PAGE as u64, Permissions::RX)
            .unwrap();
        memory.prepare_shared().unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_hardware();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        for _ in 0..2 {
            let mut first = Executor::new().unwrap();
            let mut second = Executor::new().unwrap();
            for executor in [&mut first, &mut second] {
                let mut state = Aarch64State {
                    pc: 0x10000,
                    sp: 0x21000,
                    ..Default::default()
                };
                let before = super::super::clock::sample().unwrap();
                let exit = executor
                    .run(&mut state, &mut view, Duration::from_millis(100))
                    .unwrap();
                let after = super::super::clock::sample().unwrap();
                assert_eq!(exit.reason, ExitReason::Syscall);
                assert!(before.ticks <= state.registers[0] && state.registers[0] <= after.ticks);
                assert_eq!(state.registers[1], before.frequency);
            }
        }
    }
    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn anonymous_blocks_keep_four_kib_permission_revocation() {
        use trames_memory::{Memory, Permissions};
        const BASE: u64 = 0x200000;
        let mut memory = Memory::new(trames_memory::ADDRESS_LIMIT as usize);
        memory
            .map(
                BASE,
                trames_memory::HARDWARE_MAPPING_CHUNK_SIZE,
                Permissions::RW,
            )
            .unwrap();
        memory.prepare_shared().unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_hardware();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let mut executor = Executor::new().unwrap();
        executor.synchronize(&view).unwrap();
        let fault = |address, write| Mailbox {
            syndrome: (0x24 << 26) | if write { 1 << 6 } else { 0 } | 4,
            address,
            ..Default::default()
        };
        executor.fault(&mut view, &fault(BASE, true)).unwrap();
        assert!(executor.space().tables.binding(BASE).unwrap().1);
        assert!(executor.individual_bindings().is_empty());
        assert!(view.hardware_block_range(BASE).is_some());
        drop(view);
        let protected = BASE + 8 * PAGE as u64;
        memory
            .protect(protected, PAGE as u64, Permissions::R)
            .unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        executor.synchronize(&view).unwrap();
        assert!(!executor.individual_bindings().contains_key(&protected));
        assert!(!executor.space().tables.binding(BASE).unwrap().1);
        assert!(view.hardware_block_range(BASE).is_none());
        assert!(executor.fault(&mut view, &fault(protected, true)).is_err());
        executor.fault(&mut view, &fault(protected, false)).unwrap();
        assert!(!executor.individual_bindings()[&protected].info.writable);
        executor
            .fault(&mut view, &fault(protected - PAGE as u64, true))
            .unwrap();
        executor
            .fault(&mut view, &fault(protected + PAGE as u64, true))
            .unwrap();
        assert!(executor
            .space()
            .tables
            .lock(protected - PAGE as u64)
            .satisfies(protected - PAGE as u64, Access::Write));
        assert!(executor
            .space()
            .tables
            .lock(protected + PAGE as u64)
            .satisfies(protected + PAGE as u64, Access::Write));
    }
    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn block_writes_to_unwrapped_pages_survive_fork_and_remain_private() {
        use trames_memory::{Memory, Permissions};
        const BASE: u64 = 0x200000;
        const CODE: u64 = 0x10000;
        let mut parent = Memory::new(trames_memory::ADDRESS_LIMIT as usize);
        parent.map(BASE, BLOCK, Permissions::RW).unwrap();
        parent.map(CODE, PAGE as u64, Permissions::RW).unwrap();
        // Original STR x0,[x10]; SVC, through the real EL0 block translation.
        parent
            .write_array(CODE, 0xf9000140u32.to_le_bytes())
            .unwrap();
        parent
            .write_array(CODE + 4, 0xd4000001u32.to_le_bytes())
            .unwrap();
        parent.protect(CODE, PAGE as u64, Permissions::RX).unwrap();
        // A previous fork must not disable fresh canonical extents forever.
        let older_child = parent.clone();
        parent.prepare_shared().unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_hardware();
        let mut executor = Executor::new().unwrap();
        let target = BASE + BLOCK - PAGE as u64;
        let mut view = parent.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        executor.synchronize(&view).unwrap();
        executor
            .fault(
                &mut view,
                &Mailbox {
                    syndrome: (0x24 << 26) | (1 << 6) | 4,
                    address: BASE,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(executor.space().tables.binding(BASE).unwrap().1);
        assert_eq!(
            view.hardware_block_range(BASE).unwrap().resident_bytes(),
            0,
            "installing a block must not reach its pages"
        );
        let mut state = Aarch64State {
            pc: CODE,
            ..Default::default()
        };
        state.registers[0] = 71;
        state.registers[10] = target;
        assert_eq!(
            executor
                .run(&mut state, &mut view, Duration::from_secs(1))
                .unwrap()
                .reason,
            ExitReason::Syscall
        );
        assert!(
            !executor.individual_bindings().contains_key(&target),
            "the far page was written through the block"
        );
        drop(view);
        parent.commit_parallel().unwrap();
        assert_eq!(older_child.read_u64(target).unwrap(), 0);
        let mut child = parent.clone();
        assert_eq!(child.read_u64(target).unwrap(), 71);
        let mut view = parent.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        state.pc = CODE;
        state.registers[0] = 97;
        assert_eq!(
            executor
                .run(&mut state, &mut view, Duration::from_secs(1))
                .unwrap()
                .reason,
            ExitReason::Syscall
        );
        drop(view);
        parent.commit_parallel().unwrap();
        assert_eq!(parent.read_u64(target).unwrap(), 97);
        assert_eq!(child.read_u64(target).unwrap(), 71);
        child.write_array(target, 113u64.to_le_bytes()).unwrap();
        assert_eq!(parent.read_u64(target).unwrap(), 97);
    }
    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn small_mapping_changes_do_not_rebuild_untracked_private_write_frames() {
        use trames_memory::{Memory, Permissions};
        const BASE: u64 = 0x200000;
        const COUNT: usize = 128;
        let mut memory = Memory::new(trames_memory::ADDRESS_LIMIT as usize);
        memory
            .map(BASE, COUNT as u64 * PAGE as u64, Permissions::RW)
            .unwrap();
        memory.prepare_shared().unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_hardware();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let mut executor = Executor::new().unwrap();
        executor.synchronize(&view).unwrap();
        for index in 0..COUNT {
            executor
                .fault(
                    &mut view,
                    &Mailbox {
                        syndrome: (0x24 << 26) | (1 << 6) | 4,
                        address: BASE + index as u64 * PAGE as u64,
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        executor.synchronize(&view).unwrap();
        assert_eq!(executor.individual_bindings().len(), COUNT);
        assert!(executor
            .individual_bindings()
            .values()
            .all(|p| p.info.writable));
        assert!(!executor.space().has_writes());
        drop(view);
        memory.protect(BASE, PAGE as u64, Permissions::R).unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let before = executor.write_frame_inspections;
        executor.synchronize(&view).unwrap();
        assert_eq!(executor.write_frame_inspections - before, 0);
        assert_eq!(executor.individual_bindings().len(), COUNT - 1);
        assert!(!executor.individual_bindings().contains_key(&BASE));
    }
    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn page_borrow_does_not_stop_native_execution_on_a_neighbor_in_the_same_range() {
        use trames_memory::{HardwareRange, Memory, Permissions};
        const BASE: u64 = 0x200000;
        const CODE: u64 = 0x10000;
        let mut memory = Memory::new(trames_memory::ADDRESS_LIMIT as usize);
        memory.map(CODE, PAGE as u64, Permissions::RW).unwrap();
        memory
            .write_array(CODE, 0xf9400140u32.to_le_bytes())
            .unwrap();
        memory
            .write_array(CODE + 4, 0xd4000001u32.to_le_bytes())
            .unwrap();
        memory.protect(CODE, PAGE as u64, Permissions::RX).unwrap();
        memory
            .map(
                BASE,
                trames_memory::HARDWARE_MAPPING_CHUNK_SIZE,
                Permissions::RW,
            )
            .unwrap();
        memory.prepare_shared().unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_hardware();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let mut executor = Executor::new().unwrap();
        let range = executor
            .vm
            .allocate(trames_memory::HARDWARE_MAPPING_CHUNK_SIZE as usize)
            .unwrap();
        unsafe {
            range.pointer().add(PAGE).cast::<u64>().write(413);
        }
        let exported = unsafe {
            view.export_hardware_range(BASE, || Ok(range.clone() as Arc<dyn HardwareRange>))
        }
        .unwrap();
        assert!(exported.is_some());
        let (page, _) = unsafe {
            view.export_hardware_page_with_mapping(
                BASE,
                Access::Read,
                |bytes| executor.vm.page(bytes),
                |mapping| executor.vm.import(mapping),
            )
        }
        .unwrap();
        struct Lease(Arc<dyn HardwareStorage>);
        impl Drop for Lease {
            fn drop(&mut self) {
                self.0.end_host_access();
            }
        }
        page.begin_host_access();
        let _lease = Lease(page);
        let mut state = Aarch64State {
            pc: CODE,
            ..Default::default()
        };
        state.registers[10] = BASE + PAGE as u64;
        let exit = executor
            .run(&mut state, &mut view, Duration::from_secs(1))
            .unwrap();
        assert_eq!(exit.reason, ExitReason::Syscall);
        assert_eq!(state.registers[0], 413);
    }
    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn small_mapping_changes_revalidate_only_affected_cached_leaves() {
        use trames_memory::{Memory, Permissions};
        const BASE: u64 = 0x200000;
        const COUNT: usize = 128;
        let mut memory = Memory::default();
        memory
            .map(BASE, COUNT as u64 * PAGE as u64, Permissions::RW)
            .unwrap();
        memory.prepare_shared().unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_hardware();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let mut executor = Executor::new().unwrap();
        executor.synchronize(&view).unwrap();
        for index in 0..COUNT {
            executor
                .fault(
                    &mut view,
                    &Mailbox {
                        syndrome: (0x24 << 26) | 4,
                        address: BASE + index as u64 * PAGE as u64,
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        executor.synchronize(&view).unwrap();
        assert_eq!(executor.individual_bindings().len(), COUNT);
        drop(view);
        memory.protect(BASE, PAGE as u64, Permissions::R).unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let before = executor.mapping_inspections;
        executor.synchronize(&view).unwrap();
        assert_eq!(executor.mapping_inspections - before, 1);
        assert!(
            !executor.individual_bindings().contains_key(&BASE),
            "old writable leaf must be revoked"
        );
        assert_eq!(executor.individual_bindings().len(), COUNT - 1);
        drop(view);
        memory.unmap(BASE + PAGE as u64, PAGE as u64).unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let before = executor.mapping_inspections;
        executor.synchronize(&view).unwrap();
        assert_eq!(executor.mapping_inspections - before, 1);
        assert!(!executor
            .individual_bindings()
            .contains_key(&(BASE + PAGE as u64)));
        assert_eq!(executor.individual_bindings().len(), COUNT - 2);
    }
    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn cached_root_return_preserves_its_version_and_revalidates_inactive_edits() {
        use trames_memory::{Memory, Permissions};
        const BASE: u64 = 0x200000;
        let mut a = Memory::default();
        a.map(BASE, 128 * PAGE as u64, Permissions::RW).unwrap();
        a.prepare_shared().unwrap();
        let mut b = Memory::default();
        b.map(BASE, PAGE as u64, Permissions::RW).unwrap();
        b.prepare_shared().unwrap();
        let mut ar = trames_memory::parallel::Registry::default();
        ar.use_hardware();
        let mut br = trames_memory::parallel::Registry::default();
        br.use_hardware();
        let mut av = a.parallel_view(&mut ar).unwrap();
        av.enable_hardware();
        let mut bv = b.parallel_view(&mut br).unwrap();
        bv.enable_hardware();
        let mut executor = Executor::new().unwrap();
        executor.synchronize(&av).unwrap();
        for index in 0..128 {
            executor
                .fault(
                    &mut av,
                    &Mailbox {
                        syndrome: (0x24 << 26) | 4,
                        address: BASE + index * PAGE as u64,
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        executor.synchronize(&av).unwrap();
        executor.synchronize(&bv).unwrap();
        let before = executor.mapping_inspections;
        executor.synchronize(&av).unwrap();
        assert_eq!(
            executor.mapping_inspections - before,
            0,
            "unchanged cached roots must not re-query every physical binding"
        );
        assert_eq!(executor.individual_bindings().len(), 128);
        executor.synchronize(&bv).unwrap();
        drop(av);
        a.protect(BASE, PAGE as u64, Permissions::R).unwrap();
        let mut av = a.parallel_view(&mut ar).unwrap();
        av.enable_hardware();
        let before = executor.mapping_inspections;
        executor.synchronize(&av).unwrap();
        assert_eq!(executor.mapping_inspections - before, 1);
        assert!(!executor.individual_bindings().contains_key(&BASE));
        assert_eq!(executor.individual_bindings().len(), 127);
        executor.synchronize(&bv).unwrap();
        drop(av);
        a.discard(BASE + PAGE as u64, PAGE as u64).unwrap();
        a.write_array(BASE + PAGE as u64, 97u64.to_le_bytes())
            .unwrap();
        let mut av = a.parallel_view(&mut ar).unwrap();
        av.enable_hardware();
        executor.synchronize(&av).unwrap();
        assert!(
            !executor
                .individual_bindings()
                .contains_key(&(BASE + PAGE as u64)),
            "inactive discard/replacement must withdraw the old physical leaf"
        );
        assert_eq!(executor.individual_bindings().len(), 126);
    }
    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn multiple_live_working_sets_survive_round_trips_without_translation_rebuilds() {
        use trames_memory::{Memory, Permissions};
        const BASE: u64 = 0x200000;
        const COUNT: usize = 17000;
        let mut a = Memory::default();
        a.map(BASE, COUNT as u64 * PAGE as u64, Permissions::RW)
            .unwrap();
        a.prepare_shared().unwrap();
        let mut b = Memory::default();
        b.map(BASE, COUNT as u64 * PAGE as u64, Permissions::RW)
            .unwrap();
        b.prepare_shared().unwrap();
        let mut ar = trames_memory::parallel::Registry::default();
        ar.use_hardware();
        let mut br = trames_memory::parallel::Registry::default();
        br.use_hardware();
        let mut av = a.parallel_view(&mut ar).unwrap();
        av.enable_hardware();
        let mut bv = b.parallel_view(&mut br).unwrap();
        bv.enable_hardware();
        let mut executor = Executor::new().unwrap();
        // Count and compare the complete 4 KiB working set, including
        // pages covered by a block or backed by a split range.
        let working_set = |executor: &Executor| {
            let tables = &executor.space().tables;
            assert_eq!(tables.mapped_pages(), COUNT);
            let pages = (0..COUNT)
                .map(|index| {
                    let va = BASE + index as u64 * PAGE as u64;
                    assert!(
                        tables.lock(va).satisfies(va, Access::Read),
                        "missing {va:#x}"
                    );
                    tables.binding(va).unwrap()
                })
                .collect::<Vec<_>>();
            (tables.root(), pages)
        };
        let mut initial = Vec::new();
        for view in [&mut av, &mut bv] {
            executor.synchronize(view).unwrap();
            for index in 0..COUNT {
                executor
                    .fault(
                        view,
                        &Mailbox {
                            syndrome: (0x24 << 26) | 4,
                            address: BASE + index as u64 * PAGE as u64,
                            ..Default::default()
                        },
                    )
                    .unwrap();
            }
            initial.push(working_set(&executor));
        }
        assert_ne!(initial[0].0, initial[1].0);
        for _ in 0..3 {
            for (view, expected) in [&mut av, &mut bv].into_iter().zip(&initial) {
                let before = executor.mapping_inspections;
                executor.synchronize(view).unwrap();
                let (root, pages) = working_set(&executor);
                assert_eq!(root, expected.0, "live root was evicted by its peer");
                for (index, page) in pages.iter().enumerate() {
                    assert_eq!(*page, expected.1[index], "replaced mapping at page {index}");
                }
                assert_eq!(executor.mapping_inspections, before);
            }
        }
    }
    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn assignment_reuses_budget_and_stops_it_before_the_next_task() {
        use trames_memory::{Memory, Permissions};
        let mut memory = Memory::default();
        memory.map(0x10000, 4096, Permissions::RW).unwrap();
        memory
            .write(0x10000, &[0x01, 0x00, 0x00, 0xd4, 0xff, 0xff, 0xff, 0x17])
            .unwrap();
        memory.protect(0x10000, 4096, Permissions::RX).unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_hardware();
        memory.prepare_shared().unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let mut executor = Executor::new().unwrap();
        let mut state = Aarch64State {
            pc: 0x10000,
            ..Default::default()
        };
        executor.begin_assignment().unwrap();
        let quantum = Duration::from_secs(1);
        assert_eq!(
            executor.run(&mut state, &mut view, quantum).unwrap().reason,
            ExitReason::Syscall
        );
        let end = executor.budget.as_ref().unwrap().0;
        for _ in 0..32 {
            assert_eq!(
                executor.run(&mut state, &mut view, quantum).unwrap().reason,
                ExitReason::Syscall
            );
            assert_eq!(
                executor.budget.as_ref().unwrap().0,
                end,
                "SVC must not renew the slice"
            );
        }
        // An expired retained slice must yield without executing the next SVC.
        executor.budget.as_mut().unwrap().0 = Instant::now();
        let saved = state.clone();
        assert_eq!(
            executor.run(&mut state, &mut view, quantum).unwrap().reason,
            ExitReason::Yield
        );
        assert_eq!(state, saved);
        assert!(executor.budget.is_none());
        executor.finish_assignment();
        // A parked assignment must not retain a live timer or signal target.
        executor.begin_assignment().unwrap();
        assert_eq!(
            executor.run(&mut state, &mut view, quantum).unwrap().reason,
            ExitReason::Syscall
        );
        executor.finish_assignment();
        assert!(executor.budget.is_none());
        assert!(!executor.assignment);
        // The signal-target lifetime is independently covered by timer tests;
        // this test also drops the vCPU with a new assignment still armed.
        executor.begin_assignment().unwrap();
        assert_eq!(
            executor.run(&mut state, &mut view, quantum).unwrap().reason,
            ExitReason::Syscall
        );
        drop(executor);
        let next = Executor::new().unwrap();
        drop(next);
    }
    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn repeated_deadlines_preserve_the_entire_el0_register_bank() {
        use trames_memory::{Memory, Permissions};
        let mut memory = Memory::default();
        memory.map(0x10000, 4096, Permissions::RW).unwrap();
        let mut code = Vec::new();
        for reg in (0..31u32).filter(|&reg| reg != 9) {
            code.push(0x91000400 | (reg << 5) | reg); // ADD Xn,Xn,#1
        }
        code.push(0xf1000529); // SUBS X9,X9,#1
        code.push(0x54000001 | (((-(code.len() as i32)) as u32 & 0x7ffff) << 5));
        code.push(0xd4000001);
        for (i, instruction) in code.iter().enumerate() {
            memory
                .write_array(0x10000 + i as u64 * 4, instruction.to_le_bytes())
                .unwrap();
        }
        memory.protect(0x10000, 4096, Permissions::RX).unwrap();
        memory.prepare_shared().unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_hardware();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let mut executor = Executor::new().unwrap();
        let mut state = Aarch64State {
            registers: std::array::from_fn(|i| 0x1000 + i as u64),
            vectors: std::array::from_fn(|i| 0x112233445566778899aabbccdd000000u128 + i as u128),
            pc: 0x10000,
            sp: 0x90000,
            tpidr_el0: 0x12345678,
            ..Default::default()
        };
        state.registers[9] = 500_000;
        let mut expected = state.clone();
        for (i, reg) in expected.registers.iter_mut().enumerate() {
            *reg = if i == 9 { 0 } else { *reg + 500_000 };
        }
        expected.pc += code.len() as u64 * 4;
        expected.nzcv = 0x60000000;
        let mut yields = 0;
        loop {
            match executor
                .run(&mut state, &mut view, Duration::from_micros(100))
                .unwrap()
                .reason
            {
                ExitReason::Syscall => break,
                ExitReason::Yield => {
                    yields += 1;
                    assert!(yields < 10_000, "bounded hardware loop must finish");
                }
            }
        }
        assert!(yields > 2, "exercise repeated asynchronous checkpoints");
        assert_eq!(state, expected);
    }
    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn independent_executors_keep_user_and_private_translations_separate() {
        use trames_memory::{Memory, Permissions};
        struct Affinity(libc::cpu_set_t);
        impl Drop for Affinity {
            fn drop(&mut self) {
                assert_eq!(
                    unsafe { libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &self.0) },
                    0
                );
            }
        }
        let mut original: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &mut original) },
            0
        );
        let affinity = Affinity(original);
        let cpu = (0..libc::CPU_SETSIZE as usize)
            .find(|&i| unsafe { libc::CPU_ISSET(i, &affinity.0) })
            .unwrap();
        let mut single: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        unsafe { libc::CPU_SET(cpu, &mut single) };
        assert_eq!(
            unsafe { libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &single) },
            0
        );
        let mut memories = [Memory::default(), Memory::default()];
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_hardware();
        for (i, memory) in memories.iter_mut().enumerate() {
            memory.map(0x10000, 4096, Permissions::RW).unwrap();
            // Original MOV x19,#value; LDR x18,[x20]; SVC, with distinct code/data.
            memory
                .write_array(
                    0x10000,
                    (0xd2800013u32 | ((41 + i as u32) << 5)).to_le_bytes(),
                )
                .unwrap();
            memory
                .write_array(0x10004, 0xf9400292u32.to_le_bytes())
                .unwrap();
            memory
                .write_array(0x10008, 0xd4000001u32.to_le_bytes())
                .unwrap();
            memory.protect(0x10000, 4096, Permissions::RX).unwrap();
            memory.map(0x20000, 4096, Permissions::RW).unwrap();
            memory
                .write_array(0x20000, (i as u64 + 41).to_le_bytes())
                .unwrap();
            memory.prepare_shared().unwrap();
        }
        let mut executors = [Executor::new().unwrap(), Executor::new().unwrap()];
        let mut views = memories
            .iter_mut()
            .map(|m| m.parallel_view(&mut registry).unwrap())
            .collect::<Vec<_>>();
        for view in &mut views {
            view.enable_hardware();
        }
        for separate in [true, false] {
            for _ in 0..32 {
                for i in 0..2 {
                    let mut state = Aarch64State {
                        pc: 0x10000,
                        ..Default::default()
                    };
                    state.registers[20] = 0x20000;
                    state.registers[8] = 172 + i as u64;
                    let executor = &mut executors[if separate { i } else { 0 }];
                    assert_eq!(
                        executor
                            .run(&mut state, &mut views[i], Duration::from_millis(100))
                            .unwrap()
                            .reason,
                        ExitReason::Syscall
                    );
                    assert_eq!(
                        (
                            state.pc,
                            state.registers[18],
                            state.registers[19],
                            state.registers[8]
                        ),
                        (0x1000c, i as u64 + 41, i as u64 + 41, 172 + i as u64)
                    );
                }
            }
        }
    }
    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn interrupted_completed_notification_preserves_the_pending_syscall() {
        use trames_memory::{Memory, Permissions};
        let mut memory = Memory::default();
        memory.map(0x10000, 4096, Permissions::RW).unwrap();
        for (index, instruction) in [0xd2801588u32, 0xd4000001, 0x91000673, 0xd4000001]
            .iter()
            .enumerate()
        {
            memory
                .write_array(0x10000 + index as u64 * 4, instruction.to_le_bytes())
                .unwrap();
        }
        memory.protect(0x10000, 4096, Permissions::RX).unwrap();
        memory.prepare_shared().unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_hardware();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let mut executor = Executor::new().unwrap();
        let mut state = Aarch64State {
            pc: 0x10000,
            ..Default::default()
        };
        let quantum = Duration::from_millis(100);
        assert_eq!(
            executor.run(&mut state, &mut view, quantum).unwrap().reason,
            ExitReason::Syscall
        );
        // Reproduce a stopped completed EL1 notification followed by EINTR,
        // before the outer runtime has consumed its request. No guest opcode
        // or execution memory is patched to force this boundary.
        unsafe {
            (&raw mut (*executor.run).immediate_exit).write_volatile(1);
        }
        assert!(matches!(executor.event().unwrap(), Event::Interrupted));
        let request = executor
            .checkpoint(&mut state)
            .unwrap()
            .expect("completed SVC must remain pending");
        assert_eq!(
            (request.event, state.pc, state.registers[8]),
            (1, 0x10008, 172)
        );
        state.registers[0] = 99;
        assert_eq!(
            executor.run(&mut state, &mut view, quantum).unwrap().reason,
            ExitReason::Syscall
        );
        assert_eq!(
            (state.pc, state.registers[19], state.registers[0]),
            (0x10010, 1, 99)
        );
    }

    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn interrupted_restore_preserves_a_pending_read_only_revocation() {
        use trames_memory::{Memory, Permissions};
        let mut memory = Memory::default();
        memory.map(0x10000, PAGE as u64, Permissions::RW).unwrap();
        // str x0, [x1]; svc #0. The first execution populates a writable TLB
        // entry; the original instructions are retained for the protected retry.
        memory
            .write_array(0x10000, 0xf9000020u32.to_le_bytes())
            .unwrap();
        memory
            .write_array(0x10004, 0xd4000001u32.to_le_bytes())
            .unwrap();
        memory
            .protect(0x10000, PAGE as u64, Permissions::RX)
            .unwrap();
        memory.map(0x20000, PAGE as u64, Permissions::RW).unwrap();
        memory.prepare_shared().unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_hardware();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let mut executor = Executor::new().unwrap();
        let mut state = Aarch64State {
            pc: 0x10000,
            ..Default::default()
        };
        state.registers[1] = 0x20000;
        let quantum = Duration::from_millis(100);
        assert_eq!(
            executor.run(&mut state, &mut view, quantum).unwrap().reason,
            ExitReason::Syscall
        );
        drop(view);
        memory
            .protect(0x20000, PAGE as u64, Permissions::R)
            .unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        state.pc = 0x10000;
        executor.synchronize(&view).unwrap();
        executor.start(&state).unwrap();
        // synchronize already performed the real TLBI. Stopping the following
        // restore must not resurrect the old writable translation, regardless
        // of whether a mailbox flag still exists.
        let generation = executor.space().tables.generation();
        assert_ne!(generation, 0);
        assert_eq!(executor.acked_tlb_gen, generation);
        unsafe {
            (&raw mut (*executor.run).immediate_exit).write_volatile(1);
        }
        assert!(matches!(executor.event().unwrap(), Event::Interrupted));
        assert!(executor.checkpoint(&mut state).unwrap().is_none());
        assert_eq!(executor.acked_tlb_gen, generation);
        assert!(matches!(
            executor.run(&mut state, &mut view, quantum),
            Err(crate::aarch64::EngineError::Memory(
                MemoryError::Permission {
                    address: 0x20000,
                    ..
                }
            ))
        ));
    }

    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn completed_syscalls_resume_without_register_resets_or_extra_smccc_runs() {
        let mut memory = trames_memory::Memory::default();
        memory
            .map(0x10000, 4096, trames_memory::Permissions::RW)
            .unwrap();
        memory
            .write_array(0x10000, 0xd4000001u32.to_le_bytes())
            .unwrap();
        memory
            .write_array(0x10004, 0x17ffffffu32.to_le_bytes())
            .unwrap();
        memory
            .protect(0x10000, 4096, trames_memory::Permissions::RX)
            .unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_hardware();
        memory.prepare_shared().unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let mut executor = Executor::new().unwrap();
        let mut state = Aarch64State {
            pc: 0x10000,
            ..Default::default()
        };
        let quantum = Duration::from_millis(100);
        assert_eq!(
            executor.run(&mut state, &mut view, quantum).unwrap().reason,
            ExitReason::Syscall
        );
        let runs = executor.run_calls;
        let resets = executor.resume_resets;
        for index in 0..100 {
            // Exercise unchanged live controls, then actual context/control
            // changes. Every SVC captures the real EL0 FP/SIMD bank again.
            if index % 2 == 0 {
                state.fpcr = ((index / 2) % 4) << 22;
                state.fpsr = (index / 2) & 31;
                state.vectors = std::array::from_fn(|i| (index as u128) << 64 | i as u128);
            }
            let expected = (state.fpcr, state.fpsr, state.vectors);
            assert_eq!(
                executor.run(&mut state, &mut view, quantum).unwrap().reason,
                ExitReason::Syscall
            );
            assert_eq!((state.fpcr, state.fpsr, state.vectors), expected);
        }
        assert_eq!(
            executor.run_calls - runs,
            if executor.vm.smccc { 100 } else { 200 }
        );
        assert_eq!(executor.resume_resets, resets);
    }
    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn address_space_switch_retains_shared_code_and_withdraws_private_data() {
        use trames_memory::{Memory, Permissions};
        let mut original = Memory::default();
        original.map(0x10000, 4096, Permissions::RW).unwrap();
        original
            .write_array(0x10000, 0xd4000001u32.to_le_bytes())
            .unwrap();
        original.protect(0x10000, 4096, Permissions::RX).unwrap();
        original.map(0x20000, 4096, Permissions::RW).unwrap();
        original.write_array(0x20000, 1u64.to_le_bytes()).unwrap();
        let mut other = original.clone();
        other.write_array(0x20000, 2u64.to_le_bytes()).unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_hardware();
        original.prepare_shared().unwrap();
        other.prepare_shared().unwrap();
        let mut first = original.parallel_view(&mut registry).unwrap();
        let mut second = other.parallel_view(&mut registry).unwrap();
        first.enable_hardware();
        second.enable_hardware();
        let mut executor = Executor::new().unwrap();
        let mut state = Aarch64State {
            pc: 0x10000,
            ..Default::default()
        };
        let quantum = Duration::from_millis(100);
        executor.run(&mut state, &mut first, quantum).unwrap();
        let first_context = get(&executor.cpu, system_register(3, 0, 2, 0, 0)).unwrap() >> 48;
        let shared = executor.individual_bindings()[&0x10000].info.storage_id;
        // Force one data mapping exactly as the real data-abort admission path.
        executor
            .fault(
                &mut first,
                &Mailbox {
                    syndrome: (0x24 << 26) | 4,
                    address: 0x20000,
                    ..Default::default()
                },
            )
            .unwrap();
        let private = executor.individual_bindings()[&0x20000].info.storage_id;
        executor.synchronize(&second).unwrap();
        let second_context = get(&executor.cpu, system_register(3, 0, 2, 0, 0)).unwrap() >> 48;
        assert_eq!(
            first_context, second_context,
            "one lifetime ASID is reused only after actual root-switch TLBI"
        );
        assert!(executor.individual_bindings().is_empty());
        state.pc = 0x10000;
        executor.run(&mut state, &mut second, quantum).unwrap();
        executor
            .fault(
                &mut second,
                &Mailbox {
                    syndrome: (0x24 << 26) | 4,
                    address: 0x20000,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_ne!(
            executor.individual_bindings()[&0x20000].info.storage_id,
            private
        );
        let runs = executor.run_calls;
        for _ in 0..8 {
            executor.synchronize(&first).unwrap();
            assert_eq!(
                get(&executor.cpu, system_register(3, 0, 2, 0, 0)).unwrap() >> 48,
                first_context
            );
            assert_eq!(
                executor.individual_bindings()[&0x10000].info.storage_id,
                shared
            );
            assert_eq!(
                executor.individual_bindings()[&0x20000].info.storage_id,
                private
            );
            state.pc = 0x10000;
            executor.run(&mut state, &mut first, quantum).unwrap();
            state.pc = 0x10000;
            executor.run(&mut state, &mut second, quantum).unwrap();
        }
        assert_eq!(
            executor.run_calls - runs,
            if executor.vm.smccc { 48 } else { 96 }
        );
        drop(first);
        original.unmap(0x20000, 4096).unwrap();
        let mut changed = original.parallel_view(&mut registry).unwrap();
        changed.enable_hardware();
        executor.synchronize(&changed).unwrap();
        assert!(!executor.individual_bindings().contains_key(&0x20000));
        assert_eq!(
            executor.individual_bindings()[&0x10000].info.storage_id,
            shared
        );
    }
    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn retired_mm_owner_is_released_after_root_detach_without_a_worker_lru() {
        use trames_memory::{Memory, Permissions};
        let mut executor = Executor::new().unwrap();
        let mut previous: Option<std::sync::Weak<dyn HardwareStorage>> = None;
        let upper = executor.upper.root.gpa();
        let asid = executor.asid;
        for _ in 0..68 {
            let mut memory = Memory::default();
            memory.map(0x10000, 4096, Permissions::RW).unwrap();
            memory
                .write_array(0x10000, 0xd4000001u32.to_le_bytes())
                .unwrap();
            memory.protect(0x10000, 4096, Permissions::RX).unwrap();
            memory.prepare_shared().unwrap();
            let mut registry = trames_memory::parallel::Registry::default();
            registry.use_hardware();
            let mut view = memory.parallel_view(&mut registry).unwrap();
            view.enable_hardware();
            executor
                .run(
                    &mut Aarch64State {
                        pc: 0x10000,
                        ..Default::default()
                    },
                    &mut view,
                    Duration::from_millis(100),
                )
                .unwrap();
            assert_eq!(upper, executor.upper.root.gpa());
            assert_eq!(asid, executor.asid);
            if let Some(old) = previous.take() {
                assert!(
                    old.upgrade().is_none(),
                    "detached mm is not cached in a worker"
                );
            }
            previous = Some(executor.individual_bindings()[&0x10000].owner.clone());
            drop(view);
            drop(memory);
            drop(registry);
            assert!(
                previous.as_ref().unwrap().upgrade().is_some(),
                "installed root retains its exact owner"
            );
        }
        drop(executor);
        assert!(
            previous.unwrap().upgrade().is_none(),
            "CPU detaches before releasing its final mm"
        );
    }

    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn sparse_table_retirement_releases_empty_subtrees() {
        use trames_memory::{
            parallel::{AnonymousEdit, Registry},
            Memory, Permissions,
        };
        // A one-page VMA has direct descriptors and requires a join. A
        // range-only VMA permits live edits. Populate the same three 4 KiB
        // leaves in disjoint subtrees and verify retirement for both.
        for (len, live) in [(PAGE as u64, false), (128 * 1024, true)] {
            let mut memory = Memory::default();
            let addresses = [0x1000, 0x7fff_1234_5000, 0x1234_5678_9000];
            for va in addresses {
                memory.map(va, len, Permissions::RW).unwrap();
            }
            memory.prepare_shared().unwrap();
            let mut registry = Registry::default();
            registry.use_hardware();
            let mut view = memory.parallel_view(&mut registry).unwrap();
            view.enable_hardware();
            let mut executor = Executor::new().unwrap();
            executor.synchronize(&view).unwrap();
            for va in addresses {
                executor.map_page(&mut view, va, Access::Write).unwrap();
            }
            let space = executor.space().clone();
            assert_eq!(space.tables.mapped_pages(), 3);
            let before = space.tables.generation();
            for va in addresses {
                let edited = memory.edit_anonymous_live(va, PAGE as u64, AnonymousEdit::Unmap);
                if live {
                    edited
                        .expect("range-only mapping must accept live unmap")
                        .unwrap();
                    assert!(space.tables.binding(va).is_none());
                } else {
                    assert!(edited.is_none());
                    assert!(space.tables.binding(va).is_some());
                }
            }
            if live {
                view.refresh_mappings();
                executor.service_shared().unwrap();
            } else {
                assert_eq!(space.tables.generation(), before);
                drop(view);
                memory.commit_parallel().unwrap();
                for va in addresses {
                    memory.unmap(va, PAGE as u64).unwrap();
                }
                view = memory.parallel_view(&mut registry).unwrap();
                view.enable_hardware();
                executor.synchronize(&view).unwrap();
            }
            assert!(Arc::ptr_eq(&space, executor.space()));
            assert!(space.tables.generation() > before);
            for va in addresses {
                assert_eq!(view.read_array::<1>(va), Err(MemoryError::Unmapped(va)));
            }
            assert_eq!(space.tables.mapped_pages(), 0);
            assert_eq!(space.tables.retired_count(), 0);
        }
    }
    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn every_restore_pc_and_completed_doorbell_has_a_complete_user_checkpoint() {
        let mut executor = Executor::new().unwrap();
        let expected = Aarch64State {
            registers: std::array::from_fn(|i| 0x1000 + i as u64),
            pc: 0x1234_5678,
            sp: 0x90000,
            nzcv: 0xa0000000,
            tpidr_el0: 0x12345678,
            vectors: std::array::from_fn(|i| 0x112233445566778899aabbccdd000000u128 + i as u128),
            ..Default::default()
        };
        executor.start(&expected).unwrap();
        let positions = (offset(&raw const trames_engine_resume)
            ..offset(&raw const trames_engine_saving))
            .step_by(4)
            .chain([
                offset(&raw const trames_engine_hvc_return),
                offset(&raw const trames_engine_mmio_return),
            ]);
        for position in positions {
            set(
                &executor.cpu,
                core_register(std::mem::offset_of!(kvm_regs, regs.pc)),
                VECTOR + position,
            )
            .unwrap();
            let mut state = Aarch64State::default();
            assert!(executor.checkpoint(&mut state).unwrap().is_none());
            assert_eq!(state, expected, "PC +{position:#x}");
        }
    }
    #[test]
    #[ignore = "requires real ARM64 Linux KVM and 4KiB host pages"]
    fn hardware_step_can_pause_inside_a_real_partial_el1_save() {
        let mut executor = Executor::new().unwrap();
        use trames_memory::{parallel::Registry, Memory, Permissions};
        let mut memory = Memory::default();
        memory.map(0x10000, PAGE as u64, Permissions::RW).unwrap();
        memory
            .write_array(0x10000, 0xd4000001u32.to_le_bytes())
            .unwrap();
        memory
            .write_array(0x10004, 0x14000000u32.to_le_bytes())
            .unwrap();
        memory
            .protect(0x10000, PAGE as u64, Permissions::RX)
            .unwrap();
        memory.prepare_shared().unwrap();
        let mut registry = Registry::default();
        registry.use_hardware();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        executor.synchronize(&view).unwrap();
        executor
            .map_page(&mut view, 0x10000, Access::Execute)
            .unwrap();
        let expected = Aarch64State {
            registers: std::array::from_fn(|i| 0x1000 + i as u64),
            pc: 0x10000,
            sp: 0x30000,
            nzcv: 0xa0000000,
            tpidr_el0: 0x12345678,
            vectors: std::array::from_fn(|i| 0x112233445566778899aabbccdd000000u128 + i as u128),
            ..Default::default()
        };
        executor.start(&expected).unwrap();
        executor
            .cpu
            .set_guest_debug(&kvm_guest_debug {
                control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_SINGLESTEP,
                ..Default::default()
            })
            .unwrap();
        let mut reached = false;
        for _ in 0..512 {
            let guard = unsafe {
                executor.timer.arm(
                    &raw mut (*executor.run).immediate_exit,
                    Duration::from_millis(100),
                )
            }
            .unwrap();
            executor.raw_run().unwrap();
            drop(guard);
            let pc = get(
                &executor.cpu,
                core_register(std::mem::offset_of!(kvm_regs, regs.pc)),
            )
            .unwrap();
            let pstate = get(
                &executor.cpu,
                core_register(std::mem::offset_of!(kvm_regs, regs.pstate)),
            )
            .unwrap();
            if pstate & 15 != 0
                && pc >= VECTOR + offset(&raw const trames_engine_saving) + 12
                && pc < VECTOR + offset(&raw const trames_engine_hvc_return)
            {
                reached = true;
                break;
            }
        }
        executor
            .cpu
            .set_guest_debug(&kvm_guest_debug::default())
            .unwrap();
        assert!(
            reached,
            "hardware single-step must actually enter the EL1 save range"
        );
        let mut state = Aarch64State::default();
        let event = executor
            .checkpoint(&mut state)
            .unwrap()
            .expect("pending SVC must be returned rather than discarded as Yield");
        assert_eq!(event.event, 1);
        let mut expected = expected;
        expected.pc += 4;
        assert_eq!(state, expected);
    }
    fn loop_memory() -> (trames_memory::Memory, trames_memory::parallel::Registry) {
        let mut memory = trames_memory::Memory::new(trames_memory::ADDRESS_LIMIT as usize);
        memory
            .map(0x10000, PAGE as u64, trames_memory::Permissions::RW)
            .unwrap();
        memory
            .write_array(0x10000, 0x14000000u32.to_le_bytes())
            .unwrap();
        memory
            .protect(0x10000, PAGE as u64, trames_memory::Permissions::RX)
            .unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        SharedSpace::prepare(&mut memory, &mut registry).unwrap();
        (memory, registry)
    }
    fn canaries(worker: usize) -> Aarch64State {
        Aarch64State {
            registers: std::array::from_fn(|i| 0x1234_0000 + ((worker as u64) << 8) + i as u64),
            vectors: std::array::from_fn(|i| {
                (0xaabb_ccdd_1122_3344u128 << 64) | ((worker as u128) << 8) | i as u128
            }),
            pc: 0x10000,
            sp: 0x7fff_0000,
            nzcv: 0xa0000000,
            tpidr_el0: 0x12345678,
            fpcr: 1 << 22,
            fpsr: 1,
            ..Default::default()
        }
    }
    #[test]
    #[ignore = "requires real Linux/aarch64 KVM; run under BOTH smccc and mmio"]
    fn pure_tlbi_preserves_all_registers_at_el0_and_each_partial_el1_position() {
        let (mut memory, mut registry) = loop_memory();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let mut e = Executor::new().unwrap();
        let mut state = canaries(0);
        assert_eq!(
            e.run(&mut state, &mut view, Duration::from_millis(5))
                .unwrap()
                .reason,
            ExitReason::Yield
        );
        let before = e.capture_el0().unwrap();
        e.flush_native().unwrap();
        assert_eq!(
            e.capture_el0().unwrap(),
            before,
            "actual EL0 bank survives pure TLBI"
        );
        let pc = core_register(std::mem::offset_of!(kvm_regs, regs.pc));
        let ps = core_register(std::mem::offset_of!(kvm_regs, regs.pstate));
        let sp1 = core_register(std::mem::offset_of!(kvm_regs, sp_el1));
        for position in (offset(&raw const trames_engine_resume)
            ..offset(&raw const trames_engine_hvc_return))
            .step_by(4)
        {
            set(&e.cpu, pc, VECTOR + position).unwrap();
            set(&e.cpu, ps, 0xa000_03c5).unwrap();
            set(&e.cpu, core_register(0), 0xdead_0000 + position).unwrap();
            set(&e.cpu, core_register(8), 0xbeef_0000 + position).unwrap();
            let before = e.capture_el0().unwrap();
            let stack = get(&e.cpu, sp1).unwrap();
            e.flush_native().unwrap();
            assert_eq!(get(&e.cpu, ps).unwrap(), 0xa000_03c5);
            assert_eq!(get(&e.cpu, sp1).unwrap(), stack);
            assert_eq!(
                e.capture_el0().unwrap(),
                before,
                "partial EL1 PC +{position:#x}"
            );
            assert!(
                !e.pending_mmio,
                "emulated STR completed before interrupted PC restoration"
            );
        }
    }
    #[test]
    #[ignore = "requires real Linux/aarch64 KVM; run under BOTH smccc and mmio"]
    fn twelve_native_peers_keep_the_entire_bank_through_96_live_bbm_edits() {
        use std::sync::{mpsc, Barrier};
        use trames_memory::parallel::AnonymousEdit;
        const LIVE: u64 = 0x200000;
        let (mut memory, mut registry) = loop_memory();
        memory
            .map(LIVE, BLOCK, trames_memory::Permissions::RW)
            .unwrap();
        SharedSpace::prepare(&mut memory, &mut registry).unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let space = view.mm().execution_state::<SharedSpace>().unwrap();
        let mut controller = Executor::new().unwrap();
        controller.synchronize(&view).unwrap();
        let barrier = Arc::new(Barrier::new(13));
        let (send, receive) = mpsc::channel();
        std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for worker in 0..12 {
                let mut view = view.clone();
                let barrier = barrier.clone();
                let send = send.clone();
                workers.push(scope.spawn(move || {
                    let mut e = Executor::new().unwrap();
                    let mut state = canaries(worker);
                    assert_eq!(
                        e.run(&mut state, &mut view, Duration::from_millis(5))
                            .unwrap()
                            .reason,
                        ExitReason::Yield
                    );
                    let expected = state.clone();
                    let captures = e.captures.get();
                    let upper = e.upper.root.gpa();
                    let lower = e.space().tables.root();
                    send.send(e.interrupt.clone()).unwrap();
                    barrier.wait();
                    assert_eq!(
                        e.run(&mut state, &mut view, Duration::from_secs(10))
                            .unwrap()
                            .reason,
                        ExitReason::Yield
                    );
                    assert_eq!(
                        e.captures.get() - captures,
                        1,
                        "only final scheduler exit exports the EL0 bank"
                    );
                    assert_eq!(
                        state, expected,
                        "31 GPR/32 SIMD/NZCV/FPCR/FPSR/TLS canaries"
                    );
                    assert_eq!(upper, e.upper.root.gpa());
                    assert_eq!(lower, e.space().tables.root());
                    (
                        upper,
                        lower,
                        e.interrupt
                            .tlb_kicks
                            .load(std::sync::atomic::Ordering::Relaxed),
                    )
                }));
            }
            let interrupts: Vec<_> = (0..12).map(|_| receive.recv().unwrap()).collect();
            barrier.wait();
            for round in 0..96 {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !interrupts.iter().all(|cpu| cpu.requests.running()) {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_micros(50));
                }
                let address = LIVE + (round / 3) * 65536;
                let length = if round & 1 == 0 { PAGE as u64 } else { 65536 };
                controller
                    .map_page(&mut view, address, Access::Write)
                    .unwrap();
                let before = space.tables.generation();
                memory
                    .edit_anonymous_live(
                        address,
                        length,
                        match round % 3 {
                            0 => AnonymousEdit::Discard,
                            1 => AnonymousEdit::Protect(trames_memory::Permissions::R),
                            _ => AnonymousEdit::Unmap,
                        },
                    )
                    .unwrap()
                    .unwrap();
                assert!(space.tables.generation() > before);
                if round % 3 == 1 {
                    memory
                        .edit_anonymous_live(
                            address,
                            length,
                            AnonymousEdit::Protect(trames_memory::Permissions::RW),
                        )
                        .unwrap()
                        .unwrap();
                }
            }
            for cpu in interrupts {
                trames_execution::ExecutionInterrupt::request_exit(&*cpu);
            }
            let results: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
            assert_eq!(
                results
                    .iter()
                    .map(|r| r.0)
                    .collect::<std::collections::BTreeSet<_>>()
                    .len(),
                12
            );
            assert!(results.iter().all(|r| r.1 == space.tables.root()));
            assert!(results.iter().map(|r| r.2).sum::<usize>() > 0);
        });
        assert_eq!(space.tables.retired_count(), 0);
    }
    #[test]
    #[ignore = "requires real Linux/aarch64 KVM; run under BOTH smccc and mmio"]
    fn pooled_fd_retains_its_private_upper_controls_for_its_native_lifetime() {
        let (mut memory, mut registry) = loop_memory();
        let mut expected = None;
        for _ in 0..128 {
            let mut e = Executor::new().unwrap();
            let identity = (e.id, e.upper.root.gpa(), e._vectors.gpa(), e.mailbox.gpa());
            assert_eq!(*expected.get_or_insert(identity), identity);
            let mut view = memory.parallel_view(&mut registry).unwrap();
            view.enable_hardware();
            let mut state = canaries(0);
            assert_eq!(
                e.run(&mut state, &mut view, Duration::from_millis(2))
                    .unwrap()
                    .reason,
                ExitReason::Yield
            );
        }
    }
    #[test]
    #[ignore = "requires real Linux/aarch64 KVM; run under BOTH smccc and mmio"]
    fn no_present_arm_leaf_means_no_native_kick_or_tlbi_generation() {
        use trames_memory::parallel::AnonymousEdit;
        const LIVE: u64 = 0x200000;
        let (mut memory, mut registry) = loop_memory();
        memory
            .map(LIVE, BLOCK, trames_memory::Permissions::RW)
            .unwrap();
        SharedSpace::prepare(&mut memory, &mut registry).unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let space = view.mm().execution_state::<SharedSpace>().unwrap();
        let interrupt = crate::deadline::Interrupt::new().unwrap();
        let _probe = space.tlb.register(4096, &interrupt);
        let _running = interrupt.requests.enter().unwrap();
        let generation = space.tables.generation();
        view.write_array(LIVE, 17u64.to_le_bytes()).unwrap();
        memory
            .edit_anonymous_live(LIVE, PAGE as u64, AnonymousEdit::Discard)
            .unwrap()
            .unwrap();
        view.refresh_mappings();
        assert_eq!(view.read_array::<8>(LIVE).unwrap(), [0; 8]);
        memory
            .edit_anonymous_live(LIVE, PAGE as u64, AnonymousEdit::Unmap)
            .unwrap()
            .unwrap();
        view.refresh_mappings();
        assert_eq!(view.read_array::<8>(LIVE), Err(MemoryError::Unmapped(LIVE)));
        assert_eq!(space.tables.generation(), generation);
        assert_eq!(
            interrupt
                .tlb_kicks
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
    }
    #[test]
    #[ignore = "requires real Linux/aarch64 KVM; run under BOTH smccc and mmio"]
    fn a_private_upper_fault_cannot_hit_a_populated_last_user_shard() {
        use trames_memory::{parallel::Registry, Memory, Permissions};
        let lower = VECTOR & 0x0000_ffff_ffff_f000;
        let mut memory = Memory::default();
        memory.map(lower, PAGE as u64, Permissions::RX).unwrap();
        let mut registry = Registry::default();
        SharedSpace::prepare(&mut memory, &mut registry).unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        let mut e = Executor::new().unwrap();
        e.synchronize(&view).unwrap();
        e.map_page(&mut view, lower, Access::Execute).unwrap();
        assert!(e
            .space()
            .tables
            .lock(lower)
            .satisfies(lower, Access::Execute));
        assert!(matches!(e.map_page(&mut view,VECTOR,Access::Execute),
            Err(super::super::EngineError::Memory(MemoryError::AddressRange(address)))
            if address == VECTOR & 0x00ff_ffff_ffff_ffff));
    }
}
