// SPDX-License-Identifier: GPL-3.0-or-later
//! EL0 backend for Session. Only architectural exits cross this boundary.
use super::{
    session::{faulted, Page, PREEMPT},
    DIRECT,
};
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
use core::{arch::asm, mem::offset_of};
use trames_engine::{Cpu, CpuFault, DecodeStats, SliceOutcome};
use trames_execution::{
    Aarch64Abi, Aarch64State as State, ExecutionArchitecture, Features, Registers,
};
use trames_memory::{
    parallel::{Registry, View},
    Access, ExecutionState, HardwarePublication, HardwareStorage, HardwareWrites, Memory,
    MemoryError,
};
use trames_shared::spin::SpinLock;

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
pub struct User(State);
impl Registers for User {
    fn pc(&self) -> u64 {
        self.0.pc
    }
    fn x(&self, i: usize) -> u64 {
        self.0.x(i)
    }
    fn set_x(&mut self, i: usize, x: u64) {
        self.0.set_x(i, x)
    }
}
const _: () = assert!(
    offset_of!(State, registers) == 0
        && offset_of!(State, sp) == 248
        && offset_of!(State, pc) == 256
        && offset_of!(State, nzcv) == 264
        && offset_of!(State, tpidr_el0) == 272
);

#[repr(C, align(16))]
struct Fp {
    q: [u128; 32],
    control: u64,
    status: u64,
}
unsafe extern "C" {
    fn enter_el0(state: *mut State, fp: *mut Fp, trap: *mut [u64; 2]);
}

// Memory owns its table and hardware pins. Fork creates a new Space,
// CLONE_VM reuses the original. Never carry a guard into EL0 or allocation.
struct Space(SpinLock<Option<Tables>>);
impl ExecutionState for Space {
    fn invalidate_instructions(&self) {
        sync_code();
    }
}
fn sync_code() {
    // SAFETY: only this CPU executes this mm.
    unsafe { asm!("dsb ish", "ic iallu", "dsb ish", "isb", options(nostack)) }
}

// The single CPU reserves ASID 0 for the empty root and 1 for the
// current user mm. Flush that ASID before reuse, never the kernel TLB.
const USER_ASID: u64 = 1 << 48;
static CURRENT: AtomicU64 = AtomicU64::new(0);
fn invalidate_user() {
    // SAFETY: TTBR0 is detached. All EL0 entries are non-global.
    unsafe {
        asm!("dsb ishst", "tlbi aside1, {}", "dsb ish", "isb", in(reg)USER_ASID, options(nostack))
    }
}

struct Tables {
    pages: Vec<Page>,
    loans: Vec<Arc<dyn HardwareStorage>>,
    writes: HardwareWrites,
    version: u64,
    publication: HardwarePublication,
}
impl Tables {
    fn new(view: &View) -> Result<Self, MemoryError> {
        Ok(Self {
            pages: alloc::vec![Page::new()?],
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
    fn activate(&self) {
        let ipa = self.pages[0].physical_address();
        if CURRENT.load(Relaxed) != ipa {
            invalidate_user();
            CURRENT.store(ipa, Relaxed);
        }
        // SAFETY: interrupts masked, TTBR0 was empty. All retained leaves
        // have just been checked under the current mapping read scope.
        unsafe {
            asm!("dsb ishst","msr ttbr0_el1, {}","isb",in(reg) (ipa | USER_ASID),options(nostack))
        }
    }
    fn fault(&mut self, view: &View, va: u64, access: Access) -> Result<(), MemoryError> {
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
        // Valid 4 KiB page, normal memory, inner shareable, AF, nG, PXN.
        let mut leaf = grant.owner.physical_address() | 0xf03 | (1 << 53);
        if p.read {
            leaf |= 1 << 6;
        }
        if !grant.info.writable {
            leaf |= 1 << 7;
        }
        if !p.execute {
            leaf |= 1 << 54;
        }
        self.loans.try_reserve(1).map_err(|_| MemoryError::Limit)?;
        self.pages.try_reserve(3).map_err(|_| MemoryError::Limit)?;
        let mut table = self.pages[0].pointer().cast::<u64>();
        // SAFETY: all descriptors come from this owner. EL0 cannot map a
        // translation table. Break before making a writable replacement.
        unsafe {
            for shift in [39, 30, 21] {
                let slot = table.add(((va >> shift) & 511) as usize);
                let mut descriptor = slot.read_volatile();
                if descriptor == 0 {
                    let page = Page::new()?;
                    descriptor = page.physical_address() | 3;
                    self.pages.push(page);
                    slot.write_volatile(descriptor);
                }
                table = (DIRECT + (descriptor & !4095)) as *mut u64;
            }
            let slot = table.add(((va >> 12) & 511) as usize);
            self.writes.replace(va & !4095, grant.write);
            self.loans.push(grant.owner);
            if slot.read_volatile() != 0 {
                slot.write_volatile(0);
                asm!("dsb ishst","tlbi vae1, {}","dsb ish","isb", in(reg) USER_ASID | (va >> 12),options(nostack));
            }
            slot.write_volatile(leaf);
            asm!("dsb ishst", "isb", options(nostack));
            if p.execute {
                sync_code();
            }
        }
        Ok(())
    }
}
impl Drop for Tables {
    fn drop(&mut self) {
        if CURRENT.load(Relaxed) == self.pages[0].physical_address() {
            invalidate_user();
            CURRENT.store(0, Relaxed);
        }
    }
}
impl User {
    fn enter(&mut self, view: &View) -> Result<SliceOutcome, MemoryError> {
        let space = view
            .execution_state::<Space>()
            .ok_or(MemoryError::InvalidRange)?;
        let saved = space.0.try_lock(&PREEMPT, 0).unwrap().take();
        let mut tables = match saved.filter(|old| old.current(view)) {
            Some(saved) => saved,
            None => Tables::new(view)?,
        };
        tables.writes.publish(view)?;
        tables.activate();
        let result = self.execute(view, &mut tables);
        // SAFETY: return to the reserved, empty root before handing the mm
        // back to Session. No stale translation is accessible under ASID 0.
        unsafe { asm!("msr ttbr0_el1, xzr", "isb", options(nostack)) }
        *space.0.try_lock(&PREEMPT, 0).unwrap() = Some(tables);
        result
    }
    fn execute(&mut self, view: &View, tables: &mut Tables) -> Result<SliceOutcome, MemoryError> {
        let mut fp = Fp {
            q: self.0.vectors,
            control: self.0.fpcr.into(),
            status: self.0.fpsr.into(),
        };
        loop {
            let mut trap = [0; 2];
            // SAFETY: assembly consumes the three exclusive images only for
            // this call. All registers are restored before resuming Rust.
            unsafe { enter_el0(&mut self.0, &mut fp, &mut trap) }
            let [esr, far] = trap;
            if esr == u64::MAX {
                time::wake();
                super::session::preempted();
                self.save(&fp);
                return Ok(SliceOutcome::Yield { instructions: 0 });
            }
            let access = match esr >> 26 {
                0x20 => Access::Execute,
                0x24 if esr & 64 != 0 => Access::Write,
                0x24 => Access::Read,
                _ => {
                    self.save(&fp);
                    return Ok(match esr >> 26 {
                        0x15 => SliceOutcome::Syscall { instructions: 0 },
                        0x3c => SliceOutcome::Fault(CpuFault::Trap {
                            pc: self.0.pc,
                            instruction: 0,
                            signal: 5,
                            code: 1,
                        }),
                        _ => SliceOutcome::Fault(CpuFault::Instruction {
                            pc: self.0.pc,
                            instruction: 0,
                        }),
                    });
                }
            };
            let va = far & 0x00ff_ffff_ffff_ffff;
            faulted();
            let result = match esr & 63 {
                4..=7 | 12..=15 if va < 1 << 48 => tables.fault(view, va, access),
                33 => Err(MemoryError::Alignment(va)),
                _ => Err(MemoryError::Unmapped(va)),
            };
            if let Err(error) = result {
                super::session::diagnostic(format_args!(
                    "pc={:#x} esr={esr:#x} va={va:#x} {error:?}",
                    self.0.pc
                ));
                self.save(&fp);
                return Err(error);
            }
        }
    }
    fn save(&mut self, fp: &Fp) {
        self.0.vectors = fp.q;
        self.0.fpcr = fp.control as u32;
        self.0.fpsr = fp.status as u32;
    }
    fn failed(&self, error: MemoryError) -> SliceOutcome {
        SliceOutcome::Fault(CpuFault::Memory {
            pc: self.0.pc,
            error,
        })
    }
}
impl Cpu for User {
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
        // Session's wall, monotonic and boot samples use this same CNTVCT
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
    const FEATURES: Features = Features {
        hwcap: 3,
        hwcap2: 0,
    };
    const FEATURE_NAMES: &'static str = "fp asimd";
    const EXACT_INSTRUCTIONS: bool = false;
    fn new(pc: u64, sp: u64) -> Self {
        Self(Aarch64Abi::initial_state(pc, sp))
    }
    fn sp(&self) -> u64 {
        self.0.sp
    }
    fn set_sp(&mut self, v: u64) {
        self.0.sp = v
    }
    fn set_pc(&mut self, v: u64) {
        self.0.pc = v
    }
    fn set_tls(&mut self, v: u64) {
        self.0.tpidr_el0 = v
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
            Ok::<_, MemoryError>(Arc::new(Space(SpinLock::new(None))))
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
            Err(_) => SliceOutcome::Fault(CpuFault::Host(
                "concurrent mapping in single CPU boot".into(),
            )),
        }
    }
}
