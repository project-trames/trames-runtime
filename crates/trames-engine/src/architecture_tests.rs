// SPDX-License-Identifier: GPL-3.0-or-later
//! Contract checks only: these fixtures execute no guest instructions.
use super::*;
use alloc::rc::Rc;
use alloc::string::ToString;
use trames_execution::{ArchitecturalState, Features, X86_64Abi, X86_64Features};

#[derive(Default)]
struct LocalEngine {
    _thread_local: Rc<()>,
}
#[derive(Clone)]
struct ContextCpu<A: ExecutionArchitecture> {
    state: A::State,
}
impl<A: ExecutionArchitecture> Default for ContextCpu<A> {
    fn default() -> Self {
        Self {
            state: A::initial_state(0, 0),
        }
    }
}
macro_rules! contract_cpu {
    ($abi:ty, $features:expr) => {
        impl Cpu<$abi> for ContextCpu<$abi> {
            type Engine = LocalEngine;
            const FEATURES: <$abi as ExecutionArchitecture>::Features = $features;
            const FEATURE_NAMES: &'static str = "contract fixture";
            const EXACT_INSTRUCTIONS: bool = false;
            fn new(pc: u64, sp: u64) -> Self {
                Self {
                    state: <$abi>::initial_state(pc, sp),
                }
            }
            fn sp(&self) -> u64 {
                self.state.stack_pointer()
            }
            fn set_sp(&mut self, value: u64) {
                self.state.set_stack_pointer(value);
            }
            fn set_pc(&mut self, value: u64) {
                self.state.set_program_counter(value);
            }
            fn set_tls(&mut self, value: u64) {
                self.state.set_thread_pointer(value);
            }
            fn architectural_state(&self) -> <$abi as ExecutionArchitecture>::State {
                self.state.clone()
            }
            fn restore_architectural_state(
                &mut self,
                state: &<$abi as ExecutionArchitecture>::State,
            ) {
                self.state.clone_from(state);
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
            fn run(&mut self, _: &mut Self::Engine, _: &mut Memory, _: u64) -> SliceOutcome<$abi> {
                SliceOutcome::Yield { instructions: 0 }
            }
            fn run_parallel(
                &mut self,
                _: &mut Self::Engine,
                _: &mut View,
                _: u64,
            ) -> SliceOutcome<$abi> {
                SliceOutcome::Yield { instructions: 0 }
            }
        }
    };
}
contract_cpu!(
    Aarch64Abi,
    Features {
        hwcap: 0,
        hwcap2: 0
    }
);
contract_cpu!(X86_64Abi, X86_64Features);

#[test]
fn cpu_checkpoints_and_features_follow_the_static_architecture_without_arm_registers() {
    fn movable<T: Send>() {}
    movable::<ContextCpu<Aarch64Abi>>();
    movable::<ContextCpu<X86_64Abi>>();
    let mut x86 = <ContextCpu<X86_64Abi> as Cpu<X86_64Abi>>::new(0x400001, 0x700000);
    let mut state = x86.architectural_state();
    state.regs.rbx = 0xfeed;
    state.fp.0[160..176].fill(0xab);
    state.gs_base = 0x1234;
    x86.restore_architectural_state(&state);
    x86.set_tls(0x500000);
    state.fs_base = 0x500000;
    assert_eq!(x86.architectural_state(), state);
    assert_eq!(x86.sp(), 0x700000);
    assert_eq!(
        <ContextCpu<X86_64Abi> as Cpu<X86_64Abi>>::features(),
        X86_64Features
    );
    assert_eq!(
        core::mem::size_of::<ContextCpu<Aarch64Abi>>(),
        core::mem::size_of::<trames_execution::Aarch64State>()
    );
    assert_eq!(
        core::mem::size_of::<ContextCpu<X86_64Abi>>(),
        core::mem::size_of::<trames_execution::X86_64UserState>()
    );
}

#[test]
fn exception_metadata_does_not_require_an_arm_instruction_word() {
    let fault = CpuFault::<X86_64Abi>::Exception(trames_execution::X86_64Exception {
        pc: 0x400003,
        vector: 14,
        error_code: 7,
        address: Some(0x700000),
        signal: 11,
        code: 2,
    });
    assert!(fault.pending_page().is_none());
    assert!(fault.to_string().contains("CPU exception 14"));
    assert!(fault.to_string().contains("error 0x7"));
    assert!(!fault.is_single_step());
    assert!(
        CpuFault::<X86_64Abi>::Exception(trames_execution::X86_64Exception {
            pc: 0x400003,
            vector: 1,
            error_code: 0,
            address: None,
            signal: 5,
            code: 2
        })
        .is_single_step()
    );
}

#[test]
fn arm_execution_returns_keep_their_pre_generic_layout() {
    assert_eq!(core::mem::size_of::<CpuFault>(), 32);
    assert_eq!(core::mem::size_of::<SliceOutcome>(), 40);
}
