// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use alloc::sync::Arc;
use trames_memory::{
    CgroupMemoryKind, CgroupMemoryTarget, CgroupPageCharge, CgroupReclaim, MemoryCgroup, PageWait,
};
struct Held(Arc<PageWait>);
impl CgroupReclaim for Held {
    fn reclaim(&self, _: &MemoryCgroup, _: usize) -> usize {
        0
    }
    fn writeback(&self, _: &Arc<MemoryCgroup>, _: usize) -> Option<Arc<PageWait>> {
        (!self.0.ready()).then(|| self.0.clone())
    }
}
#[test]
fn stack_entropy_pointers_and_completed_page_writes_survive_allocation_pressure() {
    let group = MemoryCgroup::new(None);
    group.set_limit(2 * PAGE_SIZE as usize);
    let target = Arc::new(CgroupMemoryTarget::default());
    target.set(Some(group.clone()));
    let _scope = target.scope();
    let ballast = CgroupPageCharge::new(CgroupMemoryKind::File).unwrap();
    let held = Arc::new(Held(Arc::default()));
    ballast.register_reclaimer(&(held.clone() as Arc<dyn CgroupReclaim>));
    let mut elf = LoadedElf {
        abi: PhantomData,
        memory: Memory::new(2 * STACK_SIZE as usize),
        entry: 0x1000,
        phdr: None,
        phnum: 0,
        start_entry: 0x1000,
        interpreter_base: 0,
        code: (0x1000, 0x2000),
        data: (0, 0),
        brk_base: 0x2000,
    };
    let mut stack = InitialStack::new(
        &elf,
        &[vec![b'a'; PAGE_SIZE as usize + 30]],
        &[],
        &Default::default(),
        Features {
            hwcap: 0,
            hwcap2: 0,
        },
        &[],
        None,
    )
    .unwrap();
    let writes = stack.writes.clone();
    let Err(ImageError::Memory(MemoryError::Pending(fault))) = stack.run(&mut elf.memory) else {
        panic!("original stack pressure")
    };
    assert!(stack.written != 0);
    assert!(target.take_oom().is_none());
    target.set(Some(MemoryCgroup::new(None)));
    group.set_limit(8 * PAGE_SIZE as usize);
    assert!(
        fault.wait.ready(),
        "new max credits wake the retained allocation"
    );
    let sp = stack.run(&mut elf.memory).unwrap();
    assert_eq!(sp, stack.sp);
    for (address, bytes) in writes {
        let mut actual = vec![0; bytes.len()];
        elf.memory.read(address, &mut actual).unwrap();
        assert_eq!(actual, bytes);
    }
    assert_eq!(elf.memory.read_u64(sp).unwrap(), 1);
    drop(elf);
    assert_eq!(group.current(), PAGE_SIZE as usize);
    drop(ballast);
}

#[test]
fn amd64_stack_has_native_platform_auxv_and_sigreturn_without_arm_features() {
    let mut elf = LoadedElfFor::<X86_64Abi> {
        abi: PhantomData,
        memory: Memory::default(),
        entry: 0x200001,
        phdr: Some(0x200040),
        phnum: 2,
        start_entry: 0x200001,
        interpreter_base: 0,
        code: (0x200000, 0x201000),
        data: (0, 0),
        brk_base: 0x201000,
    };
    let sp = build_initial_stack_for(
        &mut elf,
        &[b"app".to_vec()],
        &[b"A=B".to_vec()],
        &Default::default(),
        X86_64Features,
        &[(33, 0x600000)],
        None,
    )
    .unwrap();
    assert_eq!(sp % 16, 0);
    assert_eq!(elf.memory.read_u64(sp).unwrap(), 1);
    let mut at = sp + 5 * 8;
    let mut auxv = alloc::collections::BTreeMap::new();
    loop {
        let key = elf.memory.read_u64(at).unwrap();
        let value = elf.memory.read_u64(at + 8).unwrap();
        if key == 0 {
            break;
        }
        auxv.insert(key, value);
        at += 16;
    }
    assert_eq!(elf.memory.read_array::<7>(auxv[&15]).unwrap(), *b"x86_64\0");
    assert_eq!(auxv[&16], 0);
    assert_eq!(auxv[&26], 0);
    assert_eq!(auxv[&51], 2048);
    assert_eq!(auxv[&9], elf.entry);
    assert_eq!(auxv[&33], 0x600000);
    assert_eq!(
        elf.memory.read_array::<9>(0x7fff_ffd0_0000).unwrap(),
        X86_64Abi::SIGRETURN
    );
    assert!(elf
        .memory
        .check(0x7fff_ffd0_0000, 1, trames_memory::Access::Write)
        .is_err());
}

#[test]
fn jit_va_limit_places_stack_trampoline_vdso_and_mmap_below_sixteen_gib() {
    let limit = 1 << 34;
    let mut elf = LoadedElf {
        abi: PhantomData,
        memory: Memory::default(),
        entry: 0x1000,
        phdr: None,
        phnum: 0,
        start_entry: 0x1000,
        interpreter_base: 0,
        code: (0x1000, 0x2000),
        data: (0, 0),
        brk_base: 0x2000,
    };
    elf.memory.set_va_limit(limit).unwrap();
    let mut stack = InitialStack::new(
        &elf,
        &[b"jit-test".to_vec()],
        &[b"A=B".to_vec()],
        &Default::default(),
        Features {
            hwcap: 0,
            hwcap2: 0,
        },
        &[],
        None,
    )
    .unwrap();
    let sp = stack.run(&mut elf.memory).unwrap();
    assert!(sp < limit);
    assert_eq!(elf.memory.read_u64(sp).unwrap(), 1);
    assert_eq!(
        elf.memory
            .read_array::<8>(stack.trampoline_address)
            .unwrap(),
        Aarch64Abi::SIGRETURN[..8]
    );
    let mut vdso = crate::vdso::Install::new(&elf.memory).unwrap();
    assert!(vdso.run(&mut elf.memory).unwrap() < limit);
    use crate::memory_abi::LinuxMemoryAbi;
    let reservation =
        Aarch64Abi::find_mapping(&elf.memory, 0x4000_0000_0000, PAGE_SIZE, 0).unwrap();
    assert!(reservation < limit);
    assert!(!Aarch64Abi::hint_available(
        &elf.memory,
        limit,
        PAGE_SIZE,
        0
    ));
    assert_eq!(elf.memory.find_free(limit - PAGE_SIZE, PAGE_SIZE * 2), None);
    assert!(elf.memory.highest_mapped_end() < limit);
    let shared = elf.memory.share();
    assert_eq!(shared.va_limit(), limit);
}

#[test]
fn exec_stack_mapping_obeys_the_soft_limit_and_rejects_overflow() {
    let mut elf = LoadedElf {
        abi: PhantomData,
        memory: Memory::new(2 * STACK_SIZE as usize),
        entry: 0x1000,
        phdr: None,
        phnum: 0,
        start_entry: 0x1000,
        interpreter_base: 0,
        code: (0x1000, 0x2000),
        data: (0, 0),
        brk_base: 0x2000,
    };

    let make_stack = |elf: &LoadedElf, size: usize| {
        InitialStack::with_stack_limit(
            elf,
            &[vec![b'a'; size]],
            &[],
            &Default::default(),
            Features {
                hwcap: 0,
                hwcap2: 0,
            },
            &[],
            None,
            102400,
        )
    };
    assert!(matches!(
        make_stack(&elf, 102400),
        Err(ImageError::Arguments(_))
    ));
    let mut stack = make_stack(&elf, 12).unwrap();
    stack.run(&mut elf.memory).unwrap();
    let base = stack.stack_top - 102400;
    assert!(elf.memory.read_array::<1>(base).is_ok());
    assert!(elf.memory.read_array::<1>(base - 1).is_err());
}
