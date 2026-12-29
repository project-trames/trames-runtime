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
    pub cold: super::asm::ColdSection,
    pub words: Vec<u32>,
    pub faults: Vec<trames_memory::FastmemFault>,
    pub successors: Vec<u64>,
    pub translated: usize,
    pub links: Vec<super::flow::Link>,
    pub body: usize,
    pub loop_entry: Option<usize>,
}
struct MemorySite {
    instruction: usize,
    instruction_count: usize,
    restore_atomic_frame: bool,
    cross: Option<CrossLoad>,
    bounds: Option<(usize, u8)>,
    split: Option<usize>,
    pc: u64,
    retired: u64,
}
struct CrossLoad {
    branch: usize,
    offset: i64,
    width: u32,
    vectors: Vec<u8>,
}
mod atomic;
mod system_ops;
mod vector_ops;
pub use atomic::AtomicOp;
#[cfg(test)]
pub fn compile(pc: u64, source_words: &[u32]) -> Translation {
    compile_mode(pc, source_words, false)
}
#[cfg(test)]
pub fn compile_mode(pc: u64, source_words: &[u32], linked: bool) -> Translation {
    compile_execution(pc, source_words, linked, false)
}
// A trace contains one linear path, never a graph or a second register
// allocation pass. The contiguous source is retained by the cache, including
// any short gap skipped by a forward B.
fn path(
    words: &[u32],
    pc: u64,
    stitch: bool,
) -> impl Iterator<Item = (usize, u32, Option<usize>)> + '_ {
    let mut resume = 0;
    let mut blocks = 1;
    let mut exclusive = false;
    words
        .iter()
        .copied()
        .enumerate()
        .filter_map(move |(i, word)| {
            if i < resume {
                return None;
            }
            let here = pc.wrapping_add(i as u64 * 4);
            if let Some(op) = AtomicOp::decode(word) {
                if op.load_exclusive() {
                    exclusive = true;
                }
                if op.store_exclusive() {
                    exclusive = false;
                }
            }
            let step =
                (stitch && !exclusive && blocks < super::flow::MAX_BLOCKS && ends_block(word))
                    .then(|| {
                        super::flow::forward_step(word, here, pc, blocks, |at| {
                            words.get((at.wrapping_sub(pc) / 4) as usize).copied()
                        })
                    })
                    .flatten()
                    .filter(|&step| {
                        i + step < words.len().min(64)
                            && (pc ^ here.wrapping_add(step as u64 * 4)) < trames_memory::PAGE_SIZE
                    });
            if let Some(step) = step {
                resume = i + step;
                blocks += 1;
            }
            Some((i, word, step))
        })
}

pub fn compile_execution(pc: u64, source_words: &[u32], linked: bool, fast: bool) -> Translation {
    let mut uses = [0usize; 32];
    let mut preload_fp = false;
    if linked
        && fast
        && source_words.last().is_some_and(|&word| {
            control_successors(word, pc.wrapping_add((source_words.len() as u64 - 1) * 4))
                .contains(&pc)
        })
    {
        for (i, word, _) in path(source_words, pc, true) {
            if let Some(op) = MemoryOp::decode(word) {
                preload_fp |= op.vector;
                // This is only a placement hint. The emitter proves the
                // bound and base independently at the actual memory site.
                if !op.zero
                    && !op.literal
                    && !op.writeback
                    && (!op.register || op.bounded_index(i.checked_sub(1).map(|i| source_words[i])))
                {
                    uses[op.rn] += 1;
                }
            } else if !preload_fp {
                preload_fp = vector_ops::decode(word).is_some_and(|op| host_permits(op.required));
            }
        }
    }
    let base = (0..32)
        .max_by_key(|&rn| uses[rn])
        .filter(|&rn| uses[rn] != 0);
    compile_loop(pc, source_words, linked, fast, base, preload_fp)
}
fn compile_loop(
    pc: u64,
    source_words: &[u32],
    linked: bool,
    fast: bool,
    base: Option<usize>,
    preload_fp: bool,
) -> Translation {
    let mut a = Assembler::new();
    a.counted = !fast;
    if linked {
        a.emit(0xd503245f); // BTI c: call-entry stores LR before scratch use.
        a.emit(0xf90003fe); // STR x30,[sp]
        a.emit(0x14000001); // B body
    }
    let body = a.position() * 4;
    a.landing();
    let mut links = super::flow::Flow::new(fast);
    let mut retired = 0;
    let mut sites = Vec::new();
    let mut terminated = false;
    let mut base_cache = BaseCache::default();
    // The FP helper uses BLR (x30). Run it before establishing an address
    // proof, so an internal backedge can reuse both.
    if preload_fp {
        ensure_fp(&mut a);
    }
    let preheader_bounds = base.map(|base| {
        let rn = read(&mut a, base as u8, true, 16);
        base_cache.translate(&mut a, rn, Some(base))
    });
    let hot = a.position() * 4;
    let mut loop_entry = None;
    let mut fp_loaded = preload_fp;
    let mut successors = Vec::new();
    let mut translated = 0;
    let mut exclusive_end = None;
    let stitch = linked && fast;
    let mut pending = Vec::<(super::flow::Side, Proof)>::new();
    // There can be only one terminal backedge. Remember just its label
    // and entry requirements if it targets the interior of this trace.
    let inner_target = source_words.last().and_then(|&last| {
        let end = pc.wrapping_add((source_words.len() as u64 - 1) * 4);
        super::flow::loop_target(last, end)
            .filter(|&target| stitch && target > pc && (pc ^ end) < trames_memory::PAGE_SIZE)
    });
    let mut label = None;
    let mut used_preheader = base.is_none();
    let mut previous = None;
    for (i, word, follow) in path(source_words, pc, stitch) {
        // Adjacent producer facts are strictly local. A branch may bypass
        // that producer even when it supplies the same base/FP proof.
        let mut producer = previous.take();
        let here = pc.wrapping_add(i as u64 * 4);
        let current = Proof {
            address: base_cache,
            fp_loaded,
        };
        if exclusive_end.is_none_or(|end| i > end) {
            pending.retain(|&(edge, proof)| {
                if edge.target == here && proof.covers(current) {
                    producer = None;
                    edge.resolve(&mut a);
                    false
                } else {
                    true
                }
            });
            if inner_target == Some(here) {
                producer = None;
                label = Some((a.position(), current));
            }
        }
        if producer.is_none() {
            // Extra register facts are strictly straight-line. Proof::covers
            // allows an edge to supply only the current x30 base.
            base_cache.checked = 0;
            a.join();
        }
        let condition = super::flow::conditional_target(word, here);
        if let Some(target) = condition.filter(|_| exclusive_end.is_some_and(|end| i < end)) {
            super::flow::Side::emit(&mut a, word, target).defer(
                &mut links,
                retired + 1,
                linked,
                target <= here,
            );
            successors.push(target);
            retired += 1;
            translated += 1;
            continue;
        }
        if let Some(step) = follow {
            if let Some(target) = condition.filter(|&target| target != here.wrapping_add(4)) {
                let (test, side) = if step == 1 {
                    (word, target)
                } else {
                    // Follow the taken loop arm. B.cond inverts bit zero,
                    // CBZ/TBZ invert bit 24. AL and NV never stitch.
                    let invert = if word & 0xff000010 == 0x54000000 {
                        1
                    } else {
                        1 << 24
                    };
                    (word ^ invert, here.wrapping_add(4))
                };
                pending.push((super::flow::Side::emit(&mut a, test, side), current));
            }
            retired += 1;
            translated += 1;
            continue;
        }
        if let Some((at, _)) =
            label.filter(|&(_, required)| i + 1 == source_words.len() && current.covers(required))
        {
            super::flow::backedge(&mut a, &mut links, word, here, at);
            if condition.is_some() {
                successors.push(here.wrapping_add(4));
            }
            translated += 1;
            terminated = true;
            break;
        }
        if if linked {
            super::flow::control(&mut a, &mut links, word, here, retired)
        } else {
            control(&mut a, word, here, retired)
        } {
            // The normal entry establishes x30 once. Only a self-backedge
            // whose emitted body still carries that exact base proof may skip
            // it; all incoming edges and fault resumes use the normal entry.
            // An earlier exclusive side exit can have a different x30 proof.
            if (base.is_some() || preload_fp)
                && (base.is_none() || base_cache.base == base && !successors.contains(&pc))
            {
                loop_entry = Some(hot);
            }
            translated += 1;
            successors.extend(control_successors(word, here));
            terminated = true;
            break;
        }
        if let Some(atomic) = AtomicOp::decode(word) {
            if atomic.load_exclusive() {
                if let Some(end) = exclusive_window(&source_words[i + 1..], here.wrapping_add(4)) {
                    exclusive_end = Some(i + 1 + end);
                } else {
                    exit(&mut a, here, abi::BAIL, retired);
                    terminated = true;
                    break;
                }
            }
            base_cache = BaseCache::default();
            sites.push((word, atomic.emit(&mut a, here, retired)));
        } else if word & 0xfffff0ff == 0xd503305f {
            a.emit(word); // CLREX, including its architecturally ignored imm4.
        } else if let Some(memory) = MemoryOp::decode(word) {
            if memory.vector && !fp_loaded {
                ensure_fp(&mut a);
                fp_loaded = true;
                base_cache = BaseCache::default();
            }
            let site = memory.emit(&mut a, here, retired, &mut base_cache, producer);
            used_preheader |=
                site.bounds.is_none() && !memory.literal && !memory.zero && Some(memory.rn) == base;
            sites.push((word, site));
        } else {
            let effect =
                if let Some(op) = vector_ops::decode(word).filter(|op| host_permits(op.required)) {
                    if !fp_loaded {
                        ensure_fp(&mut a);
                        fp_loaded = true;
                        base_cache = BaseCache::default();
                    }
                    match op.form {
                        vector_ops::Form::FromGpr { .. } => {
                            // DUP's ignored high imm5 bits are normalized exactly
                            // as in the prior v2 path before GPR field rewriting.
                            let canonical = if word & 0xbfe0fc00 == 0x0e000c00 {
                                let size = 1 << ((word >> 16) & 31).trailing_zeros();
                                (word & !0x001f0000) | (size << 16)
                            } else {
                                word
                            };
                            rewrite(&mut a, canonical, &[source(5, false)])
                        }
                        vector_ops::Form::ToGpr | vector_ops::Form::ToGprFlags => {
                            rewrite(&mut a, word, &[dest(false)])
                        }
                        _ => {
                            a.emit(word);
                            Clobber::NONE
                        }
                    }
                } else if let Some(effect) =
                    system(&mut a, word, &mut fp_loaded).or_else(|| plain(&mut a, word, here))
                {
                    effect
                } else {
                    exit(&mut a, here, abi::BAIL, retired);
                    terminated = true;
                    break;
                };
            base_cache.apply(effect);
        }
        // A loop can overwrite Rn, then establish a fresh proof for it.
        // That does not justify checking its unrelated incoming value: a
        // scalar in Rn could force an exit before the very first instruction.
        if !used_preheader && base_cache.base != base {
            return compile_loop(pc, source_words, linked, fast, None, preload_fp);
        }
        previous = Some(word);
        retired += 1;
        translated += 1;
    }
    if !terminated {
        // Short forward jumps retire once even though they skip source bytes.
        let next = pc.wrapping_add(source_words.len() as u64 * 4);
        if linked {
            account(&mut a, retired);
            super::flow::direct(&mut a, &mut links, next, true);
        } else {
            exit(&mut a, next, abi::NEXT, retired);
        }
        successors.push(next);
    }
    for (edge, _) in pending {
        edge.defer(&mut links, 0, true, false);
        successors.push(edge.target);
    }
    if base.is_some() && loop_entry.is_none() {
        return compile_loop(pc, source_words, linked, fast, None, preload_fp);
    }
    if stitch {
        a.cold.start = Some(a.position());
    }
    let mut faults = Vec::new();
    if let Some((bounds, check)) = preheader_bounds {
        a.patch_branch(bounds, a.position(), 0xb5000000 | check as u32, 19, 5);
        exit(&mut a, pc, abi::BAIL, 0);
    }
    for (word, site) in sites {
        for instruction in site.instruction..site.instruction + site.instruction_count {
            faults.push(trames_memory::FastmemFault {
                instruction: (instruction * 4) as u32,
                recovery: (a.position() * 4) as u32,
            });
        }
        a.landing();
        a.store(reg(16), reg(CTX), offset_of!(Context, fault_address));
        if site.restore_atomic_frame {
            a.emit(0xa94007e0); // LDP x0,x1,[sp]
            a.emit(0xa9410fe2); // LDP x2,x3,[sp,#16]
            a.emit(0x910103ff); // ADD sp,sp,#64
        }
        // A peer may have rewritten guest code while this old generation was
        // executing. Recover the original operand, never decode the new bytes.
        a.constant(reg(17), word as u64);
        a.store(reg(17), reg(CTX), offset_of!(Context, fault_instruction));
        exit(&mut a, site.pc, abi::MEMORY, site.retired);
        if let Some(split) = site.split {
            a.patch_branch(split, a.position(), 0x37600010, 14, 5);
            if linked && fast {
                // The trampoline flushes all data operands. Retain the
                // original store word even if a peer changes its code page.
                a.constant(reg(17), word as u64);
                a.store(reg(17), reg(CTX), offset_of!(Context, fault_instruction));
            }
            exit(&mut a, site.pc, abi::BAIL, site.retired);
        }
        if let Some((bounds, register)) = site.bounds {
            a.patch_branch(bounds, a.position(), 0xb5000000 | register as u32, 19, 5);
            exit(&mut a, site.pc, abi::BAIL, site.retired);
        }
        if let Some(cross) = site.cross {
            a.patch_branch(cross.branch, a.position(), 0x37600010, 14, 5);
            let frame = cross.vectors.len() as u32 * 16;
            a.emit(0xd10003ff | (frame << 10));
            for (i, &vector) in cross.vectors.iter().enumerate() {
                a.emit(0x3d8003e0 | ((i as u32) << 10) | vector as u32);
            }
            if cross.offset == 0 {
                a.mov(reg(16), reg(30));
            } else {
                a.emit(
                    (if cross.offset < 0 {
                        0xd1000000
                    } else {
                        0x91000000
                    }) | ((cross.offset.unsigned_abs() as u32) << 10)
                        | (30 << 5)
                        | 16,
                );
            }
            let probe = a.position();
            a.emit(0x39400210 | ((cross.width - 1) << 10)); // LDRB w16,[x16,#end]
            let transfer = a.position();
            a.emit(a.words[site.instruction]);
            a.emit(0x910003ff | (frame << 10));
            let resume = a.position();
            a.emit(0);
            a.patch_branch(resume, site.instruction + 1, 0x14000000, 26, 0);
            let recovery = a.position();
            a.landing();
            a.store(reg(16), reg(CTX), offset_of!(Context, fault_address));
            for (i, &vector) in cross.vectors.iter().enumerate() {
                a.emit(0x3dc003e0 | ((i as u32) << 10) | vector as u32);
            }
            a.emit(0x910003ff | (frame << 10));
            a.constant(reg(17), word as u64);
            a.store(reg(17), reg(CTX), offset_of!(Context, fault_instruction));
            exit(&mut a, site.pc, abi::MEMORY, site.retired);
            for at in [probe, transfer] {
                faults.push(trames_memory::FastmemFault {
                    instruction: (at * 4) as u32,
                    recovery: (recovery * 4) as u32,
                });
            }
        }
    }
    faults.sort_unstable_by_key(|fault| fault.instruction);
    super::flow::append_misses(&mut a, &mut links);
    Translation {
        words: a.words,
        cold: a.cold,
        faults,
        successors,
        translated,
        links: links.links,
        body,
        loop_entry,
    }
}

fn exclusive_window(words: &[u32], pc: u64) -> Option<usize> {
    let end = words
        .iter()
        .take(16)
        .position(|&word| AtomicOp::decode(word).is_some_and(AtomicOp::store_exclusive))?;
    let after = pc.wrapping_add((end as u64 + 1) * 4);
    let mut proof = Assembler::new();
    for (i, &word) in words[..end].iter().enumerate() {
        let here = pc.wrapping_add(i as u64 * 4);
        if let Some(target) = super::flow::conditional_target(word, here) {
            if (pc.wrapping_sub(4)..after).contains(&target) {
                return None;
            }
        } else if MemoryOp::decode(word).is_some_and(|op| !op.vector)
            || AtomicOp::decode(word)
                .is_some_and(|op| !op.load_exclusive() && !op.store_exclusive())
            || word & 0xfffff0ff == 0xd503305f
            || plain(&mut proof, word, here).is_some()
        {
        } else {
            return None;
        }
    }
    Some(end)
}

// No implicit "preserved" result for new instruction families. Operand
// rewriting knows both the architectural write and every scratch it took.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Clobber {
    x30: bool,
    written_guest: Option<usize>,
}
impl Clobber {
    const NONE: Self = Self {
        x30: false,
        written_guest: None,
    };
    fn destination(rd: u32) -> Self {
        Self {
            x30: false,
            written_guest: (rd != 31).then_some(rd as usize),
        }
    }
}

// The guest register bank, NZCV and SP already flow across native branches.
// A taken side path may bypass a check only if it supplies every fact the
// destination assumed. A changed value in Rn is fine with a fresh x30 proof.
#[derive(Clone, Copy)]
struct Proof {
    address: BaseCache,
    fp_loaded: bool,
}
impl Proof {
    fn covers(self, required: Self) -> bool {
        (!required.fp_loaded || self.fp_loaded)
            && (required.address.base.is_none() || self.address.base == required.address.base)
    }
}
#[derive(Clone, Copy, Default)]
struct BaseCache {
    base: Option<usize>,
    // Guest registers whose bits 34..55 are known zero on this path.
    // This is not a page or permission grant; every access can fault.
    checked: u32,
}

impl BaseCache {
    fn apply(&mut self, effect: Clobber) {
        if effect.x30 {
            *self = Self::default();
        } else if let Some(rd) = effect.written_guest {
            self.checked &= !(1 << rd);
            if self.base == Some(rd) {
                self.base = None;
            }
        }
    }
    fn after_memory(&mut self, op: MemoryOp) {
        if op.writeback {
            // Pre-index leaves x30 at the checked effective address.
            // Post-index validates only the old value of Rn.
            self.checked &= !(1 << op.rn);
            if op.post {
                self.base = None;
            }
        }
        if !op.write && !op.vector {
            // Scalar Rt/Rt2 == 31 names ZR, not SP.
            self.apply(Clobber::destination(op.word & 31));
            if op.pair {
                self.apply(Clobber::destination((op.word >> 10) & 31));
            }
        }
    }
    // Check bits 34..55, ignoring only the guest top-byte tag. The address
    // lives in x16 or a resident register and survives until writeback.
    fn translate(&mut self, a: &mut Assembler, rn: u8, base: Option<usize>) -> (usize, u8) {
        debug_assert_ne!(rn, 17);
        debug_assert_ne!(rn, 30);
        a.extract(
            reg(17),
            reg(rn),
            super::fastmem::ARENA_BITS,
            56 - super::fastmem::ARENA_BITS,
        );
        let bounds = a.position();
        a.emit(0);
        self.select(a, rn, base);
        (bounds, 17)
    }
    fn select(&mut self, a: &mut Assembler, rn: u8, base: Option<usize>) {
        // translate or the straight-line register proof has ruled out bits
        // 34..55. Linux/AArch64 ignores bits 56..63 on user data accesses.
        // Keep the tag out of imported mappings on MTE-capable hosts.
        // No guest tag is passed to a syscall or used as a Rust pointer.
        const HWCAP2_MTE: u64 = 1 << 18;
        add_checked_offset(a, rn, super::features::host().hwcap2 & HWCAP2_MTE != 0);
        self.base = base;
    }
}

fn add_checked_offset(a: &mut Assembler, rn: u8, strip_tag: bool) {
    if strip_tag {
        a.extract(reg(30), reg(rn), 0, super::fastmem::ARENA_BITS);
        a.add(reg(30), reg(27), reg(30));
    } else {
        a.add(reg(30), reg(27), reg(rn));
    }
}

#[derive(Clone, Copy)]
pub struct MemoryOp {
    word: u32,
    pub write: bool,
    pub rn: usize,
    offset: i64,
    register: bool,
    writeback: bool,
    post: bool,
    pair: bool,
    vector: bool,
    structure: bool,
    zero: bool,
    literal: bool,
}
impl MemoryOp {
    pub fn decode(word: u32) -> Option<Self> {
        if word & 0x3b000000 == 0x18000000 {
            let opc = word >> 30;
            let vector = word & (1 << 26) != 0;
            if opc == 3 {
                return None;
            } // PRFM is a hint; SIMD opc=3 is unallocated.
            return Some(Self {
                word,
                write: false,
                rn: 31,
                offset: sign((word >> 5) & 0x7ffff, 19) * 4,
                register: false,
                writeback: false,
                post: false,
                pair: false,
                vector,
                structure: false,
                zero: false,
                literal: true,
            });
        }

        if word & !31 == 0xd50b7420 {
            return Some(Self {
                word,
                write: true,
                rn: (word & 31) as usize,
                offset: 0,
                register: false,
                writeback: false,
                post: false,
                pair: false,
                vector: false,
                structure: false,
                literal: false,
                zero: true,
            });
        }
        if word & 0xbf000000 == 0x0d000000 {
            // Complete AdvSIMD single structures: lane LD/ST1..4 and
            // LD1R..LD4R. Only Rn/Rm are GPRs; vector lanes stay resident.
            let opcode = (word >> 13) & 7;
            let size = (word >> 10) & 3;
            let s = (word >> 12) & 1;
            let load = word & (1 << 22) != 0;
            let element = match opcode >> 1 {
                0 => 1,
                1 if size & 1 == 0 => 2,
                2 if size == 0 => 4,
                2 if size == 1 && s == 0 => 8,
                3 if load && s == 0 => 1 << size,
                _ => return None,
            };
            let post = word & (1 << 23) != 0;
            if !post && (word >> 16) & 31 != 0 {
                return None;
            }
            let structures = (((opcode & 1) << 1) | ((word >> 21) & 1)) + 1;
            return Some(Self {
                word,
                write: !load,
                rn: ((word >> 5) & 31) as usize,
                offset: (element * structures) as i64,
                register: false,
                writeback: post,
                post: true,
                pair: false,
                vector: true,
                structure: true,
                literal: false,
                zero: false,
            });
        }
        if word & 0xbf200000 == 0x0c000000 {
            let vectors = match (word >> 12) & 15 {
                7 => 1,
                10 | 8 => 2,
                6 | 4 => 3,
                2 | 0 => 4,
                _ => return None,
            };
            let post = word & (1 << 23) != 0;
            if !post && (word >> 16) & 31 != 0 {
                return None;
            }
            if word & (1 << 30) == 0
                && (word >> 10) & 3 == 3
                && matches!((word >> 12) & 15, 0 | 4 | 8)
            {
                return None;
            }
            return Some(Self {
                word,
                write: word & (1 << 22) == 0,
                rn: ((word >> 5) & 31) as usize,
                offset: vectors * if word & (1 << 30) != 0 { 16 } else { 8 },
                register: false,
                writeback: post,
                post: true,
                pair: false,
                vector: true,
                structure: true,
                literal: false,
                zero: false,
            });
        }
        let vector = word & (1 << 26) != 0;
        if word & 0x3a000000 == 0x28000000 {
            let op = word >> 30;
            let write = word & (1 << 22) == 0;
            let mode = (word >> 23) & 3;
            let rn = ((word >> 5) & 31) as usize;
            let rt = word & 31;
            let rt2 = (word >> 10) & 31;
            let writeback = mode == 1 || mode == 3;
            if op == 3
                || !vector && op == 1 && (write || mode == 0)
                || !write && rt == rt2
                || !vector && writeback && rn != 31 && (rn as u32 == rt || rn as u32 == rt2)
            {
                return None;
            }
            return Some(Self {
                word,
                write,
                rn,
                offset: sign((word >> 15) & 127, 7)
                    * if vector {
                        4 << op
                    } else if op == 2 {
                        8
                    } else {
                        4
                    },
                register: false,
                writeback,
                post: mode == 1,
                pair: true,
                vector,
                structure: false,
                literal: false,
                zero: false,
            });
        }
        let mut size = word >> 30;
        let op = (word >> 22) & 3;
        if vector {
            if op >= 2 {
                if size != 0 {
                    return None;
                }
                size = 4;
            }
        } else if op == 2 && size == 3 || op == 3 && size >= 2 {
            return None;
        }
        let mut register = false;
        let mut writeback = false;
        let mut post = false;
        let offset = if word & 0x3b000000 == 0x39000000 {
            (((word >> 10) & 4095) << size) as i64
        } else if word & 0x3b200c00 == 0x38000000 {
            sign((word >> 12) & 511, 9)
        } else if word & 0x3b200c00 == 0x38200800 && word & (1 << 14) != 0 {
            register = true; // UXTW, UXTX, SXTW or SXTX; no sub-word extensions.
            0
        } else if word & 0x3b200400 == 0x38000400 {
            writeback = true;
            post = word & (1 << 11) == 0;
            // Constrained-unpredictable base/data overlap stays in the existing
            // architectural implementation, never in host machine code.
            if !vector && (word >> 5) & 31 == word & 31 && word & 31 != 31 {
                return None;
            }
            sign((word >> 12) & 511, 9)
        } else {
            return None;
        };
        Some(Self {
            word,
            write: if vector { op & 1 == 0 } else { op == 0 },
            rn: ((word >> 5) & 31) as usize,
            offset,
            register,
            writeback,
            post,
            pair: false,
            vector,
            structure: false,
            literal: false,
            zero: false,
        })
    }
    // UBFM (including UXTB, UXTH, UBFX and UBFIZ) bounds its result
    // independently of the source. Include both the optional index scale
    // and the last byte of the transfer. Even at the last arena byte the
    // host instruction can reach at most the inaccessible trailing guard.
    fn bounded_index(self, producer: Option<u32>) -> bool {
        let rm = (self.word >> 16) & 31;
        if rm == 31 {
            return true;
        }
        let Some(word) = producer else { return false };
        if word & 0x7f80001f != 0x53000000 | rm {
            return false;
        }
        let width = if word >> 31 == 0 { 32 } else { 64 };
        let r = (word >> 16) & 63;
        let s = (word >> 10) & 63;
        if (word >> 22) & 1 != word >> 31 || r >= width || s >= width {
            return false;
        }
        let bits = (s + width - r) % width + 1;
        let scale = self.scale();
        let shift = if self.word & (1 << 12) != 0 { scale } else { 0 };
        bits <= 16
            && (((1usize << bits) - 1) << shift) + (1 << scale) - 1
                <= trames_memory::FastmemReservation::GUARD_BYTES
    }
    fn emit(
        self,
        a: &mut Assembler,
        pc: u64,
        retired: u64,
        cache: &mut BaseCache,
        producer: Option<u32>,
    ) -> MemorySite {
        let site = if self.literal {
            self.emit_literal(a, pc, retired, cache)
        } else if self.zero {
            self.emit_zero(a, pc, retired, cache)
        } else if self.structure {
            self.emit_structure(a, pc, retired, cache)
        } else if self.pair {
            self.emit_pair(a, pc, retired, cache)
        } else if self.writeback || self.register && !self.bounded_index(producer) {
            self.emit_addressed(a, pc, retired, cache)
        } else {
            self.emit_scalar(a, pc, retired, cache)
        };
        cache.after_memory(self);
        site
    }
    fn emit_scalar(
        self,
        a: &mut Assembler,
        pc: u64,
        retired: u64,
        cache: &mut BaseCache,
    ) -> MemorySite {
        let rt = (self.word & 31) as u8;
        let host_rt = if self.vector || rt == 31 {
            rt
        } else {
            MAP[rt as usize].unwrap_or(17)
        };
        let bounds = self.prepare_base(a, cache);
        let mut word = self.word;
        if self.register {
            let rm = read(a, ((word >> 16) & 31) as u8, false, 16);
            word = (word & !0x001f0000) | ((rm as u32) << 16);
        }
        if !self.vector && self.write && (12..=18).contains(&rt) {
            a.load(reg(17), reg(CTX), (rt as usize - 12) * 8);
        }
        let instruction = a.position();
        a.emit((word & !1023) | (30 << 5) | host_rt as u32);
        if !self.vector && !self.write && (12..=18).contains(&rt) {
            a.store(reg(17), reg(CTX), (rt as usize - 12) * 8);
        }
        MemorySite {
            instruction,
            instruction_count: 1,
            restore_atomic_frame: false,
            cross: None,
            bounds,
            split: None,
            pc,
            retired,
        }
    }
    fn prepare_base(self, a: &mut Assembler, cache: &mut BaseCache) -> Option<(usize, u8)> {
        let bit = 1 << self.rn;
        let known = cache.checked & bit != 0;
        cache.checked |= bit;
        if cache.base == Some(self.rn) {
            return None;
        }
        let rn = read(a, self.rn as u8, true, 16);
        if known {
            cache.select(a, rn, Some(self.rn));
            None
        } else {
            Some(cache.translate(a, rn, Some(self.rn)))
        }
    }
    fn emit_literal(
        self,
        a: &mut Assembler,
        pc: u64,
        retired: u64,
        cache: &mut BaseCache,
    ) -> MemorySite {
        *cache = BaseCache::default();
        let address = pc.wrapping_add(self.offset as u64) & 0x00ff_ffff_ffff_ffff;
        let bounds = if address >= 1 << super::fastmem::ARENA_BITS {
            a.constant(reg(16), 1);
            let at = a.position();
            a.emit(0);
            Some((at, 16))
        } else {
            None
        };
        a.constant(reg(30), address);
        a.add(reg(30), reg(27), reg(30));
        let rt = (self.word & 31) as u8;
        let host = if self.vector || rt == 31 {
            rt
        } else {
            MAP[rt as usize].unwrap_or(17)
        };
        let template = match (self.vector, self.word >> 30) {
            (false, 0) => 0xb9400000,
            (false, 1) => 0xf9400000,
            (false, 2) => 0xb9800000,
            (true, 0) => 0xbd400000,
            (true, 1) => 0xfd400000,
            (true, 2) => 0x3dc00000,
            _ => unreachable!(),
        };
        let instruction = a.position();
        a.emit(template | (30 << 5) | host as u32);
        if !self.vector && (12..=18).contains(&rt) {
            destination(a, rt, host);
        }
        MemorySite {
            instruction,
            instruction_count: 1,
            restore_atomic_frame: false,
            cross: None,
            bounds,
            split: None,
            pc,
            retired,
        }
    }
    fn emit_addressed(
        self,
        a: &mut Assembler,
        pc: u64,
        retired: u64,
        cache: &mut BaseCache,
    ) -> MemorySite {
        let keep = self.register && cache.base.is_some();
        let bounds = if self.post {
            self.prepare_base(a, cache)
        } else {
            let rn = read(a, self.rn as u8, true, 16);
            if self.register {
                let rm = read(a, ((self.word >> 16) & 31) as u8, false, 17);
                let shift = if self.word & (1 << 12) != 0 {
                    self.scale()
                } else {
                    0
                };
                a.emit(
                    0x8b200000
                        | ((rm as u32) << 16)
                        | (self.word & 0xe000)
                        | (shift << 10)
                        | ((rn as u32) << 5)
                        | 16,
                ); // ADD extended
            } else {
                self.adjust(a, rn, 16);
            }
            if keep {
                // Keep a live x30 proof across an unrelated indexed access.
                // x16 is dead after this transfer. Mask its tag and all high
                // bits, then use the arena as the host base directly.
                let bits = super::fastmem::ARENA_BITS;
                a.extract(reg(17), reg(16), bits, 56 - bits);
                let bounds = a.position();
                a.emit(0);
                a.extract(reg(16), reg(16), 0, bits);
                Some((bounds, 17))
            } else {
                // Pre-index writes the checked effective address back to Rn.
                Some(cache.translate(a, 16, self.writeback.then_some(self.rn)))
            }
        };
        let rt = (self.word & 31) as u8;
        let host = if self.vector || rt == 31 {
            rt
        } else {
            MAP[rt as usize].unwrap_or(17)
        };
        if !self.vector && self.write && (12..=18).contains(&rt) {
            a.load(reg(17), reg(CTX), (rt as usize - 12) * 8);
        }
        let instruction = a.position();
        let mode = if keep {
            0x38206800 | (16 << 16) | (27 << 5) // [x27,x16]
        } else {
            0x39000000 | (30 << 5) // [x30]
        };
        a.emit(mode | (self.word & 0xc4c00000) | host as u32);
        if !self.vector && !self.write && (12..=18).contains(&rt) {
            a.store(reg(17), reg(CTX), (rt as usize - 12) * 8);
        }
        if self.post {
            self.advance(a);
        } else if self.writeback {
            self.commit_base(a, 16);
        }
        MemorySite {
            instruction,
            instruction_count: 1,
            restore_atomic_frame: false,
            cross: None,
            bounds,
            split: None,
            pc,
            retired,
        }
    }
    fn commit_base(self, a: &mut Assembler, value: u8) {
        if let Some(host) = MAP[self.rn] {
            if value != host {
                a.mov(reg(host), reg(value));
            }
        } else {
            a.store(reg(value), reg(CTX), (self.rn - 12) * 8);
        }
    }
    fn advance(self, a: &mut Assembler) {
        let rn = read(a, self.rn as u8, true, 16);
        self.adjust(a, rn, rn);
        self.commit_base(a, rn);
    }
    fn adjust(self, a: &mut Assembler, rn: u8, rd: u8) {
        a.emit(
            (if self.offset < 0 {
                0xd1000000
            } else {
                0x91000000
            }) | ((self.offset.unsigned_abs() as u32) << 10)
                | ((rn as u32) << 5)
                | rd as u32,
        );
    }
    fn scale(self) -> u32 {
        if self.vector && self.word & (1 << 23) != 0 {
            4
        } else {
            self.word >> 30
        }
    }
    fn emit_zero(
        self,
        a: &mut Assembler,
        pc: u64,
        retired: u64,
        cache: &mut BaseCache,
    ) -> MemorySite {
        *cache = BaseCache::default();
        let rn = read(a, self.rn as u8, false, 30);
        a.extract(
            reg(16),
            reg(rn),
            super::fastmem::ARENA_BITS,
            56 - super::fastmem::ARENA_BITS,
        );
        let bounds = a.position();
        a.emit(0);
        a.extract(reg(16), reg(rn), 6, super::fastmem::ARENA_BITS - 6);
        a.emit(0x8b000000 | (16 << 16) | (6 << 10) | (27 << 5) | 30);
        // Guest DCZID is fixed at 64 bytes. Alignment keeps all four stores
        // inside one guest page; every store has its own registered recovery.
        let instruction = a.position();
        for pair in 0..4 {
            a.emit(0xa9007fdf | ((pair * 2) << 15));
        }
        MemorySite {
            instruction,
            instruction_count: 4,
            restore_atomic_frame: false,
            cross: None,
            bounds: Some((bounds, 16)),
            split: None,
            pc,
            retired,
        }
    }
    fn emit_structure(
        self,
        a: &mut Assembler,
        pc: u64,
        retired: u64,
        cache: &mut BaseCache,
    ) -> MemorySite {
        let bounds = self.prepare_base(a, cache);
        let split = (self.offset > 1).then(|| pair_boundary(a, 30, 0, self.offset as u32));
        let cross = if !self.write {
            let vectors = if self.word & 0xbf000000 == 0x0d000000 {
                ((((self.word >> 13) & 1) << 1) | ((self.word >> 21) & 1)) + 1
            } else {
                match (self.word >> 12) & 15 {
                    7 => 1,
                    10 | 8 => 2,
                    6 | 4 => 3,
                    2 | 0 => 4,
                    _ => unreachable!(),
                }
            };
            split.map(|branch| CrossLoad {
                branch,
                offset: 0,
                width: self.offset as u32,
                vectors: (0..vectors).map(|i| ((self.word + i) & 31) as u8).collect(),
            })
        } else {
            None
        };
        let instruction = a.position();
        a.emit((self.word & !0x009f03e0) | (30 << 5)); // Native non-writeback structure transfer.
        if self.writeback {
            let rm = ((self.word >> 16) & 31) as u8;
            if rm == 31 {
                self.advance(a);
            } else {
                let rn = read(a, self.rn as u8, true, 16);
                let rm = read(a, rm, false, 17);
                a.add(reg(rn), reg(rn), reg(rm));
                self.commit_base(a, rn);
            }
        }
        MemorySite {
            instruction,
            instruction_count: 1,
            restore_atomic_frame: false,
            cross,
            bounds,
            split: if self.write { split } else { None },
            pc,
            retired,
        }
    }
    /// At this exit no store or writeback has run. Reconstruct the two
    /// register operands or the interleaved vectors from the flushed state.
    pub(super) fn complete_split(
        self,
        cpu: &mut trames_interpreter::Cpu,
        arena: &super::fastmem::Arena,
        view: &mut trames_memory::parallel::View,
    ) -> bool {
        if !self.write {
            return false;
        }
        let mut bytes = [0u8; 64];
        let rt = (self.word & 31) as usize;
        let mut delta = self.offset as u64;
        let len = if self.pair {
            let width = self.pair_width() as usize / 2;
            for (out, reg) in bytes
                .chunks_exact_mut(width)
                .zip([rt, ((self.word >> 10) & 31) as usize])
            {
                let operand = if self.vector {
                    cpu.vector(reg)
                } else {
                    cpu.x(reg) as u128
                };
                out.copy_from_slice(&operand.to_le_bytes()[..width]);
            }
            2 * width
        } else if self.structure {
            // Multiple structures store either consecutive register bytes
            // or the same lane of each consecutive register in turn.
            let rm = ((self.word >> 16) & 31) as usize;
            if self.writeback && rm != 31 {
                delta = cpu.x(rm);
            }
            let len = self.offset as usize;
            if self.word & (1 << 24) == 0 {
                let vector_bytes = if self.word & (1 << 30) != 0 { 16 } else { 8 };
                let count = len / vector_bytes;
                let unit = if matches!((self.word >> 12) & 15, 0 | 4 | 8) {
                    1 << ((self.word >> 10) & 3)
                } else {
                    vector_bytes
                };
                for i in 0..count {
                    let value = cpu.vector((rt + i) & 31).to_le_bytes();
                    for (lane, input) in value[..vector_bytes].chunks_exact(unit).enumerate() {
                        let at = (lane * count + i) * unit;
                        bytes[at..at + unit].copy_from_slice(input);
                    }
                }
            } else {
                // For ST1-ST4 of a single lane, Q:S:size selects the byte
                // offset with the low element-size encoding bits removed.
                let count = (((self.word >> 12) & 2) | ((self.word >> 21) & 1)) as usize + 1;
                let unit = len / count;
                let lane =
                    ((((self.word >> 27) & 8) | ((self.word >> 10) & 7)) as usize) & !(unit - 1);
                for (i, out) in bytes[..len].chunks_exact_mut(unit).enumerate() {
                    let value = cpu.vector((rt + i) & 31).to_le_bytes();
                    out.copy_from_slice(&value[lane..lane + unit]);
                }
            }
            len
        } else {
            return false;
        };
        let base = if self.rn == 31 {
            cpu.sp()
        } else {
            cpu.x(self.rn)
        };
        let updated = base.wrapping_add(delta);
        let start = if self.post { base } else { updated };
        if !arena.write_split(view, start & 0x00ff_ffff_ffff_ffff, &bytes[..len]) {
            return false;
        }
        if self.writeback {
            if self.rn == 31 {
                cpu.set_sp(updated);
            } else {
                cpu.set_x(self.rn, updated);
            }
        }
        cpu.pc = cpu.pc.wrapping_add(4);
        true
    }
    fn pair_width(self) -> u32 {
        if self.vector {
            8 << (self.word >> 30)
        } else if self.word >> 30 == 2 {
            16
        } else {
            8
        }
    }
    fn emit_pair(
        self,
        a: &mut Assembler,
        pc: u64,
        retired: u64,
        cache: &mut BaseCache,
    ) -> MemorySite {
        let bounds = self.prepare_base(a, cache);
        let offset = if self.post { 0 } else { self.offset };
        let width = self.pair_width();
        let split = (self.write || self.vector).then(|| pair_boundary(a, 30, offset, width));
        let cross = if !self.write && self.vector {
            split.map(|branch| CrossLoad {
                branch,
                offset,
                width,
                vectors: vec![(self.word & 31) as u8, ((self.word >> 10) & 31) as u8],
            })
        } else {
            None
        };
        let rt = (self.word & 31) as u8;
        let rt2 = ((self.word >> 10) & 31) as u8;
        let (first, second) = if self.vector {
            (rt, rt2)
        } else if self.write {
            (read(a, rt, false, 16), read(a, rt2, false, 17))
        } else {
            // Both load results are scratch until the complete pair succeeds.
            // A fault cannot expose a partially updated guest register bank.
            (16, 17)
        };
        let mut word = (self.word & !0x01807fff)
            | 0x01000000
            | ((second as u32) << 10)
            | (30 << 5)
            | first as u32;
        if self.post {
            word &= !0x003f8000;
        } else if self.writeback {
            // Commit the pre-indexed address to host x30 on success. The
            // entire immediate range lies within the reservation and its
            // guards. A completed access cannot have landed in a guard,
            // so x30 exactly represents the guest base after advance().
            // Host x30 is never a data operand of a scalar pair.
            word |= 1 << 23;
        }
        let instruction = a.position();
        a.emit(word);
        if !self.write && !self.vector {
            for (guest, host) in [(rt, 16), (rt2, 17)] {
                if guest == 31 {
                    continue;
                }
                if let Some(target) = MAP[guest as usize] {
                    a.mov(reg(target), reg(host));
                } else {
                    a.store(reg(host), reg(CTX), (guest as usize - 12) * 8);
                }
            }
        }
        if self.writeback {
            self.advance(a);
        }
        MemorySite {
            instruction,
            instruction_count: 1,
            restore_atomic_frame: false,
            cross,
            bounds,
            split: if self.write { split } else { None },
            pc,
            retired,
        }
    }
}

// Multi-transfer stores can commit an earlier element before a later-page
// abort. Keep that actual partial-write case on the checked provider boundary.
// The common page-contained transfer remains one native instruction.
fn pair_boundary(a: &mut Assembler, rn: u8, offset: i64, width: u32) -> usize {
    let source = if offset == 0 {
        rn
    } else {
        a.emit(
            (if offset < 0 { 0xd1000000 } else { 0x91000000 })
                | ((offset.unsigned_abs() as u32) << 10)
                | ((rn as u32) << 5)
                | 16,
        );
        16
    };
    a.extract(reg(16), reg(source), 0, 12);
    a.add_immediate(reg(16), reg(16), width - 1);
    let split = a.position();
    a.emit(0);
    split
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

pub(super) fn exit(a: &mut Assembler, pc: u64, reason: u64, retired: u64) {
    a.constant(reg(16), pc);
    a.store(reg(16), reg(CTX), offset_of!(Context, pc));
    finish(a, reason, retired);
}
pub(super) fn finish(a: &mut Assembler, reason: u64, retired: u64) {
    a.constant(reg(16), reason);
    a.store(reg(16), reg(CTX), offset_of!(Context, exit));
    account(a, retired);
    a.load(reg(16), reg(CTX), offset_of!(Context, leave));
    a.br(reg(16));
}
pub(super) fn account(a: &mut Assembler, retired: u64) {
    if a.counted && retired != 0 {
        a.load(reg(17), reg(CTX), offset_of!(Context, retired));
        a.add_immediate(reg(17), reg(17), retired as u32);
        a.store(reg(17), reg(CTX), offset_of!(Context, retired));
    }
}
pub(super) fn sign(value: u32, bits: u32) -> i64 {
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

pub(super) fn read(a: &mut Assembler, guest: u8, sp: bool, scratch: u8) -> u8 {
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

fn rewrite(a: &mut Assembler, word: u32, operands: &[Operand]) -> Clobber {
    let mut physical = [None; 32];
    let mut scratch = SCRATCH;
    let mut used = 0;
    let mut result = word;
    for operand in operands.iter().filter(|o| o.read) {
        let guest = ((word >> operand.shift) & 31) as usize;
        if guest != 31 && MAP[guest].is_none() && physical[guest].is_none() {
            // Keep the canonical cold store for faults and side exits, but
            // a directly following consumer can still read its host source.
            let forwarded = (used == 0).then(|| a.cold_store(guest)).flatten();
            if forwarded == Some(17) {
                scratch.swap(0, 1);
            }
            let temp = scratch[used];
            used += 1;
            if forwarded.is_none() {
                a.load(reg(temp), reg(CTX), (guest - 12) * 8);
            }
            physical[guest] = Some(temp);
        }
    }
    let mut writeback = None;
    let mut effect = Clobber::NONE;
    for operand in operands {
        let guest = ((word >> operand.shift) & 31) as usize;
        let host = if guest == 31 && !operand.sp {
            31
        } else if let Some(host) = MAP[guest] {
            host
        } else {
            // The destination may overwrite any source after the instruction
            // has consumed it. MADD with three cold inputs needs only 3 temps.
            let host = physical[guest].unwrap_or(SCRATCH[0]);
            if operand.write {
                writeback = Some((guest, host));
            }
            host
        };
        effect.x30 |= host == 30;
        if operand.write && (guest != 31 || operand.sp) {
            debug_assert!(effect.written_guest.is_none());
            effect.written_guest = Some(guest);
        }
        result = (result & !(31 << operand.shift)) | ((host as u32) << operand.shift);
    }
    a.emit(result);
    if let Some((guest, host)) = writeback {
        a.store(reg(host), reg(CTX), (guest - 12) * 8);
    }
    effect
}

fn plain(a: &mut Assembler, word: u32, pc: u64) -> Option<Clobber> {
    let sf = word >> 31;
    let effect = if word & 0x1f000000 == 0x10000000 {
        let imm = sign(((word >> 5) & 0x7ffff) << 2 | ((word >> 29) & 3), 21);
        let value = if sf == 0 {
            pc.wrapping_add(imm as u64)
        } else {
            (pc & !4095).wrapping_add((imm * 4096) as u64)
        };
        constant_destination(a, (word & 31) as u8, value)
    } else if word & 0x1f800000 == 0x12800000
        && (word >> 29) & 3 != 1
        && (sf != 0 || (word >> 21) & 3 < 2)
    {
        let mut d = dest(false);
        d.read = (word >> 29) & 3 == 3; // MOVK preserves other halfwords.
        rewrite(a, word, &[d])
    } else if word & 0x1f800000 == 0x11000000 {
        // Bit 23 is fixed zero: never forward UNALLOCATED or ADDG/SUBG here.
        rewrite(a, word, &[dest(word & (1 << 29) == 0), source(5, true)])
    } else if word & 0x1f800000 == 0x12000000 && logical_valid(word) {
        rewrite(
            a,
            word,
            &[dest(word & 0x60000000 != 0x60000000), source(5, false)],
        )
    } else if word & 0x1f800000 == 0x13000000
        && (word >> 29) & 3 != 3
        && (word >> 22) & 1 == sf
        && (sf != 0 || word & 0x00208000 == 0)
    {
        let mut d = dest(false);
        d.read = (word >> 29) & 3 == 1; // BFM is read-modify-write.
        rewrite(a, word, &[d, source(5, false)])
    } else if word & 0x3fe00410 == 0x3a400000 {
        // CCMP/CCMN have no GPR destination; low NZCV bits and immediate RHS
        // must never be interpreted as register fields.
        if word & (1 << 11) == 0 {
            rewrite(a, word, &[source(5, false), source(16, false)])
        } else {
            rewrite(a, word, &[source(5, false)])
        }
    } else if three_registers(word) {
        rewrite(a, word, &[dest(false), source(5, false), source(16, false)])
    } else if word & 0x1fe00000 == 0x0b200000 && (word >> 10) & 7 <= 4 {
        rewrite(
            a,
            word,
            &[
                dest(word & (1 << 29) == 0),
                source(5, true),
                source(16, false),
            ],
        )
    } else if word & 0x7fff0000 == 0x5ac00000
        && ((word >> 10) & 63 <= 5)
        && (sf != 0 || (word >> 10) & 63 != 3)
    {
        rewrite(a, word, &[dest(false), source(5, false)])
    } else if word & 0x7f000000 == 0x1b000000 {
        let op = (word >> 21) & 7;
        if op == 0 || sf != 0 && matches!(op, 1 | 5) {
            rewrite(
                a,
                word,
                &[
                    dest(false),
                    source(5, false),
                    source(16, false),
                    source(10, false),
                ],
            )
        } else if sf != 0 && matches!(op, 2 | 6) && word & (1 << 15) == 0 {
            // High multiply ignores Ra. Canonicalize it before host execution.
            rewrite(
                a,
                word | (31 << 10),
                &[dest(false), source(5, false), source(16, false)],
            )
        } else {
            return None;
        }
    } else if word & !31 == 0xd53b00e0 {
        constant_destination(a, (word & 31) as u8, 4) // guest DCZID_EL0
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
            Clobber::NONE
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
            Clobber::destination(word & 31)
        }
    } else if word == 0xd503201f
        || word == 0xd503203f
        || matches!(word & 0xfffff0ff, 0xd50330bf | 0xd503309f)
        || word == 0xd5033fdf
    {
        a.emit(word);
        Clobber::NONE
    } else {
        return None;
    };
    Some(effect)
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
        || (word & 0x7fe0e000 == 0x1ac04000
            && (sf != 0) == ((word >> 10) & 3 == 3)
            && super::features::host().hwcap & (1 << 7) != 0)
}

fn constant_destination(a: &mut Assembler, guest: u8, value: u64) -> Clobber {
    let host = if guest == 31 {
        31
    } else {
        MAP[guest as usize].unwrap_or(16)
    };
    a.constant(reg(host), value);
    if (12..=18).contains(&guest) {
        a.store(reg(host), reg(CTX), (guest as usize - 12) * 8);
    }
    Clobber::destination(guest as u32)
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
fn host_permits(required: trames_execution::Features) -> bool {
    let host = super::features::host();
    host.hwcap & required.hwcap == required.hwcap
        && host.hwcap2 & required.hwcap2 == required.hwcap2
}
fn destination(a: &mut Assembler, guest: u8, value: u8) {
    if guest == 31 {
        return;
    }
    if let Some(host) = MAP[guest as usize] {
        a.mov(reg(host), reg(value));
    } else {
        a.store(reg(value), reg(CTX), (guest as usize - 12) * 8);
    }
}
fn system(a: &mut Assembler, word: u32, fp_loaded: &mut bool) -> Option<Clobber> {
    let host = super::features::host();
    if host.hwcap & (1 << 27) != 0 {
        if word == 0xd500401f {
            a.emit(word);
            return Some(Clobber::NONE);
        }
        if word & 0xffe07c10 == 0xba000400 || word & 0xffffbc1f == 0x3a00080d {
            return Some(rewrite(a, word, &[source(5, false)]));
        }
    }
    if host.hwcap2 & (1 << 7) != 0 && matches!(word, 0xd500403f | 0xd500405f) {
        a.emit(word);
        return Some(Clobber::NONE);
    }
    if host.hwcap2 & (1 << 34) != 0 {
        if matches!(word & 0x7ffffc00, 0x5ac01800 | 0x5ac01c00 | 0x5ac02000) {
            return Some(rewrite(a, word, &[dest(false), source(5, false)]));
        }
        if word & 0x7fe0f000 == 0x1ac06000 {
            return Some(rewrite(
                a,
                word,
                &[dest(false), source(5, false), source(16, false)],
            ));
        }
        if word & 0x7ff00000 == 0x11c00000 {
            return Some(rewrite(a, word, &[dest(false), source(5, false)]));
        }
    }

    use system_ops::Register::*;
    use trames_interpreter::NativeSystemRegister as R;
    let prefetch = word & 0xffc00000 == 0xf9800000
        || word & 0xff000000 == 0xd8000000
        || word & 0xffe00c00 == 0xf8800000
        || word & 0xffe00c00 == 0xf8a00800 && word & (1 << 14) != 0;
    if prefetch || system_ops::hint(word) {
        // Disabled guest PAC/BTI/GCS/profiling HINTs have existing NOP
        // semantics. Never execute guest host-control HINTs against our LR.
        a.emit(0xd503201f);
        return Some(Clobber::NONE);
    }
    if system_ops::barrier(word) {
        if word == 0xd50330ff && super::features::host().hwcap & (1 << 29) == 0 {
            return None;
        }
        a.emit(word);
        return Some(Clobber::NONE);
    }
    if matches!(word & !31, 0xd53b4200 | 0xd51b4200) {
        return Some(if word & (1 << 21) != 0 {
            rewrite(a, word, &[dest(false)])
        } else {
            rewrite(a, word, &[source(0, false)])
        });
    }
    let op = system_ops::register(word)?;
    // RNDR retains the reference implementation unless real host RNG exists.
    if matches!(op, Random) && super::features::host().hwcap2 & (1 << 16) == 0 {
        return None;
    }
    let load_fp = system_ops::floating(op) && !*fp_loaded;
    if load_fp {
        ensure_fp(a);
        *fp_loaded = true;
    }
    let guest = (word & 31) as u8;
    let mut effect = match op {
        Constant(value) => constant_destination(a, guest, value),
        Counter { synchronized } => {
            if synchronized {
                a.emit(0xd5033fdf);
            }
            rewrite(a, 0xd53be040 | u32::from(guest), &[dest(false)])
        }
        Random => rewrite(a, word, &[dest(false)]),
        ClearExclusive => {
            a.emit(word);
            Clobber::NONE
        }
        Read(R::Tls | R::Tls2 | R::Fpcr) => {
            let Read(register) = op else { unreachable!() };
            let offset = match register {
                R::Tls => offset_of!(Context, tpidr_el0),
                R::Tls2 => offset_of!(Context, tpidr2_el0),
                _ => offset_of!(Context, fpcr),
            };
            a.load(reg(16), reg(CTX), offset);
            destination(a, guest, 16);
            Clobber::destination(guest as u32)
        }
        Write(R::Tls | R::Tls2) => {
            let Write(register) = op else { unreachable!() };
            let value = read(a, guest, false, 16);
            a.store(
                reg(value),
                reg(CTX),
                if matches!(register, R::Tls) {
                    offset_of!(Context, tpidr_el0)
                } else {
                    offset_of!(Context, tpidr2_el0)
                },
            );
            Clobber::NONE
        }
        Read(R::Fpsr) => {
            a.emit(0xd53b4430); // MRS x16,FPSR
            a.load(reg(17), reg(CTX), offset_of!(Context, fpsr));
            a.emit(0xaa110210); // ORR x16,x16,x17: retain modeled sticky bits.
            a.store(reg(16), reg(CTX), offset_of!(Context, fpsr));
            destination(a, guest, 16);
            Clobber::destination(guest as u32)
        }
        Write(R::Fpcr | R::Fpsr) => {
            let Write(register) = op else { unreachable!() };
            let value = read(a, guest, false, 16);
            let control = matches!(register, R::Fpcr);
            a.constant(reg(17), if control { 0x07c80000 } else { 0x0800009f });
            a.emit(0x0a110010 | ((value as u32) << 5)); // AND w16,wValue,w17
            a.store(
                reg(16),
                reg(CTX),
                if control {
                    offset_of!(Context, fpcr)
                } else {
                    offset_of!(Context, fpsr)
                },
            );
            a.emit(if control { 0xd51b4410 } else { 0xd51b4430 });
            Clobber::NONE
        }
    };
    effect.x30 |= load_fp;
    Some(effect)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_diamonds_resolve_only_with_compatible_state() {
        let body = [
            0xf9400022, 0xb400004c, 0x91000442, 0x3600004d, 0x91000842, 0xf9000022, 0xf1000400,
            0x54ffff21,
        ];
        let code = compile_execution(0x1000, &body, true, true);
        assert_eq!(code.translated, body.len());
        assert_eq!(code.faults.len(), 2);
        assert!(code.loop_entry.is_some());
        assert_eq!(code.successors, [0x1020, 0x1000]);
        assert_eq!(code.links.len(), 2);
        // Each cold branch operand is read into x16. No intervening slot,
        // miss or indirect landing pad between the two memory operations.
        let hot = &code.words
            [code.faults[0].instruction as usize / 4..=code.faults[1].instruction as usize / 4];
        assert_eq!(hot.len(), 8);
        assert_eq!(hot[2], 0xb4000050);
        assert_eq!(hot[5], 0x36000050);
        let counted = compile_execution(0x1000, &body, true, false);
        assert_eq!(counted.translated, 2);
        let fp = compile_execution(
            0x1000,
            &[0x3600004c, 0x4e21d400, 0x4e21d402, 0xd4000001],
            true,
            true,
        );
        assert_eq!(fp.words.iter().filter(|&&w| w == 0xd63f0200).count(), 1);
        assert!(fp.links.iter().any(|link| link.target == 0x1008));
    }

    #[test]
    fn inner_loop_uses_a_local_backedge_with_an_inline_stop_check() {
        let body = [
            0x91002021, 0x91000421, 0xb400004d, 0x91000442, 0xf1000400, 0x54ffff81,
        ];
        let code = compile_execution(0x1000, &body, true, true);
        assert_eq!(code.translated, body.len());
        assert_eq!(code.successors, [0x1018]);
        let at = code
            .words
            .iter()
            .position(|w| w & 0xff00001f == 0x54000001)
            .unwrap();
        assert_eq!(code.words[at - 2] & 0xffc003ff, 0xb9400391);
        assert_eq!(code.words[at - 1] & 0xff00001f, 0x35000011);
        let delta = sign((code.words[at] >> 5) & 0x7ffff, 19);
        assert_eq!(code.words[(at as i64 + delta) as usize], 0x91000421);
    }

    #[test]
    fn base_proof_distinguishes_scratch_pressure_flags_sp_and_cold_destinations() {
        let mut a = Assembler::new();
        let mut cache = BaseCache::default();
        let load = MemoryOp::decode(0xf9400185).unwrap(); // LDR x5,[x12]
        assert!(load.emit(&mut a, 0, 0, &mut cache, None).bounds.is_some());
        for word in [0x8b0e01b0, 0xfa4d118c, 0xf10023ff, 0xd51bd04c] {
            // ADD x16,x13,x14 can recycle x16 after the two cold reads.
            // CCMP and CMP have no GPR destination. MSR only reads x12.
            cache.apply(plain(&mut a, word, 0).unwrap());
            assert_eq!(cache.base, Some(12), "{word:08x}");
        }
        cache.apply(plain(&mut a, 0x9b0e3db0, 0).unwrap()); // three cold MADD inputs
        assert_eq!(cache.base, None);
        assert_eq!(cache.checked, 0);
        assert!(load.emit(&mut a, 0, 0, &mut cache, None).bounds.is_some());
        cache.apply(system(&mut a, 0xd53bd04c, &mut false).unwrap());
        assert_eq!(cache.base, None); // MRS x12,TPIDR_EL0
        assert_eq!(cache.checked & (1 << 12), 0);
        let sp = MemoryOp::decode(0xf94003e3).unwrap();
        assert!(sp.emit(&mut a, 0, 0, &mut cache, None).bounds.is_some());
        cache.apply(plain(&mut a, 0xf10023ff, 0).unwrap());
        assert_eq!(cache.base, Some(31));
        cache.apply(plain(&mut a, 0x910043ff, 0).unwrap());
        assert_eq!(cache.base, None);
        assert_eq!(cache.checked & (1 << 31), 0);
    }

    #[test]
    fn indexed_guard_requires_an_adjacent_bounded_producer_on_every_path() {
        let half = MemoryOp::decode(0x78616901).unwrap();
        let scaled = MemoryOp::decode(0x78615902).unwrap();
        let wide = MemoryOp::decode(0x3ce17901).unwrap();
        assert!(half.bounded_index(Some(0xd37f3821))); // UBFIZ with 16 result bits
        assert!(!scaled.bounded_index(Some(0xd37f3821)));
        assert!(!half.bounded_index(Some(0xd37f3c21))); // 17 result bits
        assert!(!half.bounded_index(Some(0x53603c21))); // reserved 32-bit UBFM
        assert!(!half.bounded_index(Some(0xd3003c21))); // mismatched N
        assert!(!half.bounded_index(Some(0x93407c21))); // SXTW
        assert!(!half.bounded_index(Some(0xd37f3822))); // different Rd
        assert!(wide.bounded_index(Some(0x53083c21)));
        assert!(!wide.bounded_index(Some(0x53003c21)));
        for (prefix, guarded) in [(0xd503201f, true), (0xb400004c, false)] {
            let code = compile_execution(
                0x1000,
                &[prefix, 0xd37f3821, 0x78616901, 0xd4000001],
                true,
                true,
            );
            let access = code.words[code.faults[0].instruction as usize / 4];
            assert_eq!(access & (1 << 21) != 0, guarded);
        }
    }
    #[test]
    fn indexed_loop_keeps_a_checked_table_base_across_an_unrelated_load() {
        let words = [
            0x3861690f, 0x6b0a01ff, 0xd37f3821, 0x78616901, 0xf1000400, 0x54ffff61,
        ];
        let code = compile_execution(0x1000, &words, true, true);
        let start = code.loop_entry.unwrap() / 4;
        let second = code.faults[1].instruction as usize / 4;
        assert_eq!(code.words[second], 0x78616bc1); // LDRH w1,[x30,x1]
        assert_eq!(
            code.words[code.faults[0].instruction as usize / 4],
            0x38706b71
        );
        assert!(!code.words[start..second].contains(&0xf9400f90)); // no spill reload for CMP
        assert_eq!(code.words[second - 1], 0xd37f3821);
    }

    #[test]
    fn checked_address_addition_keeps_the_guest_register_and_flags() {
        let mut a = Assembler::new();
        add_checked_offset(&mut a, 16, false);
        assert_eq!(a.words, [0x8b10037e]); // ADD x30,x27,x16
        let mut a = Assembler::new();
        add_checked_offset(&mut a, 16, true);
        assert_eq!(a.words, [0xd340861e, 0x8b1e037e]); // UBFX #0,#34; ADD
    }

    #[test]
    fn indexed_addresses_reuse_the_base_and_write_back_only_after_access() {
        let mut a = Assembler::new();
        let mut cache = BaseCache::default();
        for (word, checked, base) in [
            (0xf86d798e, true, None),     // LDR x14,[x12,x13,LSL #3]
            (0xf8408d8e, true, Some(12)), // LDR x14,[x12,#8]!
            (0xf800858e, false, None),    // STR x14,[x12],#8
            (0xf9400183, true, Some(12)), // LDR x3,[x12]
            (0xf840858e, false, None),    // LDR x14,[x12],#8
        ] {
            let before = a.position();
            let op = MemoryOp::decode(word).unwrap();
            let site = op.emit(&mut a, 0, 0, &mut cache, None);
            assert_eq!(site.bounds.is_some(), checked, "{word:08x}");
            assert_eq!(cache.base, base);
            if op.writeback {
                // Cold Rn = x12. Only a successful access reaches STR x16,[x28].
                let wb = a.words[before..]
                    .iter()
                    .position(|w| *w == 0xf9000390)
                    .unwrap();
                assert!(site.instruction < before + wb);
            }
        }
        let adds = a
            .words
            .iter()
            .filter(|&&w| w == 0x8b10037e || w == 0x8b1e037e);
        assert_eq!(adds.count(), 3);
    }

    #[test]
    fn self_loops_preload_pair_address_and_vector_state_before_the_backedge() {
        for (loop_body, fp) in [
            ([0xad400420, 0x4e21d402, 0xad010422], true),
            ([0xa9400c22, 0x91000442, 0xa9000c22], false),
        ] {
            let [load, add, store] = loop_body;
            let words = [load, add, store, 0xf1000400, 0x54ffff81];
            let block = compile_execution(0x1000, &words, true, true);
            let hot = block.loop_entry.unwrap() / 4;
            let first_pc = block.faults[0].instruction as usize / 4;
            assert!(hot <= first_pc && first_pc > block.body / 4);
            let preheader = &block.words[block.body / 4..hot];
            assert_eq!(
                preheader.iter().filter(|&&w| w == 0xd63f0200).count(),
                usize::from(fp)
            );
            let select_base = |&w: &u32| w == 0x8b01037e || w == 0x8b1e037e;
            assert!(preheader.iter().any(select_base));
            assert!(!block.words[hot..].contains(&0xd63f0200));
            assert!(!block.words[hot..].iter().any(select_base));
            assert!(compile_execution(0x1000, &words, true, false)
                .loop_entry
                .is_none());
        }
    }
    #[test]
    fn no_writeback_pairs_reuse_the_original_stack_base_proof() {
        let mut assembler = Assembler::new();
        let mut cache = BaseCache::default();
        let first =
            MemoryOp::decode(0xa90007e0)
                .unwrap()
                .emit(&mut assembler, 0x1000, 0, &mut cache, None);
        let second =
            MemoryOp::decode(0xa90137ec)
                .unwrap()
                .emit(&mut assembler, 0x1004, 1, &mut cache, None);
        let third =
            MemoryOp::decode(0xad0207e0)
                .unwrap()
                .emit(&mut assembler, 0x1008, 2, &mut cache, None);
        assert!(first.bounds.is_some());
        assert!(second.bounds.is_none());
        assert!(third.bounds.is_none());
        assert_eq!(cache.base, Some(31));
    }
    #[test]
    fn pre_index_pairs_update_the_cached_address_before_following_stack_accesses() {
        let mut cache = BaseCache::default();
        let mut a = Assembler::new();
        let mut step = |word| {
            MemoryOp::decode(word)
                .unwrap()
                .emit(&mut a, 0x1000, 0, &mut cache, None)
        };
        let first = step(0xa9bc7bfd); // STP x29,x30,[sp,#-64]!
        assert!(first.bounds.is_some());
        assert!(step(0xa90153f3).bounds.is_none()); // STP x19,x20,[sp,#16]
        assert!(step(0xa9415bf5).bounds.is_none()); // LDP x21,x22,[sp,#16]
        let pop = step(0xa8c473fb); // LDP x27,x28,[sp],#64
        assert!(pop.bounds.is_none());
        assert!(step(0xa90153f3).bounds.is_some());
        assert_eq!((a.words[first.instruction] >> 23) & 3, 3);
        assert_eq!((a.words[pop.instruction] >> 23) & 3, 2);
    }
    #[test]
    fn alternating_bases_reuse_the_check_until_an_operand_changes() {
        let mut cache = BaseCache::default();
        let mut a = Assembler::new();
        let mut step = |word| {
            let op = MemoryOp::decode(word).unwrap();
            let site = op.emit(&mut a, 0x1000, 0, &mut cache, None);
            site.bounds.is_some()
        };
        assert!(step(0xf9400022)); // LDR x2,[x1]
        assert!(step(0xf9400064)); // LDR x4,[x3]
        assert!(!step(0xf9400425)); // LDR x5,[x1,#8]
        assert!(!step(0xa9400464)); // LDP x4,x1,[x3]
        assert!(step(0xf9400022)); // new x1
        assert!(!step(0xf8408425)); // LDR x5,[x1],#8
        assert!(!step(0xf9400064));
        assert!(step(0xf9400022)); // post-indexed x1
        assert!(!step(0xf9400061)); // LDR x1,[x3]
        assert!(step(0xf9400022));
        assert!(step(0xf94003e2)); // LDR x2,[sp]
        assert!(!step(0xa940087f)); // LDP xzr,x2,[x3]
        assert!(!step(0xf94003e2)); // ZR did not write SP
        assert!(!step(0x4cc673e0)); // LD1 {v0.16b},[sp],x6
        assert!(step(0xf94003e2));
    }
    #[test]
    fn single_structure_selector_space_matches_reference_admission() {
        use trames_engine::{CpuFault, SliceOutcome};
        use trames_memory::{Memory, Permissions, PAGE_SIZE};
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
        for q in 0..2 {
            for load in 0..2 {
                for r in 0..2 {
                    for opcode in 0..8 {
                        for s in 0..2 {
                            for size in 0..4 {
                                for post in 0..2 {
                                    for rm in [0, 17, 31] {
                                        let word = 0x0d000000u32
                                            | (q << 30)
                                            | (post << 23)
                                            | (load << 22)
                                            | (r << 21)
                                            | (rm << 16)
                                            | (opcode << 13)
                                            | (s << 12)
                                            | (size << 10)
                                            | 31;
                                        memory.write_array(0x1000, word.to_le_bytes()).unwrap();
                                        let mut cpu = trames_interpreter::Cpu::new(0x1000, 0x2ff0);
                                        cpu.set_x(0, 0x2000);
                                        cpu.set_x(17, 32);
                                        let allocated = match cpu.run_slice(&mut memory, 1) {
                                            SliceOutcome::Yield { instructions: 1 } => true,
                                            SliceOutcome::Fault(CpuFault::Instruction {
                                                ..
                                            }) => false,
                                            other => panic!("{word:08x}: {other:?}"),
                                        };
                                        assert_eq!(
                                            MemoryOp::decode(word).is_some(),
                                            allocated,
                                            "{word:08x}"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn rejected_encodings_do_not_reach_host_execution() {
        for word in [
            0, 0xffffffff, 0xd4000002, 0xd4200000, 0x11800000, 0x9200fc00, 0x1ac0fc00,
        ] {
            let mut a = Assembler::new();
            assert!(plain(&mut a, word, 0x1000).is_none(), "{word:08x}");
            assert!(a.words.is_empty());
        }
    }
    #[test]
    fn vector_reverse_rejects_reserved_64_bit_elements() {
        for q in 0..2 {
            for size in 0..4 {
                let word = 0x0e200800 | (q << 30) | (size << 22) | (31 << 5) | 18;
                assert_eq!(vector_ops::decode(word).is_some(), size < 3, "{word:08x}");
            }
        }
    }
    #[test]
    fn immediate_bit23_is_rejected_for_every_size_op_shift_and_immediate() {
        for control in 0..16 {
            for imm in 0..4096 {
                let word =
                    0x11000000 | ((control & 7) << 29) | ((control >> 3) << 22) | (imm << 10);
                assert!(plain(&mut Assembler::new(), word, 0x1000).is_some());
                let mut a = Assembler::new();
                assert!(
                    plain(&mut a, word | (1 << 23), 0x1000).is_none(),
                    "{word:08x}"
                );
                assert!(a.words.is_empty());
            }
        }
    }
    #[test]
    fn multiply_selector_matrix_rejects_reserved_size_op_and_sub_combinations() {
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
                            let admitted = plain(&mut a, word, 0x1000).is_some();
                            assert_eq!(
                                admitted,
                                op54 == 0
                                    && (op31 == 0
                                        || sf == 1
                                            && (matches!(op31, 1 | 5)
                                                || matches!(op31, 2 | 6) && o0 == 0)),
                                "{word:08x}"
                            );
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
