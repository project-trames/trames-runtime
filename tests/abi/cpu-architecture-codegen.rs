// SPDX-License-Identifier: GPL-3.0-or-later
//! Compare the actual ARM engine's new generic contract to its direct methods.
use trames_execution::{Aarch64Abi, Aarch64State, ArchitecturalState};
use trames_interpreter::Cpu;

#[no_mangle]
pub fn cpu_checkpoint_aarch64(cpu: &Cpu) -> Aarch64State {
    <Cpu as trames_engine::Cpu<Aarch64Abi>>::architectural_state(cpu)
}
#[no_mangle]
pub fn baseline_cpu_checkpoint_aarch64(cpu: &Cpu) -> Aarch64State {
    cpu.architectural_state()
}
#[no_mangle]
pub fn context_result_aarch64(state: &mut Aarch64State, result: u64) {
    state.set_syscall_result(result);
}
#[no_mangle]
pub fn baseline_context_result_aarch64(state: &mut Aarch64State, result: u64) {
    state.registers[0] = result;
}

#[no_mangle]
pub fn cpu_syscall_roles_aarch64(cpu: &mut Cpu, number: u64, args: [u64; 6], result: u64) -> u64 {
    use trames_execution::SyscallRegisters;
    cpu.set_syscall_number(number);
    for (i, value) in args.into_iter().enumerate() {
        cpu.set_syscall_argument(i, value);
    }
    cpu.set_syscall_result(result);
    cpu.syscall_number()
}
#[no_mangle]
pub fn baseline_cpu_syscall_roles_aarch64(
    cpu: &mut Cpu,
    number: u64,
    args: [u64; 6],
    result: u64,
) -> u64 {
    use trames_execution::Registers;
    cpu.set_x(8, number);
    for (i, value) in args.into_iter().enumerate() {
        cpu.set_x(i, value);
    }
    cpu.set_x(0, result);
    cpu.x(8)
}

#[no_mangle]
pub fn cpu_single_step_aarch64(fault: &trames_engine::CpuFault) -> bool {
    fault.is_single_step()
}
#[no_mangle]
pub fn baseline_cpu_single_step_aarch64(fault: &trames_engine::CpuFault) -> bool {
    matches!(
        fault,
        trames_engine::CpuFault::Trap {
            signal: 5,
            code: 2,
            ..
        }
    )
}
