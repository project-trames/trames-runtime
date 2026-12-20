// SPDX-License-Identifier: GPL-3.0-or-later
// Shared Hosted hardware fixture. Exercise both stale leaves with actual
// CPU writes, keeping the original worker, view and mm through the move.
use super::Cpu;
use trames_engine::{Cpu as _, SliceOutcome};
use trames_memory::{
    parallel::Registry, Access, AnonymousEdit, CpuMemory, MappingProgress, Memory, MemoryError,
    Permissions, HARDWARE_MAPPING_CHUNK_SIZE as BLOCK, PAGE_SIZE as PAGE,
};

const CODE: u64 = 0x400000;

#[cfg(target_arch = "aarch64")]
use trames_execution::Aarch64Abi as Abi;
#[cfg(target_arch = "x86_64")]
use trames_execution::X86_64Abi as Abi;

fn memory_with_increment() -> Memory {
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
    memory
}

fn incrementer() -> impl FnMut(&mut trames_memory::parallel::View, u64) -> SliceOutcome<Abi> {
    let mut cpu = Cpu::new(CODE, 0x7fff_ffff_e000);
    let mut engine = super::Engine::default();
    move |view, at| {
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
    }
}

#[test]
#[cfg_attr(target_os = "linux", ignore = "requires native KVM")]
#[cfg_attr(
    target_os = "macos",
    ignore = "requires signed HVF runner (tests/native/hvf-remap.py)"
)]
fn moving_two_populated_leaves_keeps_only_the_new_translation() {
    let mut memory = memory_with_increment();
    const BASE: u64 = 1 << 32;
    const SRC: u64 = BASE + 3 * PAGE;
    const DST: u64 = BASE + 2 * BLOCK - PAGE;
    memory.map(BASE, BLOCK, Permissions::RW).unwrap();
    memory.map(BASE + BLOCK, BLOCK, Permissions::RW).unwrap();
    let mut registry = Registry::default();
    Cpu::prepare_hardware_memory(&mut memory, &mut registry).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::prepare_hardware_view(&mut view);
    let mut increment = incrementer();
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

#[test]
#[cfg_attr(target_os = "linux", ignore = "requires native KVM")]
#[cfg_attr(
    target_os = "macos",
    ignore = "requires signed HVF runner (tests/native/hvf-remap.py)"
)]
fn later_protection_edit_cannot_mask_cow_on_a_retained_writable_translation() {
    use std::sync::Arc;
    use trames_memory::{CgroupMemoryTarget, MemoryCgroup};

    const WORD: u64 = 2 * BLOCK + CODE;
    const OTHER: u64 = WORD + BLOCK;
    let paid = MemoryCgroup::new(None);
    paid.set_limit(4 * PAGE as usize);
    let writer = MemoryCgroup::new(None);
    writer.set_limit(0);
    let target = Arc::new(CgroupMemoryTarget::default());
    let _scope = target.scope();
    target.set(Some(paid));
    let mut memory = memory_with_increment();
    for base in [WORD, OTHER] {
        memory.map(base, PAGE, Permissions::RW).unwrap();
    }
    let mut registry = Registry::default();
    Cpu::prepare_hardware_memory(&mut memory, &mut registry).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::prepare_hardware_view(&mut view);
    let mut increment = incrementer();
    assert!(matches!(
        increment(&mut view, WORD),
        SliceOutcome::Syscall { .. }
    ));
    let before = view.mm().hardware_generation();
    let domain = view.mm().hardware_publication().identity().0;
    // A retained parent has no ordinary fork_epoch rebuild. This CPU still
    // has its writable PTE. A later unrelated delta cannot validate that PTE.
    let child = memory.try_fork().unwrap();
    assert_eq!(child.read_u64(WORD), Ok(1));
    assert_ne!(before, view.mm().hardware_generation());
    drop(view);
    memory.commit_parallel().unwrap();
    memory.protect(OTHER, PAGE, Permissions::R).unwrap();
    target.set(Some(writer.clone()));
    Cpu::prepare_hardware_memory(&mut memory, &mut registry).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::prepare_hardware_view(&mut view);
    assert_eq!(view.mm().hardware_publication().identity().0, domain);
    assert!(matches!(
        view.mm().hardware_mapping_delta(before),
        Err(trames_memory::HardwareMappingReset::Cow)
    ));
    let denied = increment(&mut view, WORD);
    assert!(
        matches!(
            denied,
            SliceOutcome::Fault(trames_engine::CpuFault::Memory {
                error: MemoryError::Limit,
                ..
            })
        ),
        "{denied:?}"
    );
    assert_eq!(view.read_u64(WORD), Ok(1));
    assert_eq!(writer.current(), 0);
    writer.set_limit(PAGE as usize);
    assert!(matches!(
        increment(&mut view, WORD),
        SliceOutcome::Syscall { .. }
    ));
    assert_eq!(writer.current(), PAGE as usize);
    drop(view);
    memory.commit_parallel().unwrap();
    assert_eq!(memory.read_u64(WORD), Ok(2));
    assert_eq!(child.read_u64(WORD), Ok(1));
}
