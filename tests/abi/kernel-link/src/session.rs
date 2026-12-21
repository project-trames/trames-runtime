// SPDX-License-Identifier: GPL-3.0-or-later
//! Test CPU emits two traps. ELF setup, argument and ABI handling, worker
//! dispatch, Linux syscalls, task exit and final collection are production.
use trames_engine::{Cpu, DecodeStats, SliceOutcome};
#[cfg(target_arch = "aarch64")]
use trames_execution::Aarch64Abi as Abi;
#[cfg(target_arch = "x86_64")]
use trames_execution::X86_64Abi as Abi;
use trames_execution::{ArchitecturalState, ExecutionArchitecture, SyscallRegisters};
use trames_session::{MemoryLimits, Runtime, RuntimeOptions};
type State = <Abi as ExecutionArchitecture>::State;
#[derive(Clone, Default)]
struct Traps(State);
#[cfg(target_arch = "aarch64")]
impl trames_execution::Registers for Traps {
    fn pc(&self) -> u64 {
        self.0.pc
    }
    fn x(&self, i: usize) -> u64 {
        self.0.x(i)
    }
    fn set_x(&mut self, i: usize, x: u64) {
        self.0.set_x(i, x);
    }
}
#[cfg(target_arch = "x86_64")]
impl trames_execution::X86_64RegisterFile for Traps {
    fn general_registers(&self) -> &trames_execution::X86_64Registers {
        &self.0.regs
    }
    fn general_registers_mut(&mut self) -> &mut trames_execution::X86_64Registers {
        &mut self.0.regs
    }
    fn original_syscall(&self) -> u64 {
        self.0.orig_rax
    }
    fn set_original_syscall(&mut self, n: u64) {
        self.0.orig_rax = n;
    }
}
impl Traps {
    fn step(&mut self) -> SliceOutcome<Abi> {
        assert!(!crate::PREEMPT.disabled());
        #[cfg(target_arch = "aarch64")]
        let (getpid, exit, width) = (172, 94, 4);
        #[cfg(target_arch = "x86_64")]
        let (getpid, exit, width) = (39, 231, 2);
        let pc = ArchitecturalState::program_counter(&self.0);
        if pc == 0x1078 {
            self.set_syscall_number(getpid);
        } else {
            assert_eq!(pc, 0x1078 + width);
            assert!(self.syscall_result() > 0 && self.syscall_result() <= i32::MAX as u64);
            self.set_syscall_number(exit);
            self.set_syscall_argument(0, 37);
        }
        self.set_pc(pc + width);
        SliceOutcome::Syscall { instructions: 1 }
    }
}
impl Cpu<Abi> for Traps {
    type Access = trames_memory::TaskMemory;
    type Engine = ();
    type Options = ();
    #[cfg(target_arch = "aarch64")]
    const FEATURES: trames_execution::Features = trames_execution::Features {
        hwcap: 0,
        hwcap2: 0,
    };
    #[cfg(target_arch = "x86_64")]
    const FEATURES: trames_execution::X86_64Features = trames_execution::X86_64Features;
    const FEATURE_NAMES: &'static str = "session fixture";
    const EXACT_INSTRUCTIONS: bool = true;
    fn initialize_mm(memory: &mut trames_memory::Memory) -> Result<(), trames_memory::MemoryError> {
        memory.prepare_hardware()
    }
    fn new(pc: u64, sp: u64) -> Self {
        Self(Abi::initial_state(pc, sp))
    }
    fn sp(&self) -> u64 {
        self.0.stack_pointer()
    }
    fn set_sp(&mut self, sp: u64) {
        self.0.set_stack_pointer(sp);
    }
    fn set_pc(&mut self, pc: u64) {
        self.0.set_program_counter(pc);
    }
    fn set_tls(&mut self, tls: u64) {
        self.0.set_thread_pointer(tls);
    }
    fn architectural_state(&self) -> State {
        self.0.clone()
    }
    fn restore_architectural_state(&mut self, state: &State) {
        self.0.clone_from(state);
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
    fn run_resident(
        &mut self,
        _: &mut (),
        _: &mut trames_memory::TaskMemory,
        _: bool,
        _: &impl trames_engine::SliceControl,
    ) -> SliceOutcome<Abi> {
        self.step()
    }
}
pub fn probe(elf: &[u8]) {
    let options = RuntimeOptions {
        memory_limits: MemoryLimits::configured(None, Some(128 << 20)).unwrap(),
        ..Default::default()
    };
    let mut runtime = Runtime::<Traps>::load_with_options(
        elf,
        &["init".into()],
        &[],
        trames_vfs::Vfs::default(),
        options,
    )
    .unwrap();
    runtime.cpu_count = 1;
    let exit = runtime
        .run(&mut trames_linux::CapturedOutput::default(), 1000)
        .unwrap();
    assert_eq!(exit.code, 37);
}
