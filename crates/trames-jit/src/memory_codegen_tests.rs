// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::io::Write;
use trames_memory::{Memory, Permissions};
#[test]
fn memory_fragments_and_decoded_operands_keep_original_native_code() {
    let Some(path) = std::env::var_os("TRAMES_JIT_MEMORY_CODEGEN") else {
        return;
    };
    let mut output = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    writeln!(output, "LAYOUT {}", std::mem::size_of::<Operation>()).unwrap();
    let mut m = Memory::default();
    m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    let mut count = 0;
    for line in
        include_str!("../../../docs/validation/jit-memory-encoding-20261128/codegen.words").lines()
    {
        let word = u32::from_str_radix(line, 16).unwrap();
        m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write_array(0x1000, word.to_le_bytes()).unwrap();
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let op = Operation::compile_for_features(
            &m,
            0x1000,
            trames_execution::Features {
                hwcap: u64::MAX,
                hwcap2: u64::MAX,
            },
        )
        .unwrap();
        let Some(op) = op else {
            writeln!(output, "{word:08x} NONE").unwrap();
            continue;
        };
        let address = match op.address {
            Address::CacheLine => (0, 0, 0, 0),
            Address::Offset(n) => (1, n, 0, 0),
            Address::Pre(n) => (2, n, 0, 0),
            Address::Post(n) => (3, n, 0, 0),
            Address::PostRegister(n) => (4, n as u64, 0, 0),
            Address::Literal(n) => (5, n, 0, 0),
            Address::Pointer { offset, mode } => (6, offset, mode, 0),
            Address::Register { reg, option, shift } => (7, reg as u64, option, shift),
        };
        let atomic = match op.atomic {
            None => (0, 0, 0),
            Some(Atomic::Rmw { source }) => (1, source, 0),
            Some(Atomic::RmwPair) => (2, 0, 0),
            Some(Atomic::Cas { compare, pair }) => (3, compare, u8::from(pair)),
        };
        writeln!(
            output,
            "{word:08x} {} {} {} {} {} {} {:?} {:?} {:?} {:?} {:?} {:?} {:?}",
            op.pc,
            op.rn,
            op.rt,
            op.size,
            op.load,
            op.vector,
            address,
            op.second,
            op.ordered,
            op.maintenance.map(|v| v as u8),
            atomic,
            op.exclusive.map(|v| (v.word, v.status)),
            op.structure.map(|v| (v.registers, v.preserve))
        )
        .unwrap();
        write!(output, "OPCODE {:?}", op.opcode).unwrap();
        if let Some(code) = &op.code {
            for w in code.published_words() {
                write!(output, " {w:08x}").unwrap();
            }
        }
        writeln!(output).unwrap();
        count += 1;
    }
    eprintln!("Memory fragment/operand native-code receipt: {count}");
}
