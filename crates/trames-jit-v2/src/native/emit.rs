// SPDX-License-Identifier: GPL-3.0-or-later
//! One register rewriter. Only validated encoding classes reach host execution;
//! other instructions end the block at the reference single-step boundary.
use super::{
    abi::{self, Context, CTX, MAP, SCRATCH},
    asm::{reg, Assembler},
};
use std::mem::offset_of;

#[derive(Clone, Copy)]
struct Operand {
    shift: u32,
    read: bool,
    write: bool,
    sp: bool,
}
fn source(shift: u32, sp: bool) -> Operand {
    Operand {
        shift,
        read: true,
        write: false,
        sp,
    }
}
fn dest(sp: bool) -> Operand {
    Operand {
        shift: 0,
        read: false,
        write: true,
        sp,
    }
}

pub struct Translation {
    pub words: Vec<u32>,
    pub faults: Vec<trames_memory::FastmemFault>,
    pub successors: Vec<u64>,
    pub translated: usize,
}
struct MemorySite {
    instruction: usize,
    bounds: Option<usize>,
    pc: u64,
    retired: u64,
}
pub fn compile(pc: u64, source_words: &[u32]) -> Translation {
    let mut a = Assembler::new();
    a.landing();
    let mut retired = 0;
    let mut sites = Vec::new();
    let mut terminated = false;
    let mut base_cache = None;
    let mut fp_loaded = false;
    let mut successors = Vec::new();
    let mut translated = 0;
    for (i, &word) in source_words.iter().enumerate() {
        let here = pc.wrapping_add(i as u64 * 4);
        if control(&mut a, word, here, retired) {
            translated += 1;
            successors = control_successors(word, here);
            terminated = true;
            break;
        }
        if let Some(memory) = MemoryOp::decode(word) {
            sites.push(memory.emit(&mut a, here, retired, &mut base_cache));
        } else {
            base_cache = None;
            if vector_baseline(word) {
                if !fp_loaded {
                    ensure_fp(&mut a);
                    fp_loaded = true;
                }
                a.emit(word);
            } else if !plain(&mut a, word, here) {
                exit(&mut a, here, abi::BAIL, retired);
                terminated = true;
                break;
            }
        }
        retired += 1;
        translated += 1;
    }
    if !terminated {
        exit(&mut a, pc.wrapping_add(retired * 4), abi::NEXT, retired);
        successors.push(pc.wrapping_add(retired * 4));
    }
    let mut faults = Vec::new();
    for site in sites {
        faults.push(trames_memory::FastmemFault {
            instruction: (site.instruction * 4) as u32,
            recovery: (a.position() * 4) as u32,
        });
        a.landing();
        a.store(reg(16), reg(CTX), offset_of!(Context, fault_address));
        exit(&mut a, site.pc, abi::MEMORY, site.retired);
        if let Some(bounds) = site.bounds {
            a.patch_branch(bounds, a.position(), 0xb5000010, 19, 5);
            exit(&mut a, site.pc, abi::BAIL, site.retired);
        }
    }
    Translation {
        words: a.words,
        faults,
        successors,
        translated,
    }
}

#[derive(Clone, Copy)]
pub struct MemoryOp {
    word: u32,
    pub write: bool,
    pub rn: usize,
    offset: i64,
}
impl MemoryOp {
    pub fn decode(word: u32) -> Option<Self> {
        if word & (1 << 26) != 0 {
            return None;
        }
        let size = word >> 30;
        let op = (word >> 22) & 3;
        if op == 2 && size == 3 || op == 3 && size >= 2 {
            return None;
        }
        let offset = if word & 0x3b000000 == 0x39000000 {
            (((word >> 10) & 4095) << size) as i64
        } else if word & 0x3b200c00 == 0x38000000 {
            sign((word >> 12) & 511, 9)
        } else {
            return None;
        };
        Some(Self {
            word,
            write: op == 0,
            rn: ((word >> 5) & 31) as usize,
            offset,
        })
    }
    pub fn address(self, cpu: &trames_interpreter::Cpu) -> u64 {
        let base = if self.rn == 31 {
            cpu.sp()
        } else {
            cpu.x(self.rn)
        };
        base.wrapping_add(self.offset as u64) & 0x00ff_ffff_ffff_ffff
    }
    fn emit(
        self,
        a: &mut Assembler,
        pc: u64,
        retired: u64,
        cache: &mut Option<usize>,
    ) -> MemorySite {
        let rt = (self.word & 31) as u8;
        let host_rt = if rt == 31 {
            31
        } else {
            MAP[rt as usize].unwrap_or(17)
        };
        if self.write && (12..=18).contains(&rt) {
            a.load(reg(17), reg(CTX), (rt as usize - 12) * 8);
        }
        let bounds = if *cache == Some(self.rn) {
            None
        } else {
            let rn = read(a, self.rn as u8, true, 30);
            a.extract(
                reg(16),
                reg(rn),
                super::fastmem::ARENA_BITS,
                56 - super::fastmem::ARENA_BITS,
            );
            let bounds = a.position();
            a.emit(0);
            a.extract(reg(16), reg(rn), 0, super::fastmem::ARENA_BITS);
            a.add(reg(30), reg(27), reg(16));
            *cache = Some(self.rn);
            Some(bounds)
        };
        let instruction = a.position();
        a.emit((self.word & !1023) | (30 << 5) | host_rt as u32);
        if !self.write && rt as usize == self.rn && rt != 31 {
            *cache = None;
        }
        if !self.write && (12..=18).contains(&rt) {
            a.store(reg(17), reg(CTX), (rt as usize - 12) * 8);
        }
        MemorySite {
            instruction,
            bounds,
            pc,
            retired,
        }
    }
}

pub fn ends_block(word: u32) -> bool {
    word & 0x7c000000 == 0x14000000
        || word & 0xff000010 == 0x54000000
        || word & 0x7e000000 == 0x34000000
        || word & 0x7e000000 == 0x36000000
        || matches!(word & 0xfffffc1f, 0xd61f0000 | 0xd63f0000 | 0xd65f0000)
        || word & 0xff000000 == 0xd4000000
}

fn control_successors(word: u32, pc: u64) -> Vec<u64> {
    let next = pc.wrapping_add(4);
    if word & 0x7c000000 == 0x14000000 {
        let target = pc.wrapping_add((sign(word & 0x03ffffff, 26) * 4) as u64);
        if word >> 31 != 0 {
            vec![target, next]
        } else {
            vec![target]
        }
    } else if word & 0xff000010 == 0x54000000 || word & 0x7e000000 == 0x34000000 {
        vec![
            next,
            pc.wrapping_add((sign((word >> 5) & 0x7ffff, 19) * 4) as u64),
        ]
    } else if word & 0x7e000000 == 0x36000000 {
        vec![
            next,
            pc.wrapping_add((sign((word >> 5) & 0x3fff, 14) * 4) as u64),
        ]
    } else if word == 0xd4000001 {
        vec![next]
    } else {
        Vec::new()
    }
}

fn exit(a: &mut Assembler, pc: u64, reason: u64, retired: u64) {
    a.constant(reg(16), pc);
    a.store(reg(16), reg(CTX), offset_of!(Context, pc));
    finish(a, reason, retired);
}
fn finish(a: &mut Assembler, reason: u64, retired: u64) {
    a.constant(reg(16), reason);
    a.store(reg(16), reg(CTX), offset_of!(Context, exit));
    a.constant(reg(16), retired);
    a.store(reg(16), reg(CTX), offset_of!(Context, retired));
    a.load(reg(16), reg(CTX), offset_of!(Context, leave));
    a.br(reg(16));
}
fn sign(value: u32, bits: u32) -> i64 {
    ((value << (32 - bits)) as i32 >> (32 - bits)) as i64
}

fn control(a: &mut Assembler, word: u32, pc: u64, retired: u64) -> bool {
    let next = pc.wrapping_add(4);
    if word == 0xd4000001 {
        exit(a, next, abi::SYSCALL, retired + 1);
    } else if word & 0x7c000000 == 0x14000000 {
        if word >> 31 != 0 {
            a.constant(reg(15), next);
        }
        exit(
            a,
            pc.wrapping_add((sign(word & 0x03ffffff, 26) * 4) as u64),
            abi::NEXT,
            retired + 1,
        );
    } else if word & 0xff000010 == 0x54000000
        || word & 0x7e000000 == 0x34000000
        || word & 0x7e000000 == 0x36000000
    {
        let (template, bits, shift) = if word & 0xff000010 == 0x54000000 {
            (word & !0x00ffffe0, 19, 5)
        } else {
            let rt = read(a, (word & 31) as u8, false, 16);
            if word & 0x7e000000 == 0x34000000 {
                ((word & !0x00ffffff) | rt as u32, 19, 5)
            } else {
                ((word & !0x0007ffff) | rt as u32, 14, 5)
            }
        };
        let displacement = sign((word >> shift) & ((1 << bits) - 1), bits) * 4;
        let branch = a.position();
        a.emit(0);
        exit(a, next, abi::NEXT, retired + 1);
        a.patch_branch(branch, a.position(), template, bits, shift);
        exit(
            a,
            pc.wrapping_add(displacement as u64),
            abi::NEXT,
            retired + 1,
        );
    } else if matches!(word & 0xfffffc1f, 0xd61f0000 | 0xd63f0000 | 0xd65f0000) {
        // Read before updating guest LR: BLR x30 uses the old LR as target.
        let rn = read(a, ((word >> 5) & 31) as u8, false, 16);
        a.store(reg(rn), reg(CTX), offset_of!(Context, pc));
        if word & 0xfffffc1f == 0xd63f0000 {
            a.constant(reg(15), next);
        }
        finish(a, abi::NEXT, retired + 1);
    } else {
        return false;
    }
    true
}

fn read(a: &mut Assembler, guest: u8, sp: bool, scratch: u8) -> u8 {
    if guest == 31 && !sp {
        return 31;
    }
    match MAP[guest as usize] {
        Some(reg) => reg,
        None => {
            a.load(reg(scratch), reg(CTX), (guest as usize - 12) * 8);
            scratch
        }
    }
}

fn rewrite(a: &mut Assembler, word: u32, operands: &[Operand]) {
    let mut physical = [None; 32];
    let mut used = 0;
    let mut result = word;
    for operand in operands.iter().filter(|o| o.read) {
        let guest = ((word >> operand.shift) & 31) as usize;
        if guest != 31 && MAP[guest].is_none() && physical[guest].is_none() {
            let temp = SCRATCH[used];
            used += 1;
            a.load(reg(temp), reg(CTX), (guest - 12) * 8);
            physical[guest] = Some(temp);
        }
    }
    let mut writeback = None;
    for operand in operands {
        let guest = ((word >> operand.shift) & 31) as usize;
        let host = if guest == 31 && !operand.sp {
            31
        } else if let Some(host) = MAP[guest] {
            host
        } else {
            // The destination may overwrite any source after the instruction
            // has consumed it. MADD with three cold inputs needs only 3 temps.
            let host = physical[guest].unwrap_or(SCRATCH[used.min(2)]);
            if operand.write {
                writeback = Some((guest, host));
            }
            host
        };
        result = (result & !(31 << operand.shift)) | ((host as u32) << operand.shift);
    }
    a.emit(result);
    if let Some((guest, host)) = writeback {
        a.store(reg(host), reg(CTX), (guest - 12) * 8);
    }
}

fn plain(a: &mut Assembler, word: u32, pc: u64) -> bool {
    let sf = word >> 31;
    if word & 0x1f000000 == 0x10000000 {
        let imm = sign(((word >> 5) & 0x7ffff) << 2 | ((word >> 29) & 3), 21);
        let value = if sf == 0 {
            pc.wrapping_add(imm as u64)
        } else {
            (pc & !4095).wrapping_add((imm * 4096) as u64)
        };
        constant_destination(a, (word & 31) as u8, value);
    } else if word & 0x1f800000 == 0x12800000
        && (word >> 29) & 3 != 1
        && (sf != 0 || (word >> 21) & 3 < 2)
    {
        let mut d = dest(false);
        d.read = (word >> 29) & 3 == 3; // MOVK preserves other halfwords.
        rewrite(a, word, &[d]);
    } else if word & 0x1f800000 == 0x11000000 {
        // Bit 23 is fixed zero: never forward UNALLOCATED or ADDG/SUBG here.
        rewrite(a, word, &[dest(word & (1 << 29) == 0), source(5, true)]);
    } else if word & 0x1f800000 == 0x12000000 && logical_valid(word) {
        rewrite(
            a,
            word,
            &[dest(word & 0x60000000 != 0x60000000), source(5, false)],
        );
    } else if word & 0x1f800000 == 0x13000000
        && (word >> 29) & 3 != 3
        && (word >> 22) & 1 == sf
        && (sf != 0 || word & 0x00208000 == 0)
    {
        let mut d = dest(false);
        d.read = (word >> 29) & 3 == 1; // BFM is read-modify-write.
        rewrite(a, word, &[d, source(5, false)]);
    } else if three_registers(word) {
        rewrite(a, word, &[dest(false), source(5, false), source(16, false)]);
    } else if word & 0x1fe00000 == 0x0b200000 && (word >> 10) & 7 <= 4 {
        rewrite(
            a,
            word,
            &[
                dest(word & (1 << 29) == 0),
                source(5, true),
                source(16, false),
            ],
        );
    } else if word & 0x7fff0000 == 0x5ac00000
        && ((word >> 10) & 63 <= 5)
        && (sf != 0 || (word >> 10) & 63 != 3)
    {
        rewrite(a, word, &[dest(false), source(5, false)]);
    } else if word & 0x7fe00000 == 0x1b000000 {
        // This mask fixes op54=0 AND op31=0. Both o0 values are the baseline
        // MADD/MSUB forms for W/X; long/high multiplies remain interpreter work.
        rewrite(
            a,
            word,
            &[
                dest(false),
                source(5, false),
                source(16, false),
                source(10, false),
            ],
        );
    } else if matches!(
        word & !31,
        0xd53bd040 | 0xd53bd0a0 | 0xd51bd040 | 0xd51bd0a0
    ) {
        let offset = if word & !31 == 0xd53bd040 || word & !31 == 0xd51bd040 {
            offset_of!(Context, tpidr_el0)
        } else {
            offset_of!(Context, tpidr2_el0)
        };
        let guest = (word & 31) as u8;
        if word & (1 << 21) == 0 {
            let source = read(a, guest, false, 16);
            a.store(reg(source), reg(CTX), offset);
        } else {
            let target = if guest == 31 {
                31
            } else {
                MAP[guest as usize].unwrap_or(16)
            };
            a.load(reg(target), reg(CTX), offset);
            if (12..=18).contains(&guest) {
                a.store(reg(target), reg(CTX), (guest as usize - 12) * 8);
            }
        }
    } else if word == 0xd503201f
        || word == 0xd503203f
        || matches!(word & 0xfffff0ff, 0xd50330bf | 0xd503309f)
        || word == 0xd5033fdf
    {
        a.emit(word);
    } else {
        return false;
    }
    true
}

fn three_registers(word: u32) -> bool {
    let sf = word >> 31;
    let shift = sf != 0 || word & 0x8000 == 0;
    (word & 0x7fa00000 == 0x13800000 && (word >> 22) & 1 == sf && shift) // EXTR
        || (word & 0x1f200000 == 0x0b000000 && (word >> 22) & 3 != 3 && shift)
        || (word & 0x1f000000 == 0x0a000000 && shift) // logical shifted
        || word & 0x1fe0fc00 == 0x1a000000 // ADC/SBC
        || word & 0x3fe00800 == 0x1a800000 // conditional select
        || (word & 0x7fe00000 == 0x1ac00000 && matches!((word >> 10) & 63, 2 | 3 | 8..=11))
}

fn constant_destination(a: &mut Assembler, guest: u8, value: u64) {
    let host = if guest == 31 {
        31
    } else {
        MAP[guest as usize].unwrap_or(16)
    };
    a.constant(reg(host), value);
    if (12..=18).contains(&guest) {
        a.store(reg(host), reg(CTX), (guest as usize - 12) * 8);
    }
}
fn logical_valid(word: u32) -> bool {
    let n = (word >> 22) & 1;
    let imms = (word >> 10) & 63;
    if word >> 31 == 0 && n != 0 {
        return false;
    }
    let selector = (n << 6) | (!imms & 63);
    if selector < 2 {
        return false;
    }
    let size = 31 - selector.leading_zeros();
    imms & ((1 << size) - 1) != (1 << size) - 1
}
fn ensure_fp(a: &mut Assembler) {
    a.load(reg(16), reg(CTX), offset_of!(Context, fp_active));
    let branch = a.position();
    a.emit(0);
    a.load(reg(16), reg(CTX), offset_of!(Context, ensure_fp));
    a.blr(reg(16));
    a.patch_branch(branch, a.position(), 0xb5000010, 19, 5);
}
fn vector_baseline(word: u32) -> bool {
    // Only baseline vector-only fields: never interpret a GPR field as a SIMD
    // register, nor forward optional FP16/SVE/PAC instructions on an old core.
    matches!(
        word & 0xffa0fc00,
        0x1e200800 | 0x1e201800 | 0x1e202800 | 0x1e203800
    ) || matches!(
        word & 0xbfe0fc00,
        0x0e208400 | 0x2e208400 | 0x0e201c00 | 0x0ea01c00 | 0x2e201c00
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejected_encodings_do_not_reach_host_execution() {
        for word in [
            0, 0xffffffff, 0xd4000002, 0xd4200000, 0x11800000, 0x9200fc00, 0x1ac0fc00,
        ] {
            let mut a = Assembler::new();
            assert!(!plain(&mut a, word, 0x1000), "{word:08x}");
            assert!(a.words.is_empty());
        }
    }
    #[test]
    fn immediate_bit23_is_rejected_for_every_size_op_shift_and_immediate() {
        for control in 0..16 {
            for imm in 0..4096 {
                let word =
                    0x11000000 | ((control & 7) << 29) | ((control >> 3) << 22) | (imm << 10);
                assert!(plain(&mut Assembler::new(), word, 0x1000));
                let mut a = Assembler::new();
                assert!(!plain(&mut a, word | (1 << 23), 0x1000), "{word:08x}");
                assert!(a.words.is_empty());
            }
        }
    }
    #[test]
    fn multiply_selector_matrix_only_admits_baseline_madd_msub() {
        for sf in 0..2 {
            for op54 in 0..4 {
                for op31 in 0..8 {
                    for o0 in 0..2 {
                        for ra in [0, 12, 31] {
                            let word = 0x1b000000
                                | (sf << 31)
                                | (op54 << 29)
                                | (op31 << 21)
                                | (14 << 16)
                                | (o0 << 15)
                                | (ra << 10)
                                | (13 << 5)
                                | 15;
                            let mut a = Assembler::new();
                            let admitted = plain(&mut a, word, 0x1000);
                            assert_eq!(admitted, op54 == 0 && op31 == 0, "{word:08x}");
                            if !admitted {
                                assert!(a.words.is_empty());
                            }
                        }
                    }
                }
            }
        }
    }
}
