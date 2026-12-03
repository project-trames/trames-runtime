// SPDX-License-Identifier: GPL-3.0-or-later
//! Compile this consumer once per selected task graph; never execute guest code.
use trames_execution::SyscallRegisters;
use trames_kernel::{
    signal::{FrameCommit, FrameProgress, IoTask},
    GuestState,
};

#[no_mangle]
pub fn task_profile_arguments(state: &GuestState) -> [u64; 6] {
    state.syscall_arguments()
}
#[no_mangle]
pub fn baseline_task_profile_arguments(state: &GuestState) -> [u64; 6] {
    #[cfg(not(feature = "guest-amd64"))]
    {
        state.registers[..6].try_into().unwrap()
    }
    #[cfg(feature = "guest-amd64")]
    {
        let r = &state.regs;
        [r.rdi, r.rsi, r.rdx, r.r10, r.r8, r.r9]
    }
}
#[no_mangle]
pub fn task_profile_trace_update(task: &IoTask) -> Option<GuestState> {
    task.take_trace_update()
}
#[no_mangle]
pub fn task_profile_state_bytes() -> usize {
    std::mem::size_of::<GuestState>()
}
#[no_mangle]
pub fn task_profile_commit_bytes() -> usize {
    std::mem::size_of::<FrameCommit>()
}
#[no_mangle]
pub fn task_profile_progress_bytes() -> usize {
    std::mem::size_of::<FrameProgress>()
}
