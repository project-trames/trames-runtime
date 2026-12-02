// SPDX-License-Identifier: GPL-3.0-or-later
//! Fixed-size hot decode rows. Original words live in the cold page sidecar.
use super::{Addressing, Instruction, Op, Register};

#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct CompactInst {
    pub generation: u16,
    pub tag: u8,
    op: u8,
    rd: u8,
    rn: u8,
    rm: u8,
    aux: u8,
    imm: u64,
}
const _: () = assert!(std::mem::size_of::<CompactInst>() == 16);
pub(super) const PAGE_END: u8 = 63;
const ONES: [u64; 64] = {
    let mut rows = [u64::MAX; 64];
    let mut i = 1;
    while i < 64 {
        rows[i] = (1u64 << i) - 1;
        i += 1;
    }
    rows
};
impl CompactInst {
    /// Conservative tag filter for the fusion rules. Most reached neighbors
    /// cannot fuse; do not expand and repack them merely to discover that.
    pub fn may_fuse_before(self, next: Self) -> bool {
        match next.tag {
            21 => matches!(self.tag, 5 | 6 | 8 | 9),
            19 => matches!(self.tag, 22 | 28..=32),
            23 | 38..=43 => matches!(self.tag, 23 | 38..=43),
            _ => false,
        }
    }
    pub fn native_stub(&mut self, function: u16) {
        self.tag = 61;
        self.imm = (self.imm & 0xffff) | ((function as u64) << 32);
    }
    pub fn stub_target(&self) -> (u64, u64) {
        (0x10000 | (self.imm & 0xffff), self.imm >> 32)
    }
    pub fn sentinel(generation: u16) -> Self {
        Self {
            generation,
            tag: PAGE_END,
            ..Self::default()
        }
    }
    #[cold]
    #[inline(never)]
    pub fn pack(ins: Instruction, generation: u16) -> Self {
        let mut row = Self {
            generation,
            rd: ins.rd.0,
            rn: ins.rn.0,
            rm: ins.rm.0,
            op: (ins.wide as u8) << 7,
            ..Self::default()
        };
        let mut extra = 0;
        row.tag = match ins.op {
            Op::Nop => 0,
            Op::Svc => 1,
            Op::Move { opc, shift, value } => {
                extra = opc;
                row.aux = shift;
                row.imm = value;
                2
            }
            Op::Address { immediate } => {
                row.imm = immediate;
                3
            }
            Op::AddImmediate { value } => {
                row.imm = value;
                4
            }
            Op::FlagsImmediate { sub, value } => {
                extra = sub as u8;
                row.imm = value;
                5
            }
            Op::AddShift {
                sub,
                flags,
                kind,
                amount,
            } => {
                extra = sub as u8 | ((flags as u8) << 1) | (kind << 2);
                row.aux = amount;
                6
            }
            Op::FlagsBranch {
                value,
                offset,
                condition,
                sub,
                immediate,
                kind,
                amount,
            } => {
                extra = sub as u8 | ((immediate as u8) << 1) | (kind << 2);
                row.aux = condition;
                row.imm = value | ((offset & 0x1f_ffff) << 24) | ((amount as u64) << 45);
                7
            }
            Op::LogicalShift {
                opc,
                invert,
                kind,
                amount,
            } => {
                extra = opc | ((invert as u8) << 2) | (kind << 3);
                row.aux = amount;
                8
            }
            Op::LogicalImmediate { opc, value } => {
                extra = opc;
                row.imm = value;
                9
            }
            Op::Bitfield {
                opc,
                r,
                tmask,
                wmask,
                ..
            } => {
                let len = tmask.count_ones() as u8;
                row.aux = r | ((len & 3) << 6);
                extra = opc | ((len >> 2) << 2);
                row.imm = wmask;
                10
            }
            Op::Select {
                condition,
                invert,
                increment,
            } => {
                extra = invert as u8 | ((increment as u8) << 1);
                row.aux = condition;
                11
            }
            Op::AddExtended {
                sub,
                flags,
                signed,
                bits,
                amount,
            } => {
                extra = sub as u8
                    | ((flags as u8) << 1)
                    | ((signed as u8) << 2)
                    | (((bits.trailing_zeros() as u8) - 3) << 3);
                row.aux = amount;
                12
            }
            Op::Compare {
                condition,
                immediate,
                sub,
                nzcv,
            } => {
                extra = immediate as u8 | ((sub as u8) << 1);
                row.aux = condition | (nzcv << 4);
                13
            }
            Op::Multiply { kind, ra, sub } => {
                extra = kind | ((sub as u8) << 3);
                row.aux = ra.0;
                14
            }
            Op::ShiftVariable { kind } => {
                extra = kind;
                15
            }
            Op::Divide { signed } => {
                extra = signed as u8;
                16
            }
            Op::Branch { offset, link } => {
                extra = link as u8;
                row.imm = offset;
                17
            }
            Op::RegisterBranch { link } => {
                extra = link as u8;
                18
            }
            Op::CompareBranch { offset, nonzero } => {
                extra = nonzero as u8;
                row.imm = offset;
                19
            }
            Op::TestBranch {
                offset,
                bit,
                nonzero,
            } => {
                extra = nonzero as u8;
                row.aux = bit;
                row.imm = offset;
                20
            }
            Op::ConditionalBranch { offset, condition } => {
                row.aux = condition;
                row.imm = offset;
                21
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
            } => {
                let power = size.trailing_zeros() as u8;
                let mode = match addressing {
                    Addressing::Offset(n) => {
                        row.imm = n;
                        0
                    }
                    Addressing::Pre(n) => {
                        row.imm = n;
                        1
                    }
                    Addressing::Post(n) => {
                        row.imm = n;
                        2
                    }
                    Addressing::Register { option, shift } => {
                        row.aux = option | (shift << 3);
                        3
                    }
                };
                row.op = opc | ((vector as u8) << 2) | (mode << 3) | (power << 5);
                if matches!(ins.op, Op::CheckedMemoryImmediate { .. }) {
                    22
                } else {
                    28 + power + 5 * (if vector { opc & 1 == 0 } else { opc == 0 }) as u8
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
            } => {
                let power = size.trailing_zeros() as u8 - 2;
                row.imm = offset;
                row.aux = second.0;
                row.op = power
                    | ((load as u8) << 2)
                    | ((vector as u8) << 3)
                    | ((signed as u8) << 4)
                    | ((writeback as u8) << 5)
                    | ((post as u8) << 6);
                if matches!(ins.op, Op::CheckedPair { .. }) {
                    23
                } else {
                    38 + power + 3 * !load as u8
                }
            }
            Op::Memory { writes } => {
                extra = writes as u8;
                24
            }
            Op::FallbackWrite => 25,
            Op::FallbackPure { memory, code_sync } => {
                row.op = memory as u8 | ((code_sync as u8) << 1);
                52
            }
            Op::Vector(form) => {
                row.op = form.kind
                    | (((form.bits.trailing_zeros() as u8) - 3) << 4)
                    | ((form.wide as u8) << 7);
                row.aux = form.lane;
                row.imm = form.value;
                49
            }
            Op::Structure(form) => {
                row.op = (form.vectors - 1)
                    | (((form.bytes == 16) as u8) << 2)
                    | ((form.load as u8) << 3)
                    | ((form.post as u8) << 4);
                if form.fast {
                    if form.load {
                        60
                    } else {
                        50
                    }
                } else {
                    57
                }
            }
            Op::Ordered(form) => {
                row.op = form.size.trailing_zeros() as u8 | (form.opc << 2);
                row.imm = form.offset;
                if form.fast {
                    51
                } else {
                    56
                }
            }
            Op::FloatScalar(form) => {
                row.op = form.kind | (((form.bits == 64) as u8) << 7);
                row.aux = form.ra | (form.neg << 5);
                row.imm = form.value;
                46
            }
            Op::FloatCompare(form) => {
                row.op = form.signaling as u8
                    | ((form.zero as u8) << 1)
                    | (((form.bits == 64) as u8) << 7);
                47
            }
            Op::FloatConvert(form) => {
                row.op = form.wide as u8
                    | ((form.unsigned as u8) << 1)
                    | ((form.to_integer as u8) << 2)
                    | (form.rounding << 3)
                    | (((form.bits == 64) as u8) << 7);
                row.imm = form.scale as u64;
                48
            }
            Op::TestFlagsBranch(form) => {
                row.aux = form.condition;
                if form.immediate {
                    extra = 32 | ((form.offset >> 16) as u8 & 31);
                    row.rd = form.offset as u8;
                    row.rm = (form.offset >> 8) as u8;
                    row.imm = form.value;
                } else {
                    extra = form.invert as u8 | (form.kind << 1);
                    row.imm = (form.offset & 0x1f_ffff) | ((form.amount as u64) << 21);
                }
                53
            }
            Op::LoadBranch(form) => {
                row.op = form.nonzero as u8 | ((form.wide as u8) << 1);
                row.aux = form.size;
                row.imm = (form.offset & 0xffff) | ((form.branch & 0x1f_ffff) << 16);
                if form.fast {
                    54
                } else {
                    58
                }
            }
            Op::Pair2(form) => {
                row.op = form.flags;
                row.imm = ((form.offset >> 3) & 127)
                    | (((form.offset2 >> 3) & 127) << 7)
                    | ((form.third.0 as u64) << 14)
                    | ((form.fourth.0 as u64) << 20)
                    | ((((form.delta >> 3) as u64) & 15) << 26);
                if form.fast() {
                    55
                } else {
                    59
                }
            }
            Op::SystemRead(kind) => {
                row.op = kind;
                44
            }
            Op::Crc { bytes, castagnoli } => {
                row.op = bytes.trailing_zeros() as u8 | ((castagnoli as u8) << 2);
                45
            }
            Op::CompareRegistersBranch(b) => {
                row.imm = b.register as u64
                    | ((b.operand as u64) << 8)
                    | ((b.bits as u64) << 16)
                    | ((b.condition as u64) << 24)
                    | ((b.offset as u16 as u64) << 32);
                26
            }
            Op::Lookup(lookup) => {
                row.imm = lookup.packed();
                27
            }
        };
        row.op |= extra;
        row
    }
    #[cold]
    #[inline(never)]
    pub fn expand_cold(&self, word: u32) -> Instruction {
        self.expand::<255>(word)
    }
    #[inline(always)]
    pub fn expand<const TAG: usize>(&self, word: u32) -> Instruction {
        let wide = self.op & 128 != 0;
        let op = self.op;
        let value = if self.tag == 61 {
            self.imm & 0xffff
        } else {
            self.imm
        };
        let tag = if TAG == 255 { self.tag as usize } else { TAG };
        let operation = match tag {
            0 => Op::Nop,
            1 => Op::Svc,
            2 | 61 => Op::Move {
                opc: op & 3,
                shift: self.aux & 48,
                value,
            },
            3 => Op::Address { immediate: value },
            4 => Op::AddImmediate { value },
            5 => Op::FlagsImmediate {
                sub: op & 1 != 0,
                value,
            },
            6 => Op::AddShift {
                sub: op & 1 != 0,
                flags: op & 2 != 0,
                kind: (op >> 2) & 3,
                amount: self.aux,
            },
            7 => Op::FlagsBranch {
                value: value & 0xff_ffff,
                offset: super::sign_extend((value >> 24) & 0x1f_ffff, 21),
                condition: self.aux & 15,
                sub: op & 1 != 0,
                immediate: op & 2 != 0,
                kind: (op >> 2) & 3,
                amount: (value >> 45) as u8,
            },
            8 => Op::LogicalShift {
                opc: op & 3,
                invert: op & 4 != 0,
                kind: (op >> 3) & 3,
                amount: self.aux,
            },
            9 => Op::LogicalImmediate { opc: op & 3, value },
            10 => {
                let len = (self.aux >> 6) | (((op >> 2) & 31) << 2);
                let r = self.aux & 63;
                Op::Bitfield {
                    opc: op & 3,
                    r,
                    s: len.wrapping_sub(1).wrapping_add(r) & if wide { 63 } else { 31 },
                    wmask: value,
                    tmask: ONES[len as usize & 63],
                }
            }
            11 => Op::Select {
                condition: self.aux & 15,
                invert: op & 1 != 0,
                increment: op & 2 != 0,
            },
            12 => Op::AddExtended {
                sub: op & 1 != 0,
                flags: op & 2 != 0,
                signed: op & 4 != 0,
                bits: 8 << ((op >> 3) & 3),
                amount: self.aux,
            },
            13 => Op::Compare {
                condition: self.aux & 15,
                immediate: op & 1 != 0,
                sub: op & 2 != 0,
                nzcv: self.aux >> 4,
            },
            14 => Op::Multiply {
                kind: op & 7,
                ra: Register(self.aux),
                sub: op & 8 != 0,
            },
            15 => Op::ShiftVariable { kind: op & 3 },
            16 => Op::Divide {
                signed: op & 1 != 0,
            },
            17 => Op::Branch {
                offset: value,
                link: op & 1 != 0,
            },
            18 => Op::RegisterBranch { link: op & 1 != 0 },
            19 => Op::CompareBranch {
                offset: value,
                nonzero: op & 1 != 0,
            },
            20 => Op::TestBranch {
                offset: value,
                bit: self.aux & 63,
                nonzero: op & 1 != 0,
            },
            21 => Op::ConditionalBranch {
                offset: value,
                condition: self.aux & 15,
            },
            22 | 28..=37 => Op::MemoryImmediate {
                size: 1 << (op >> 5),
                opc: op & 3,
                vector: op & 4 != 0,
                addressing: match (op >> 3) & 3 {
                    0 => Addressing::Offset(value),
                    1 => Addressing::Pre(value),
                    2 => Addressing::Post(value),
                    _ => Addressing::Register {
                        option: self.aux & 7,
                        shift: self.aux >> 3,
                    },
                },
            },
            23 | 38..=43 => Op::Pair {
                offset: value,
                size: 4 << (op & 3),
                second: Register(self.aux),
                load: op & 4 != 0,
                vector: op & 8 != 0,
                signed: op & 16 != 0,
                writeback: op & 32 != 0,
                post: op & 64 != 0,
            },
            24 => Op::Memory {
                writes: op & 1 != 0,
            },
            25 => Op::FallbackWrite,
            52 => Op::FallbackPure {
                memory: op & 1 != 0,
                code_sync: op & 2 != 0,
            },
            49 => Op::Vector(super::simd::Vector {
                kind: op & 15,
                bits: 8 << ((op >> 4) & 3),
                wide,
                lane: self.aux & 127,
                value,
            }),
            50 | 57 | 60 => Op::Structure(super::memory_extensions::Structure {
                vectors: (op & 3) + 1,
                bytes: if op & 4 != 0 { 16 } else { 8 },
                load: op & 8 != 0,
                post: op & 16 != 0,
                fast: tag != 57,
            }),
            51 | 56 => Op::Ordered(super::memory_extensions::Ordered {
                size: 1 << (op & 3),
                opc: (op >> 2) & 3,
                offset: value,
                fast: tag == 51,
            }),
            53 => Op::TestFlagsBranch(super::fusion::TestBranch {
                value,
                offset: super::sign_extend(
                    if op & 32 != 0 {
                        self.rd as u64 | ((self.rm as u64) << 8) | (((op & 31) as u64) << 16)
                    } else {
                        value & 0x1f_ffff
                    },
                    21,
                ),
                condition: self.aux & 15,
                immediate: op & 32 != 0,
                invert: op & 1 != 0,
                kind: (op >> 1) & 3,
                amount: ((value >> 21) & 63) as u8,
            }),
            54 | 58 => Op::LoadBranch(super::fusion::LoadBranch {
                offset: super::sign_extend(value & 0xffff, 16),
                branch: super::sign_extend((value >> 16) & 0x1f_ffff, 21),
                size: self.aux,
                nonzero: op & 1 != 0,
                wide: op & 2 != 0,
                fast: tag == 54,
            }),
            55 | 59 => Op::Pair2(super::fusion::Pair2 {
                offset: super::sign_extend(value & 127, 7).wrapping_mul(8),
                offset2: super::sign_extend((value >> 7) & 127, 7).wrapping_mul(8),
                third: Register(((value >> 14) & 63) as u8),
                fourth: Register(((value >> 20) & 63) as u8),
                delta: (super::sign_extend((value >> 26) & 15, 4) as i8).wrapping_mul(8),
                flags: (op & 31) | (((tag == 55) as u8) << 5),
            }),
            44 => Op::SystemRead(op),
            46 => Op::FloatScalar(super::floating::Scalar {
                kind: op & 15,
                bits: if wide { 64 } else { 32 },
                ra: self.aux & 31,
                neg: (self.aux >> 5) & 3,
                value,
            }),
            47 => Op::FloatCompare(super::floating::Compare {
                bits: if wide { 64 } else { 32 },
                signaling: op & 1 != 0,
                zero: op & 2 != 0,
            }),
            48 => Op::FloatConvert(super::floating::Convert {
                bits: if wide { 64 } else { 32 },
                wide: op & 1 != 0,
                unsigned: op & 2 != 0,
                to_integer: op & 4 != 0,
                rounding: (op >> 3) & 7,
                scale: value as u8,
            }),
            45 => Op::Crc {
                bytes: 1 << (op & 3),
                castagnoli: op & 4 != 0,
            },
            26 => Op::CompareRegistersBranch(super::super::control::CompareBranch {
                register: value as u8,
                operand: (value >> 8) as u8,
                bits: (value >> 16) as u8,
                condition: (value >> 24) as u8,
                offset: (value >> 32) as u16 as i16,
            }),
            27 => Op::Lookup(super::super::lookup::Lookup::unpack(value)),
            // SAFETY: only initialized rows from pack reach a matching static
            // handler. The sentinel has a separate dispatch and never expands.
            _ => unsafe { std::hint::unreachable_unchecked() },
        };
        let ins = Instruction {
            word,
            rd: Register(if tag == 53 { 33 } else { self.rd }),
            rn: Register(self.rn),
            rm: Register(if tag == 53 && op & 32 != 0 {
                32
            } else {
                self.rm
            }),
            wide,
            op: operation,
        };
        if TAG == 255 && matches!(self.tag, 22 | 23) {
            ins.checked_memory()
        } else {
            ins
        }
    }
}
