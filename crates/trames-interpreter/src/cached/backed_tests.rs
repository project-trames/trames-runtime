// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use trames_memory::{MappedResidents, Memory, MemoryError, PageBacking, Permissions, SharedPage};

#[test]
fn guarded_anonymous_readers_observe_zero_materialization_and_peer_writes() {
    for peers in [false, true] {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        for (index, word) in [0xf9400020u32, 0xf9400062, 0xd4000001].iter().enumerate() {
            memory
                .write_array(0x1000 + index as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.map(0x3000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write_array(0x3000, 99u64.to_le_bytes()).unwrap();
        memory.protect(0x3000, PAGE_SIZE, Permissions::R).unwrap();
        let mut registry = Default::default();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        let mut peer = peers.then(|| memory.parallel_view(&mut registry).unwrap());
        let mut cohort = vec![&mut view];
        if let Some(peer) = &mut peer {
            cohort.push(peer);
        }
        assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut cohort) });
        drop(cohort);
        let mut engine = super::super::Engine::default();
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(1, 0xab00_0000_0000_2000);
        cpu.set_x(3, 0x3000);
        for expected in [0u64, 0, 7, 23] {
            if expected != 0 {
                if let Some(peer) = &mut peer {
                    peer.write_array(0x2000, expected.to_le_bytes()).unwrap();
                } else {
                    view.write_array(0x2000, expected.to_le_bytes()).unwrap();
                }
            }
            cpu.pc = 0x1000;
            assert!(matches!(
                cpu.run_with_engine(&mut engine, &mut view, 2048),
                SliceOutcome::Syscall { instructions: 3 }
            ));
            assert_eq!(cpu.x(0), expected);
            assert_eq!(cpu.x(2), 99);
            assert!(engine
                .decoded
                .data
                .as_ref()
                .unwrap()
                .lookup::<8, false>(0x3000)
                .is_some());
        }
        let data = engine.decoded.data.as_ref().unwrap();
        assert_eq!(data.cached_read_hits.get(), 3);
        assert_eq!(
            data.admissions.get(),
            if peers { 1 } else { 2 },
            "zero changes must not flush unrelated reads"
        );
    }
}

struct FilePage {
    bytes: Arc<SharedPage>,
    owners: MappedResidents,
    identity: u64,
    eof: AtomicBool,
}
impl FilePage {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            bytes: Arc::new(SharedPage::new(std::array::from_fn(|i| i as u8))),
            owners: Default::default(),
            identity: trames_memory::new_backing_identity(),
            eof: AtomicBool::new(false),
        })
    }
}
impl PageBacking for FilePage {
    fn mapped_residents(&self) -> Option<&MappedResidents> {
        Some(&self.owners)
    }
    fn parallel_key(&self) -> Option<(u64, u64)> {
        Some((self.identity, 0))
    }
    fn shared_page(&self) -> Option<Arc<SharedPage>> {
        Some(self.bytes.clone())
    }
    fn cpu_borrow_safe(&self) -> bool {
        true
    }
    fn check(&self, address: u64) -> Result<(), MemoryError> {
        if self.eof.load(Ordering::Relaxed) {
            Err(MemoryError::Bus(address))
        } else {
            Ok(())
        }
    }
    fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
        self.bytes.copy_read(offset, out);
        Ok(())
    }
    fn write(&self, offset: usize, bytes: &[u8]) -> Result<(), MemoryError> {
        self.bytes.copy_write(offset, bytes);
        Ok(())
    }
    fn sync(&self) -> Result<(), MemoryError> {
        Ok(())
    }
    fn version(&self) -> u64 {
        0
    }
    fn writable(&self) -> bool {
        true
    }
    fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
        Err(MemoryError::InvalidRange)
    }
}
fn source(words: &[u32], file: &Arc<FilePage>) -> Memory {
    let mut m = Memory::new(2 * PAGE_SIZE as usize);
    m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    for (slot, word) in words.iter().enumerate() {
        m.write_array(0x1000 + slot as u64 * 4, word.to_le_bytes())
            .unwrap();
    }
    m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    m.map_backed(0x2000, vec![file.clone()], true, Permissions::R, false)
        .unwrap();
    m
}
#[test]
fn literal_reads_preserve_stable_raw_and_metadata_read_rows() {
    for backed in [false, true] {
        for literal in [
            0x18000002u32,
            0x58000002,
            0x98000002,
            0x1c000002,
            0x5c000002,
            0x9c000002,
            0xd8000002,
        ] {
            let words = [0xf9400020, literal | (63 << 5), 0xf9400023, 0xd4000001];
            let file = FilePage::new();
            let fixture = || {
                let mut memory = source(&words, &file);
                if !backed {
                    memory.unmap(0x2000, PAGE_SIZE).unwrap();
                    memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
                    memory.write_array(0x2000, 77u64.to_le_bytes()).unwrap();
                }
                memory.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
                memory.write_array(0x1100, u128::MAX.to_le_bytes()).unwrap();
                memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
                memory
            };
            let mut memory = fixture();
            let mut oracle_memory = fixture();
            let mut oracle = Cpu::new(0x1000, 0);
            oracle.set_x(1, 0x2000);
            for _ in 0..4 {
                oracle.step(&mut oracle_memory).unwrap();
            }
            let mut view = memory.parallel_view(&mut Default::default()).unwrap();
            assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
            let mut engine = crate::Engine::default();
            let mut cpu = Cpu::new(0x1000, 0);
            cpu.set_x(1, 0x2000);
            assert!(matches!(
                cpu.run_with_engine(&mut engine, &mut view, 4096),
                SliceOutcome::Syscall { instructions: 4 }
            ));
            assert_eq!(cpu.architectural_state(), oracle.architectural_state());
            let data = engine.decoded.data.as_ref().unwrap();
            assert_eq!(
                data.admissions.get(),
                usize::from(!backed),
                "literal={literal:x} backed={backed}"
            );
            if backed {
                assert_eq!(data.cached_read_hits.get(), 1);
            } else {
                assert!(data.lookup::<8, false>(0x2000).is_some());
            }
        }
    }
}
#[test]
fn literal_faults_and_final_credit_match_the_single_step_oracle() {
    for instruction in [0x58010002u32, 0xdc010002, 0xd8010002] {
        for budget in [1, 2, 3, 4096] {
            let file = FilePage::new();
            let mut memory = source(&[0xf9400020, instruction, 0xd4000001], &file);
            memory.unmap(0x2000, PAGE_SIZE).unwrap();
            memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
            // The literal at 0x1004 reaches unmapped 0x3004. Reserved vector
            // encodings must fault before reading; prefetch must not fault.
            memory.protect(0x2000, PAGE_SIZE, Permissions::R).unwrap();
            let mut oracle_memory = memory.clone();
            let mut oracle = Cpu::new(0x1000, 0);
            oracle.set_x(1, 0x2000);
            let mut view = memory.parallel_view(&mut Default::default()).unwrap();
            assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
            let mut cpu = Cpu::new(0x1000, 0);
            cpu.set_x(1, 0x2000);
            let mut engine = crate::Engine::default();
            loop {
                let actual = cpu.run_with_engine(&mut engine, &mut view, budget);
                let expected = oracle.run_reference(&mut oracle_memory, budget);
                assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
                assert_eq!(cpu.architectural_state(), oracle.architectural_state());
                if !matches!(actual, SliceOutcome::Yield { .. }) {
                    break;
                }
            }
        }
    }
}
#[test]
fn backed_scalar_vector_and_pair_reads_keep_exact_faults_budgets_and_tagged_addresses() {
    for (word, _size) in [
        (0x39400020, 1),
        (0x79400020, 2),
        (0xb9400020, 4),
        (0xb9800020, 4),
        (0x39800020, 1),
        (0xf9400020, 8),
        (0xf8408420, 8),
        (0x3dc00020, 16),
        (0xa9400820, 16),
        (0xa8c10820, 16),
        (0xad400820, 32),
        (0x4c402020, 64),
        (0x4cdf2020, 64),
    ] {
        for offset in [0u64, 4080, 4092] {
            for budget in [1, 2, 3, 4, 5, 2048] {
                let file = FilePage::new();
                let mut m = source(&[word, word, word, word, 0xd4000001], &file);
                let mut expected = m.clone();
                let mut view = m.parallel_view(&mut Default::default()).unwrap();
                assert!(unsafe {
                    trames_memory::parallel::View::try_private_epoch(&mut [&mut view])
                });
                let mut cpu = Cpu::new(0x1000, 0);
                cpu.set_x(1, 0xab00_0000_0000_2000 + offset);
                let mut oracle = cpu.clone();
                let mut engine = super::super::Engine::default();
                let actual = cpu.run_with_engine(&mut engine, &mut view, budget);
                let reference = oracle.run_reference(&mut expected, budget);
                assert_eq!(
                    format!("{actual:?}"),
                    format!("{reference:?}"),
                    "{word:x}/{offset}/{budget}"
                );
                assert_eq!(cpu.architectural_state(), oracle.architectural_state());
                // The step-by-step oracle does not maintain slice fault_retired.
                // This straight-line program's PC gives the exact completed prefix.
                assert_eq!(
                    cpu.fault_retired(),
                    if matches!(reference, SliceOutcome::Fault(_)) {
                        (oracle.pc - 0x1000) / 4
                    } else {
                        0
                    }
                );
                if budget == 2048 && offset == 0 {
                    assert!(engine.decoded.data.as_ref().unwrap().cached_read_hits.get() >= 2);
                }
            }
        }
    }
}
#[test]
fn retained_file_reader_observes_writes_quota_revocation_permissions_and_eof() {
    let file = FilePage::new();
    file.bytes.copy_write(0, &7u64.to_le_bytes());
    let mut m = source(&[0x91000463, 0xf9400020, 0xd4000001], &file);
    let mut view = m.parallel_view(&mut Default::default()).unwrap();
    assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
    let mut cpu = Cpu::new(0x1000, 0);
    cpu.set_x(1, 0x2000);
    let mut engine = super::super::Engine::default();
    for value in [7u64, 13, 27] {
        file.bytes.copy_write(0, &value.to_le_bytes());
        cpu.pc = 0x1000;
        assert!(matches!(
            cpu.run_with_engine(&mut engine, &mut view, 2048),
            SliceOutcome::Syscall { instructions: 3 }
        ));
        assert_eq!(cpu.x(0), value);
    }
    assert_eq!(
        engine.decoded.data.as_ref().unwrap().cached_read_hits.get(),
        2
    );
    file.owners.invalidate_cache();
    m.set_limit(PAGE_SIZE as usize).unwrap();
    cpu.pc = 0x1000;
    assert!(matches!(
        cpu.run_with_engine(&mut engine, &mut view, 2048),
        SliceOutcome::Fault(CpuFault::Memory {
            pc: 0x1004,
            error: MemoryError::Limit
        })
    ));
    assert_eq!(cpu.fault_retired(), 1);
    assert_eq!(cpu.x(3), 4);
    assert_eq!(cpu.x(0), 27);
    m.set_limit(2 * PAGE_SIZE as usize).unwrap();
    cpu.pc = 0x1000;
    assert!(matches!(
        cpu.run_with_engine(&mut engine, &mut view, 2048),
        SliceOutcome::Syscall { instructions: 3 }
    ));
    assert_eq!(m.resident_bytes(), 2 * PAGE_SIZE as usize);
    drop(view);
    m.protect(
        0x2000,
        PAGE_SIZE,
        Permissions {
            read: false,
            write: false,
            execute: true,
        },
    )
    .unwrap();
    let mut view = m.parallel_view(&mut Default::default()).unwrap();
    assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
    cpu.pc = 0x1000;
    assert!(matches!(
        cpu.run_with_engine(&mut engine, &mut view, 2048),
        SliceOutcome::Fault(CpuFault::Memory {
            pc: 0x1004,
            error: MemoryError::Permission { .. }
        })
    ));
    assert_eq!(cpu.fault_retired(), 1);
    drop(view);
    m.unmap(0x2000, PAGE_SIZE).unwrap();
    file.eof.store(true, Ordering::Relaxed);
    m.map_backed(0x2000, vec![file], true, Permissions::R, false)
        .unwrap();
    let mut view = m.parallel_view(&mut Default::default()).unwrap();
    assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
    cpu.pc = 0x1000;
    assert!(matches!(
        cpu.run_with_engine(&mut engine, &mut view, 2048),
        SliceOutcome::Fault(CpuFault::Memory {
            pc: 0x1004,
            error: MemoryError::Bus(0x2000)
        })
    ));
    assert_eq!(cpu.fault_retired(), 1);
}

#[test]
fn cached_file_load_branch_keeps_both_conditions_and_exact_short_budgets() {
    for value in [0u64, 7] {
        let file = FilePage::new();
        file.bytes.copy_write(0, &value.to_le_bytes());
        let mut m = source(&[0xf9400020, 0xb5000040, 0xd28000a3, 0xd4000001], &file);
        let mut expected = m.clone();
        let mut view = m.parallel_view(&mut Default::default()).unwrap();
        assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(1, 0x2000);
        let mut engine = super::super::Engine::default();
        for budget in [2048, 2048, 1, 2, 3, 4, 2048, 2048] {
            cpu.pc = 0x1000;
            cpu.set_x(3, 9);
            let mut oracle = cpu.clone();
            let actual = cpu.run_with_engine(&mut engine, &mut view, budget);
            let reference = oracle.run_reference(&mut expected, budget);
            assert_eq!(format!("{actual:?}"), format!("{reference:?}"));
            assert_eq!(cpu.architectural_state(), oracle.architectural_state());
        }
        let data = engine.decoded.data.as_ref().unwrap();
        assert!(data.cached_read_hits.get() > 0);
        assert!(data.load_branch_hits.get() > 0);
    }
}

#[test]
fn cached_file_pair_fusion_keeps_overlap_gaps_and_writeback_order() {
    fn pair(r1: u32, r2: u32, offset: i32, mode: u32) -> u32 {
        0xa8400000
            | (mode << 23)
            | (((offset / 8) as u32 & 127) << 15)
            | (r2 << 10)
            | (10 << 5)
            | r1
    }
    for (offset, mode, offset2, mode2) in [
        (0, 2, 0, 2),
        (0, 2, 8, 2),
        (0, 2, -16, 2),
        (0, 2, 48, 2),
        (-32, 3, 16, 2),
        (32, 1, -16, 2),
        (0, 2, 16, 1),
    ] {
        for (third, fourth) in [(2, 3), (0, 1), (31, 31), (10, 2)] {
            let file = FilePage::new();
            let words = [
                pair(0, 1, offset, mode),
                pair(third, fourth, offset2, mode2),
                0xd4000001,
            ];
            // Architecturally constrained register aliases retain the existing
            // checked path; require hits only for the supported fused form.
            let fast = fusion::follow(Instruction::decode(words[0]), Instruction::decode(words[1]))
                .is_some_and(|ins| matches!(ins.op, Op::Pair2(form) if form.fast()));
            let mut memory = source(&words, &file);
            let mut expected = memory.clone();
            let mut view = memory.parallel_view(&mut Default::default()).unwrap();
            assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
            let mut engine = super::super::Engine::default();
            for budget in [2048, 2048, 1, 2, 3, 2048, 2048] {
                let mut cpu = Cpu::new(0x1000, 0);
                cpu.set_x(10, 0xab00_0000_0000_2100);
                let mut oracle = cpu.clone();
                let actual = cpu.run_with_engine(&mut engine, &mut view, budget);
                let reference = oracle.run_reference(&mut expected, budget);
                assert_eq!(format!("{actual:?}"), format!("{reference:?}"));
                assert_eq!(cpu.architectural_state(), oracle.architectural_state());
            }
            let data = engine.decoded.data.as_ref().unwrap();
            if fast {
                assert!(data.cached_read_hits.get() >= 4);
                assert!(data.pair2_hits.get() > 0);
            }
        }
    }
}
