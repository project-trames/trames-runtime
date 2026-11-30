// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded, worker-private native CFGs. Exact/debug execution never enters here.
use super::*;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const MAX_BLOCKS: usize = 16;
const MAX_INSNS: usize = 192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bound {
    Constant(u64),
    Register { reg: u32, wide: bool },
}
#[derive(Clone, Copy)]
struct Extent {
    bound: Bound,
    shift: u32,
    size: usize,
}
#[derive(Clone)]
struct Span {
    base: u32,
    ranges: Vec<Extent>,
    sites: Vec<u64>,
    bias_base: bool,
    read: bool,
    write: bool,
}
fn span_end(bound: u64, shift: u32, size: usize) -> Option<u64> {
    bound
        .checked_mul(1u64.checked_shl(shift)?)?
        .checked_add(size as u64)
}
fn bias(words: &mut Vec<u32>, spans: &[Span], undo: bool) {
    for (i, span) in spans.iter().enumerate() {
        if span.bias_base {
            let base = hot(span.base).unwrap();
            get(words, 16, offset!(biases) + i as u32 * 8);
            words.push(
                (if undo { 0xcb000000 } else { 0x8b000000 }) | (16 << 16) | (base << 5) | base,
            );
        }
    }
}
fn indexed_memory(
    e: &mut Emit,
    op: &crate::memory_ops::Operation,
    word: u32,
    before: u64,
    spans: &[Span],
    mapping: RegMap,
) {
    let crate::memory_ops::Address::Register { reg, .. } = op.address else {
        unreachable!()
    };
    let span = spans
        .iter()
        .position(|s| s.base == op.base_register())
        .unwrap();
    let base = if spans[span].bias_base {
        mapping.hot(op.base_register()).unwrap()
    } else {
        get(&mut e.words, 30, offset!(span_bases) + span as u32 * 8);
        30
    };
    let index = mapping.guest(&mut e.words, reg as u32, 16);
    let rt = if op.vector {
        op.rt as u32
    } else if op.load {
        mapping.hot(op.rt as u32).unwrap_or(17)
    } else {
        mapping.guest(&mut e.words, op.rt as u32, 17)
    };
    let native = (word & !0x1f03ff) | (index << 16) | (base << 5) | rt;
    let at = e.words.len();
    e.words.push(native);
    if op.load && !op.vector {
        mapping.output(&mut e.words, op.rt as u32, rt);
    }
    e.sites.push(Site {
        misses: vec![],
        faults: vec![at],
        resume: e.words.len(),
        op,
        before,
        before_memory: 0,
        shared: None,
        primary_fixups: Vec::new(),
        private: None,
    });
}
fn immediate_mask(word: u32) -> Option<u64> {
    let n = (word >> 22) & 1;
    let s = (word >> 10) & 63;
    let r = (word >> 16) & 63;
    let value = (n << 6) | (!s & 63);
    if value == 0 {
        return None;
    }
    let len = 31 - value.leading_zeros();
    if len < 1 {
        return None;
    }
    let size = 1u32 << len;
    let levels = size - 1;
    let ones = (s & levels) + 1;
    if ones == size {
        return None;
    }
    let mask = if size == 64 {
        u64::MAX
    } else {
        (1u64 << size) - 1
    };
    let elem = (1u64 << ones) - 1;
    let rotate = r & levels;
    let elem = if rotate == 0 {
        elem
    } else {
        ((elem >> rotate) | (elem << (size - rotate))) & mask
    };
    let width = if word >> 31 == 0 { 32 } else { 64 };
    let mut result = 0;
    for offset in (0..width).step_by(size as usize) {
        result |= elem << offset;
    }
    Some(result)
}
type Bounds = [Option<Bound>; 33];
fn written(insn: &Instruction) -> u64 {
    use crate::memory_ops::Address;
    let mut mask = insn.emit.writes;
    if let Some(op) = &insn.operation {
        if op.load && !op.vector {
            mask |= 1 << op.rt;
            if let Some(r) = op.second {
                mask |= 1 << r;
            }
        }
        if matches!(
            op.address,
            Address::Pre(_)
                | Address::Post(_)
                | Address::PostRegister(_)
                | Address::Pointer { mode: 1 | 3, .. }
        ) {
            mask |= 1u64 << op.base_register();
        }
    }
    if matches!(insn.end, Some(End::Register { link: Some(_), .. })) {
        mask |= 1 << 30;
    }
    mask & !(1 << 31)
}
fn transfer(insn: &Instruction, mut bounds: Bounds, invariant: u64) -> Bounds {
    let word = insn.word;
    let rd = (word & 31) as usize;
    let rn = ((word >> 5) & 31) as usize;
    let rm = ((word >> 16) & 31) as usize;
    let old = bounds;
    let writes = written(insn);
    for (r, b) in bounds.iter_mut().enumerate() {
        if writes & (1u64 << r) != 0 {
            *b = None;
        }
    }
    if let Some(op) = &insn.operation {
        if op.load
            && !op.vector
            && op.second.is_none()
            && op.opcode.is_some_and(|w| (w >> 22) & 3 == 1)
            && op.size <= 2
        {
            bounds[op.rt] = Some(Bound::Constant((1u64 << (op.size * 8)) - 1));
        }
    }
    let mut next = None;
    if word & 0x7f800000 == 0x53000000 {
        let r = (word >> 16) & 63;
        let n = (word >> 10) & 63;
        let width = if word >> 31 == 0 { 32 } else { 64 };
        let low_mask = |bits| u64::MAX >> (64 - bits);
        next = if n >= r {
            let maximum = low_mask(n - r + 1);
            Some(Bound::Constant(match old[rn] {
                Some(Bound::Constant(v)) => (v >> r).min(maximum),
                _ => maximum,
            }))
        } else {
            let maximum = low_mask(n + 1);
            let input = match old[rn] {
                Some(Bound::Constant(v)) => v.min(maximum),
                _ => maximum,
            };
            Some(Bound::Constant(input << (width - r)))
        };
    } else if matches!(word & 0x7f800000, 0x12000000 | 0x72000000) {
        next = immediate_mask(word).map(Bound::Constant);
    } else if matches!(word & 0x7f200000, 0x0a000000 | 0x6a000000) && word & 0x00c0fc00 == 0 {
        next = match (old[rn], old[rm]) {
            (Some(Bound::Constant(a)), Some(Bound::Constant(b))) => Some(Bound::Constant(a.min(b))),
            (Some(a), _) | (_, Some(a)) => Some(a),
            _ => None,
        };
        if next.is_none() || matches!(next,Some(Bound::Constant(n)) if n>=1024*1024) {
            for r in [rm, rn] {
                if r != 31 && invariant & (1u64 << r) != 0 {
                    next = Some(Bound::Register {
                        reg: r as u32,
                        wide: word >> 31 != 0,
                    });
                    break;
                }
            }
        }
    } else if word & 0x7fe0ffe0 == 0x2a0003e0 {
        // MOV Wd,Wm / MOV Xd,Xm (ORR with ZR, without a shift).
        next = old[rm];
    } else if word & 0xfffffc00 == 0x93407c00 {
        // SXTW preserves a proven nonnegative 32-bit bound.
        next = old[rn].filter(|b| matches!(b, Bound::Constant(v) if *v < 1 << 31));
    }
    if rd != 31 && insn.emit.writes & (1u64 << rd) != 0 {
        bounds[rd] = next;
    }
    bounds[31] = Some(Bound::Constant(0));
    bounds
}
fn bound_states(
    insns: &[Instruction],
    known: &BTreeMap<u64, usize>,
    invariant: u64,
) -> Vec<Bounds> {
    let mut initial = [None; 33];
    initial[31] = Some(Bound::Constant(0));
    let mut input = vec![None; insns.len()];
    input[0] = Some(initial);
    let mut queue = VecDeque::from([0]);
    while let Some(i) = queue.pop_front() {
        let output = transfer(&insns[i], input[i].unwrap(), invariant);
        for pc in successors(&insns[i]) {
            if let Some(&j) = known.get(&pc) {
                let merged = if let Some(mut prev) = input[j] {
                    for r in 0..33 {
                        prev[r] = match (prev[r], output[r]) {
                            (Some(Bound::Constant(a)), Some(Bound::Constant(b))) => {
                                Some(Bound::Constant(a.max(b)))
                            }
                            (a, b) if a == b => a,
                            _ => None,
                        };
                    }
                    prev
                } else {
                    output
                };
                if input[j] != Some(merged) {
                    input[j] = Some(merged);
                    queue.push_back(j);
                }
            }
        }
    }
    input.into_iter().map(|s| s.unwrap_or(initial)).collect()
}
fn analyse_spans(insns: &[Instruction], known: &BTreeMap<u64, usize>) -> Vec<Span> {
    use crate::memory_ops::Address;
    let writes = insns.iter().fold(0, |w, i| w | written(i));
    let bounds = bound_states(insns, known, !writes);
    let mut candidates: BTreeMap<u32, Span> = BTreeMap::new();
    let mut original = 0;
    for (i, insn) in insns.iter().enumerate() {
        if let Some(op) = &insn.operation {
            let base = op.base_register();
            match op.address {
                Address::Register { reg, .. } | Address::PostRegister(reg) => {
                    original |= 1u64 << reg
                }
                _ => {}
            }
            let extent = if let Address::Register { reg, option, shift } = op.address {
                bounds[i][reg]
                    .filter(|b| match b {
                        Bound::Constant(n) => !matches!(option, 6 | 7) || *n < i32::MAX as u64,
                        Bound::Register { .. } => !matches!(option, 6 | 7),
                    })
                    .map(|bound| Extent {
                        bound,
                        shift,
                        size: op.size,
                    })
            } else {
                None
            };
            if let Some(extent) = extent.filter(|e| match e.bound {
                Bound::Constant(n) => {
                    span_end(n, e.shift, e.size).is_some_and(|n| n <= 1024 * 1024)
                }
                Bound::Register { .. } => e.shift < 20,
            }) {
                let span = candidates.entry(base).or_insert(Span {
                    base,
                    ranges: Vec::new(),
                    sites: Vec::new(),
                    bias_base: false,
                    read: false,
                    write: false,
                });
                span.ranges.push(extent);
                span.sites.push(insn.pc);
                span.read |= op.load;
                span.write |= !op.load;
            } else {
                original |= 1u64 << base;
            }
            if !op.vector {
                original |= 1u64 << op.rt;
                if let Some(r) = op.second {
                    original |= 1u64 << r;
                }
            }
        }
        original |= insn.emit.reads;
        match insn.end {
            Some(End::Register { reg, .. }) => original |= 1u64 << reg,
            Some(End::Choice { word, .. }) => {
                if let Some(c) = trames_interpreter::control::CompareBranch::decode(word) {
                    original |= 1u64 << c.register;
                    if !c.immediate() {
                        original |= 1u64 << c.operand;
                    }
                } else if word & 0xff000000 != 0x54000000 {
                    original |= 1u64 << (word & 31);
                }
            }
            _ => {}
        }
    }
    candidates
        .into_values()
        .filter(|s| writes & (1u64 << s.base) == 0)
        .map(|mut s| {
            s.bias_base = hot(s.base).is_some() && original & (1u64 << s.base) == 0;
            s
        })
        .take(4)
        .collect()
}
pub(in crate::native) struct SpanPlan {
    spans: Vec<Span>,
    cache: Rc<SpanCache>,
    entry: Cell<usize>,
    pub(super) pc: u64,
    #[cfg(test)]
    admitted: Cell<u64>,
    #[cfg(test)]
    pub(super) bridges: Cell<u64>,
}
/// Worker-local raw prefix read by generated entry checks. Session invalidates
/// fast_entry before any original byte loan can end. Rc pins this metadata.
#[repr(C)]
#[derive(Default)]
pub(in crate::native) struct SpanCache {
    fast_entry: Cell<usize>,
    bases: Cell<[u64; 4]>,
    lengths: Cell<[usize; 4]>,
    biases: Cell<[u64; 4]>,
    host_bases: Cell<[u64; 4]>,
    pub(in crate::native) registered: Cell<bool>,
}
impl SpanCache {
    pub(in crate::native) fn invalidate(&self) {
        self.fast_entry.set(0);
        self.registered.set(false);
    }
}
/// All misses restore guest NZCV before the original full cold bridge. Hot
/// hits touch only worker-local metadata, with no Rust CPU or memory callback.
fn span_cache_probe(words: &mut Vec<u32>, plan: &SpanPlan) {
    constant(words, 16, Rc::as_ptr(&plan.cache) as usize as u64);
    load(
        words,
        17,
        16,
        std::mem::offset_of!(SpanCache, fast_entry) as u32,
    );
    let empty = words.len();
    words.push(0xb4000011); // CBZ x17, original bridge; flags unchanged
    words.push(0xd53b421e); // MRS x30,NZCV
    put(words, 30, 25, offset!(nzcv));
    let mut misses = Vec::new();
    for (i, span) in plan.spans.iter().enumerate() {
        let base = guest(words, span.base, 17);
        load(
            words,
            30,
            16,
            std::mem::offset_of!(SpanCache, bases) as u32 + i as u32 * 8,
        );
        words.push(0xca000000 | (30 << 16) | (base << 5) | 17); // EOR x17,base,x30
        misses.push(words.len());
        words.push(0xb5000011); // CBNZ x17, miss
        for range in &span.ranges {
            if let Bound::Register { reg, wide } = range.bound {
                let bound = guest(words, reg, 17);
                // W bounds ignore the upper half exactly as cold admission.
                if !wide {
                    words.push(0x2a0003f1 | (bound << 16));
                } else if bound != 17 {
                    words.push(0xaa0003f1 | (bound << 16));
                }
                load(
                    words,
                    30,
                    16,
                    std::mem::offset_of!(SpanCache, lengths) as u32 + i as u32 * 8,
                );
                words.push(0xd10003de | ((range.size as u32) << 10)); // length - width
                if range.shift != 0 {
                    words.push(0xd340ffde | (range.shift << 16));
                }
                words.push(0xeb1e023f); // CMP x17,x30; bound <= (length-width)>>shift
                misses.push(words.len());
                words.push(0x54000008); // B.HI miss
            }
        }
    }
    for i in 0..plan.spans.len() as u32 {
        load(
            words,
            17,
            16,
            std::mem::offset_of!(SpanCache, biases) as u32 + i * 8,
        );
        put(words, 17, 25, offset!(biases) + i * 8);
        load(
            words,
            17,
            16,
            std::mem::offset_of!(SpanCache, host_bases) as u32 + i * 8,
        );
        put(words, 17, 25, offset!(span_bases) + i * 8);
    }
    load(
        words,
        17,
        16,
        std::mem::offset_of!(SpanCache, fast_entry) as u32,
    );
    get(words, 30, offset!(nzcv));
    words.push(0xd51b421e); // MSR NZCV,x30
    words.push(0xd61f0220); // BR x17
    let miss = words.len();
    get(words, 30, offset!(nzcv));
    words.push(0xd51b421e);
    for at in misses {
        jump(words, at, miss);
    }
    let bridge = words.len();
    jump(words, empty, bridge);
}
impl SpanPlan {
    pub(super) fn host_bases(&self, cpu: &Cpu, biases: [u64; 4]) -> [u64; 4] {
        let mut bases = [0; 4];
        for (i, span) in self.spans.iter().enumerate() {
            let base = if span.base == 32 {
                cpu.sp()
            } else {
                cpu.x(span.base as usize)
            };
            bases[i] = base.wrapping_add(biases[i]);
        }
        bases
    }
    #[cfg(test)]
    pub(super) fn borrow(
        &self,
        cpu: &Cpu,
        memory: &mut impl CpuMemory,
    ) -> Option<(usize, [u64; 4])> {
        self.borrow_with(cpu, memory, None)
    }
    pub(super) fn cached_borrow(
        &self,
        cpu: &Cpu,
        memory: &mut impl CpuMemory,
        session: &session::Session,
    ) -> Option<(usize, [u64; 4])> {
        self.borrow_with(cpu, memory, Some(session))
    }
    fn borrow_with(
        &self,
        cpu: &Cpu,
        memory: &mut impl CpuMemory,
        session: Option<&session::Session>,
    ) -> Option<(usize, [u64; 4])> {
        let entry = self.entry.get();
        if entry == 0 {
            return None;
        }
        let mut bases = [0; 4];
        let mut lengths = [0; 4];
        for (i, span) in self.spans.iter().enumerate() {
            let base = if span.base == 32 {
                cpu.sp()
            } else {
                cpu.x(span.base as usize)
            };
            let mut len = 0;
            for range in &span.ranges {
                let bound = match range.bound {
                    Bound::Constant(n) => n,
                    Bound::Register { reg, wide } => {
                        let n = cpu.x(reg as usize);
                        if wide {
                            n
                        } else {
                            n as u32 as u64
                        }
                    }
                };
                let end = span_end(bound, range.shift, range.size)?;
                if end > 1024 * 1024 {
                    return None;
                }
                len = len.max(end as usize);
            }
            bases[i] = base;
            lengths[i] = len;
        }
        if session.is_some()
            && self.cache.fast_entry.get() == entry
            && self.cache.bases.get() == bases
            && lengths
                .iter()
                .zip(self.cache.lengths.get())
                .all(|(&n, old)| n <= old)
        {
            return Some((entry, self.cache.biases.get()));
        }
        let mut biases = [0; 4];
        for (i, span) in self.spans.iter().enumerate() {
            let base = bases[i];
            let clean = base & 0x00ff_ffff_ffff_ffff;
            let pointer = unsafe {
                if span.read && span.write {
                    memory.cpu_direct_read_write_span(clean, lengths[i])
                } else {
                    memory.cpu_direct_span(clean, lengths[i], span.write)
                }
            }?;
            biases[i] = (pointer as u64).wrapping_sub(base);
        }
        if let Some(session) = session {
            session.retain_span(&self.cache);
            self.cache.bases.set(bases);
            self.cache.lengths.set(lengths);
            self.cache.biases.set(biases);
            self.cache.host_bases.set(self.host_bases(cpu, biases));
            self.cache.fast_entry.set(entry);
        }
        #[cfg(test)]
        self.admitted.set(self.admitted.get() + 1);
        Some((entry, biases))
    }
}

pub(in crate::native) struct Region {
    code: Code,
    // Literals in cold fixups point into these stable allocations.
    #[allow(clippy::vec_box)]
    _operations: Vec<Box<crate::memory_ops::Operation>>,
    pub blocks: usize,
    pub instructions: usize,
    pub groups: usize,
    pub exits: Vec<u64>,
    plan: Box<SpanPlan>,
    fast: Option<Box<Region>>,
    #[cfg(test)]
    mapping: RegMap,
}
impl Region {
    pub(in crate::native) fn entry(&self) -> usize {
        self.code.pointer as usize
    }
    pub(in crate::native) fn host_words(&self) -> u64 {
        self.code.words as u64 + self.fast.as_ref().map_or(0, |r| r.host_words())
    }
    pub(in crate::native) fn spans(&self) -> usize {
        self.plan.spans.len()
    }
    #[cfg(test)]
    pub(in crate::native) fn borrow(
        &self,
        cpu: &Cpu,
        memory: &mut impl CpuMemory,
    ) -> Option<(usize, [u64; 4])> {
        self.plan.borrow(cpu, memory)
    }
}
struct Instruction {
    pc: u64,
    word: u32,
    emit: Emit,
    end: Option<End>,
    operation: Option<Box<crate::memory_ops::Operation>>,
}
impl Instruction {
    fn floating(&self) -> bool {
        self.emit.floating || self.operation.as_ref().is_some_and(|op| op.vector)
    }
}
fn fp_states(insns: &[Instruction], known: &BTreeMap<u64, usize>) -> (Vec<bool>, Vec<bool>) {
    let mut predecessors = vec![Vec::new(); insns.len()];
    for (i, insn) in insns.iter().enumerate() {
        for pc in successors(insn) {
            if let Some(&j) = known.get(&pc) {
                predecessors[j].push(i);
            }
        }
    }
    // A must analysis, including backedges. Start at TOP and descend so a loop
    // dominated by a real FP instruction does not acquire a per-iteration test.
    let mut before = vec![true; insns.len()];
    let mut after = before.clone();
    loop {
        let mut changed = false;
        for i in 0..insns.len() {
            let b =
                i != 0 && !predecessors[i].is_empty() && predecessors[i].iter().all(|&p| after[p]);
            let a = b || insns[i].floating();
            changed |= before[i] != b || after[i] != a;
            before[i] = b;
            after[i] = a;
        }
        if !changed {
            break;
        }
    }
    (before, after)
}
fn activate_fp(
    words: &mut Vec<u32>,
    guards: &mut Vec<usize>,
    needed: bool,
    aligned: bool,
) -> usize {
    if needed {
        get(words, 16, offset!(fp_active));
        guards.push(words.len());
        words.push(0xb4000010);
        if aligned {
            while words.len() % 8 != 0 {
                words.push(0xd503201f);
            }
        }
    }
    words.len()
}
struct FpEntry<'a> {
    mapping: RegMap,
    guards: &'a mut Vec<usize>,
    active: bool,
    aligned: bool,
}
fn branch(words: &mut Vec<u32>, target: usize) {
    let at = words.len();
    words.push(0x14000000 | ((target as i64 - at as i64) as u32 & 0x3ffffff));
}
fn patch(words: &mut [u32], at: usize, target: usize) {
    if words[at] & 0x7c000000 == 0x14000000 {
        words[at] = 0x14000000 | ((target as i64 - at as i64) as u32 & 0x3ffffff);
    } else {
        jump(words, at, target);
    }
}
fn reaches(word: u32, from: usize, to: usize) -> bool {
    let bits = if word & 0x7c000000 == 0x14000000 {
        26
    } else if word & 0x7e000000 == 0x36000000 {
        14
    } else {
        19
    };
    let delta = to as i64 - from as i64;
    (-(1i64 << (bits - 1))..(1i64 << (bits - 1))).contains(&delta)
}
fn choice(e: &mut Emit, word: u32) -> u32 {
    if let Some(c) = trames_interpreter::control::CompareBranch::decode(word) {
        let lhs = e.read(c.register as u32, 0);
        let mut op = (word & !0x3fff) | lhs;
        if !c.immediate() {
            let rhs = e.read(c.operand as u32, 1 << lhs);
            op = (op & !(31 << 16)) | (rhs << 16);
        }
        op
    } else if word & 0xff000000 == 0x54000000 {
        word & !0xffffe0
    } else {
        let r = e.read(word & 31, 0);
        (word
            & if word & 0x7e000000 == 0x36000000 {
                !0x7ffff
            } else {
                !0xffffff
            })
            | r
    }
}
// Extra fixed and indirect exits share the existing generation-revoked IBTC.
// No private RX bytes, guest bytes or pointer-bearing code are patched on link.
fn indirect(words: &mut Vec<u32>, slot: usize) {
    put(words, 16, 25, offset!(pc));
    words.extend([0xd3422a11]);
    get(words, 30, offset!(links));
    let off = (IBTC_BASE + 2 * IBTC_SLOTS * 2) * 8;
    words.extend([
        0x914003de | (((off / 4096) as u32) << 10),
        0x8b1113d1,
        0xa9407a31,
        0xca110211,
    ]);
    let miss = words.len();
    words.push(0xb5000011);
    let empty = words.len();
    words.push(0xb400001e);
    words.push(0xd61f03c0);
    let cold = words.len();
    jump(words, miss, cold);
    jump(words, empty, cold);
    leave(words, None, slot as u64, false);
}
struct ColdGroup {
    miss: usize,
    words: Vec<u32>,
    sites: Vec<Site>,
    fast_faults: Vec<usize>,
    resume: usize,
}
struct Edge {
    at: usize,
    source: usize,
    pc: u64,
    charge: u64,
}
fn successors(insn: &Instruction) -> Vec<u64> {
    match insn.end {
        Some(End::Fixed(pc)) => vec![pc],
        Some(End::Choice { fall, taken, .. }) => vec![taken, fall],
        Some(_) => vec![],
        None => vec![insn.pc.wrapping_add(4)],
    }
}
fn order(
    pc: u64,
    insns: &[Instruction],
    known: &BTreeMap<u64, usize>,
    seen: &mut BTreeSet<u64>,
    out: &mut Vec<usize>,
) {
    let Some(&i) = known.get(&pc) else {
        return;
    };
    if !seen.insert(pc) {
        return;
    }
    for next in successors(&insns[i]) {
        order(next, insns, known, seen, out);
    }
    out.push(i);
}

#[derive(Clone, Copy)]
struct Fast<'a> {
    mapping: RegMap,
    spans: &'a [Span],
    resumes: &'a BTreeMap<u64, usize>,
}
#[allow(clippy::too_many_arguments)]
pub(in crate::native) fn compile(
    memory: &impl CpuMemory,
    start: u64,
    slot: usize,
    arena: &code_arena::Arena,
    groups: bool,
    align: bool,
    indexed: bool,
    shared: bool,
) -> Result<Option<Region>, CpuFault> {
    build(
        memory, start, slot, arena, groups, align, indexed, shared, None,
    )
}
#[allow(clippy::too_many_arguments)]
fn build(
    memory: &impl CpuMemory,
    start: u64,
    slot: usize,
    arena: &code_arena::Arena,
    groups: bool,
    align: bool,
    indexed: bool,
    shared: bool,
    fast: Option<Fast<'_>>,
) -> Result<Option<Region>, CpuFault> {
    let shared_primary =
        shared && !memory.cpu_native_available() && memory.cpu_native_shared_available();
    let mut instructions = Vec::new();
    let mut known = BTreeMap::new();
    let mut queue = VecDeque::from([start]);
    let mut leaders = BTreeSet::from([start]);
    while let Some(mut pc) = queue.pop_front() {
        if known.contains_key(&pc) {
            continue;
        }
        loop {
            if instructions.len() == MAX_INSNS || known.contains_key(&pc) {
                break;
            }
            // Speculative successors may be unmapped/unsupported: retain an
            // external exit, never turn an untaken path into a compilation fault.
            let Ok(word) = memory.fetch_u32(pc) else {
                break;
            };
            if !crate::features::permits(crate::features::profile().allowed, word) {
                break;
            }
            let mut emit = Emit::new();
            let (end, operation) = if let Some(decoded) = emit.instruction(word, pc, memory) {
                if matches!(decoded, Some(End::Syscall(_))) {
                    break;
                }
                (decoded, None)
            } else if let Ok(Some(op)) =
                crate::memory_ops::Operation::for_word(word, pc, crate::features::profile().allowed)
            {
                if op.exclusive.is_some()
                    || op.atomic.is_some()
                    || op.ordered
                    || op.maintenance.is_some()
                    || op.opcode.is_none()
                {
                    break;
                }
                (None, Some(Box::new(op)))
            } else {
                break;
            };
            emit.finish_instruction();
            known.insert(pc, instructions.len());
            instructions.push(Instruction {
                pc,
                word,
                emit,
                end,
                operation,
            });
            let next = pc.wrapping_add(4);
            match end {
                Some(End::Choice { fall, taken, .. }) => {
                    for target in [fall, taken] {
                        if leaders.contains(&target) || leaders.len() < MAX_BLOCKS {
                            leaders.insert(target);
                            queue.push_back(target);
                        }
                    }
                    break;
                }
                Some(End::Fixed(target)) => {
                    if leaders.contains(&target) || leaders.len() < MAX_BLOCKS {
                        leaders.insert(target);
                        // Direct forward successors are laid out immediately.
                        pc = target;
                        continue;
                    }
                    break;
                }
                Some(End::Register { .. }) => break,
                Some(End::Syscall(_)) => unreachable!(),
                None => pc = next,
            }
        }
    }
    if instructions.len() < 2 || !known.contains_key(&start) {
        return Ok(None);
    }
    // For a loop-root region, retain exactly the discovered SCC containing the
    // root. Exit-only tails must not destroy invariants of the natural loop.
    // Every discovered node is reachable from start, so reverse reachability
    // identifies this SCC without another forward traversal.
    let mut predecessors = vec![Vec::new(); instructions.len()];
    for (i, insn) in instructions.iter().enumerate() {
        for pc in successors(insn) {
            if let Some(&j) = known.get(&pc) {
                predecessors[j].push(i);
            }
        }
    }
    let root = known[&start];
    if !predecessors[root].is_empty() {
        let mut retained = BTreeSet::new();
        let mut pending = vec![root];
        while let Some(i) = pending.pop() {
            if retained.insert(instructions[i].pc) {
                pending.extend_from_slice(&predecessors[i]);
            }
        }
        instructions.retain(|i| retained.contains(&i.pc));
        known = instructions
            .iter()
            .enumerate()
            .map(|(i, n)| (n.pc, i))
            .collect();
        leaders.retain(|pc| retained.contains(pc));
    }
    // Reverse postorder puts diamond joins after both predecessors. A backward
    // layout edge is then a cycle cut, rather than an artificial charge at the
    // join of an ordinary if/else.
    let mut layout = Vec::new();
    order(
        start,
        &instructions,
        &known,
        &mut BTreeSet::new(),
        &mut layout,
    );
    let mut old: Vec<_> = instructions.into_iter().map(Some).collect();
    let mut instructions: Vec<_> = layout
        .into_iter()
        .rev()
        .map(|i| old[i].take().unwrap())
        .collect();
    known = instructions
        .iter()
        .enumerate()
        .map(|(i, n)| (n.pc, i))
        .collect();
    let mut loop_heads = BTreeSet::new();
    for (i, insn) in instructions.iter().enumerate() {
        for pc in successors(insn) {
            if known.get(&pc).is_some_and(|&j| j <= i) {
                loop_heads.insert(pc);
            }
        }
    }
    // Split at discovered targets, including a target inside an already read BB.
    let mut distance = vec![1u64; instructions.len()];
    let mut incoming = vec![(0u64, 0u64); instructions.len()];
    for (i, insn) in instructions.iter().enumerate() {
        let (sum, count) = incoming[i];
        if count != 0 {
            distance[i] = (sum + count / 2) / count;
        }
        let successors: Vec<u64> = match insn.end {
            Some(End::Fixed(pc)) => vec![pc],
            Some(End::Choice { fall, taken, .. }) => vec![fall, taken],
            Some(_) => vec![],
            None => vec![insn.pc.wrapping_add(4)],
        };
        for pc in successors {
            if let Some(&j) = known.get(&pc).filter(|&&j| j > i) {
                incoming[j].0 += distance[i] + 1;
                incoming[j].1 += 1;
            }
        }
    }
    // Admission belongs to an actual loop root, not an acyclic table lookup or
    // an untaken inner-loop successor. Observed backedges promote inner roots
    // separately; their internal iterations then bypass this boundary.
    let spans = if indexed && loop_heads.contains(&start) {
        analyse_spans(&instructions, &known)
    } else {
        Vec::new()
    };
    let mapping = fast.map_or_else(
        || {
            if !loop_heads.contains(&start) {
                return RegMap::default();
            }
            let mut used = 0;
            let mut frequency = [0usize; 8];
            for insn in &instructions {
                let mut regs = insn.emit.reads | written(insn);
                if let Some(op) = &insn.operation {
                    regs |= 1u64 << op.base_register();
                    if let crate::memory_ops::Address::Register { reg, .. }
                    | crate::memory_ops::Address::PostRegister(reg) = op.address
                    {
                        regs |= 1u64 << reg;
                    }
                    if !op.vector {
                        regs |= 1u64 << op.rt;
                        if let Some(r) = op.second {
                            regs |= 1u64 << r;
                        }
                    }
                }
                match insn.end {
                    Some(End::Register { reg, .. }) => regs |= 1u64 << reg,
                    Some(End::Choice { word, .. }) => {
                        if let Some(c) = trames_interpreter::control::CompareBranch::decode(word) {
                            regs |= 1u64 << c.register;
                            if !c.immediate() {
                                regs |= 1u64 << c.operand;
                            }
                        } else if word & 0xff000000 != 0x54000000 {
                            regs |= 1u64 << (word & 31);
                        }
                    }
                    _ => {}
                }
                used |= regs;
                let mut counted = regs;
                if let Some(op) = &insn.operation {
                    let base = op.base_register();
                    let data = !op.vector
                        && (op.rt as u32 == base || op.second.is_some_and(|r| r as u32 == base));
                    let index = matches!(op.address, crate::memory_ops::Address::Register{reg,..}
                        | crate::memory_ops::Address::PostRegister(reg) if reg as u32 == base);
                    if !data
                        && !index
                        && spans
                            .iter()
                            .any(|span| span.base == base && span.sites.contains(&insn.pc))
                    {
                        // The span-fast body uses its separate host base, not
                        // this original guest register. Do not pay entry/exit
                        // residency only for a read already removed by spans.
                        counted &= !(1u64 << base);
                    }
                }
                for (i, reg) in COLD.iter().enumerate() {
                    frequency[i] += usize::from(counted & (1u64 << reg) != 0);
                }
            }
            RegMap::choose(frequency, used)
        },
        |f| f.mapping,
    );
    if !mapping.is_empty() {
        for insn in &mut instructions {
            if insn.operation.is_none() {
                let mut emit = Emit::mapped(mapping);
                emit.instruction(insn.word, insn.pc, memory)
                    .expect("same admitted region instruction");
                emit.finish_instruction();
                insn.emit = emit;
            }
        }
    }
    let plan = Box::new(SpanPlan {
        spans,
        cache: Rc::default(),
        entry: Cell::new(0),
        pc: start,
        #[cfg(test)]
        admitted: Cell::new(0),
        #[cfg(test)]
        bridges: Cell::new(0),
    });
    let active = fast.map_or(&[][..], |f| f.spans);
    let mut words = vec![0xd50324df];
    if fast.is_none() && !plan.spans.is_empty() {
        constant(&mut words, 16, (&*plan as *const SpanPlan) as usize as u64);
        put(&mut words, 16, 25, offset!(span_plan));
        span_cache_probe(&mut words, &plan);
        get(&mut words, 16, offset!(span_bridge));
        words.push(0xd63f0200);
        get(&mut words, 16, offset!(span_entry));
        let miss = words.len();
        words.push(0xb4000010);
        words.push(0xd61f0200);
        let ordinary = words.len();
        jump(&mut words, miss, ordinary);
    }

    mapping.enter(&mut words);
    let (fp_before, fp_after) = fp_states(&instructions, &known);
    let mut fp_guards = Vec::new();
    bias(&mut words, active, false);
    let mut labels = BTreeMap::new();
    let mut bodies = BTreeMap::new();
    let mut budgets = Vec::new();
    let mut edges = Vec::new();
    let mut sites = Vec::new();
    let mut cold_groups = Vec::new();
    let mut operations = Vec::new();
    let mut group_count = 0;
    let mut i = 0;
    while i < instructions.len() {
        let insn = &instructions[i];
        if align && loop_heads.contains(&insn.pc) {
            while words.len() % 8 != 0 {
                words.push(0xd503201f);
            }
        }
        labels.insert(insn.pc, words.len());
        if groups && !shared_primary {
            if let Some((consumed, count, body)) = coalesce(
                &instructions[i..],
                &leaders,
                &distance[i..],
                &mut words,
                &mut cold_groups,
                shared && memory.cpu_native_shared_available(),
                FpEntry {
                    mapping,
                    guards: &mut fp_guards,
                    active: fp_before[i],
                    aligned: align && loop_heads.contains(&insn.pc),
                },
            ) {
                bodies.insert(insn.pc, body);
                for n in 0..consumed {
                    if n != 0 {
                        labels.insert(instructions[i + n].pc, usize::MAX);
                    }
                }
                i += consumed;
                group_count += count;
                let pc = instructions[i - 1].pc.wrapping_add(4);
                if i < instructions.len() && instructions[i].pc == pc {
                    continue;
                }
                let at = words.len();
                words.push(0x14000000);
                edges.push(Edge {
                    at,
                    source: i - 1,
                    pc,
                    charge: distance[i - 1],
                });
                continue;
            }
        }
        bodies.insert(
            insn.pc,
            activate_fp(
                &mut words,
                &mut fp_guards,
                insn.floating() && !fp_before[i],
                align && loop_heads.contains(&insn.pc),
            ),
        );
        let mut body = Emit::mapped(mapping);
        body.shared_primary = shared_primary;
        if let Some(op) = &insn.operation {
            if fast.is_some() && active.iter().any(|s| s.sites.contains(&insn.pc)) {
                indexed_memory(&mut body, op, insn.word, distance[i] - 1, active, mapping);
            } else {
                body.memory(
                    op,
                    distance[i] - 1,
                    0,
                    true,
                    shared && memory.cpu_native_shared_available(),
                );
            }
        } else {
            body.words.extend_from_slice(&insn.emit.words);
        }
        let base = words.len();
        words.append(&mut body.words);
        for mut site in body.sites {
            site.relocate(base);
            sites.push(site);
        }
        let next_pc = instructions.get(i + 1).map(|i| i.pc);
        match insn.end {
            Some(End::Choice { word, fall, taken }) => {
                let mut tail = Emit::mapped(mapping);
                let test = choice(&mut tail, word);
                words.append(&mut tail.words);
                let at = words.len();
                words.push(test);
                // CMPBR has only a signed 9-bit displacement. Its near island
                // keeps every far CFG/cold target in range without expansion in
                // guest memory.
                let at = if trames_interpreter::control::CompareBranch::decode(word).is_some() {
                    words.push(0x14000002);
                    let target = words.len();
                    jump(&mut words, at, target);
                    words.push(0x14000000);
                    target
                } else {
                    at
                };
                edges.push(Edge {
                    at,
                    source: i,
                    pc: taken,
                    charge: distance[i],
                });
                if next_pc != Some(fall) {
                    let at = words.len();
                    words.push(0x14000000);
                    edges.push(Edge {
                        at,
                        source: i,
                        pc: fall,
                        charge: distance[i],
                    });
                }
            }
            Some(End::Register {
                reg,
                link: ret,
                masked,
            }) => {
                let src = mapping.guest(&mut words, reg, 16);
                if masked {
                    words.push(0xd340bc00 | (src << 5) | 16);
                } else if src != 16 {
                    words.push(0xaa0003f0 | (src << 16));
                }
                if let Some(ret) = ret {
                    constant(&mut words, 28, ret);
                }
                put(&mut words, 16, 25, offset!(pc));
                bias(&mut words, active, true);
                mapping.leave(&mut words);
                get(&mut words, 16, offset!(pc));
                charge(&mut words, distance[i], None, false, &mut budgets);
                indirect(&mut words, slot);
            }
            Some(End::Syscall(_)) => unreachable!(),
            end => {
                let pc = if let Some(End::Fixed(pc)) = end {
                    pc
                } else {
                    insn.pc.wrapping_add(4)
                };
                if next_pc != Some(pc) {
                    let at = words.len();
                    words.push(0x14000000);
                    edges.push(Edge {
                        at,
                        source: i,
                        pc,
                        charge: distance[i],
                    });
                }
            }
        }
        i += 1;
    }
    let mut exits = Vec::new();
    for edge in &edges {
        if !labels.get(&edge.pc).is_some_and(|&p| p != usize::MAX)
            && !exits.contains(&edge.pc)
            && exits.len() < LINK_ARMS
        {
            exits.push(edge.pc);
        }
    }
    for edge in edges {
        let internal = known.get(&edge.pc).and_then(|&j| {
            labels
                .get(&edge.pc)
                .filter(|&&p| p != usize::MAX)
                .map(|&p| {
                    (
                        j,
                        if fp_after[edge.source] {
                            bodies.get(&edge.pc).copied().unwrap_or(p)
                        } else {
                            p
                        },
                    )
                })
        });
        if let Some((j, label)) = internal.filter(|(j, _)| *j > edge.source) {
            let _ = j;
            if !reaches(words[edge.at], edge.at, label) {
                return Ok(None);
            }
            patch(&mut words, edge.at, label);
        } else {
            let cold = words.len();
            if !reaches(words[edge.at], edge.at, cold) {
                return Ok(None);
            }
            patch(&mut words, edge.at, cold);
            if internal.is_none() {
                bias(&mut words, active, true);
                mapping.leave(&mut words);
            }
            let amount = internal.map_or(edge.charge, |(j, _)| {
                edge.charge.saturating_sub(distance[j]) + 1
            });
            charge(
                &mut words,
                amount,
                Some(edge.pc),
                internal.is_some(),
                &mut budgets,
            );
            if let Some((_, label)) = internal {
                branch(&mut words, label);
            } else if let Some(arm) = exits.iter().position(|&pc| pc == edge.pc) {
                link(&mut words, slot, arm, edge.pc, slot as u64);
            } else {
                constant(&mut words, 16, edge.pc);
                indirect(&mut words, slot);
            }
        }
    }
    // Group fallback streams are never on a hot fall-through path.
    for group in cold_groups {
        let base = words.len();
        patch(&mut words, group.miss, base);
        words.extend_from_slice(&group.words);
        for (mut site, fast) in group.sites.into_iter().zip(group.fast_faults) {
            site.relocate(base);
            site.faults.push(fast);
            sites.push(site);
        }
        branch(&mut words, group.resume);
    }
    for at in fp_guards {
        let cold = words.len();
        jump(&mut words, at, cold);
        get(&mut words, 16, offset!(ensure_fp));
        words.push(0xd63f0200);
        branch(&mut words, at + 1);
    }
    for (at, pc, biased) in budgets {
        let cold = words.len();
        jump(&mut words, at, cold);
        if biased {
            bias(&mut words, active, true);
            mapping.leave(&mut words);
        }
        words.push(0xcb1803f1);
        put(&mut words, 17, 25, offset!(overrun));
        words.push(0xaa1f03f8);
        leave(&mut words, pc, NO_SLOT, false);
    }
    let mut fixups = Vec::new();
    let mut resumes = BTreeMap::new();
    for mut site in sites {
        fixups.extend_from_slice(&site.primary_fixups);
        let cold = words.len();
        for at in site.misses.drain(..) {
            patch(&mut words, at, cold);
        }
        let retry = site
            .private_retry(&mut words, site.resume, &mut fixups)
            .unwrap_or_else(|| {
                shared_access(
                    &mut words,
                    site.shared.as_ref(),
                    unsafe { &*site.op },
                    site.resume,
                    &mut fixups,
                )
            });
        for at in site.faults {
            fixups.push((at * 4, retry * 4));
        }
        let pc = unsafe { &*site.op }.pc();
        resumes.insert(pc, site.resume);
        if let Some(fast) = fast {
            bias(&mut words, active, true);
            mapping.leave(&mut words);
            for (field, value) in [
                (offset!(operation), site.op as usize as u64),
                (offset!(before), site.before),
            ] {
                constant(&mut words, 16, value);
                put(&mut words, 16, 25, field);
            }
            get(&mut words, 16, offset!(span_access_bridge));
            words.push(0xd63f0200);
            get(&mut words, 16, offset!(resume));
            let stop = words.len();
            words.push(0xb4000010);
            if !mapping.is_empty() {
                mapping.enter(&mut words);
                get(&mut words, 16, offset!(resume));
            }
            let plain = words.len();
            words.push(0x37080010);
            bias(&mut words, active, false);
            branch(&mut words, site.resume);
            let target = words.len();
            jump(&mut words, plain, target);
            constant(
                &mut words,
                16,
                *fast.resumes.get(&pc).expect("ordinary memory continuation") as u64,
            );
            words.push(0xd61f0200);
            let target = words.len();
            jump(&mut words, stop, target);
            get(&mut words, 16, offset!(leave));
            words.push(0xd61f0200);
            continue;
        }
        mapping.leave(&mut words);
        for (field, value) in [
            (offset!(operation), site.op as usize as u64),
            (offset!(before), site.before),
        ] {
            constant(&mut words, 16, value);
            put(&mut words, 16, 25, field);
        }
        get(&mut words, 16, offset!(region_bridge));
        words.push(0xd63f0200);
        get(&mut words, 16, offset!(resume));
        let stopped = words.len();
        words.push(0xb4000010);
        mapping.enter(&mut words);
        branch(&mut words, site.resume);
        let stop = words.len();
        jump(&mut words, stopped, stop);
        get(&mut words, 16, offset!(leave));
        words.push(0xd61f0200);
    }
    for insn in &mut instructions {
        if let Some(op) = insn.operation.take() {
            operations.push(op);
        }
    }
    let code = unsafe { arena.publish(&words, &fixups) }
        .map_err(|e| CpuFault::Host(format!("JIT region publication: {e}")))?;
    let resumes: BTreeMap<_, _> = resumes
        .into_iter()
        .map(|(pc, offset)| (pc, code.pointer as usize + offset * 4))
        .collect();
    let fast_code = if fast.is_none() && !plan.spans.is_empty() {
        build(
            memory,
            start,
            slot,
            arena,
            groups,
            align,
            false,
            shared,
            Some(Fast {
                mapping,
                spans: &plan.spans,
                resumes: &resumes,
            }),
        )?
        .map(Box::new)
    } else {
        None
    };
    if let Some(code) = &fast_code {
        plan.entry.set(code.entry());
    }
    Ok(Some(Region {
        code,
        plan,
        fast: fast_code,
        _operations: operations,
        blocks: leaders.len(),
        instructions: instructions.len(),
        groups: group_count,
        exits,
        #[cfg(test)]
        mapping,
    }))
}
fn charge(
    words: &mut Vec<u32>,
    amount: u64,
    pc: Option<u64>,
    biased: bool,
    budgets: &mut Vec<(usize, Option<u64>, bool)>,
) {
    words.push(0xd1000318 | ((amount as u32) << 10));
    budgets.push((words.len(), pc, biased));
    words.push(0xb7f80018);
}

// Keep x30 as a native anchor across adjacent constant-offset accesses. Scalar
// instructions using that scratch end a group; no register liveness guess enters
// generated code. A failed group probe executes the ordinary per-op cold copy.
fn coalesce(
    insns: &[Instruction],
    leaders: &BTreeSet<u64>,
    distance: &[u64],
    words: &mut Vec<u32>,
    cold_groups: &mut Vec<ColdGroup>,
    shared: bool,
    fp: FpEntry<'_>,
) -> Option<(usize, usize, usize)> {
    use crate::memory_ops::Address;
    let mapping = fp.mapping;
    let first = insns[0].operation.as_ref()?;
    let base = first.base_register();
    let usable = |op: &crate::memory_ops::Operation| {
        matches!(op.address, Address::Offset(_))
            && op.base_register() == base
            && op.structure.is_none()
            && op.opcode.is_some()
            && (!op.load
                || op.vector
                || (op.rt as u32 != base && op.second.is_none_or(|r| r as u32 != base)))
    };
    if !usable(first) {
        return None;
    }
    let mut n = 0;
    let mut low = i64::MAX;
    let mut high = i64::MIN;
    let mut write = false;
    let mut accesses = 0;
    for (i, insn) in insns.iter().take(48).enumerate() {
        if i != 0 && (leaders.contains(&insn.pc) || insn.pc != insns[i - 1].pc + 4) {
            break;
        }
        let Some(op) = insn.operation.as_ref() else {
            if insn.end.is_some()
                || insn.emit.writes & (1u64 << base) != 0
                || insn.emit.clobbers & (1 << 30) != 0
            {
                break;
            }
            continue;
        };
        if !usable(op) || accesses == 16 {
            break;
        }
        let Address::Offset(off) = op.address else {
            unreachable!()
        };
        let off = off as i64;
        let Some(end) = off.checked_add(op.size as i64) else {
            break;
        };
        let min = low.min(off) & !15;
        let max = high.max(end);
        if max - min > 256 {
            break;
        }
        low = min;
        high = max;
        write |= !op.load;
        n = i + 1;
        accesses += 1;
    }
    if accesses < 2 {
        return None;
    }
    let body = activate_fp(
        words,
        fp.guards,
        !fp.active && insns[..n].iter().any(Instruction::floating),
        fp.aligned,
    );
    let span = (high - low) as u32;
    let base_reg = mapping.guest(words, base, 16);
    add_offset(words, 16, base_reg, low as u64, 17);
    words.extend([0xd340de10, 0xca502611, 0xd34c5231, 0x8b111351]);
    if write {
        words.push(0x91400a31);
    }
    words.extend([
        0xa9407a31,
        0xcb110211,
        0x9240fa31,
        0x91000231 | ((span - 1) << 10),
        0xd34cfe31,
    ]);
    let miss = words.len();
    words.push(0xb5000011);
    words.push(0x8b1003de); // x30 = host anchor
    let mut fast_faults = Vec::new();
    for insn in &insns[..n] {
        let Some(op) = insn.operation.as_ref() else {
            words.extend_from_slice(&insn.emit.words);
            fast_faults.push(None);
            continue;
        };
        let Address::Offset(off) = op.address else {
            unreachable!()
        };
        let delta = (off as i64 - low) as u32;
        let first = if op.vector {
            op.rt as u32
        } else {
            if op.load {
                mapping.hot(op.rt as u32).unwrap_or(16)
            } else {
                mapping.guest(words, op.rt as u32, 16)
            }
        };
        let word = if let Some(second) = op.second {
            let second = if op.vector {
                second as u32
            } else {
                if op.load {
                    mapping.hot(second as u32).unwrap_or(17)
                } else {
                    mapping.guest(words, second as u32, 17)
                }
            };
            (op.opcode.unwrap() & !0x3fffff)
                | ((delta / (op.size as u32 / 2)) << 15)
                | (second << 10)
                | (30 << 5)
                | first
        } else {
            let opcode = op.opcode.unwrap() & !0x3fffff;
            if delta.is_multiple_of(op.size as u32) {
                opcode | ((delta / op.size as u32) << 10) | (30 << 5) | first
            } else {
                // LDUR/STUR admit byte offsets that are not a multiple of the
                // access width. Keep that exact byte address in the imm9 form;
                // rounding it into an unsigned scaled immediate corrupts data.
                (opcode & !0x01000000) | (delta << 12) | (30 << 5) | first
            }
        };
        fast_faults.push(Some(words.len()));
        words.push(word);
        if op.load && !op.vector {
            mapping.output(words, op.rt as u32, first);
            if let Some(second) = op.second {
                mapping.output(
                    words,
                    second as u32,
                    mapping.hot(second as u32).unwrap_or(17),
                );
            }
        }
    }
    let resume = words.len();
    let mut cold = Vec::new();
    let mut cold_sites = Vec::new();
    let mut faults = Vec::new();
    for (i, insn) in insns[..n].iter().enumerate() {
        let Some(op) = insn.operation.as_ref() else {
            cold.extend_from_slice(&insn.emit.words);
            continue;
        };
        let mut e = Emit::mapped(mapping);
        e.memory(op, distance[i] - 1, 0, true, shared);
        let offset = cold.len();
        cold.append(&mut e.words);
        let mut site = e.sites.pop().unwrap();
        site.relocate(offset);
        cold_sites.push(site);
        faults.push(fast_faults[i].unwrap());
    }
    cold_groups.push(ColdGroup {
        miss,
        words: cold,
        sites: cold_sites,
        fast_faults: faults,
        resume,
    });
    Some((n, 1, body))
}

#[cfg(test)]
#[path = "region_tests.rs"]
mod tests;
