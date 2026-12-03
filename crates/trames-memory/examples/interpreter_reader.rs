// SPDX-License-Identifier: GPL-3.0-or-later
//! Compare buffered and direct operands under the identical live page guard.
use std::time::Instant;
use trames_memory::{CpuMemory, InterpreterRead, Memory, Permissions, PAGE_SIZE};
fn run<const DIRECT: bool>(reader: InterpreterRead) {
    for sample in 0..5 {
        let start = Instant::now();
        let mut checksum = 0u64;
        for _ in 0..262_144 {
            // SAFETY: the complete admitted View cohort is retained by main;
            // the exact in-page operand is read without callbacks or escape.
            let value = unsafe {
                if DIRECT {
                    reader
                        .with_read(4088, 8, |p| {
                            u64::from_le_bytes(trames_memory::read_guest_array::<8>(p))
                        })
                        .unwrap()
                } else {
                    let mut bytes = [0; 8];
                    assert!(reader.copy(4088, &mut bytes));
                    u64::from_le_bytes(bytes)
                }
            };
            checksum = checksum.wrapping_add(value);
        }
        assert_eq!(checksum, 7 * 262_144);
        println!(
            "{{\"direct\":{DIRECT},\"sample\":{sample},\"loads\":262144,\"ns\":{}}}",
            start.elapsed().as_nanos()
        );
    }
}
fn main() {
    let mut memory = Memory::default();
    memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
    memory.write_array(0x10ff8, 7u64.to_le_bytes()).unwrap();
    let mut a = memory.parallel_view(&mut Default::default()).unwrap();
    let mut b = a.clone();
    assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut a, &mut b]) });
    let reader = unsafe { a.interpreter_read(0x10000) }.unwrap();
    if std::env::args().any(|a| a == "--reverse") {
        run::<true>(reader);
        run::<false>(reader);
    } else {
        run::<false>(reader);
        run::<true>(reader);
    }
}
