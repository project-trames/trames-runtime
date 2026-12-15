// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::files::Errno;
#[cfg(feature = "guest-amd64")]
#[test]
fn amd64_registration_rejects_arm_tags_and_above_47_bit_addresses() {
    let mut memory = trames_memory::Memory::default();
    memory
        .map(0x1000, 4096, trames_memory::Permissions::RW)
        .unwrap();
    let rseq = Rseq::default();
    for address in [0xab00_0000_0000_1000, 0x0000_8000_0000_1000] {
        assert_eq!(
            rseq.call(&mut memory, [address, 32, 0, 0x5305_3053, 0, 0]),
            Err(Errno(14))
        );
    }
    assert_eq!(
        rseq.call(&mut memory, [0x1000, 32, 0, 0x5305_3053, 0, 0]),
        Ok(0)
    );
}
use trames_memory::{Memory, Permissions, PAGE_SIZE};
const TLS: u64 = 0x1000;
const DESCRIPTOR: u64 = 0x1100;
const START: u64 = 0x2000;
const ABORT: u64 = 0x2080;
const SIGNATURE: u32 = 0xd428bc00;
fn fixture() -> (Rseq, Memory) {
    let mut memory = Memory::new(PAGE_SIZE as usize * 8);
    memory.map(TLS, PAGE_SIZE * 2, Permissions::RW).unwrap();
    memory
        .write_array(ABORT - 4, SIGNATURE.to_le_bytes())
        .unwrap();
    memory
        .write_array(DESCRIPTOR + 8, START.to_le_bytes())
        .unwrap();
    memory
        .write_array(DESCRIPTOR + 16, 32u64.to_le_bytes())
        .unwrap();
    memory
        .write_array(DESCRIPTOR + 24, ABORT.to_le_bytes())
        .unwrap();
    let rseq = Rseq::default();
    rseq.call(&mut memory, [TLS, 32, 0, SIGNATURE as u64, 0, 0])
        .unwrap();
    assert_eq!(rseq.resume(&mut memory, 0x3000, 2), Ok(0x3000));
    (rseq, memory)
}
fn arm(memory: &mut Memory) {
    memory
        .write_array(TLS + 8, DESCRIPTOR.to_le_bytes())
        .unwrap();
}
#[test]
fn preemption_migration_and_signal_abort_before_exposing_the_new_cpu() {
    for event in 0..3 {
        let (rseq, mut memory) = fixture();
        arm(&mut memory);
        let next = if event == 0 {
            rseq.preempt();
            rseq.resume(&mut memory, START + 4, 2)
        } else if event == 1 {
            rseq.resume(&mut memory, START + 4, 3)
        } else {
            rseq.signal(&mut memory, START + 4)
        };
        assert_eq!(next, Ok(ABORT));
        assert_eq!(memory.read_array::<8>(TLS + 8).unwrap(), [0; 8]);
        let cpu = if event == 1 { 3u32 } else { 2u32 };
        assert_eq!(memory.read_array::<4>(TLS).unwrap(), cpu.to_le_bytes());
        assert_eq!(memory.read_array::<4>(TLS + 4).unwrap(), cpu.to_le_bytes());
        assert_eq!(memory.read_array::<4>(TLS + 24).unwrap(), cpu.to_le_bytes());
    }
}
#[test]
fn post_commit_and_uninterrupted_execution_do_not_branch_to_abort() {
    let (rseq, mut memory) = fixture();
    arm(&mut memory);
    assert_eq!(rseq.resume(&mut memory, START + 4, 2), Ok(START + 4));
    assert_ne!(memory.read_array::<8>(TLS + 8).unwrap(), [0; 8]);
    rseq.preempt();
    assert_eq!(rseq.resume(&mut memory, START + 32, 2), Ok(START + 32));
    assert_eq!(memory.read_array::<8>(TLS + 8).unwrap(), [0; 8]);
}
#[test]
fn registration_errno_order_and_failed_unregister_keep_the_original_state() {
    let (rseq, mut memory) = fixture();
    assert_eq!(
        rseq.call(&mut memory, [TLS, 32, 0, SIGNATURE as u64, 0, 0]),
        Err(Errno(16))
    );
    assert_eq!(rseq.call(&mut memory, [TLS, 32, 0, 0, 0, 0]), Err(Errno(1)));
    assert_eq!(
        rseq.call(&mut memory, [TLS + 1, 32, 1, 0, 0, 0]),
        Err(Errno(22))
    );
    assert_eq!(rseq.call(&mut memory, [TLS, 32, 1, 0, 0, 0]), Err(Errno(1)));
    memory.protect(TLS, PAGE_SIZE, Permissions::R).unwrap();
    assert_eq!(
        rseq.call(&mut memory, [TLS, 32, 1, SIGNATURE as u64, 0, 0]),
        Err(Errno(14))
    );
    memory.protect(TLS, PAGE_SIZE, Permissions::RW).unwrap();
    assert_eq!(
        rseq.call(&mut memory, [TLS, 32, 1, SIGNATURE as u64, 0, 0]),
        Ok(0)
    );
    assert_eq!(
        memory.read_array::<4>(TLS + 4).unwrap(),
        u32::MAX.to_le_bytes()
    );
    assert_eq!(rseq.resume(&mut memory, START, 3), Ok(START));
}
#[test]
fn fork_inherits_a_registration_and_exec_clear_never_writes_the_old_address_space() {
    let (parent, mut memory) = fixture();
    let child = Rseq::default();
    child.inherit(&parent);
    arm(&mut memory);
    assert_eq!(child.resume(&mut memory, START + 4, 1), Ok(ABORT));
    arm(&mut memory);
    parent.clear();
    assert_eq!(parent.resume(&mut memory, START + 4, 0), Ok(START + 4));
    assert_eq!(
        memory.read_array::<8>(TLS + 8).unwrap(),
        DESCRIPTOR.to_le_bytes()
    );
}
#[test]
fn bad_signature_version_flags_and_abort_range_are_detected_before_pc_change() {
    for variant in 0..4 {
        let (rseq, mut memory) = fixture();
        arm(&mut memory);
        match variant {
            0 => memory.write_array(ABORT - 4, 0u32.to_le_bytes()).unwrap(),
            1 => memory.write_array(DESCRIPTOR, 1u32.to_le_bytes()).unwrap(),
            2 => memory.write_array(TLS + 16, 1u32.to_le_bytes()).unwrap(),
            _ => memory
                .write_array(DESCRIPTOR + 24, (START + 8).to_le_bytes())
                .unwrap(),
        }
        rseq.preempt();
        assert!(rseq.resume(&mut memory, START + 4, 2).is_err());
    }
}
