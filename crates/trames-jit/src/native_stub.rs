// SPDX-License-Identifier: GPL-3.0-or-later
//! Frozen-code native prefix terminal. Registry still authorizes the complete
//! five-word transport before effects; no speculative RET read or inline effect.
use trames_engine::CpuFault;
use trames_memory::{CpuMemory, PAGE_SIZE};
#[derive(Clone, Copy)]
pub(super) struct Stub {
    module: u64,
    function: u64,
}
impl Stub {
    pub(super) fn compile(
        memory: &impl CpuMemory,
        pc: u64,
        limit: u64,
        mode: u8,
        enabled: bool,
    ) -> Result<Option<Self>, CpuFault> {
        if !enabled || mode & 8 == 0 || limit < 4 || pc & (PAGE_SIZE - 1) > PAGE_SIZE - 16 {
            return Ok(None);
        }
        let first = memory
            .fetch_u32(pc)
            .map_err(|error| CpuFault::Memory { pc, error })?;
        if first & !0x001f_ffe0 != 0xd2800010 {
            return Ok(None);
        }
        let Ok(second) = memory.fetch_u32(pc + 4) else {
            return Ok(None);
        };
        if second != 0xf2a00030 {
            return Ok(None);
        }
        let Ok(third) = memory.fetch_u32(pc + 8) else {
            return Ok(None);
        };
        if third & !0x001f_ffe0 != 0xd2800011 {
            return Ok(None);
        }
        if memory.fetch_u32(pc + 12).ok() != Some(0xd44a8a40) {
            return Ok(None);
        }
        Ok(Some(Self {
            module: 0x10000 | u64::from((first >> 5) & 0xffff),
            function: u64::from((third >> 5) & 0xffff),
        }))
    }
    pub(super) fn prepare(self, cpu: &mut trames_interpreter::Cpu, pc: u64) {
        cpu.set_x(16, self.module);
        cpu.set_x(17, self.function);
        cpu.pc = pc + 12;
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Cache, Exit, MemoryOps};
    use trames_engine::Cpu as _;
    use trames_execution::Registers;
    use trames_memory::{Memory, Permissions, PAGE_SIZE};
    fn code(at: u64, ret: bool) -> Memory {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        for (i, word) in [0xd2800030u32, 0xf2a00030, 0xd2800071, 0xd44a8a40]
            .iter()
            .enumerate()
        {
            m.write_array(at + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        if ret {
            m.write_array(at + 16, 0xd65f03c0u32.to_le_bytes()).unwrap();
        }
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        m
    }
    #[test]
    fn native_prefix_never_fetches_an_unreached_ret_page() {
        let mut m = code(0x1ff0, false);
        let mut cpu = trames_interpreter::Cpu::new(0x1ff0, 0x4000);
        cpu.set_native_calls(true);
        let mut cache = Cache::default();
        let out = cache.execute(&mut cpu, &mut m, 4).unwrap();
        assert!(matches!(out.exit, Exit::NativeCall));
        assert_eq!(
            (out.instructions, cpu.pc, cpu.x(16), cpu.x(17)),
            (3, 0x1ffc, 0x10001, 3)
        );
        let node = cache
            .nodes
            .iter()
            .flatten()
            .find(|node| node.key.0 == 0x1ff0)
            .unwrap();
        assert!(matches!(
            node.memory.as_deref(),
            Some(MemoryOps::NativeStub(_))
        ));
        assert_eq!(node.instructions(), 4, "pending HLT requires one credit");
    }
    #[test]
    fn prefix_terminal_matches_all_short_credits_options_and_unsupported_calls() {
        for enabled in [false, true] {
            for allowed in [false, true] {
                for budget in 0..=8 {
                    let mut m = code(0x1000, true);
                    let mut other = m.clone();
                    let mut cpu = crate::Cpu::new(0x1000, 0x4000);
                    let mut reference = trames_interpreter::Cpu::new(0x1000, 0x4000);
                    cpu.set_native_calls(allowed);
                    reference.set_native_calls(allowed);
                    for i in 0..31 {
                        cpu.set_x(i, 0x12340000 + i as u64);
                        reference.set_x(i, 0x12340000 + i as u64);
                    }
                    let options = trames_engine::ExecutionOptions {
                        native_stub_fusion: enabled,
                        statistics: false,
                        ..Default::default()
                    };
                    cpu.set_execution_options(options);
                    reference.set_execution_options(options);
                    let mut engine = crate::Engine::default();
                    let actual = cpu.run_slice(&mut engine, &mut m, budget);
                    let expected = reference.run_slice(&mut other, budget);
                    assert_eq!(
                        format!("{actual:?}"),
                        format!("{expected:?}"),
                        "enabled={enabled} allowed={allowed} budget={budget}"
                    );
                    assert_eq!(cpu.architectural_state(), reference.architectural_state());
                    assert_eq!(cpu.fault_retired(), reference.fault_retired());
                    if budget >= 4 {
                        assert_eq!(
                            engine.native.nodes.iter().flatten().any(|node| matches!(
                                node.memory.as_deref(),
                                Some(MemoryOps::NativeStub(_))
                            )),
                            enabled
                        );
                    }
                }
            }
        }
    }
    #[test]
    fn prefix_cache_revalidates_code_and_disabling_the_option_removes_terminals() {
        let mut m = code(0x1000, true);
        let mut cpu = crate::Cpu::new(0x1000, 0x4000);
        cpu.set_native_calls(true);
        let mut engine = crate::Engine::default();
        for (function, enabled) in [(3u32, true), (4, true), (5, false), (6, true)] {
            m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
            m.write_array(0x1008, (0xd2800011 | (function << 5)).to_le_bytes())
                .unwrap();
            m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
            cpu.set_pc(0x1000);
            cpu.set_execution_options(trames_engine::ExecutionOptions {
                native_stub_fusion: enabled,
                statistics: false,
                ..Default::default()
            });
            assert!(
                matches!(cpu.run_slice(&mut engine, &mut m, 8), trames_engine::SliceOutcome::NativeCall { instructions: 3, function: actual, .. } if actual==u64::from(function))
            );
            assert_eq!(
                engine
                    .native
                    .nodes
                    .iter()
                    .flatten()
                    .any(|node| matches!(node.memory.as_deref(), Some(MemoryOps::NativeStub(_)))),
                enabled
            );
        }
    }
}
