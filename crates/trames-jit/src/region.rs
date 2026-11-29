// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded, worker-private native CFGs. Exact/debug execution never enters here.
use super::*;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const MAX_BLOCKS: usize = 16;
const MAX_INSNS: usize = 192;

#[derive(Clone)]
struct Span {
    base: u32,
    len: usize,
    read: bool,
    write: bool,
}
fn bias(words: &mut Vec<u32>, spans: &[Span], undo: bool) {
    for (i, span) in spans.iter().enumerate() {
        let base = hot(span.base).unwrap();
        get(words, 16, offset!(biases) + i as u32 * 8);
        words.push((if undo { 0xcb000000 } else { 0x8b000000 }) | (16 << 16) | (base << 5) | base);
    }
}
fn indexed_memory(e: &mut Emit, op: &crate::memory_ops::Operation, word: u32, before: u64) {
    let crate::memory_ops::Address::Register { reg, .. } = op.address else {
        unreachable!()
    };
    let index = guest(&mut e.words, reg as u32, 16);
    let rt = if op.vector {
        op.rt as u32
    } else if op.load {
        hot(op.rt as u32).unwrap_or(17)
    } else {
        guest(&mut e.words, op.rt as u32, 17)
    };
    let native = (word & !0x1f03ff) | (index << 16) | (hot(op.base_register()).unwrap() << 5) | rt;
    let at = e.words.len();
    e.words.push(native);
    if op.load && !op.vector {
        output(&mut e.words, op.rt as u32, rt);
    }
    e.sites.push(Site {
        misses: vec![],
        faults: vec![at],
        resume: e.words.len(),
        op,
        before,
        before_memory: 0,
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
fn analyse_spans(insns: &[Instruction], leaders: &BTreeSet<u64>) -> Vec<Span> {
    use crate::memory_ops::Address;
    let mut bounds = [None; 33];
    bounds[31] = Some(0u64);
    let mut candidates: BTreeMap<u32, Span> = BTreeMap::new();
    let mut rejected = 0u64;
    for insn in insns {
        if leaders.contains(&insn.pc) {
            bounds = [None; 33];
            bounds[31] = Some(0);
        }
        if let Some(op) = &insn.operation {
            let base = op.base_register();
            match op.address {
                Address::Register { reg, .. } | Address::PostRegister(reg) => {
                    rejected |= 1u64 << reg
                }
                _ => {}
            }
            let bound = if let Address::Register { reg, option, shift } = op.address {
                bounds[reg]
                    .filter(|&x| !matches!(option, 6 | 7) || x < i32::MAX as u64)
                    .and_then(|x| x.checked_shl(shift))
                    .and_then(|x| x.checked_add(op.size as u64))
            } else {
                None
            };
            if let Some(len) = bound.filter(|&n| n <= 1024 * 1024 && n != 0 && hot(base).is_some())
            {
                let span = candidates.entry(base).or_insert(Span {
                    base,
                    len: 0,
                    read: false,
                    write: false,
                });
                span.len = span.len.max(len as usize);
                span.read |= op.load;
                span.write |= !op.load;
            } else {
                rejected |= 1u64 << base;
            }
            if matches!(
                op.address,
                Address::Pre(_)
                    | Address::Post(_)
                    | Address::PostRegister(_)
                    | Address::Pointer { mode: 1 | 3, .. }
            ) {
                bounds[base as usize] = None;
            }
            if !op.vector {
                if op.load {
                    bounds[op.rt] = None;
                    if let Some(r) = op.second {
                        bounds[r] = None;
                    }
                }
                // A biased base may never escape as stored guest data.
                rejected |= 1u64 << op.rt;
                if let Some(r) = op.second {
                    rejected |= 1u64 << r;
                }
            }
        }
        rejected |= insn.emit.reads | insn.emit.writes;
        match insn.end {
            Some(End::Register { reg, .. }) => rejected |= 1u64 << reg,
            Some(End::Choice { word, .. }) => {
                if let Some(c) = trames_interpreter::control::CompareBranch::decode(word) {
                    rejected |= 1u64 << c.register;
                    if !c.immediate() {
                        rejected |= 1u64 << c.operand;
                    }
                } else if word & 0xff000000 != 0x54000000 {
                    rejected |= 1u64 << (word & 31);
                }
            }
            _ => {}
        }
        let word = insn.word;
        let rd = (word & 31) as usize;
        let mut next = None;
        // UBFM/UBFX/UXTB/UXTH definitions dominate the following indexed use
        // within this BB. Cross-BB guesses and unbounded dynamic masks decline.
        if word & 0x7f800000 == 0x53000000 {
            let r = (word >> 16) & 63;
            let s = (word >> 10) & 63;
            if s >= r && s - r < 20 {
                next = Some((1u64 << (s - r + 1)) - 1);
            }
        } else if word & 0x7f800000 == 0x12000000 {
            next = immediate_mask(word);
        } else if word & 0x7f200000 == 0x0a000000 && word & 0x00c0fc00 == 0 {
            next = bounds[((word >> 5) & 31) as usize]
                .into_iter()
                .chain(bounds[((word >> 16) & 31) as usize])
                .min();
        }
        for (r, bound) in bounds.iter_mut().enumerate().take(31) {
            if insn.emit.writes & (1u64 << r) != 0 {
                *bound = None;
            }
        }
        if rd != 31 && insn.emit.writes & (1u64 << rd) != 0 {
            bounds[rd] = next;
        }
    }
    candidates
        .into_values()
        .filter(|s| rejected & (1u64 << s.base) == 0)
        .take(4)
        .collect()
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
    spans: Vec<Span>,
    fast: Option<Box<Region>>,
}
impl Region {
    pub(in crate::native) fn entry(&self) -> usize {
        self.code.pointer as usize
    }
    pub(in crate::native) fn host_words(&self) -> u64 {
        self.code.words as u64 + self.fast.as_ref().map_or(0, |r| r.host_words())
    }
    pub(in crate::native) fn spans(&self) -> usize {
        self.spans.len()
    }
    pub(in crate::native) fn borrow(
        &self,
        cpu: &Cpu,
        memory: &mut impl CpuMemory,
    ) -> Option<(usize, [u64; 4])> {
        let entry = self.fast.as_ref()?.entry();
        let mut biases = [0; 4];
        for (i, span) in self.spans.iter().enumerate() {
            let base = if span.base == 32 {
                cpu.sp
            } else {
                cpu.x(span.base as usize)
            };
            let clean = base & 0x00ff_ffff_ffff_ffff;
            let pointer = unsafe {
                if span.read && span.write {
                    memory.cpu_native_read_write_span(clean, span.len)
                } else {
                    memory.cpu_native_span(clean, span.len, span.write)
                }
            }?;
            biases[i] = (pointer as u64).wrapping_sub(base);
        }
        Some((entry, biases))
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

pub(in crate::native) fn compile(
    memory: &impl CpuMemory,
    start: u64,
    slot: usize,
    arena: &code_arena::Arena,
    groups: bool,
    align: bool,
    indexed: bool,
) -> Result<Option<Region>, CpuFault> {
    build(memory, start, slot, arena, groups, align, indexed, None)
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
    fast: Option<(&[Span], &BTreeMap<u64, usize>)>,
) -> Result<Option<Region>, CpuFault> {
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
            } else if let Ok(Some(op)) = crate::memory_ops::Operation::compile(memory, pc) {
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
    let spans = if indexed {
        analyse_spans(&instructions, &leaders)
    } else {
        Vec::new()
    };
    let active = fast.map_or(&[][..], |(spans, _)| spans);
    let groups = groups && spans.is_empty() && fast.is_none();
    let mut words = vec![0xd50324df];
    let (fp_before, fp_after) = fp_states(&instructions, &known);
    let mut fp_guards = Vec::new();
    bias(&mut words, active, false);
    let mut labels = BTreeMap::new();
    let mut bodies = BTreeMap::new();
    let mut budgets = Vec::new();
    let mut edges = Vec::new();
    let mut sites = Vec::new();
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
        if groups {
            if let Some((consumed, count, body)) = coalesce(
                &instructions[i..],
                &leaders,
                &distance[i..],
                &mut words,
                &mut sites,
                FpEntry {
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
        let mut body = Emit::new();
        if let Some(op) = &insn.operation {
            if fast.is_some() && active.iter().any(|s| s.base == op.base_register()) {
                indexed_memory(&mut body, op, insn.word, distance[i] - 1);
            } else {
                body.memory(op, distance[i] - 1, 0, true);
            }
        } else {
            body.words.extend_from_slice(&insn.emit.words);
        }
        let base = words.len();
        words.append(&mut body.words);
        for mut site in body.sites {
            for at in site.misses.iter_mut().chain(&mut site.faults) {
                *at += base;
            }
            site.resume += base;
            sites.push(site);
        }
        let next_pc = instructions.get(i + 1).map(|i| i.pc);
        match insn.end {
            Some(End::Choice { word, fall, taken }) => {
                let mut tail = Emit::new();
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
                let src = guest(&mut words, reg, 16);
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
            && exits.len() < 2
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
        }
        words.push(0xcb1803f1);
        put(&mut words, 17, 25, offset!(overrun));
        words.push(0xaa1f03f8);
        leave(&mut words, pc, NO_SLOT, false);
    }
    let mut fixups = Vec::new();
    for site in sites {
        let cold = words.len();
        for at in site.misses {
            patch(&mut words, at, cold);
        }
        for at in site.faults {
            fixups.push((at * 4, cold * 4));
        }
        if let Some((_, normal)) = fast {
            bias(&mut words, active, true);
            let pc = unsafe { &*site.op }.pc();
            constant(
                &mut words,
                16,
                *normal.get(&pc).expect("ordinary region instruction") as u64,
            );
            words.push(0xd61f0200);
            continue;
        }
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
    let labels: BTreeMap<_, _> = labels
        .into_iter()
        .filter(|(_, offset)| *offset != usize::MAX)
        .map(|(pc, offset)| (pc, code.pointer as usize + offset * 4))
        .collect();
    let fast_code = if fast.is_none() && !spans.is_empty() {
        build(
            memory,
            start,
            slot,
            arena,
            false,
            align,
            false,
            Some((&spans, &labels)),
        )?
        .map(Box::new)
    } else {
        None
    };
    Ok(Some(Region {
        code,
        spans,
        fast: fast_code,
        _operations: operations,
        blocks: leaders.len(),
        instructions: instructions.len(),
        groups: group_count,
        exits,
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
    sites: &mut Vec<Site>,
    fp: FpEntry<'_>,
) -> Option<(usize, usize, usize)> {
    use crate::memory_ops::Address;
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
    let base_reg = guest(words, base, 16);
    add_offset(words, 16, base_reg, low as u64, 17);
    words.extend([0xd340de10, 0xca402611, 0xd34c5231, 0x8b111351]);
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
                hot(op.rt as u32).unwrap_or(16)
            } else {
                guest(words, op.rt as u32, 16)
            }
        };
        let word = if let Some(second) = op.second {
            let second = if op.vector {
                second as u32
            } else {
                if op.load {
                    hot(second as u32).unwrap_or(17)
                } else {
                    guest(words, second as u32, 17)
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
            output(words, op.rt as u32, first);
            if let Some(second) = op.second {
                output(words, second as u32, hot(second as u32).unwrap_or(17));
            }
        }
    }
    let skip = words.len();
    words.push(0x14000000);
    // Cold copy has exact per-instruction fault recovery and never replays a
    // preceding successful store, even when a later operation faults.
    for (i, insn) in insns[..n].iter().enumerate() {
        let Some(op) = insn.operation.as_ref() else {
            words.extend_from_slice(&insn.emit.words);
            continue;
        };
        let mut e = Emit::new();
        e.memory(op, distance[i] - 1, 0, true);
        let offset = words.len();
        if i == 0 {
            patch(words, miss, offset);
        }
        words.append(&mut e.words);
        let mut site = e.sites.pop().unwrap();
        for at in site.misses.iter_mut().chain(&mut site.faults) {
            *at += offset;
        }
        site.resume += offset;
        site.faults.push(fast_faults[i].unwrap());
        sites.push(site);
    }
    let join = words.len();
    patch(words, skip, join);
    Some((n, 1, body))
}

#[cfg(test)]
#[path = "region_tests.rs"]
mod tests;
