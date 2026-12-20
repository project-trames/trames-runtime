// SPDX-License-Identifier: GPL-3.0-or-later
// Shared Hosted hardware fixture. Exercise both stale leaves with actual
// CPU writes, keeping the original worker, view and mm through the move.
use super::Cpu;
use trames_engine::{Cpu as _, SliceOutcome};
use trames_memory::{
    parallel::{AnonymousEdit, Registry},
    Access, CpuMemory, MappingProgress, Memory, MemoryError, Permissions,
    HARDWARE_MAPPING_CHUNK_SIZE as BLOCK, PAGE_SIZE as PAGE,
};

const CODE: u64 = 0x400000;

#[test]
#[cfg_attr(target_os = "linux", ignore = "requires native KVM")]
fn moving_two_populated_leaves_keeps_only_the_new_translation() {
    #[cfg(target_arch = "x86_64")]
    // incq (%rbx), mov $39,%eax, syscall
    let code = [0x48, 0xff, 0x03, 0xb8, 39, 0, 0, 0, 0x0f, 0x05];
    #[cfg(target_arch = "aarch64")]
    // ldr x0,[x10], add x0,x0,#1, str x0,[x10], svc #0
    let code: Vec<u8> = [0xf9400140u32, 0x91000400, 0xf9000140, 0xd4000001]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();

    let mut memory = Memory::new(trames_memory::ADDRESS_LIMIT as usize);
    memory.map(CODE, PAGE, Permissions::RW).unwrap();
    memory.write(CODE, &code).unwrap();
    memory.protect(CODE, PAGE, Permissions::RX).unwrap();
    const BASE: u64 = 1 << 32;
    const SRC: u64 = BASE + 3 * PAGE;
    const DST: u64 = BASE + 2 * BLOCK - PAGE;
    memory.map(BASE, BLOCK, Permissions::RW).unwrap();
    memory.map(BASE + BLOCK, BLOCK, Permissions::RW).unwrap();
    let mut registry = Registry::default();
    Cpu::prepare_hardware_memory(&mut memory, &mut registry).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::prepare_hardware_view(&mut view);
    let mut cpu = Cpu::new(CODE, 0x7fff_ffff_e000);
    let mut engine = super::Engine::default();
    let mut increment = |view: &mut trames_memory::parallel::View, at: u64| {
        let mut state = cpu.architectural_state();
        #[cfg(target_arch = "aarch64")]
        {
            state.registers[10] = at;
        }
        #[cfg(target_arch = "x86_64")]
        {
            state.regs.rbx = at;
        }
        cpu.restore_architectural_state(&state);
        cpu.set_pc(CODE);
        for _ in 0..64 {
            let step = cpu.run_scheduled(&mut engine, view, None, false);
            if !matches!(step, SliceOutcome::Yield { .. }) {
                return step;
            }
        }
        panic!("increment did not reach its syscall or page fault")
    };
    for address in [SRC, SRC, DST] {
        assert!(matches!(
            increment(&mut view, address),
            SliceOutcome::Syscall { .. }
        ));
    }
    let moved = memory.with_remap(SRC..SRC + PAGE, DST..DST + PAGE, true, |mut op| {
        op.remove_target()?;
        op.commit(None)
    });
    assert!(matches!(
        moved,
        Some(Ok(MappingProgress::Committed {
            value: Ok(()),
            completion: None
        }))
    ));
    view.refresh_mappings();
    assert!(matches!(
        increment(&mut view, DST),
        SliceOutcome::Syscall { .. }
    ));
    assert_eq!(view.read_u64(DST), Ok(3));
    assert!(matches!(
        increment(&mut view, SRC),
        SliceOutcome::Fault(trames_engine::CpuFault::Memory {
            error: MemoryError::Unmapped(SRC),
            ..
        })
    ));
    assert_eq!(
        view.check(SRC, 1, Access::Write),
        Err(MemoryError::Unmapped(SRC))
    );
    assert!(matches!(
        memory.edit_anonymous_live(
            SRC,
            PAGE,
            AnonymousEdit::Map {
                permissions: Permissions::RW,
                replace: false
            }
        ),
        Some(Ok(MappingProgress::Committed {
            completion: None,
            ..
        }))
    ));
    view.refresh_mappings();
    assert!(matches!(
        increment(&mut view, SRC),
        SliceOutcome::Syscall { .. }
    ));
    assert_eq!(view.read_u64(SRC), Ok(1));
    assert_eq!(view.read_u64(DST), Ok(3));
    drop(view);
    memory.commit_parallel().unwrap();
    assert_eq!(memory.read_u64(SRC), Ok(1));
    assert_eq!(memory.read_u64(DST), Ok(3));
}
