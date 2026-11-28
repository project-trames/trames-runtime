// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{Cpu, CpuFault, SliceOutcome};
use trames_memory::{Memory, Permissions, PAGE_SIZE};
#[test]
fn rejected_pair_and_prefetch_words_fault_before_data_access_in_both_reference_engines() {
    let mut m = Memory::default();
    m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    let mut c = Cpu::new(0x1000, 0x10003);
    let mut state = c.architectural_state();
    state.vectors = [u128::MAX / 3; 32];
    state.fpsr = 0x10;
    state.tpidr_el0 = 123;
    state.tpidr2_el0 = 456;
    let mut count = 0;
    for row in include_str!(
        "../../../docs/validation/jit-memory-encoding-20261128/reference-corrections.words"
    )
    .lines()
    {
        let word = u32::from_str_radix(row.split_whitespace().next().unwrap(), 16).unwrap();
        m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write_array(0x1000, word.to_le_bytes()).unwrap();
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        for address in [0, 0x10003, u64::MAX] {
            for cached in [false, true] {
                state.registers = [address; 31];
                state.nzcv = (count % 16) << 28;
                c.restore_architectural_state(&state);
                if cached {
                    assert!(
                        matches!(c.run_slice(&mut m,1),SliceOutcome::Fault(CpuFault::Instruction{pc:0x1000,instruction})if instruction==word),
                        "cached {word:x}"
                    );
                } else {
                    assert!(
                        matches!(c.step(&mut m),Err(CpuFault::Instruction{pc:0x1000,instruction})if instruction==word),
                        "step {word:x}"
                    );
                }
                assert_eq!(c.architectural_state(), state, "{word:x}");
                count += 1;
            }
        }
    }
    assert_eq!(count, 43008);
}
