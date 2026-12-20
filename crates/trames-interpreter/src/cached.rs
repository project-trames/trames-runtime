// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded, lazily decoded code pages. No executable memory or host guest pointers.
use super::data_tlb::DataTlb;
#[cfg(test)]
mod backed_tests;
mod compact;
use compact::CompactInst;
mod dispatch;
mod extensions;
mod floating;
mod fusion;
mod memory_extensions;
mod shared;
mod simd;
use super::{
    extended::{logical_mask, ones, rotate},
    flags::ConditionFlags,
    shifted, sign_extend, width_mask, Cpu, CpuFault, Event, SliceOutcome,
};
use dispatch::TailExit;
use std::rc::Rc;
use trames_memory::{CpuMemory, PAGE_SIZE};

// Allocated lazily per worker: at most ~40 MiB of decoded rows/words.
const SLOTS: usize = 2048;
const WAYS: usize = 2;
const SETS: usize = SLOTS / WAYS;
const PAGE_WORDS: usize = PAGE_SIZE as usize / 4;

/// A resolved scalar slot or original five-bit vector/immediate field.
/// Only cold decoding and its private compact representation construct it.
#[derive(Clone, Copy, Debug)]
struct Register(u8);
impl Register {
    const fn decode(word: u32) -> Self {
        Self((word & 31) as u8)
    }
    #[inline(always)]
    fn index(self) -> usize {
        debug_assert!(self.0 < 34);
        // SAFETY: cold decoding starts with a five-bit field, then resolves
        // scalar ZERO/SINK to 32/33. Compact rows preserve those validated slots.
        // This describes an already validated index; public Cpu register access
        // and guest memory permissions retain their normal checks.
        unsafe { std::hint::assert_unchecked(self.0 < 34) };
        self.0 as usize
    }
}

#[derive(Clone, Copy, Debug)]
enum Addressing {
    Offset(u64),
    Pre(u64),
    Post(u64),
    Register { option: u8, shift: u8 },
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Nop,
    Svc,
    Move {
        opc: u8,
        shift: u8,
        value: u64,
    },
    Address {
        immediate: u64,
    },
    AddImmediate {
        value: u64,
    },
    FlagsImmediate {
        sub: bool,
        value: u64,
    },
    AddShift {
        sub: bool,
        flags: bool,
        kind: u8,
        amount: u8,
    },
    FlagsBranch {
        value: u64,
        offset: u64,
        condition: u8,
        sub: bool,
        immediate: bool,
        kind: u8,
        amount: u8,
    },
    LogicalShift {
        opc: u8,
        invert: bool,
        kind: u8,
        amount: u8,
    },
    LogicalImmediate {
        opc: u8,
        value: u64,
    },
    Bitfield {
        opc: u8,
        r: u8,
        s: u8,
        wmask: u64,
        tmask: u64,
    },
    Select {
        condition: u8,
        invert: bool,
        increment: bool,
    },
    AddExtended {
        sub: bool,
        flags: bool,
        signed: bool,
        bits: u8,
        amount: u8,
    },
    Compare {
        condition: u8,
        immediate: bool,
        sub: bool,
        nzcv: u8,
    },
    Multiply {
        kind: u8,
        ra: Register,
        sub: bool,
    },
    ShiftVariable {
        kind: u8,
    },
    Divide {
        signed: bool,
    },
    Branch {
        offset: u64,
        link: bool,
    },
    RegisterBranch {
        link: bool,
    },
    CompareBranch {
        offset: u64,
        nonzero: bool,
    },
    TestBranch {
        offset: u64,
        bit: u8,
        nonzero: bool,
    },
    ConditionalBranch {
        offset: u64,
        condition: u8,
    },
    CompareRegistersBranch(super::control::CompareBranch),
    Lookup(super::lookup::Lookup),
    // Size/kind validation and scaled offsets are done once. Other memory
    // encodings retain the complete checked reference implementation.
    MemoryImmediate {
        addressing: Addressing,
        size: u8,
        opc: u8,
        vector: bool,
    },
    Pair {
        offset: u64,
        size: u8,
        second: Register,
        load: bool,
        vector: bool,
        signed: bool,
        writeback: bool,
        post: bool,
    },
    CheckedMemoryImmediate {
        addressing: Addressing,
        size: u8,
        opc: u8,
        vector: bool,
    },
    CheckedPair {
        offset: u64,
        size: u8,
        second: Register,
        load: bool,
        vector: bool,
        signed: bool,
        writeback: bool,
        post: bool,
    },
    Memory {
        writes: bool,
    },
    FallbackWrite,
    FallbackPure {
        memory: bool,
        code_sync: bool,
    },
    SystemRead(u8),
    FloatScalar(floating::Scalar),
    FloatCompare(floating::Compare),
    FloatConvert(floating::Convert),
    Structure(memory_extensions::Structure),
    Ordered(memory_extensions::Ordered),
    Vector(simd::Vector),
    TestFlagsBranch(fusion::TestBranch),
    LoadBranch(fusion::LoadBranch),
    Pair2(fusion::Pair2),
    Crc {
        bytes: u8,
        castagnoli: bool,
    },
}

#[derive(Clone, Copy, Debug)]
struct Instruction {
    word: u32,
    rd: Register,
    rn: Register,
    rm: Register,
    wide: bool,
    op: Op,
}
impl Instruction {
    fn checked_memory(mut self) -> Self {
        self.op = match self.op {
            Op::Structure(mut form) => {
                form.fast = false;
                Op::Structure(form)
            }
            Op::Ordered(mut form) => {
                form.fast = false;
                Op::Ordered(form)
            }
            Op::MemoryImmediate {
                addressing,
                size,
                opc,
                vector,
            } => Op::CheckedMemoryImmediate {
                addressing,
                size,
                opc,
                vector,
            },
            Op::Pair {
                offset,
                size,
                second,
                load,
                vector,
                signed,
                writeback,
                post,
            } => Op::CheckedPair {
                offset,
                size,
                second,
                load,
                vector,
                signed,
                writeback,
                post,
            },
            other => other,
        };
        self
    }

    fn decode(word: u32) -> Self {
        let wide = word >> 31 != 0;
        let opc = ((word >> 29) & 3) as u8;
        let kind = ((word >> 22) & 3) as u8;
        let amount = ((word >> 10) & 63) as u8;
        let branch_offset = sign_extend((((word >> 5) & 0x7ffff) as u64) << 2, 21);
        let op = if word == 0xd44a8a40 {
            // Pending virtual HLT has no memory effects. The engine handler
            // classifies/retire loans before invocation; final exits still drop
            // the owning slice loan, including unsupported-call faults.
            Op::FallbackPure {
                memory: false,
                code_sync: false,
            }
        } else if word == 0xd503201f {
            Op::Nop
        } else if word & 0xffe0001f == 0xd4000001 {
            Op::Svc
        } else if word & 0x1f800000 == 0x12800000 {
            let shift = ((word >> 21) & 3) as u8 * 16;
            if opc == 1 || (!wide && shift >= 32) {
                Op::FallbackWrite
            } else {
                Op::Move {
                    opc,
                    shift,
                    value: (((word >> 5) & 0xffff) as u64) << shift,
                }
            }
        } else if word & 0x1f000000 == 0x10000000 {
            Op::Address {
                immediate: sign_extend(
                    ((((word >> 5) & 0x7ffff) as u64) << 2) | ((word >> 29) & 3) as u64,
                    21,
                ),
            }
        } else if word & 0x1f800000 == 0x11000000 {
            let sub = word & (1 << 30) != 0;
            let value =
                (((word >> 10) & 0xfff) as u64) << if word & (1 << 22) != 0 { 12 } else { 0 };
            if word & (1 << 29) != 0 {
                Op::FlagsImmediate { sub, value }
            } else {
                // Non-S SUB immediate is addition of a decoded negative offset.
                // Width truncation is only needed at the destination write.
                Op::AddImmediate {
                    value: if sub { value.wrapping_neg() } else { value },
                }
            }
        } else if word & 0x1f200000 == 0x0b000000 {
            if kind == 3 || (!wide && amount >= 32) {
                Op::FallbackWrite
            } else {
                Op::AddShift {
                    sub: word & (1 << 30) != 0,
                    flags: word & (1 << 29) != 0,
                    kind,
                    amount,
                }
            }
        } else if word & 0x1f000000 == 0x0a000000 {
            if !wide && amount >= 32 {
                Op::FallbackWrite
            } else {
                Op::LogicalShift {
                    opc,
                    invert: word & (1 << 21) != 0,
                    kind,
                    amount,
                }
            }
        } else if word & 0x7c000000 == 0x14000000 {
            Op::Branch {
                offset: sign_extend(((word & 0x03ffffff) as u64) << 2, 28),
                link: wide,
            }
        } else if matches!(word & 0xfffffc1f, 0xd61f0000 | 0xd63f0000 | 0xd65f0000) {
            Op::RegisterBranch {
                link: word & 0xfffffc1f == 0xd63f0000,
            }
        } else if word & 0x7e000000 == 0x34000000 {
            Op::CompareBranch {
                offset: branch_offset,
                nonzero: word & (1 << 24) != 0,
            }
        } else if word & 0xff000000 == 0x54000000 {
            Op::ConditionalBranch {
                offset: branch_offset,
                condition: (word & 15) as u8,
            }
        } else if let Some(branch) = super::control::CompareBranch::decode(word) {
            Op::CompareRegistersBranch(branch)
        } else if let Some(lookup) = super::lookup::Lookup::decode(word) {
            Op::Lookup(lookup)
        } else if word & 0x1f800000 == 0x12000000 {
            let n = (word >> 22) & 1;
            match logical_mask(n, (word >> 10) & 63, (word >> 16) & 63, wide) {
                Some(value) if wide || n == 0 => Op::LogicalImmediate { opc, value },
                _ => Op::FallbackWrite,
            }
        } else if word & 0x1f800000 == 0x13000000 {
            let r = ((word >> 16) & 63) as u8;
            let bits = if wide { 64 } else { 32 };
            if opc == 3 || ((word >> 22) & 1) != wide as u32 || r >= bits || amount >= bits {
                Op::FallbackWrite
            } else {
                Op::Bitfield {
                    opc,
                    r,
                    s: amount,
                    wmask: rotate(ones(amount as u32 + 1), r as u32, bits as u32),
                    tmask: ones((((amount.wrapping_sub(r)) & (bits - 1)) + 1) as u32),
                }
            }
        } else if word & 0x1fe00800 == 0x1a800000 && word & (1 << 29) == 0 {
            Op::Select {
                condition: ((word >> 12) & 15) as u8,
                invert: word & (1 << 30) != 0,
                increment: word & (1 << 10) != 0,
            }
        } else if word & 0x7e000000 == 0x36000000 {
            Op::TestBranch {
                offset: sign_extend((((word >> 5) & 0x3fff) as u64) << 2, 16),
                bit: (((word >> 31) << 5) | ((word >> 19) & 31)) as u8,
                nonzero: word & (1 << 24) != 0,
            }
        } else if word & 0x1f200000 == 0x0b200000 && (word >> 10) & 7 <= 4 && word & (3 << 22) == 0
        {
            let option = ((word >> 13) & 7) as u8;
            Op::AddExtended {
                sub: word & (1 << 30) != 0,
                flags: word & (1 << 29) != 0,
                signed: option & 4 != 0,
                bits: 8 << (option & 3),
                amount: ((word >> 10) & 7) as u8,
            }
        } else if word & 0x1fe00410 == 0x1a400000 && word & (1 << 29) != 0 {
            Op::Compare {
                condition: ((word >> 12) & 15) as u8,
                immediate: word & (1 << 11) != 0,
                sub: word & (1 << 30) != 0,
                nzcv: (word & 15) as u8,
            }
        } else if word & 0x1f000000 == 0x1b000000 && word & 0x60000000 == 0 {
            let kind = ((word >> 21) & 7) as u8;
            let ra = ((word >> 10) & 31) as u8;
            let sub = word & (1 << 15) != 0;
            if kind == 0
                || (wide && matches!(kind, 1 | 5))
                || (wide && !sub && matches!(kind, 2 | 6))
            {
                Op::Multiply {
                    kind,
                    ra: Register::decode(ra as u32),
                    sub,
                }
            } else {
                Op::FallbackWrite
            }
        } else if word & 0x5fe00000 == 0x1ac00000 && word & (1 << 29) == 0 {
            match (word >> 10) & 63 {
                2 | 3 => Op::Divide {
                    signed: word & (1 << 10) != 0,
                },
                kind @ 8..=11 => Op::ShiftVariable {
                    kind: kind as u8 - 8,
                },
                _ => Op::FallbackWrite,
            }
        } else if matches!(word & 0x3b000000, 0x39000000 | 0x38000000) {
            let vector = word & (1 << 26) != 0;
            let opc = ((word >> 22) & 3) as u8;
            let size_field = word >> 30;
            let size: u8 = if vector && opc >= 2 {
                16
            } else {
                1 << size_field
            };
            let addressing = if word & 0x3b000000 == 0x39000000 {
                Some(Addressing::Offset(
                    ((word >> 10) & 4095) as u64 * size as u64,
                ))
            } else if word & (1 << 21) != 0 {
                let option = ((word >> 13) & 7) as u8;
                if (word >> 10) & 3 != 2 || !matches!(option, 2 | 3 | 6 | 7) {
                    None
                } else {
                    Some(Addressing::Register {
                        option,
                        shift: if word & (1 << 12) != 0 {
                            size.trailing_zeros() as u8
                        } else {
                            0
                        },
                    })
                }
            } else {
                let mode = (word >> 10) & 3;
                let offset = sign_extend(((word >> 12) & 511) as u64, 9);
                if (mode == 2 && vector)
                    || (matches!(mode, 1 | 3)
                        && !vector
                        && (word >> 5) & 31 != 31
                        && (word >> 5) & 31 == word & 31)
                {
                    None
                } else {
                    Some(match mode {
                        1 => Addressing::Post(offset),
                        3 => Addressing::Pre(offset),
                        _ => Addressing::Offset(offset),
                    })
                }
            };
            if (vector && opc >= 2 && size_field != 0)
                || (!vector && size >= 4 && opc == 3)
                || super::load_store::rejects_prefetch(word)
            {
                Op::FallbackWrite
            } else if let Some(addressing) = addressing {
                if !vector && size == 8 && opc == 2 {
                    Op::Nop
                } else {
                    Op::MemoryImmediate {
                        addressing,
                        size,
                        opc,
                        vector,
                    }
                }
            } else {
                Op::FallbackWrite
            }
        } else if word & 0x3a000000 == 0x28000000 {
            let vector = word & (1 << 26) != 0;
            let load = word & (1 << 22) != 0;
            let opc = word >> 30;
            let size = if vector {
                (opc != 3).then_some(4u8 << opc)
            } else {
                match opc {
                    0 => Some(4),
                    2 => Some(8),
                    1 if load => Some(4),
                    _ => None,
                }
            };
            let second = ((word >> 10) & 31) as u8;
            let mode = (word >> 23) & 3;
            let writeback = matches!(mode, 1 | 3);
            if super::load_store::rejects_pair(word) {
                Op::FallbackWrite
            } else if let Some(size) = size {
                Op::Pair {
                    offset: sign_extend(((word >> 15) & 127) as u64, 7).wrapping_mul(size as u64),
                    size,
                    second: Register::decode(second as u32),
                    load,
                    vector,
                    signed: opc == 1,
                    writeback,
                    post: mode == 1,
                }
            } else {
                Op::FallbackWrite
            }
        } else if word & 0x3b000000 == 0x18000000 {
            Op::Memory { writes: false }
        } else {
            Op::FallbackWrite
        };
        Self {
            word,
            rd: Register::decode(word),
            rn: Register::decode(word >> 5),
            rm: Register::decode(word >> 16),
            wide,
            op,
        }
        .resolved_slots()
    }
    // Register roles are fixed once, before publishing a decoded instruction.
    fn resolved_slots(mut self) -> Self {
        let source = |r: Register, sp: bool| Register(if r.0 == 31 && !sp { 32 } else { r.0 });
        let destination = |r: Register, sp: bool| Register(if r.0 == 31 && !sp { 33 } else { r.0 });
        let old_rd = self.rd;
        let mut base_sp = false;
        let mut destination_sp = false;
        let mut rd_source = false;
        let mut vector_rd = false;
        let mut vector_rn = false;
        let mut vector_rm = false;
        let mut immediate_rm = false;
        match &mut self.op {
            Op::AddImmediate { .. } => {
                base_sp = true;
                destination_sp = true;
            }
            Op::FlagsImmediate { .. } => base_sp = true,
            Op::LogicalImmediate { opc, .. } => destination_sp = *opc != 3,
            Op::AddExtended { flags, .. } => {
                base_sp = true;
                destination_sp = !*flags;
            }
            Op::Move { .. } => self.rn = source(old_rd, false),
            Op::Bitfield { .. } => self.rm = source(old_rd, false),
            Op::Compare { immediate, .. } => immediate_rm = *immediate,
            Op::Multiply { ra, .. } => *ra = source(*ra, false),
            Op::CompareBranch { .. } | Op::TestBranch { .. } => rd_source = true,
            Op::MemoryImmediate { opc, vector, .. }
            | Op::CheckedMemoryImmediate { opc, vector, .. } => {
                base_sp = true;
                vector_rd = *vector;
                rd_source = *opc == 0;
            }
            Op::Pair {
                load,
                vector,
                second,
                ..
            }
            | Op::CheckedPair {
                load,
                vector,
                second,
                ..
            } => {
                base_sp = true;
                vector_rd = *vector;
                rd_source = !*load;
                if !*vector {
                    *second = if *load {
                        destination(*second, false)
                    } else {
                        source(*second, false)
                    };
                }
            }
            Op::Vector(form) => {
                vector_rd = true;
                vector_rn = form.kind != 4;
                vector_rm = true;
            }
            Op::Structure(_) => {
                vector_rd = true;
                base_sp = true;
                immediate_rm = true;
            }
            Op::Ordered(form) => {
                base_sp = true;
                rd_source = form.opc == 0;
            }
            Op::FloatScalar(form) => {
                vector_rd = form.kind != 3;
                vector_rn = form.kind != 2;
                vector_rm = true;
            }
            Op::FloatCompare(_) => {
                vector_rd = true;
                vector_rn = true;
                vector_rm = true;
            }
            Op::FloatConvert(form) => {
                vector_rd = !form.to_integer;
                vector_rn = form.to_integer;
            }
            Op::CompareRegistersBranch(branch) => {
                branch.register = source(Register(branch.register), false).0;
                if !branch.immediate() {
                    branch.operand = source(Register(branch.operand), false).0;
                }
            }
            _ => {}
        }
        self.rd = if vector_rd {
            old_rd
        } else if rd_source {
            source(old_rd, false)
        } else {
            destination(old_rd, destination_sp)
        };
        if !vector_rn {
            self.rn = source(self.rn, base_sp);
        }
        if !immediate_rm && !vector_rm {
            self.rm = source(self.rm, false);
        }
        self
    }
    #[inline]
    fn may_write_code(&self) -> bool {
        if let Op::Pair2(form) = self.op {
            return !form.load();
        }
        matches!(
            self.op,
            Op::Memory { writes: true }
                | Op::MemoryImmediate { opc: 0, .. }
                | Op::CheckedMemoryImmediate { opc: 0, .. }
                | Op::MemoryImmediate {
                    opc: 2,
                    vector: true,
                    ..
                }
                | Op::CheckedMemoryImmediate { opc: 2, vector: true, .. }
                | Op::Pair { load: false, .. }
                | Op::CheckedPair { load: false, .. }
                // Atomics, DC ZVA and other reference fallbacks can also write.
                | Op::FallbackWrite
                | Op::Structure(memory_extensions::Structure { load: false, .. })
                | Op::Ordered(memory_extensions::Ordered { opc: 0, .. })
        )
    }
    fn followed_by(mut self, branch: Self) -> Self {
        if let Some(fused) = fusion::follow(self, branch) {
            return fused;
        }
        let Op::ConditionalBranch { offset, condition } = branch.op else {
            return self;
        };
        self.op = match self.op {
            Op::FlagsImmediate { sub, value } => Op::FlagsBranch {
                value,
                offset,
                condition,
                sub,
                immediate: true,
                kind: 0,
                amount: 0,
            },
            Op::AddShift {
                sub,
                flags: true,
                kind,
                amount,
            } => Op::FlagsBranch {
                value: 0,
                offset,
                condition,
                sub,
                immediate: false,
                kind,
                amount,
            },
            op => op,
        };
        self
    }
}

#[derive(Debug)]
struct CodePage {
    base: u64,
    identity: (u64, u64, u64),
    checked: (u64, u64, u64),
    generation: u16,
    decoded_words: u16,
    fast_memory: bool,
    extensions: bool,
    fusion: bool,
    rows: CodeRows,
    sharing: Option<std::sync::Arc<shared::Ticket>>,
    sharing_disabled: bool,
}
#[derive(Debug, Clone)]
struct DecodedRows {
    instructions: Box<[CompactInst; PAGE_WORDS + 1]>,
    words: Box<[u32; PAGE_WORDS]>,
}
impl DecodedRows {
    fn empty(generation: u16) -> Self {
        let mut instructions: Box<[CompactInst; PAGE_WORDS + 1]> =
            vec![CompactInst::default(); PAGE_WORDS + 1]
                .into_boxed_slice()
                .try_into()
                .expect("fixed code page");
        instructions[PAGE_WORDS] = CompactInst::sentinel(generation);
        Self {
            instructions,
            words: vec![0; PAGE_WORDS]
                .into_boxed_slice()
                .try_into()
                .expect("fixed words"),
        }
    }
}
#[derive(Debug)]
enum CodeRows {
    Local(DecodedRows),
    Shared(std::sync::Arc<DecodedRows>),
}
impl std::ops::Deref for CodePage {
    type Target = DecodedRows;
    fn deref(&self) -> &DecodedRows {
        match &self.rows {
            CodeRows::Local(rows) => rows,
            CodeRows::Shared(rows) => rows,
        }
    }
}
impl std::ops::DerefMut for CodePage {
    fn deref_mut(&mut self) -> &mut DecodedRows {
        match &mut self.rows {
            CodeRows::Local(rows) => rows,
            CodeRows::Shared(rows) => std::sync::Arc::make_mut(rows),
        }
    }
}
impl CodePage {
    #[cold]
    #[inline(never)]
    fn decode_slot(
        &mut self,
        memory: &impl CpuMemory,
        slot: usize,
        pc: u64,
        stats: &mut super::DecodeStats,
    ) -> Result<(), trames_memory::MemoryError> {
        // Providers opt into a side-effect-free same-page prefix. Unknown,
        // live backing and writable-code providers still fetch only this PC.
        let limit = (PAGE_WORDS - slot).min(16);
        let limit = (1..limit)
            .find(|&n| self.instructions[slot + n].generation == self.generation)
            .unwrap_or(limit);
        let mut words = [0u32; 16];
        let count = memory.fetch_instruction_words(pc, &mut words[..limit])?;
        assert!(
            count != 0 && count <= limit,
            "invalid instruction fetch prefix"
        );
        let mut previous = None;
        for (n, word) in words[..count].iter().copied().enumerate() {
            let instruction = if self.extensions {
                extensions::decode(word)
            } else {
                Instruction::decode(word)
            };
            let instruction = if self.fast_memory {
                instruction
            } else {
                instruction.checked_memory()
            };
            self.install_word(slot + n, word, instruction, previous);
            stats.instructions += 1;
            if matches!(
                instruction.op,
                Op::Svc
                    | Op::Branch { .. }
                    | Op::RegisterBranch { .. }
                    | Op::ConditionalBranch { .. }
                    | Op::CompareBranch { .. }
                    | Op::TestBranch { .. }
                    | Op::CompareRegistersBranch(_)
                    | Op::Memory { .. }
                    | Op::FallbackWrite
                    | Op::FallbackPure { .. }
            ) {
                break;
            }
            previous = Some(instruction);
        }
        self.request_sharing(memory, stats, true);
        Ok(())
    }
    fn install_word(
        &mut self,
        slot: usize,
        word: u32,
        instruction: Instruction,
        previous: Option<Instruction>,
    ) {
        self.decoded_words += u16::from(self.instructions[slot].generation != self.generation);
        self.words[slot] = word;
        self.instructions[slot] = CompactInst::pack(instruction, self.generation);
        // The fetched HLT proves the three MOVs are in this executable page.
        // Fusing those MOVs is valid even if the following RET is later changed;
        // Registry still authorizes the complete five-word stub before effects.
        if word == 0xd44a8a40
            && slot >= 3
            && self.instructions[slot - 3..=slot]
                .iter()
                .all(|row| row.generation == self.generation)
        {
            let words = &self.words[slot - 3..=slot];
            if words[0] & !0x1fffe0 == 0xd2800010
                && words[1] == 0xf2a00030
                && words[2] & !0x1fffe0 == 0xd2800011
            {
                let function = ((words[2] >> 5) & 0xffff) as u16;
                self.instructions[slot - 3].native_stub(function);
            }
        }
        // All words were reached individually or supplied by the provider's
        // no-fault same-page fetch. Adjacent batch words reuse their decoded
        // form instead of expanding the just-packed predecessor again.
        if self.fusion
            && slot != 0
            && self.instructions[slot - 1].generation == self.generation
            && self.instructions[slot - 1].may_fuse_before(self.instructions[slot])
        {
            let previous = previous
                .unwrap_or_else(|| self.instructions[slot - 1].expand_cold(self.words[slot - 1]));
            self.instructions[slot - 1] =
                CompactInst::pack(previous.followed_by(instruction), self.generation);
        }
        if self.fusion
            && slot + 1 < PAGE_WORDS
            && self.instructions[slot + 1].generation == self.generation
            && self.instructions[slot].may_fuse_before(self.instructions[slot + 1])
        {
            let instruction = instruction
                .followed_by(self.instructions[slot + 1].expand_cold(self.words[slot + 1]));
            self.instructions[slot] = CompactInst::pack(instruction, self.generation);
        }
    }
}
#[derive(Debug, Default)]
pub(super) struct Cache {
    #[cfg(feature = "cache-stats")]
    pub(super) checked_kinds: [u64; 2],
    #[cfg(feature = "cache-stats")]
    pub(super) fallback_words: std::collections::BTreeMap<u32, u64>,
    slots: Vec<Option<Box<CodePage>>>,
    recent: Vec<u8>,
    last_slot: u16,
    data: Option<Rc<DataTlb>>,
    pub(super) stats: super::DecodeStats,
}
// SAFETY: Cache is exclusively borrowed during execution. Its only additional
// DataTlb owner is the non-Send local cleanup loan, dropped before returning or
// unwinding. Cache::clone starts empty; an inactive moved cache owns the sole Rc
// and no live write grants. Dormant read pointer values are used only after a
// new borrow proves the same opaque provider scope; moving/dropping them never
// accesses guest storage or writer metadata. No safe API exposes/shares the Rc.
unsafe impl Send for Cache {}
impl Clone for Cache {
    fn clone(&self) -> Self {
        Self::default()
    } // fork copies state, not derived code
}
impl Cache {
    fn page(
        &mut self,
        memory: &impl CpuMemory,
        pc: u64,
        fast_memory: bool,
        extensions: bool,
        fusion: bool,
    ) -> Result<(&mut CodePage, &mut super::DecodeStats), trames_memory::MemoryError> {
        let base = pc & !(PAGE_SIZE - 1);
        // Use every virtual address bit, including high library addresses.
        let set = (((base >> 12).wrapping_mul(0x9e3779b97f4a7c15)) >> (64 - SETS.ilog2())) as usize;
        let first = set * WAYS + self.recent[set] as usize;
        let second = set * WAYS + (self.recent[set] as usize ^ 1);
        // Probe the most recently used way first. Reuse the same virtual page
        // on an epoch change; otherwise replace the empty or least recent way.
        let slot = if self.slots[first].as_ref().is_some_and(|p| {
            p.base == base
                && p.fast_memory == fast_memory
                && p.extensions == extensions
                && p.fusion == fusion
        }) {
            first
        } else if self.slots[second].as_ref().is_some_and(|p| {
            p.base == base
                && p.fast_memory == fast_memory
                && p.extensions == extensions
                && p.fusion == fusion
        }) {
            second
        } else if self.slots[first].is_none() {
            first
        } else {
            second
        };
        self.recent[set] = (slot % WAYS) as u8;
        self.last_slot = slot as u16;
        let checked = memory.instruction_identity();
        self.stats.lookups += 1;
        if self.slots[slot].as_ref().is_some_and(|p| {
            p.base == base
                && p.checked == checked
                && p.fast_memory == fast_memory
                && p.extensions == extensions
                && p.fusion == fusion
        }) {
            let page = self.slots[slot].as_deref_mut().expect("decoded code page");
            page.request_sharing(memory, &mut self.stats, false);
            page.adopt_shared();
            return Ok((
                self.slots[slot].as_deref_mut().expect("decoded code page"),
                &mut self.stats,
            ));
        }
        let identity = memory.instruction_page_identity(pc)?;
        if !self.slots[slot].as_ref().is_some_and(|p| {
            p.base == base
                && p.identity == identity
                && p.fast_memory == fast_memory
                && p.extensions == extensions
                && p.fusion == fusion
        }) {
            self.stats.misses += 1;
            if let Some(page) = &mut self.slots[slot] {
                if matches!(page.rows, CodeRows::Shared(_)) {
                    page.rows = CodeRows::Local(DecodedRows::empty(0));
                }
                page.sharing = None;
                page.decoded_words = 0;
                page.sharing_disabled = false;
                page.base = base;
                page.fast_memory = fast_memory;
                page.extensions = extensions;
                page.fusion = fusion;
                page.identity = identity;
                page.generation = page.generation.wrapping_add(1);
                if page.generation == 0 {
                    // Epoch wrap must never expose a stale or empty entry.
                    for entry in page.instructions.iter_mut() {
                        entry.generation = 0;
                    }
                    page.generation = 1;
                }
                page.instructions[PAGE_WORDS] = CompactInst::sentinel(page.generation);
            } else {
                self.slots[slot] = Some(Box::new(CodePage {
                    base,
                    identity,
                    checked,
                    generation: 1,
                    decoded_words: 0,
                    fast_memory,
                    extensions,
                    fusion,
                    rows: CodeRows::Local(DecodedRows::empty(1)),
                    sharing: None,
                    sharing_disabled: false,
                }));
            }
        }
        let page = self.slots[slot].as_deref_mut().expect("decoded code page");
        page.checked = checked;
        page.adopt_shared();
        Ok((page, &mut self.stats))
    }
}

impl Cpu {
    #[inline(always)]
    fn slot_read(&self, slot: usize) -> u64 {
        // SAFETY: only the private resolved/compact decoder supplies slots.
        unsafe { *self.registers.0.get_unchecked(slot) }
    }
    #[inline(always)]
    fn slot_write(&mut self, slot: usize, value: u64) {
        // SAFETY: destinations are X0..X30, SP or SINK, never ZERO.
        unsafe {
            *self.registers.0.get_unchecked_mut(slot) = value;
        }
    }
    #[inline(always)]
    fn slot_reg(&self, slot: usize, _sp: bool) -> u64 {
        self.slot_read(slot)
    }
    #[inline(always)]
    fn slot_put(&mut self, slot: usize, value: u64, wide: bool, _sp: bool) {
        self.slot_write(slot, value & width_mask(wide));
    }
    pub(super) fn run_worker_cached(
        &mut self,
        engine: &mut super::Engine,
        memory: &mut impl CpuMemory,
        budget: u64,
        cooperative: bool,
    ) -> SliceOutcome {
        // One cache per existing execution owner, not per Linux task. No TLS,
        // cross-worker lock, or new thread is needed. Memory identities include
        // the original mm and code generations; flags/registers remain per CPU.
        // A caller may have warmed the standalone API before handing this CPU
        // to a runtime. Release that old per-task working set on the transition.
        if !self.decoded.slots.is_empty() {
            self.decoded.slots = Vec::new();
            self.decoded.recent = Vec::new();
            self.decoded.data = None;
        }
        engine.decoded.stats = self.decoded.stats;
        let result = self.execute_cached(memory, budget, &mut engine.decoded, cooperative);
        self.decoded.stats = engine.decoded.stats;
        result
    }
    pub(super) fn run_cached(
        &mut self,
        memory: &mut impl CpuMemory,
        budget: u64,
        cooperative: bool,
    ) -> SliceOutcome {
        // Move the derived cache out once per slice; architectural state stays
        // directly accessible throughout execution, with no copy or FFI bounce.
        let mut cache = std::mem::take(&mut self.decoded);
        let result = self.execute_cached(memory, budget, &mut cache, cooperative);
        self.decoded = cache;
        result
    }
    fn execute_cached<M: CpuMemory>(
        &mut self,
        memory: &mut M,
        budget: u64,
        cache: &mut Cache,
        cooperative: bool,
    ) -> SliceOutcome {
        self.execute_cached_native(
            memory,
            budget,
            cache,
            cooperative,
            &mut trames_engine::DeferredNative,
        )
    }
    pub(super) fn run_worker_native<
        H: trames_engine::NativeHandler<trames_memory::parallel::View>,
    >(
        &mut self,
        engine: &mut super::Engine,
        memory: &mut trames_memory::parallel::View,
        budget: u64,
        cooperative: bool,
        handler: &mut H,
    ) -> SliceOutcome {
        if !self.decoded.slots.is_empty() {
            self.decoded.slots = Vec::new();
            self.decoded.recent = Vec::new();
            self.decoded.data = None;
        }
        engine.decoded.stats = self.decoded.stats;
        let result =
            self.execute_cached_native(memory, budget, &mut engine.decoded, cooperative, handler);
        self.decoded.stats = engine.decoded.stats;
        result
    }
    fn execute_cached_native<M: CpuMemory, H: trames_engine::NativeHandler<M>>(
        &mut self,
        memory: &mut M,
        budget: u64,
        cache: &mut Cache,
        cooperative: bool,
        handler: &mut H,
    ) -> SliceOutcome {
        // Initialize once per execution slice, outside hot code-page lookups.
        // All prior CPU loans ended before entry. Dormant read rows are inert
        // until poll_mappings/borrow revalidate them below.
        memory.refresh_mappings();
        if cache.slots.is_empty() && budget != 0 {
            cache.slots.resize_with(SLOTS, || None);
            cache.recent.resize(SETS, 0);
        }
        // Keep the small pending flag recipe separate from the register file.
        // Common handlers may retain it in host locals; fallback/exit boundaries
        // publish it before any architectural observer can see CPU state.
        let data =
            if budget != 0 && self.execution.interpreter_data_tlb && memory.interpreter_available()
            {
                Some(Rc::clone(
                    cache
                        .data
                        .get_or_insert_with(|| Rc::new(DataTlb::default())),
                ))
            } else {
                None
            };
        let _loan = data.as_ref().map(|data| {
            data.poll_mappings(memory);
            DataTlb::borrow(
                data,
                memory.interpreter_stable(),
                memory.interpreter_scope(),
            )
        });
        self.cached_slice(memory, budget, cache, data.as_deref(), cooperative, handler)
    }
    fn cached_slice<M: CpuMemory, H: trames_engine::NativeHandler<M>>(
        &mut self,
        memory: &mut M,
        budget: u64,
        cache: &mut Cache,
        data: Option<&DataTlb>,
        cooperative: bool,
        handler: &mut H,
    ) -> SliceOutcome {
        let mut executed = 0;
        let mut native_calls = 0;
        // Same bounded instruction poll as the session worker, including direct
        // embeddings with an unbounded outer budget. No per-access epoch check.
        const MAPPING_POLL: u64 = 65_536;
        let live_mappings = memory.interpreter_mapping_epoch().is_some();
        let mut next_poll = if live_mappings {
            MAPPING_POLL
        } else {
            u64::MAX
        };
        while executed < budget {
            if self.pc & 3 != 0 {
                return self.slice_fault(
                    CpuFault::Memory {
                        pc: self.pc,
                        error: trames_memory::MemoryError::Alignment(self.pc),
                    },
                    executed,
                );
            }
            if let Some(data) = data {
                data.before_checked();
            }
            let page = match cache.page(
                memory,
                self.pc,
                data.is_some(),
                self.execution.interpreter_cached_extensions,
                self.execution.interpreter_fusion,
            ) {
                Ok((page, _)) => std::ptr::from_mut(page),
                Err(error) => {
                    return self.slice_fault(CpuFault::Memory { pc: self.pc, error }, executed)
                }
            };
            match dispatch::run(
                self,
                memory,
                page,
                cache,
                (budget.min(next_poll).saturating_sub(executed), executed),
                data,
                cooperative,
            ) {
                TailExit::Page(count) => executed = count,
                TailExit::Budget(count) => {
                    executed = count;
                    if live_mappings && executed >= next_poll && executed < budget {
                        if let Some(data) = data {
                            data.poll_mappings(memory);
                        } else {
                            memory.refresh_mappings();
                        }
                        next_poll = executed.saturating_add(MAPPING_POLL);
                    } else {
                        return SliceOutcome::Yield {
                            instructions: executed,
                        };
                    }
                }
                TailExit::Stop(outcome) => {
                    let SliceOutcome::NativeCall {
                        instructions,
                        pc,
                        module,
                        function,
                    } = outcome
                    else {
                        return outcome;
                    };
                    if !self.execution.native_stub_fusion || !handler.enabled() {
                        return outcome;
                    }
                    let call = trames_engine::NativeCall {
                        pc,
                        module,
                        function,
                        args: [self.x(0), self.x(1), self.x(2)],
                    };
                    if !handler.read_only(call) {
                        if let Some(data) = data {
                            data.clear();
                        }
                    }
                    self.clear_exclusive();
                    let Some(value) = handler.invoke(memory, call) else {
                        return outcome;
                    };
                    self.set_x(0, value.value);
                    self.set_x(1, u64::from(value.fallback));
                    self.pc = pc.wrapping_add(4);
                    executed = instructions + 1;
                    if !value.fallback
                        && self.native_return(memory, budget.saturating_sub(executed))
                    {
                        executed += 1;
                    }
                    native_calls += 1;
                    if native_calls == 32 {
                        return SliceOutcome::Yield {
                            instructions: executed,
                        };
                    }
                }
            }
        }
        SliceOutcome::Yield {
            instructions: executed,
        }
    }
    // Inline each operation into its tail handler. TAG comes only from the
    // exhaustive tail_next dispatcher, with no intervening cache mutation.
    // The specialization removes the redundant second operation dispatch.
    #[inline(always)]
    fn execute_decoded<M: CpuMemory, const TAG: usize>(
        &mut self,
        ins: &Instruction,
        memory: &mut M,
        remaining: u64,
        flags: &mut ConditionFlags,
        pc: u64,
    ) -> Result<(Event, u64, u64), CpuFault> {
        let mut next = pc.wrapping_add(4);
        let mut count = 1;
        let (rd, rn, rm) = (ins.rd.index(), ins.rn.index(), ins.rm.index());
        let wide = ins.wide;
        let mask = width_mask(wide);
        match ins.op {
            Op::Nop if TAG == 0 => {}
            Op::Svc if TAG == 1 => {
                return Ok((Event::Syscall, 1, next));
            }
            Op::Move { opc, shift, value } if TAG == 2 => {
                let value = match opc {
                    0 => !value,
                    2 => value,
                    _ => (self.slot_read(rn) & !(0xffffu64 << shift)) | value,
                };
                self.slot_put(rd, value, wide, false);
            }
            Op::Address { immediate } if TAG == 3 => self.slot_write(
                rd,
                if wide {
                    (pc & !4095).wrapping_add(immediate << 12)
                } else {
                    pc.wrapping_add(immediate)
                },
            ),
            Op::AddImmediate { value } if TAG == 4 => {
                self.slot_put(rd, self.slot_reg(rn, true).wrapping_add(value), wide, true);
            }
            Op::FlagsImmediate { sub, value } if TAG == 5 => {
                let value = flags.calculate(self.slot_reg(rn, true), value, sub, true, wide);
                self.slot_put(rd, value, wide, false);
            }
            Op::AddShift {
                sub,
                flags: set_flags,
                kind,
                amount,
            } if TAG == 6 => {
                let value = flags.calculate(
                    self.slot_read(rn),
                    shifted(self.slot_read(rm), kind as u32, amount as u32, wide),
                    sub,
                    set_flags,
                    wide,
                );
                self.slot_put(rd, value, wide, false);
            }
            Op::FlagsBranch {
                value,
                offset,
                condition,
                sub,
                immediate,
                kind,
                amount,
            } if TAG == 7 => {
                let left = self.slot_reg(rn, immediate);
                let right = if immediate {
                    value
                } else {
                    shifted(self.slot_read(rm), kind as u32, amount as u32, wide)
                };
                let value = flags.calculate(left, right, sub, true, wide);
                self.slot_put(rd, value, wide, false);
                if remaining >= 2 {
                    next = if flags.condition(condition as u32) {
                        next.wrapping_add(offset)
                    } else {
                        next.wrapping_add(4)
                    };
                    count = 2;
                }
            }
            Op::LogicalShift {
                opc,
                invert,
                kind,
                amount,
            } if TAG == 8 => {
                let rhs = shifted(self.slot_read(rm), kind as u32, amount as u32, wide);
                self.decoded_logical(ins, if invert { !rhs } else { rhs }, opc, false, flags);
            }
            Op::LogicalImmediate { opc, value } if TAG == 9 => {
                self.decoded_logical(ins, value, opc, opc != 3, flags)
            }
            Op::Bitfield {
                opc,
                r,
                s,
                wmask,
                tmask,
            } if TAG == 10 => {
                let input = self.slot_read(rn) & mask;
                let value = if wide {
                    input.rotate_right(r as u32)
                } else {
                    (input as u32).rotate_right(r as u32) as u64
                };
                let value = match opc {
                    0 => {
                        let top = if self.slot_read(rn) & (1 << s) != 0 {
                            mask
                        } else {
                            0
                        };
                        (top & !tmask) | (value & wmask & tmask)
                    }
                    1 => {
                        (self.slot_read(rm) & !tmask)
                            | (((self.slot_read(rm) & !wmask) | (value & wmask)) & tmask)
                    }
                    _ => value & wmask & tmask,
                };
                self.slot_put(rd, value, wide, false);
            }
            Op::Select {
                condition,
                invert,
                increment,
            } if TAG == 11 => {
                let value = if flags.condition(condition as u32) {
                    self.slot_read(rn)
                } else {
                    let value = if invert {
                        !self.slot_read(rm)
                    } else {
                        self.slot_read(rm)
                    };
                    if increment {
                        value.wrapping_add(1)
                    } else {
                        value
                    }
                };
                self.slot_put(rd, value, wide, false);
            }
            Op::AddExtended {
                sub,
                flags: set_flags,
                signed,
                bits,
                amount,
            } if TAG == 12 => {
                let rhs = self.slot_read(rm) & ones(bits as u32);
                let rhs = if signed {
                    sign_extend(rhs, bits as u32)
                } else {
                    rhs
                };
                let value = flags.calculate(
                    self.slot_reg(rn, true),
                    rhs.wrapping_shl(amount as u32),
                    sub,
                    set_flags,
                    wide,
                );
                self.slot_put(rd, value, wide, !set_flags);
            }
            Op::Compare {
                condition,
                immediate,
                sub,
                nzcv,
            } if TAG == 13 => {
                if flags.condition(condition as u32) {
                    flags.calculate(
                        self.slot_read(rn),
                        if immediate {
                            rm as u64
                        } else {
                            self.slot_read(rm)
                        },
                        sub,
                        true,
                        wide,
                    );
                } else {
                    flags.set(nzcv as u32);
                }
            }
            Op::Multiply { kind, ra, sub } if TAG == 14 => {
                let product = match kind {
                    0 => self.slot_read(rn).wrapping_mul(self.slot_read(rm)),
                    1 => (self.slot_read(rn) as u32 as i32 as i64)
                        .wrapping_mul(self.slot_read(rm) as u32 as i32 as i64)
                        as u64,
                    5 => (self.slot_read(rn) as u32 as u64) * (self.slot_read(rm) as u32 as u64),
                    2 => {
                        ((self.slot_read(rn) as i64 as i128 * self.slot_read(rm) as i64 as i128)
                            >> 64) as u64
                    }
                    _ => ((self.slot_read(rn) as u128 * self.slot_read(rm) as u128) >> 64) as u64,
                };
                let value = if matches!(kind, 2 | 6) {
                    product
                } else if sub {
                    self.slot_read(ra.index()).wrapping_sub(product)
                } else {
                    self.slot_read(ra.index()).wrapping_add(product)
                };
                self.slot_put(rd, value, wide, false);
            }
            Op::ShiftVariable { kind } if TAG == 15 => {
                let amount = (self.slot_read(rm) & if wide { 63 } else { 31 }) as u32;
                self.slot_put(
                    rd,
                    shifted(self.slot_read(rn), kind as u32, amount, wide),
                    wide,
                    false,
                );
            }
            Op::Divide { signed } if TAG == 16 => {
                let a = self.slot_read(rn) & mask;
                let b = self.slot_read(rm) & mask;
                let value = if signed && !wide {
                    let divisor = b as u32 as i32;
                    if divisor == 0 {
                        0
                    } else {
                        (a as u32 as i32).wrapping_div(divisor) as u32 as u64
                    }
                } else if b == 0 {
                    0
                } else if signed {
                    (a as i64).wrapping_div(b as i64) as u64
                } else {
                    a / b
                };
                self.slot_put(rd, value, wide, false);
            }
            Op::Branch { offset, link } if TAG == 17 => {
                if link {
                    self.slot_write(30, next);
                }
                next = pc.wrapping_add(offset);
            }
            Op::RegisterBranch { link } if TAG == 18 => {
                let target = self.slot_read(rn);
                if link {
                    self.slot_write(30, next);
                }
                next = target;
            }
            Op::CompareBranch { offset, nonzero } if TAG == 19 => {
                if (self.slot_read(rd) & mask != 0) == nonzero {
                    next = pc.wrapping_add(offset);
                }
            }
            Op::TestBranch {
                offset,
                bit,
                nonzero,
            } if TAG == 20 => {
                if (self.slot_read(rd) & (1 << bit) != 0) == nonzero {
                    next = pc.wrapping_add(offset);
                }
            }
            Op::ConditionalBranch { offset, condition } if TAG == 21 => {
                if flags.condition(condition as u32) {
                    next = pc.wrapping_add(offset);
                }
            }
            Op::MemoryImmediate {
                addressing,
                size,
                opc,
                vector,
            }
            | Op::CheckedMemoryImmediate {
                addressing,
                size,
                opc,
                vector,
            } if TAG == 22 => {
                if !vector && size == 8 && opc == 2 {
                    return Ok((Event::Continue, 1, next));
                }
                let base = self.slot_reg(rn, true);
                let (address, writeback) = match addressing {
                    Addressing::Offset(offset) => (base.wrapping_add(offset), None),
                    Addressing::Pre(offset) => {
                        let address = base.wrapping_add(offset);
                        (address, Some(address))
                    }
                    Addressing::Post(offset) => (base, Some(base.wrapping_add(offset))),
                    Addressing::Register { option, shift } => {
                        let index = match option {
                            2 => self.slot_read(rm) as u32 as u64,
                            6 => self.slot_read(rm) as u32 as i32 as i64 as u64,
                            _ => self.slot_read(rm),
                        };
                        (base.wrapping_add(index.wrapping_shl(shift as u32)), None)
                    }
                };
                let size = size as usize;
                let fault = |error| CpuFault::Memory { pc, error };
                if if vector { opc & 1 != 0 } else { opc != 0 } {
                    let raw =
                        super::load_store::read_operand(memory, address, size).map_err(fault)?;
                    if vector {
                        self.vectors[rd] = raw;
                    } else {
                        let mut value = raw as u64;
                        if opc >= 2 {
                            value = sign_extend(value, size as u32 * 8);
                        }
                        if opc == 3 {
                            value &= u32::MAX as u64;
                        }
                        self.slot_write(rd, value);
                    }
                } else {
                    let value = if vector {
                        self.vectors[rd]
                    } else {
                        self.slot_read(rd) as u128
                    };
                    super::load_store::write_operand(memory, address, size, value)
                        .map_err(fault)?;
                }
                if let Some(value) = writeback {
                    self.slot_put(rn, value, true, true);
                }
            }
            Op::Pair {
                offset,
                size,
                second,
                load,
                vector,
                signed,
                writeback,
                post,
            }
            | Op::CheckedPair {
                offset,
                size,
                second,
                load,
                vector,
                signed,
                writeback,
                post,
            } if TAG == 23 => {
                let base = self.slot_reg(rn, true);
                let address = if post {
                    base
                } else {
                    base.wrapping_add(offset)
                };
                let second = second.index();
                let fault = |error| CpuFault::Memory { pc, error };
                if load {
                    let (first, other) = match size {
                        4 => {
                            let pair =
                                u64::from_le_bytes(memory.read_array(address).map_err(fault)?);
                            (pair as u32 as u128, (pair >> 32) as u128)
                        }
                        8 => {
                            let pair =
                                u128::from_le_bytes(memory.read_array(address).map_err(fault)?);
                            (pair as u64 as u128, pair >> 64)
                        }
                        _ => {
                            let pair = memory.read_array::<32>(address).map_err(fault)?;
                            (
                                u128::from_le_bytes(pair[..16].try_into().expect("first vector")),
                                u128::from_le_bytes(pair[16..].try_into().expect("second vector")),
                            )
                        }
                    };
                    if vector {
                        self.vectors[rd] = first;
                        self.vectors[second] = other;
                    } else {
                        self.slot_write(
                            rd,
                            if signed {
                                sign_extend(first as u64, 32)
                            } else {
                                first as u64
                            },
                        );
                        self.slot_write(
                            second,
                            if signed {
                                sign_extend(other as u64, 32)
                            } else {
                                other as u64
                            },
                        );
                    }
                } else {
                    let first = if vector {
                        self.vectors[rd]
                    } else {
                        self.slot_read(rd) as u128
                    };
                    let other = if vector {
                        self.vectors[second]
                    } else {
                        self.slot_read(second) as u128
                    };
                    match size {
                        4 => memory
                            .write_array(
                                address,
                                ((first as u32 as u64) | ((other as u32 as u64) << 32))
                                    .to_le_bytes(),
                            )
                            .map_err(fault)?,
                        8 => memory
                            .write_array(
                                address,
                                ((first as u64 as u128) | ((other as u64 as u128) << 64))
                                    .to_le_bytes(),
                            )
                            .map_err(fault)?,
                        _ => {
                            let mut bytes = [0; 32];
                            bytes[..16].copy_from_slice(&first.to_le_bytes());
                            bytes[16..].copy_from_slice(&other.to_le_bytes());
                            memory.write_array(address, bytes).map_err(fault)?;
                        }
                    }
                }
                if writeback {
                    self.slot_put(rn, base.wrapping_add(offset), true, true);
                }
            }
            Op::Memory { .. } if TAG == 24 => {
                self.pc = pc;
                if !self.execute_memory(ins.word, memory)? {
                    return Err(CpuFault::Instruction {
                        pc,
                        instruction: ins.word,
                    });
                }
            }
            Op::CompareRegistersBranch(branch) if TAG == 26 => {
                if branch.taken(
                    self.slot_read(branch.register as usize),
                    if branch.immediate() {
                        0
                    } else {
                        self.slot_read(branch.operand as usize)
                    },
                ) {
                    next = pc.wrapping_add(branch.offset as i64 as u64);
                }
            }
            Op::Lookup(lookup) if TAG == 27 => self.apply_lookup(lookup),
            Op::SystemRead(kind) if TAG == 44 => {
                let value = extensions::system_value::<true>(self, flags, kind);
                self.slot_write(rd, value);
            }
            Op::Vector(form) if TAG == 49 => simd::execute(self, ins, form),
            Op::Structure(form) if TAG == 50 => {
                memory_extensions::structure(self, ins, form, memory, pc)?
            }
            Op::Ordered(form) if TAG == 51 => {
                memory_extensions::ordered(self, ins, form, memory, pc)?
            }
            Op::TestFlagsBranch(form) if TAG == 53 => {
                fusion::test_flags(self, ins, form, flags);
                if remaining >= 2 {
                    next = pc.wrapping_add(if flags.condition(form.condition as u32) {
                        4u64.wrapping_add(form.offset)
                    } else {
                        8
                    });
                    count = 2;
                }
            }
            Op::LoadBranch(form) if TAG == 54 => {
                (count, next) = fusion::load(self, ins, form, memory, remaining, pc)?;
            }
            Op::Pair2(_) if TAG == 55 => {
                return fusion::pair(self, ins, memory, remaining, flags, pc);
            }
            Op::FloatScalar(form) if TAG == 46 => floating::scalar(self, ins, form),
            Op::FloatCompare(form) if TAG == 47 => floating::compare(self, ins, form, flags),
            Op::FloatConvert(form) if TAG == 48 => floating::convert(self, ins, form),
            Op::Crc { bytes, castagnoli } if TAG == 45 => {
                let value = extensions::crc(
                    bytes,
                    castagnoli,
                    self.slot_read(rn) as u32,
                    self.slot_read(rm),
                );
                self.slot_write(rd, value as u64);
            }
            Op::FallbackWrite | Op::FallbackPure { .. } if matches!(TAG, 25 | 52) => {
                self.pc = pc;
                self.condition_flags = *flags;
                let result = self.execute_instruction(ins.word, memory);
                *flags = self.condition_flags;
                return result.map(|event| (event, 1, self.pc));
            }
            // SAFETY: tail_next selects this specialization from this exact
            // entry's Op. No code-cache mutation occurs before executing it.
            _ => unsafe { std::hint::unreachable_unchecked() },
        }
        Ok((Event::Continue, count, next))
    }
    #[inline]
    fn decoded_logical(
        &mut self,
        ins: &Instruction,
        rhs: u64,
        opc: u8,
        sp: bool,
        flags: &mut ConditionFlags,
    ) {
        let (rd, rn, wide) = (ins.rd.index(), ins.rn.index(), ins.wide);
        let value = match opc {
            0 | 3 => self.slot_read(rn) & rhs,
            1 => self.slot_read(rn) | rhs,
            _ => self.slot_read(rn) ^ rhs,
        } & width_mask(wide);
        if opc == 3 {
            flags.set(
                ((value & (if wide { 1 << 63 } else { 1 << 31 }) != 0) as u32) << 3
                    | ((value == 0) as u32) << 2,
            );
        }
        self.slot_put(rd, value, wide, sp);
    }
}

#[inline(always)]
fn memory_address(cpu: &Cpu, ins: &Instruction) -> (u64, Option<u64>) {
    let base = cpu.slot_reg(ins.rn.index(), true);
    match ins.op {
        Op::MemoryImmediate { addressing, .. } => match addressing {
            Addressing::Offset(n) => (base.wrapping_add(n), None),
            Addressing::Pre(n) => {
                let a = base.wrapping_add(n);
                (a, Some(a))
            }
            Addressing::Post(n) => (base, Some(base.wrapping_add(n))),
            Addressing::Register { option, shift } => {
                let value = cpu.slot_read(ins.rm.index());
                let index = match option {
                    2 => value as u32 as u64,
                    6 => value as u32 as i32 as i64 as u64,
                    _ => value,
                };
                (base.wrapping_add(index.wrapping_shl(shift as u32)), None)
            }
        },
        Op::Pair {
            offset,
            writeback,
            post,
            ..
        } => (
            if post {
                base
            } else {
                base.wrapping_add(offset)
            },
            writeback.then(|| base.wrapping_add(offset)),
        ),
        // SAFETY: the static handler tables are selected only for the
        // matching validated private decoded operation/constant width.
        _ => unsafe { std::hint::unreachable_unchecked() },
    }
}
#[inline(always)]
unsafe fn load_value<const N: usize>(p: *mut u8) -> u128 {
    // The instantiated width is known at compilation; no u128 transport or
    // helper call survives for scalar byte/half/word/doubleword instructions.
    unsafe {
        match N {
            1 => u8::from_le_bytes(trames_memory::read_guest_array::<1>(p)) as u128,
            2 => u16::from_le_bytes(trames_memory::read_guest_array::<2>(p)) as u128,
            4 => u32::from_le_bytes(trames_memory::read_guest_array::<4>(p)) as u128,
            8 => u64::from_le_bytes(trames_memory::read_guest_array::<8>(p)) as u128,
            16 => u128::from_le_bytes(trames_memory::read_guest_array::<16>(p)),
            // SAFETY: the static handler tables are selected only for the
            // matching validated private decoded operation/constant width.
            _ => std::hint::unreachable_unchecked(),
        }
    }
}
// Direct guest-to-architectural-vector transfer; no temporary byte array or
// u128 stack transport. The caller retains the original page guard/CPU loan.
#[inline(always)]
unsafe fn load_vector<const N: usize>(pointer: *const u8, destination: *mut u128) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        macro_rules! load { ($instruction:literal) => {{
            std::arch::asm!($instruction, "str q0, [{destination}]", pointer=in(reg) pointer,
                destination=in(reg) destination, out("v0") _, options(nostack, preserves_flags));
        }}; }
        match N {
            1 => load!("ldr b0, [{pointer}]"),
            2 => load!("ldr h0, [{pointer}]"),
            4 => load!("ldr s0, [{pointer}]"),
            8 => load!("ldr d0, [{pointer}]"),
            16 => load!("ldr q0, [{pointer}]"),
            _ => std::hint::unreachable_unchecked(),
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    unsafe {
        destination.write(load_value::<N>(pointer.cast_mut()));
    }
}
#[inline(always)]
unsafe fn store_value<const N: usize>(p: *mut u8, value: u128) {
    unsafe {
        match N {
            1 => trames_memory::write_guest_array(p, [value as u8]),
            2 => trames_memory::write_guest_array(p, (value as u16).to_le_bytes()),
            4 => trames_memory::write_guest_array(p, (value as u32).to_le_bytes()),
            8 => trames_memory::write_guest_array(p, (value as u64).to_le_bytes()),
            16 => trames_memory::write_guest_array(p, value.to_le_bytes()),
            // SAFETY: the static handler tables are selected only for the
            // matching validated private decoded operation/constant width.
            _ => std::hint::unreachable_unchecked(),
        }
    }
}

#[cfg(test)]
use trames_memory::Memory;
#[cfg(test)]
mod tests {
    #[test]
    fn unbounded_cached_cpu_polls_live_unmap_with_and_without_data_loans() {
        use trames_memory::{
            parallel::{AnonymousEdit, View},
            Access, CpuMemory, Memory, MemoryError, Permissions,
        };
        const BASE: u64 = 0x1000_0000;
        for data_tlb in [true, false] {
            let mut memory = Memory::default();
            memory.map(0x1000, 4096, Permissions::RW).unwrap();
            // LDR x0,[x1]; STR x0,[x2]; B back. The independent flag proves
            // instructions are running inside the unbounded outer entry.
            for (i, word) in [0xf9400020u32, 0xf9000040, 0x17fffffe]
                .into_iter()
                .enumerate()
            {
                memory
                    .write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
                    .unwrap();
            }
            memory.protect(0x1000, 4096, Permissions::RX).unwrap();
            memory.map(BASE, 2 * 1024 * 1024, Permissions::RW).unwrap();
            memory.prepare_interpreter_mappings().unwrap();
            let mut reader = memory.parallel_view(&mut Default::default()).unwrap();
            let mut issuer = reader.clone();
            assert!(unsafe { View::try_shared_raw_epoch(&mut [&mut reader, &mut issuer]) });
            issuer.write_array(BASE, 71u64.to_le_bytes()).unwrap();
            let (tx, done) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let mut cpu = super::Cpu::new(0x1000, 0);
                cpu.set_interpreter_data_tlb(data_tlb);
                cpu.set_x(1, BASE);
                cpu.set_x(2, BASE + 4096);
                let outcome = cpu.run_with_engine(&mut Default::default(), &mut reader, u64::MAX);
                tx.send(outcome).unwrap();
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while issuer.read_array::<8>(BASE + 4096).unwrap() != 71u64.to_le_bytes() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "CPU never entered its loop"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            memory
                .edit_anonymous_live(BASE, 4096, AnonymousEdit::Unmap)
                .unwrap()
                .unwrap();
            issuer.finish_mapping_edit();
            assert_eq!(
                issuer.check(BASE, 1, Access::Read),
                Err(MemoryError::Unmapped(BASE))
            );
            assert!(matches!(
                done.recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap(),
                super::SliceOutcome::Fault(super::CpuFault::Memory {
                    error: MemoryError::Unmapped(BASE),
                    ..
                })
            ));
            worker.join().unwrap();
        }
    }
    use super::*;
    use crate::Flags;
    use trames_memory::Permissions;

    fn memory(words: &[u32]) -> Memory {
        let mut memory = Memory::default();
        memory
            .map(
                0x1000,
                PAGE_SIZE,
                Permissions {
                    read: true,
                    write: true,
                    execute: true,
                },
            )
            .unwrap();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        for (i, word) in words.iter().enumerate() {
            memory
                .write(0x1000 + i as u64 * 4, &word.to_le_bytes())
                .unwrap();
        }
        memory
    }
    fn equal(a: &Cpu, b: &Cpu) {
        assert_eq!(a.registers, b.registers);
        assert_eq!(a.registers[32], 0, "ZERO is immutable");
        assert_eq!(b.registers[32], 0, "oracle ZERO is immutable");
        assert_eq!(
            (
                a.pc,
                a.sp(),
                a.flags(),
                a.fpcr,
                a.fpsr,
                a.tpidr_el0,
                a.exclusive
            ),
            (
                b.pc,
                b.sp(),
                b.flags(),
                b.fpcr,
                b.fpsr,
                b.tpidr_el0,
                b.exclusive
            )
        );
        assert_eq!(a.vectors, b.vectors);
    }
    #[test]
    fn data_tlb_loops_keep_exact_budgets_state_and_tagged_addresses() {
        for (load, store) in [
            (0x39400020, 0x39000020),
            (0x79400020, 0x79000020),
            (0xb9400020, 0xb9000020),
            (0xf9400020, 0xf9000020),
        ] {
            let words = [load, 0x91000400, store, 0xf1000442, 0x54ffff81, 0xd4000001];
            for enabled in [false, true] {
                for budget in (1..=32).chain([1024, 2048]) {
                    let mut actual = memory(&words);
                    actual.write_array(0x2000, 7u64.to_le_bytes()).unwrap();
                    let mut expected = actual.clone();
                    let mut cpu = Cpu::new(0x1000, 0x2ff0);
                    cpu.set_interpreter_data_tlb(enabled);
                    cpu.set_x(1, 0xab00_0000_0000_2000);
                    cpu.set_x(2, 7);
                    cpu.set_nzcv(11);
                    let mut oracle = cpu.clone();
                    let mut engine = super::super::Engine::default();
                    loop {
                        let a = cpu.run_with_engine(&mut engine, &mut actual, budget);
                        let b = oracle.run_reference(&mut expected, budget);
                        assert_eq!(format!("{a:?}"), format!("{b:?}"));
                        equal(&cpu, &oracle);
                        assert_eq!(
                            actual.read_array::<16>(0x2000).unwrap(),
                            expected.read_array::<16>(0x2000).unwrap()
                        );
                        if matches!(a, SliceOutcome::Syscall { .. }) {
                            break;
                        }
                        assert!(matches!(a, SliceOutcome::Yield { .. }));
                    }
                    if let Some(data) = &engine.decoded.data {
                        assert!(data.lookup::<8, true>(0x2000).is_none());
                    }
                }
            }
        }
    }
    #[test]
    fn guarded_scalar_vector_and_pair_loads_match_reference_without_operand_buffers() {
        for word in [
            0x39400020, 0x79400020, 0xb9400020, 0xf9400020, 0xb9800020, 0x3d400020, 0x7d400020,
            0xbd400020, 0xfd400020, 0x3dc00020, 0x29400820, 0xa9400820, 0x2d400820, 0x6d400820,
            0xad400820,
        ] {
            for offset in [0, 1, 4064] {
                let mut root = memory(&[word, word, 0xd4000001]);
                root.write(
                    0x2000,
                    &(0..4096).map(|x| (x * 19) as u8).collect::<Vec<_>>(),
                )
                .unwrap();
                let mut a = root.parallel_view(&mut Default::default()).unwrap();
                let mut b = a.clone();
                assert!(unsafe {
                    trames_memory::parallel::View::try_private_epoch(&mut [&mut a, &mut b])
                });
                let mut cpu = Cpu::new(0x1000, 0);
                cpu.set_x(1, 0x2000 + offset);
                for reg in 0..32 {
                    cpu.set_vector(reg, u128::MAX);
                }
                let mut oracle = cpu.clone();
                let mut engine = crate::Engine::default();
                let actual = cpu.run_with_engine(&mut engine, &mut a, 4096);
                let expected = oracle.run_reference(&mut b, 4096);
                assert_eq!(
                    format!("{actual:?}"),
                    format!("{expected:?}"),
                    "{word:08x}/{offset}"
                );
                assert_eq!(
                    cpu.architectural_state(),
                    oracle.architectural_state(),
                    "{word:08x}/{offset}"
                );
                assert!(engine.decoded.data.as_ref().unwrap().cached_read_hits.get() > 0);
            }
        }
    }
    #[test]
    fn frozen_readonly_rw_pages_cache_guarded_reads_and_decline_writes_once() {
        let mut root = memory(&[
            0xf9400020, 0x91000400, 0xf9000020, 0xf1000442, 0x54ffff81, 0xd4000001,
        ]);
        root.write_array(0x2000, 0u64.to_le_bytes()).unwrap();
        let mut a = root.parallel_view(&mut Default::default()).unwrap();
        let mut b = a.clone();
        assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut a, &mut b]) });
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(1, 0x2000);
        cpu.set_x(2, 100);
        let mut engine = super::super::Engine::default();
        assert!(matches!(
            cpu.run_with_engine(&mut engine, &mut a, 2048),
            SliceOutcome::Syscall { instructions: 501 }
        ));
        assert_eq!(a.read_array::<8>(0x2000).unwrap(), 100u64.to_le_bytes());
        assert_eq!(engine.decoded.data.as_ref().unwrap().declines.get(), 1);
        assert_eq!(
            engine.decoded.data.as_ref().unwrap().cached_read_hits.get(),
            99
        );
        b.write_array(0x2000, 200u64.to_le_bytes()).unwrap();
        assert_eq!(a.read_array::<8>(0x2000).unwrap(), 200u64.to_le_bytes());
    }
    #[test]
    fn compact_trace_and_exact_drain_agree_at_page_and_credit_boundaries() {
        for budget in [0, 1, 1023, 1024, 1025, 2047, 2048, 3000, 3001, 3002, 4096] {
            let mut actual = memory(&[
                0xf9400020, 0x91000400, 0xf9000020, 0xf1000442, 0x54ffff81, 0xd4000001,
            ]);
            actual.write_array(0x2000, 0u64.to_le_bytes()).unwrap();
            let mut expected = actual.clone();
            let mut cpu = Cpu::new(0x1000, 0x2ff0);
            cpu.set_x(1, 0x2000);
            cpu.set_x(2, 600);
            cpu.set_nzcv(11);
            let mut oracle = cpu.clone();
            assert_eq!(
                format!("{:?}", cpu.run_slice(&mut actual, budget)),
                format!("{:?}", oracle.run_reference(&mut expected, budget)),
                "budget {budget}"
            );
            equal(&cpu, &oracle);
            assert_eq!(
                actual.read_array::<8>(0x2000).unwrap(),
                expected.read_array::<8>(0x2000).unwrap()
            );
        }
        for budget in [1023, 1024, 1025, 4096] {
            let mut actual = memory(&vec![0x91000400; PAGE_WORDS]);
            let mut expected = actual.clone();
            let mut cpu = Cpu::new(0x1000, 0);
            let mut oracle = cpu.clone();
            assert_eq!(
                format!("{:?}", cpu.run_slice(&mut actual, budget)),
                format!("{:?}", oracle.run_reference(&mut expected, budget))
            );
            equal(&cpu, &oracle);
            if budget > 1024 {
                assert_eq!(cpu.fault_retired(), 1024);
            }
        }
        let mut words = vec![0xd503201f; 1020];
        words.push(0xf9400020);
        let mut actual = memory(&words);
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(1, 0x9000);
        assert!(matches!(
            cpu.run_slice(&mut actual, 2048),
            SliceOutcome::Fault(CpuFault::Memory { pc: 0x1ff0, .. })
        ));
        assert_eq!(cpu.pc, 0x1ff0);
        assert_eq!(cpu.fault_retired(), 1020);
    }
    #[test]
    fn cooperative_forward_holes_and_sentinel_have_bounded_overrun() {
        use trames_engine::Cpu as _;
        for forward_hole in [false, true] {
            let mut words = vec![0xd503201f; PAGE_WORDS];
            if forward_hole {
                words[0] = 0x140003ff;
            }
            let mut root = memory(&words);
            let mut view = root.parallel_view(&mut Default::default()).unwrap();
            let mut cpu = Cpu::new(0x1000, 0);
            let mut engine = super::super::Engine::default();
            assert!(matches!(
                cpu.run_scheduled(&mut engine, &mut view, Some(0), false),
                SliceOutcome::Yield { instructions: 0 }
            ));
            assert_eq!(cpu.pc, 0x1000);
            let retired = if forward_hole { 2 } else { 1024 };
            assert!(
                matches!(cpu.run_scheduled(&mut engine, &mut view, Some(1), false), SliceOutcome::Yield { instructions } if instructions == retired)
            );
            assert_eq!(cpu.pc, 0x2000);
            cpu.pc = 0x1000;
            assert!(matches!(
                cpu.run_scheduled(&mut engine, &mut view, Some(1), true),
                SliceOutcome::Yield { instructions: 1 }
            ));
            assert_eq!(cpu.pc, if forward_hole { 0x1ffc } else { 0x1004 });
            cpu.pc = 0x1000;
            cpu.execution.interpreter_cooperative = false;
            assert!(matches!(
                cpu.run_scheduled(&mut engine, &mut view, Some(1), false),
                SliceOutcome::Yield { instructions: 1 }
            ));
        }
    }
    #[test]
    fn erased_dispatch_switches_provider_and_borrowed_view_without_retaining_it() {
        let words = [0xf9400020, 0x91000400, 0xf9000020, 0xd4000001];
        let mut direct = memory(&words);
        let mut parallel = memory(&words);
        direct.write_array(0x2000, 10u64.to_le_bytes()).unwrap();
        parallel.write_array(0x2000, 100u64.to_le_bytes()).unwrap();
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(1, 0x2000);
        let mut engine = super::super::Engine::default();
        for budget in [2048, 4, 2048, 4] {
            cpu.pc = 0x1000;
            assert!(matches!(
                cpu.run_with_engine(&mut engine, &mut direct, budget),
                SliceOutcome::Syscall { instructions: 4 }
            ));
            cpu.pc = 0x1000;
            {
                let mut view = parallel.parallel_view(&mut Default::default()).unwrap();
                assert!(matches!(
                    cpu.run_with_engine(&mut engine, &mut view, budget),
                    SliceOutcome::Syscall { instructions: 4 }
                ));
            }
        }
        assert_eq!(direct.read_array::<8>(0x2000).unwrap(), 14u64.to_le_bytes());
        assert_eq!(
            parallel.read_array::<8>(0x2000).unwrap(),
            104u64.to_le_bytes()
        );
        // Ended views can be replaced while the decoded engine stays alive.
        drop(parallel);
        let mut replacement = memory(&words);
        replacement
            .write_array(0x2000, 1000u64.to_le_bytes())
            .unwrap();
        cpu.pc = 0x1000;
        assert!(matches!(
            cpu.run_with_engine(&mut engine, &mut replacement, 2048),
            SliceOutcome::Syscall { instructions: 4 }
        ));
        assert_eq!(
            replacement.read_array::<8>(0x2000).unwrap(),
            1001u64.to_le_bytes()
        );
    }

    #[test]
    fn admission_mode_is_part_of_the_derived_code_page_key() {
        let mut root = memory(&[0xf9400020, 0x91000400, 0xf9000020, 0xd4000001]);
        root.write_array(0x2000, 0u64.to_le_bytes()).unwrap();
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(1, 0x2000);
        let mut engine = super::super::Engine::default();
        for (i, enabled) in [true, false, true, false].into_iter().enumerate() {
            cpu.pc = 0x1000;
            cpu.set_interpreter_data_tlb(enabled);
            assert!(matches!(
                cpu.run_with_engine(&mut engine, &mut root, 4),
                SliceOutcome::Syscall { instructions: 4 }
            ));
            assert_eq!(
                root.read_array::<8>(0x2000).unwrap(),
                (i as u64 + 1).to_le_bytes()
            );
        }
        assert_eq!(
            engine
                .decoded
                .slots
                .iter()
                .flatten()
                .filter(|p| p.base == 0x1000)
                .count(),
            2
        );
    }
    #[test]
    fn read_rows_survive_short_slices_but_not_a_new_view_or_admission() {
        let mut root = memory(&[0xf9400020, 0xd4000001]);
        root.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        root.write_array(0x2000, 7u64.to_le_bytes()).unwrap();
        let mut view = root.parallel_view(&mut Default::default()).unwrap();
        assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
        let mut engine = super::super::Engine::default();
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(1, 0x2000);
        for n in 0..8 {
            view.write_array(0x2000, (7 + n as u64).to_le_bytes())
                .unwrap();
            cpu.pc = 0x1000;
            assert!(matches!(
                cpu.run_with_engine(&mut engine, &mut view, 2048),
                SliceOutcome::Syscall { instructions: 2 }
            ));
            assert_eq!(cpu.x(0), 7 + n as u64);
            assert_eq!(engine.decoded.data.as_ref().unwrap().admissions.get(), 1);
        }
        // Re-admission revokes cached ownership even for the same View object.
        assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
        cpu.pc = 0x1000;
        cpu.run_with_engine(&mut engine, &mut view, 2048);
        assert_eq!(engine.decoded.data.as_ref().unwrap().admissions.get(), 2);
        drop(view);
        drop(root);
        // The Engine still holds inert addresses after their old owner dies.
        // Equal guest addresses in another allocation must re-enter admission.
        let mut backing = memory(&[0xf9400020, 0xd4000001]);
        backing.write_array(0x2000, 99u64.to_le_bytes()).unwrap();
        let mut other = backing.parallel_view(&mut Default::default()).unwrap();
        assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut other]) });
        cpu.pc = 0x1000;
        cpu.run_with_engine(&mut engine, &mut other, 2048);
        assert_eq!(cpu.x(0), 99);
        assert_eq!(engine.decoded.data.as_ref().unwrap().admissions.get(), 3);
        drop(other);
        drop(backing);
        std::thread::spawn(move || {
            // Moving an inactive Engine must not access its expired read rows.
            let mut replacement = memory(&[0xf9400020, 0xd4000001]);
            replacement
                .write_array(0x2000, 123u64.to_le_bytes())
                .unwrap();
            cpu.pc = 0x1000;
            cpu.run_with_engine(&mut engine, &mut replacement, 2048);
            assert_eq!(cpu.x(0), 123);
        })
        .join()
        .unwrap();
    }
    #[test]
    fn warmed_task_cache_moves_only_after_its_page_loans_end() {
        let words = [0xf9400020, 0x91000400, 0xf9000020, 0xd4000001];
        let mut root = memory(&words);
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(1, 0x2000);
        assert!(matches!(
            cpu.run_slice(&mut root, 4),
            SliceOutcome::Syscall { instructions: 4 }
        ));
        assert!(cpu
            .decoded
            .data
            .as_ref()
            .unwrap()
            .lookup::<8, true>(0x2000)
            .is_none());
        assert!(cpu.clone().decoded.data.is_none());
        drop(root);
        std::thread::spawn(move || {
            let mut root = memory(&words);
            root.write_array(0x2000, 200u64.to_le_bytes()).unwrap();
            cpu.pc = 0x1000;
            assert!(matches!(
                cpu.run_slice(&mut root, 4),
                SliceOutcome::Syscall { instructions: 4 }
            ));
            assert_eq!(root.read_array::<8>(0x2000).unwrap(), 201u64.to_le_bytes());
        })
        .join()
        .unwrap();
    }
    #[test]
    fn readonly_decode_batches_do_not_retire_or_fault_unreached_instructions() {
        // The second instruction faults on data access, not during decode.
        let words = [0x91000400, 0xf9400022, 0x91000400, 0xd4000001];
        for budget in [1, 2, 3, 2048] {
            let mut m = memory(&words);
            m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
            let mut reference = m.clone();
            let mut cpu = Cpu::new(0x1000, 0);
            cpu.set_x(1, 0x9000);
            let mut oracle = cpu.clone();
            let actual = cpu.run_slice(&mut m, budget);
            let expected = oracle.run_reference(&mut reference, budget);
            assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
            equal(&cpu, &oracle);
            assert_eq!(cpu.decode_stats().instructions, 4);
            assert_eq!(cpu.x(0), 1);
        }
        let mut m = memory(&[0x91000400; 32]);
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.run_slice(&mut m, 1);
        assert_eq!(cpu.decode_stats().instructions, 16);
        assert_eq!(cpu.x(0), 1);
        // Changing a prefetched, never-retired word must invalidate that prefix.
        m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write_array(0x1004, 0x91001c00u32.to_le_bytes()).unwrap();
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        cpu.run_slice(&mut m, 1);
        assert_eq!(cpu.x(0), 8);
    }
    #[test]
    fn decode_batches_stop_at_control_flow_and_keep_writable_code_incremental() {
        let words = [0x91000400, 0x14000002, 0x91000400, 0xd4000001];
        let mut m = memory(&words);
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.run_slice(&mut m, 1);
        assert_eq!(cpu.decode_stats().instructions, 1);
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.run_slice(&mut m, 1);
        assert_eq!(cpu.decode_stats().instructions, 2);
        let page = cpu
            .decoded
            .slots
            .iter()
            .flatten()
            .find(|p| p.base == 0x1000)
            .unwrap();
        assert_ne!(page.instructions[2].generation, page.generation);
    }
    #[test]
    fn cold_readonly_fusion_preserves_every_budget_in_serial_and_worker_views() {
        fn compare(actual: &mut impl CpuMemory, expected: &mut impl CpuMemory, budget: u64) {
            let mut cpu = Cpu::new(0x1000, 0x2ff0);
            cpu.set_x(1, 0x2000);
            cpu.set_x(2, 7);
            cpu.set_nzcv(11);
            let mut oracle = cpu.clone();
            let mut engine = super::super::Engine::default();
            loop {
                let a = cpu.run_with_engine(&mut engine, actual, budget);
                let b = oracle.run_reference(expected, budget);
                assert_eq!(format!("{a:?}"), format!("{b:?}"));
                equal(&cpu, &oracle);
                assert_eq!(
                    actual.read_array::<16>(0x2000).unwrap(),
                    expected.read_array::<16>(0x2000).unwrap()
                );
                if matches!(a, SliceOutcome::Syscall { .. }) {
                    break;
                }
                assert!(matches!(a, SliceOutcome::Yield { .. }));
            }
        }
        // Load/add/store plus flags/branch fusion: all successors are decoded
        // before the first cold instruction executes. Exercise every cut point.
        let words = [
            0xf9400020, 0x91000400, 0xf9000020, 0xf1000442, 0x54ffff81, 0xd4000001,
        ];
        for budget in (1..=36).chain([2048]) {
            let mut actual = memory(&words);
            actual.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
            actual.write_array(0x2000, 7u64.to_le_bytes()).unwrap();
            let mut expected = actual.clone();
            compare(&mut actual, &mut expected, budget);
            let mut actual = actual.parallel_view(&mut Default::default()).unwrap();
            let mut expected = expected.parallel_view(&mut Default::default()).unwrap();
            assert!(unsafe {
                trames_memory::parallel::View::try_private_epoch(&mut [&mut actual])
            });
            assert!(unsafe {
                trames_memory::parallel::View::try_private_epoch(&mut [&mut expected])
            });
            compare(&mut actual, &mut expected, budget);
        }
    }
    #[test]
    fn decoded_forms_keep_width_and_register_roles() {
        for base in [
            0x11001400, 0x0b000000, 0x4b000000, 0x0a000000, 0x2a000000, 0x4a000000, 0x52824680,
            0x12824680, 0x72824680, 0x1a800000, 0x1a800400, 0x5a800000, 0x5a800400, 0x13001c00,
            0x33001c00, 0x53001c00, 0x93401c00, 0xb3401c00, 0xd3401c00,
        ] {
            for wide in [0, 1 << 31] {
                for rd in [0, 3, 4, 30, 31] {
                    for rn in [0, 2, 31] {
                        for rm in [1, 3, 31] {
                            let word = base | wide | rd | (rn << 5) | (rm << 16);
                            let mut mem = memory(&[word, 0xd4000001]);
                            let mut cpu = Cpu::new(0x1000, u64::MAX);
                            for reg in 0..31 {
                                cpu.set_x(reg, (0x8000_0001_ffff_ffffu64).rotate_left(reg as u32));
                            }
                            cpu.set_nzcv(11);
                            // Reuse the row in both exact drain and fast trace,
                            // including both outcomes of conditional selects.
                            for (budget, nzcv) in [(1, 11), (2048, 11), (2048, 4)] {
                                cpu.pc = 0x1000;
                                cpu.set_nzcv(nzcv);
                                let mut oracle = cpu.clone();
                                let mut other = mem.clone();
                                assert_eq!(
                                    format!("{:?}", cpu.run_slice(&mut mem, budget)),
                                    format!("{:?}", oracle.run_reference(&mut other, budget)),
                                    "{word:08x}"
                                );
                                equal(&cpu, &oracle);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn transient_values_publish_on_memory_fallback_and_stop_boundaries() {
        for ending in [0xd4000001, 0xd503203f, 0xf9400120, 0x00000000] {
            let words = [
                0x91000400, // add x0,x0,#1
                0x8b000021, // add x1,x1,x0
                0xca010042, // eor x2,x2,x1
                0x91000463, // add x3,x3,#1
                0xf9000100, // str x0,[x8]
                0xf9400101, // ldr x1,[x8]
                0xa9000d02, // stp x2,x3,[x8]
                0xa9400500, // ldp x0,x1,[x8]
                0xdac00002, // rbit x2,x0: reference fallback
                0x8b020063, // add x3,x3,x2
                ending,
            ];
            for budget in (0..=words.len() as u64 + 1).chain([1024, 4096]) {
                let mut mem = memory(&words);
                let mut cpu = Cpu::new(0x1000, 0x2ff0);
                cpu.set_x(8, 0x2000);
                cpu.set_x(9, 0x9000); // unmapped load must preserve prior results
                for iteration in 0..2 {
                    cpu.pc = 0x1000;
                    for reg in 0..4 {
                        cpu.set_x(reg, u64::MAX - reg as u64 - iteration);
                    }
                    let mut oracle = cpu.clone();
                    let mut other = mem.clone();
                    assert_eq!(
                        format!("{:?}", cpu.run_slice(&mut mem, budget)),
                        format!("{:?}", oracle.run_reference(&mut other, budget))
                    );
                    equal(&cpu, &oracle);
                    assert_eq!(
                        mem.read_array::<16>(0x2000).unwrap(),
                        other.read_array::<16>(0x2000).unwrap()
                    );
                }
            }
        }
    }

    #[test]
    fn fused_flags_branches_preserve_budgets_conditions_and_invalidations() {
        for arithmetic in [
            0xf100041f, 0xf10007ff, 0xb1000420, 0x31000420, 0xeb01001f, 0x6b817c1f,
        ] {
            for condition in 0..16 {
                let branch = 0x54000000u32 | (3 << 5) | condition;
                for budget in [1, 2, 3, 4, 4096] {
                    let mut memory =
                        memory(&[arithmetic, branch, 0xd4000001, 0xd503201f, 0xd4000001]);
                    let mut cpu = Cpu::new(0x1004, 1);
                    cpu.run_slice(&mut memory, 1); // warm branch independently
                    cpu.pc = 0x1000;
                    cpu.set_x(0, u64::MAX);
                    cpu.set_x(1, 0x8000000000000001);
                    let mut oracle = cpu.clone();

                    let mut other = memory.clone();
                    assert_eq!(
                        format!("{:?}", cpu.run_slice(&mut memory, budget)),
                        format!("{:?}", oracle.run_reference(&mut other, budget))
                    );
                    equal(&cpu, &oracle);
                    assert!(matches!(
                        cpu.decoded
                            .slots
                            .iter()
                            .flatten()
                            .find(|p| p.base == 0x1000)
                            .unwrap()
                            .instructions[0]
                            .expand_cold(0)
                            .op,
                        Op::FlagsBranch { .. }
                    ));
                    // Replace the branch via another thread. A warmed pair must
                    // not skip the newly reached SVC or use the old target.
                    let mut thread = memory.share();
                    thread
                        .write_array(0x1004, 0xd4000001u32.to_le_bytes())
                        .unwrap();
                    other
                        .write_array(0x1004, 0xd4000001u32.to_le_bytes())
                        .unwrap();
                    cpu.pc = 0x1000;
                    oracle.pc = 0x1000;
                    assert_eq!(
                        format!("{:?}", cpu.run_slice(&mut memory, 3)),
                        format!("{:?}", oracle.run_reference(&mut other, 3))
                    );
                    equal(&cpu, &oracle);
                }
            }
        }
        // No pair spans a page: the branch's execute fault follows the compare.
        let mut memory = memory(&[]);
        memory
            .write_array(0x1ffc, 0xf100041fu32.to_le_bytes())
            .unwrap();
        memory.unmap(0x2000, PAGE_SIZE).unwrap();
        let mut cpu = Cpu::new(0x1ffc, 0);
        let mut oracle = cpu.clone();

        let mut other = memory.clone();
        assert_eq!(
            format!("{:?}", cpu.run_slice(&mut memory, 2)),
            format!("{:?}", oracle.run_reference(&mut other, 2))
        );
        equal(&cpu, &oracle);
    }
    #[test]
    fn unrelated_epochs_keep_decodes_but_exec_remapping_and_collisions_do_not() {
        let mut memory = memory(&[0xd2800020]);
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.run_slice(&mut memory, 1);
        let decoded = cpu.decode_stats().instructions;
        memory.map(0x9000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.protect(0x9000, PAGE_SIZE, Permissions::RX).unwrap();
        cpu.pc = 0x1000;
        cpu.run_slice(&mut memory, 1);
        assert_eq!(cpu.decode_stats().instructions, decoded);
        memory
            .map_fixed(0x1000, PAGE_SIZE, Permissions::RW)
            .unwrap();
        memory
            .write_array(0x1000, 0xd28000e0u32.to_le_bytes())
            .unwrap();
        cpu.pc = 0x1000;
        assert!(matches!(
            cpu.run_slice(&mut memory, 1),
            SliceOutcome::Fault(CpuFault::Memory { .. })
        ));
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        cpu.run_slice(&mut memory, 1);
        assert_eq!(cpu.x(0), 7);
        let refreshed = cpu.decode_stats().instructions;
        assert!(
            refreshed > decoded,
            "remapping invalidates the decoded prefix"
        );
        cpu.pc = 0x1000;
        cpu.run_slice(&mut memory, 1);
        assert_eq!(cpu.decode_stats().instructions, refreshed);
        // Find two conflicting pages and exercise both ways, including eviction.
        let set = |base: u64| {
            ((base >> 12).wrapping_mul(0x9e3779b97f4a7c15) >> (64 - SETS.ilog2())) as usize
        };
        let aliases: Vec<_> = (3..(SETS as u64 * 8))
            .map(|n| n * PAGE_SIZE)
            .filter(|&base| set(base) == set(0x1000))
            .take(2)
            .collect();
        for (i, &base) in aliases.iter().enumerate() {
            memory.map(base, PAGE_SIZE, Permissions::RW).unwrap();
            memory
                .write_array(base, (0xd2800000u32 | ((i as u32 + 10) << 5)).to_le_bytes())
                .unwrap();
            memory.protect(base, PAGE_SIZE, Permissions::RX).unwrap();
        }
        for (base, value) in [
            (0x1000, 7),
            (aliases[0], 10),
            (0x1000, 7),
            (aliases[0], 10),
            (aliases[1], 11),
            (0x1000, 7),
        ] {
            cpu.pc = base;
            cpu.run_slice(&mut memory, 1);
            assert_eq!(cpu.x(0), value);
        }
    }
    #[test]
    fn runtime_worker_cache_is_shared_by_tasks_without_retaining_task_working_sets() {
        use trames_engine::Cpu as Backend;
        let mut memory = memory(&[0xd28000a0]); // mov x0, #5
        let mut engine = super::super::Engine::default();
        let mut tasks: Vec<_> = (0..128).map(|_| Cpu::new(0x1000, 0)).collect();
        for task in &mut tasks {
            assert!(matches!(
                Backend::run(task, &mut engine, &mut memory, 1),
                SliceOutcome::Yield { instructions: 1 }
            ));
            assert_eq!(task.x(0), 5);
            assert_eq!(task.decode_stats().lookups, 1);
            assert!(
                task.decoded.slots.is_empty(),
                "Sleeping guest tasks own no decoded pages"
            );
        }
        assert_eq!(engine.decoded.slots.iter().flatten().count(), 1);
        assert_eq!(
            tasks
                .iter()
                .map(|t| t.decode_stats().instructions)
                .sum::<u64>(),
            1,
            "Same-mm tasks reuse decoded instructions"
        );
        let pointer = engine
            .decoded
            .slots
            .iter()
            .flatten()
            .next()
            .unwrap()
            .instructions
            .as_ptr();
        tasks[0].pc = 0x1000;
        Backend::run(&mut tasks[0], &mut engine, &mut memory, 1);
        assert_eq!(tasks[0].decode_stats().lookups, 2);
        assert_eq!(tasks[1].decode_stats().lookups, 1);
        assert_eq!(
            engine
                .decoded
                .slots
                .iter()
                .flatten()
                .next()
                .unwrap()
                .instructions
                .as_ptr(),
            pointer
        );
        // Identical VA/epochs in another mm must never execute the old word.
        let mut other = super::tests::memory(&[0xd28000e0]); // mov x0, #7
        tasks[1].pc = 0x1000;
        Backend::run(&mut tasks[1], &mut engine, &mut other, 1);
        assert_eq!(tasks[1].x(0), 7);
        tasks[0].pc = 0x1000;
        Backend::run(&mut tasks[0], &mut engine, &mut memory, 1);
        assert_eq!(tasks[0].x(0), 5);
    }
    #[test]
    fn runtime_engine_migration_preserves_fault_accounting_and_rechecks_execute_access() {
        use trames_engine::Cpu as Backend;
        let mut memory = memory(&[0xd28000a0, 0]); // mov; invalid instruction
        let mut task = Cpu::new(0x1000, 0);
        // Switching from standalone execution must release the task cache too.
        task.run_slice(&mut memory, 1);
        assert!(!task.decoded.slots.is_empty());
        let mut first = super::super::Engine::default();
        task.pc = 0x1000;
        assert!(matches!(
            Backend::run(&mut task, &mut first, &mut memory, 2),
            SliceOutcome::Fault(_)
        ));
        assert_eq!(task.fault_retired(), 1);
        assert!(task.decoded.slots.is_empty());
        let mut second = super::super::Engine::default();
        task.pc = 0x1000;
        assert!(matches!(
            Backend::run(&mut task, &mut second, &mut memory, 1),
            SliceOutcome::Yield { instructions: 1 }
        ));
        assert_eq!(task.fault_retired(), 0);
        memory.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        task.pc = 0x1000;
        assert!(matches!(
            Backend::run(&mut task, &mut first, &mut memory, 1),
            SliceOutcome::Fault(CpuFault::Memory {
                error: trames_memory::MemoryError::Permission { .. },
                ..
            })
        ));
    }
    #[test]
    fn page_cache_is_bounded_and_warm_words_do_not_hide_branch_alignment_faults() {
        let mut memory = memory(&[0xd61f0000, 0xd503201f]); // br x0; nop
        let mut cpu = Cpu::new(0x1004, 0);
        cpu.run_slice(&mut memory, 1);
        cpu.pc = 0x1000;
        cpu.set_x(0, 0x1005);
        assert!(matches!(
            cpu.run_slice(&mut memory, 2),
            SliceOutcome::Fault(CpuFault::Memory {
                pc: 0x1005,
                error: trames_memory::MemoryError::Alignment(0x1005)
            })
        ));
        let pages = SLOTS as u64 + 64;
        memory
            .map(
                0x100000,
                PAGE_SIZE * pages,
                Permissions {
                    read: true,
                    write: true,
                    execute: true,
                },
            )
            .unwrap();
        for page in 0..pages {
            let word = 0xd2800000u32 | ((page as u32) << 5);
            memory
                .write(0x100000 + page * PAGE_SIZE, &word.to_le_bytes())
                .unwrap();
        }
        for page in (0..pages).chain(0..pages) {
            cpu.pc = 0x100000 + page * PAGE_SIZE;
            assert!(matches!(
                cpu.run_slice(&mut memory, 1),
                SliceOutcome::Yield { instructions: 1 }
            ));
            assert_eq!(cpu.x(0), page);
        }
        assert_eq!(cpu.decoded.slots.len(), SLOTS);
        assert!(cpu.decoded.slots.iter().filter(|p| p.is_some()).count() <= SLOTS);
        assert!(cpu
            .decoded
            .slots
            .iter()
            .flatten()
            .all(|p| p.instructions.len() == PAGE_WORDS + 1));
    }
    #[test]
    fn page_epoch_wrap_invalidates_stale_words_without_reallocating() {
        let mut memory = memory(&[0xd2800020]);
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.run_slice(&mut memory, 1);
        let page = cpu
            .decoded
            .slots
            .iter_mut()
            .flatten()
            .find(|p| p.base == 0x1000)
            .unwrap();
        let address = page.instructions.as_ptr();
        page.generation = u16::MAX;
        page.instructions[0].generation = u16::MAX;
        memory.write(0x1000, &0xd28000e0u32.to_le_bytes()).unwrap();
        cpu.pc = 0x1000;
        cpu.run_slice(&mut memory, 1);
        assert_eq!(cpu.x(0), 7);
        let page = cpu
            .decoded
            .slots
            .iter()
            .flatten()
            .find(|p| p.base == 0x1000)
            .unwrap();
        assert_eq!(page.generation, 1);
        assert_eq!(page.instructions.as_ptr(), address);
    }
    #[test]
    fn cached_random_operands_and_reserved_words_match_single_step_oracle() {
        let families = [
            (0x12800000, 0x1f800000),
            (0x10000000, 0x1f000000),
            (0x11000000, 0x1f800000),
            (0x0b000000, 0x1f200000),
            (0x0a000000, 0x1f000000),
            (0x12000000, 0x1f800000),
            (0x13000000, 0x1f800000),
            (0x1a800000, 0x1fe00800),
            (0x39000000, 0x3b000000),
            (0x38000000, 0x3b000000),
            (0x28000000, 0x3a000000),
            (0x18000000, 0x3b000000),
            (0x0b200000, 0x1f200000),
            (0x1a400000, 0x1fe00410),
            (0x1b000000, 0x1f000000),
            (0x1ac00000, 0x5fe00000),
            (0x34000000, 0x7e000000),
            (0x36000000, 0x7e000000),
            (0x54000000, 0xff000010),
            (0x14000000, 0x7c000000),
        ];
        let mut seed = 0x71b7a32c9d11u64;
        for &(base, mask) in &families {
            for _ in 0..256 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let word = base | (seed as u32 & !mask);
                let mut memory = memory(&[word]);
                let mut cpu = Cpu::new(0x1000, 0x2ff8);
                for reg in 0..31 {
                    cpu.set_x(
                        reg,
                        if reg % 3 == 0 {
                            0x2000 + (seed & 63)
                        } else {
                            seed.rotate_left(reg as u32)
                        },
                    );
                    cpu.vectors[reg] = (seed as u128) << 64 | (!seed as u128);
                }
                cpu.set_flags(Flags {
                    n: seed & 1 != 0,
                    z: seed & 2 != 0,
                    c: seed & 4 != 0,
                    v: seed & 8 != 0,
                });
                let mut oracle = cpu.clone();
                let mut expected_memory = memory.clone();

                let actual = cpu.run_slice(&mut memory, 1);
                let expected = oracle.run_reference(&mut expected_memory, 1);
                assert_eq!(format!("{actual:?}"), format!("{expected:?}"), "{word:08x}");
                equal(&cpu, &oracle);
                let mut actual = [0; 4096];
                let mut expected = [0; 4096];
                for address in [0x1000, 0x2000] {
                    memory.read(address, &mut actual).unwrap();
                    expected_memory.read(address, &mut expected).unwrap();
                    assert_eq!(actual, expected, "memory {word:08x}");
                }
                assert_eq!(memory.revision(), expected_memory.revision());
            }
        }
    }
    #[test]
    fn budgets_syscalls_and_page_boundary_faults_match_reference() {
        let words = [
            0xd2800060, 0x91000400, 0xf100041f, 0x54ffffc1, 0xd503201f, 0xd4000001,
        ];
        for budget in [0, 1, 2, 3, 17, 4096, 9000] {
            let mut memory = memory(&words);
            let mut other = memory.clone();
            let mut cpu = Cpu::new(0x1000, 0x9000);
            let mut oracle = cpu.clone();

            assert_eq!(
                format!("{:?}", cpu.run_slice(&mut memory, budget)),
                format!("{:?}", oracle.run_reference(&mut other, budget))
            );
            equal(&cpu, &oracle);
        }
        let mut memory = memory(&[]);
        memory.write(0x1ffc, &0xd503201fu32.to_le_bytes()).unwrap();
        memory.unmap(0x2000, PAGE_SIZE).unwrap();
        let mut cpu = Cpu::new(0x1ffc, 0);
        assert!(matches!(
            cpu.run_slice(&mut memory, 1),
            SliceOutcome::Yield { instructions: 1 }
        ));
        assert_eq!(cpu.pc, 0x2000);
        assert!(matches!(
            cpu.run_slice(&mut memory, 1),
            SliceOutcome::Fault(CpuFault::Memory { pc: 0x2000, .. })
        ));
    }
    #[test]
    fn worker_cache_tracks_wx_edits_even_without_a_shared_publication() {
        use trames_engine::Cpu as _;
        let mut memory = memory(&[0xd2800020, 0xd4000001]);
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut registry = Default::default();
        let mut engine = crate::Engine::default();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        let before = view.instruction_page_identity(0x1000).unwrap();
        let mut cpu = Cpu::new(0x1000, 0);
        assert!(matches!(
            cpu.run_scheduled(&mut engine, &mut view, Some(4096), false),
            SliceOutcome::Syscall { instructions: 2 }
        ));
        assert_eq!(cpu.x(0), 1);
        drop(view);
        memory.commit_parallel().unwrap();
        memory.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut writer = memory.parallel_view(&mut registry).unwrap();
        writer
            .write_array(0x1000, 0xd2800120u32.to_le_bytes())
            .unwrap();
        drop(writer);
        memory.commit_parallel().unwrap();
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        assert_ne!(view.instruction_page_identity(0x1000).unwrap(), before);
        cpu.pc = 0x1000;
        assert!(matches!(
            cpu.run_scheduled(&mut engine, &mut view, Some(4096), false),
            SliceOutcome::Syscall { instructions: 2 }
        ));
        assert_eq!(cpu.x(0), 9);
    }
    #[test]
    fn self_modification_invalidates_the_next_instruction_inside_a_cached_page() {
        let mut memory = memory(&[0xb9000041, 0xd2800020, 0xd4000001]); // str w1,[x2]; mov x0,1; svc
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.pc = 0x1004;
        cpu.run_slice(&mut memory, 1); // warm the word about to be overwritten
        cpu.pc = 0x1000;
        cpu.set_x(1, 0xd2800120);
        cpu.set_x(2, 0x1004); // replace next word by mov x0,9
        assert!(matches!(
            cpu.run_slice(&mut memory, 2),
            SliceOutcome::Yield { instructions: 2 }
        ));
        assert_eq!(cpu.x(0), 9);
        let mut thread = memory.share();
        thread.write(0x1004, &0xd28000e0u32.to_le_bytes()).unwrap();
        cpu.pc = 0x1004;
        cpu.run_slice(&mut memory, 1);
        assert_eq!(cpu.x(0), 7);
        thread.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        cpu.pc = 0x1004;
        assert!(matches!(
            cpu.run_slice(&mut memory, 1),
            SliceOutcome::Fault(CpuFault::Memory { .. })
        ));
    }
    #[test]
    fn reference_fallback_code_stores_invalidate_a_warmed_next_word() {
        for words in [
            vec![0xb821805f, 0xd2800020],
            vec![0x885ffc44, 0x8803fc41, 0xd2800020],
        ] {
            let target = 0x1000 + (words.len() as u64 - 1) * 4;
            let mut memory = memory(&words);
            let mut cpu = Cpu::new(target, 0);
            cpu.run_slice(&mut memory, 1);
            assert_eq!(cpu.x(0), 1);
            cpu.pc = 0x1000;
            cpu.set_x(1, 0xd2800120);
            cpu.set_x(2, target);
            assert!(matches!(
                cpu.run_slice(&mut memory, words.len() as u64),
                SliceOutcome::Yield { .. }
            ));
            assert_eq!(cpu.x(0), 9);
        }
        let mut memory = memory(&[0xd50b7422, 0xd503201f]); // dc zva,x2; nop
        let mut cpu = Cpu::new(0x1004, 0);
        cpu.run_slice(&mut memory, 1);
        cpu.pc = 0x1000;
        cpu.set_x(2, 0x1000);
        assert!(matches!(
            cpu.run_slice(&mut memory, 2),
            SliceOutcome::Fault(CpuFault::Instruction {
                pc: 0x1004,
                instruction: 0
            })
        ));
    }
    #[test]
    fn independent_spaces_with_equal_epochs_do_not_reuse_decoded_code() {
        let mut a = memory(&[0xd2800020]);
        let mut b = memory(&[0xd28000e0]);
        assert_eq!(a.instruction_revision(), b.instruction_revision());
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.run_slice(&mut a, 1);
        assert_eq!(cpu.x(0), 1);
        cpu.pc = 0x1000;
        cpu.run_slice(&mut b, 1);
        assert_eq!(cpu.x(0), 7);
        b.unmap(0x1000, PAGE_SIZE).unwrap();
        b.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        b.write(0x1000, &0xd28000a0u32.to_le_bytes()).unwrap();
        b.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        cpu.pc = 0x1000;
        cpu.run_slice(&mut b, 1);
        assert_eq!(cpu.x(0), 5);
    }
}

#[cfg(test)]
#[test]
fn decoded_control_layout_receipt() {
    if let Some(path) = std::env::var_os("TRAMES_CONTROL_DECODE_LAYOUT") {
        std::fs::write(
            path,
            format!(
                "{} {} {} {}\n",
                std::mem::size_of::<Op>(),
                std::mem::size_of::<Instruction>(),
                std::mem::size_of::<CompactInst>(),
                std::mem::size_of::<Cpu>()
            ),
        )
        .unwrap();
    }
}

#[cfg(feature = "cache-stats")]
impl Drop for Cache {
    fn drop(&mut self) {
        eprintln!(
            "interpreter-checked literal={} fallback_write={}",
            self.checked_kinds[0], self.checked_kinds[1]
        );
        if self.fallback_words.is_empty() {
            return;
        }
        let mut words: Vec<_> = self.fallback_words.iter().collect();
        words.sort_unstable_by_key(|(_, count)| std::cmp::Reverse(**count));
        let total: u64 = self.fallback_words.values().sum();
        eprintln!("interpreter-fallback total={total} unique={}", words.len());
        for (word, count) in words.into_iter().take(16) {
            eprintln!("interpreter-fallback word={word:08x} count={count}");
        }
    }
}
