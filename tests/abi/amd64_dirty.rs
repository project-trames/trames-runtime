// SPDX-License-Identifier: GPL-3.0-or-later
//! Real guest PTE dirty bits, two retained CPUs, and independent file domains.
use trames_engine::{Cpu, SliceOutcome};
use trames_execution::{X86_64Abi, X86_64RegisterFile};
use trames_memory::{parallel::Registry, Memory, Permissions, PAGE_SIZE};

pub fn run<C: Cpu<X86_64Abi> + X86_64RegisterFile>() {
    const CODE: u64 = 0x10000;
    // The first two leaves straddle the boundary of a page-table chunk.
    const BASE: u64 = 0x3ff000;
    const ALIAS: u64 = 0x801000;
    let mut memory = Memory::default();
    memory.map(CODE, PAGE_SIZE, Permissions::RW).unwrap();
    // mov rbx,[rdi]; syscall; padding; add qword [rdi],1; syscall
    memory
        .write(
            CODE,
            &[
                0x48, 0x8b, 0x1f, 0x0f, 0x05, 0x90, 0x90, 0x90, 0x48, 0x83, 0x07, 0x01, 0x0f, 0x05,
            ],
        )
        .unwrap();
    memory.protect(CODE, PAGE_SIZE, Permissions::RX).unwrap();

    let mut vfs = trames_vfs::Vfs::default();
    let files = [BASE, BASE + PAGE_SIZE].map(|va| {
        let fd = vfs.memfd_create(b"dirty", 0).unwrap();
        vfs.truncate_fd(fd, PAGE_SIZE).unwrap();
        let pages = vfs.mapping_pages(fd, 0, PAGE_SIZE, true, true).unwrap();
        let source = pages[0].clone();
        memory
            .map_backed(va, pages, true, Permissions::RW, false)
            .unwrap();
        memory.write_array(va, 0u64.to_le_bytes()).unwrap();
        source
    });
    memory
        .map_backed(ALIAS, vec![files[0].clone()], true, Permissions::RW, false)
        .unwrap();

    let mut registry = Registry::default();
    let mut engines = [C::Engine::default(), C::Engine::default()];
    let mut expected = [0u64; 2];
    let mut clean = 0;
    let mut written = 0;
    for i in 0..64 {
        // Dirty both domains, then leave one or both idle across CPU changes.
        // Revoke a previously active writer in the middle and grant it again.
        if i == 32 || i == 33 {
            memory
                .protect(
                    BASE,
                    PAGE_SIZE,
                    if i == 32 {
                        Permissions::R
                    } else {
                        Permissions::RW
                    },
                )
                .unwrap();
        }
        let (address, write) = match i % 8 {
            0 if i != 32 => (BASE, true),
            1 => (BASE + PAGE_SIZE, true),
            3 | 4 => (ALIAS, true),
            6 => (BASE + PAGE_SIZE, false),
            _ => (BASE, false),
        };
        let file = usize::from(address == BASE + PAGE_SIZE);
        C::prepare_hardware_memory(&mut memory, &mut registry).unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        C::prepare_hardware_view(&mut view);
        let mut cpu = C::new(CODE + if write { 8 } else { 0 }, 0x80000);
        cpu.general_registers_mut().rdi = address;
        cpu.general_registers_mut().rax = 39;
        let mut yields = 0;
        loop {
            match cpu.run_scheduled(&mut engines[i % 2], &mut view, u64::MAX, false) {
                SliceOutcome::Syscall { .. } => break,
                SliceOutcome::Yield { .. } if yields < 64 => yields += 1,
                result => panic!("round {i}: {result:?}"),
            }
        }
        if write {
            expected[file] += 1;
            written += 1;
        } else {
            assert_eq!(cpu.general_registers().rbx, expected[file]);
            clean += 1;
        }
        drop(view);
        // Hardware writer clocks are conservative. Observe each backing's
        // actual joined file publication separately from those clocks.
        let domains = || {
            files
                .each_ref()
                .map(|f| f.parallel_change_domain().unwrap())
        };
        let before = domains();
        memory.commit_parallel().unwrap();
        let after = domains();
        for j in 0..2 {
            assert_eq!(
                before[j] != after[j],
                write && file == j,
                "round {i}, file {j}"
            );
            let mut bytes = [0; 8];
            files[j].read(0, &mut bytes).unwrap();
            assert_eq!(
                u64::from_le_bytes(bytes),
                expected[j],
                "round {i}, file {j}"
            );
        }
    }
    assert_eq!((clean, written), (33, 31));
}
