// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold affine loop traces. All operand loans and register traffic are outside
//! the native loop; unsupported control/dataflow uses the ordinary block JIT.
use super::{
    branch, constant, load, scalar, sp_register, store, Assembler, Code, Frame, SHARED_PRIMARY,
};
use crate::memory_ops::{Address, Operation};
use trames_engine::CpuFault;
use trames_interpreter::Cpu;
use trames_memory::{CpuMemory, PAGE_SIZE};

const MAX_SPAN: u64 = 1024 * 1024;
const BASES: usize = 4;
struct Base {
    guest: u32,
    stride: i64,
    low: i64,
    high: i64,
    write: bool,
    read: bool,
}
enum Step {
    Scalar(u64, u32),
    Memory(u32, Box<Operation>, usize),
    Advance(u32, usize),
    Jump,
    Forward(u32),
    Early(u32, usize),
}
struct Fault {
    operation: Box<Operation>,
    before: u64,
    offsets: [i64; BASES],
}
struct EarlyExit {
    target: u64,
    before: u64,
    offsets: [i64; BASES],
    accesses: u64,
}
#[repr(C)]
struct Context {
    frame: Frame,
    pointers: [usize; BASES],
    remaining: u64,
}
const POINTERS: u32 = std::mem::offset_of!(Context, pointers) as u32;
const REMAINING: u32 = std::mem::offset_of!(Context, remaining) as u32;
pub(super) struct Loop {
    start: u64,
    next: u64,
    count: u64,
    accesses: u64,
    bases: Vec<Base>,
    bounded: Code,
    complete: Option<(u32, Code)>,
    control_only: bool,
    faults: Vec<Fault>,
    early: Vec<EarlyExit>,
}
#[derive(Debug)]
pub(super) struct Run {
    pub instructions: u64,
    pub accesses: u64,
    pub iterations: u64,
    pub hardware: u64,
    pub staged: u64,
}
fn base_index(bases: &mut Vec<Base>, guest: u32) -> Option<usize> {
    if let Some(index) = bases.iter().position(|b| b.guest == guest) {
        return Some(index);
    }
    if bases.len() == BASES {
        return None;
    }
    bases.push(Base {
        guest,
        stride: 0,
        low: i64::MAX,
        high: i64::MIN,
        write: false,
        read: false,
    });
    Some(bases.len() - 1)
}
fn branch_register(word: u32) -> Option<u32> {
    (word & 0x7e000000 == 0x34000000 || word & 0x7e000000 == 0x36000000).then_some(word & 31)
}
fn conditional(word: u32) -> bool {
    word & 0xff000010 == 0x54000000 || branch_register(word).is_some()
}
fn offset(word: u32) -> i64 {
    let (bits, value) = if word & 0x7e000000 == 0x36000000 {
        (14, (word >> 5) & 0x3fff)
    } else {
        (19, (word >> 5) & 0x7ffff)
    };
    (((value as i64) << (64 - bits)) >> (64 - bits)) * 4
}
// Reject ordinary non-loop entries without allocating/publishing another copy
// of their memory fragments. Only a complete same-page backedge reaches decode.
fn has_backedge(memory: &impl CpuMemory, start: u64, limit: u64, windows: bool) -> bool {
    let end = (start & !(PAGE_SIZE - 1)) + PAGE_SIZE;
    let mut pc = start;
    for _ in 0..limit {
        if pc < start || pc >= end {
            return false;
        }
        let Ok(word) = memory.fetch_u32(pc) else {
            return false;
        };
        if conditional(word) {
            let target = pc.wrapping_add(offset(word) as u64);
            if target <= pc {
                return target == start;
            }
            if !windows {
                return false;
            }
            pc += 4;
            continue;
        }
        if word & 0xfc000000 == 0x14000000 {
            let delta = (((word & 0x3ffffff) as i64) << 38 >> 38) * 4;
            if delta <= 0 {
                return false;
            }
            pc = pc.wrapping_add(delta as u64);
        } else if word == 0xd503201f
            || scalar::decode(word).is_some()
            || matches!((word >> 25) & 15, 4 | 6 | 12 | 14)
        {
            pc += 4;
        } else {
            return false;
        }
    }
    false
}
impl Loop {
    pub fn host_words(&self) -> u64 {
        self.bounded.word_count()
            + self
                .complete
                .as_ref()
                .map_or(0, |(_, code)| code.word_count())
    }
    #[cfg(test)]
    pub fn compile(
        memory: &impl CpuMemory,
        start: u64,
        limit: u64,
        mode: u8,
    ) -> Result<Option<Box<Self>>, CpuFault> {
        Self::compile_with_windows(memory, start, limit, mode, true)
    }
    pub fn compile_with_windows(
        memory: &impl CpuMemory,
        start: u64,
        limit: u64,
        mode: u8,
        windows: bool,
    ) -> Result<Option<Box<Self>>, CpuFault> {
        // These providers cannot change code during this borrow. Other epochs
        // retain their existing per-block guards, not a weaker polling cadence.
        if mode & !SHARED_PRIMARY != 24 || limit < 3 || !has_backedge(memory, start, limit, windows)
        {
            return Ok(None);
        }
        let end = (start & !(PAGE_SIZE - 1)) + PAGE_SIZE;
        let mut steps = Vec::new();
        let mut bases = Vec::new();
        let mut pc = start;
        let mut terminal = None;
        let mut early = Vec::new();
        let mut accesses = 0;
        for _ in 0..limit {
            if pc < start || pc >= end {
                return Ok(None);
            }
            let Ok(word) = memory.fetch_u32(pc) else {
                return Ok(None);
            };
            if !crate::features::permits(crate::features::profile().allowed, word) {
                return Ok(None);
            }
            if conditional(word) {
                if word & 0xff000010 == 0x54000000 && word & 15 >= 14 {
                    return Ok(None);
                }
                let target = pc.wrapping_add(offset(word) as u64);
                if target == start {
                    terminal = Some((pc, word));
                    break;
                }
                if target <= pc {
                    return Ok(None);
                }
                let index = early.len();
                early.push(EarlyExit {
                    target,
                    before: steps.len() as u64,
                    offsets: [0; BASES],
                    accesses,
                });
                steps.push(Step::Early(word, index));
                pc += 4;
                continue;
            }
            if word & 0xfc000000 == 0x14000000 {
                let delta = (((word & 0x3ffffff) as i64) << 38 >> 38) * 4;
                if delta <= 0 {
                    return Ok(None);
                }
                steps.push(Step::Forward(word));
                pc = pc.wrapping_add(delta as u64);
                continue;
            }
            if word == 0xd503201f {
                steps.push(Step::Jump);
            } else if scalar::decode(word).is_some() {
                steps.push(Step::Scalar(pc, word));
            } else if let Some(op) = Operation::compile(memory, pc)? {
                if op.opcode.is_none()
                    || op.vector
                    || op.ordered
                    || op.atomic.is_some()
                    || op.exclusive.is_some()
                    || op.maintenance.is_some()
                {
                    return Ok(None);
                }
                if !matches!(
                    op.address,
                    Address::Offset(_) | Address::Pre(_) | Address::Post(_)
                ) {
                    return Ok(None);
                }
                let Some(index) = base_index(&mut bases, sp_register(op.rn as u32)) else {
                    return Ok(None);
                };
                steps.push(Step::Memory(word, Box::new(op), index));
                accesses += 1;
            } else {
                return Ok(None);
            }
            pc += 4;
        }
        let Some((last, test)) = terminal else {
            return Ok(None);
        };
        if accesses == 0 || early.iter().any(|exit| exit.target <= last) {
            // Structured multiple early exits only, not an unproved internal
            // diamond with path-dependent pointer recurrence.
            return Ok(None);
        }
        let mut offsets = [0i64; BASES];
        let mut faults = Vec::new();
        // Assign affine updates only after all memory base registers are known.
        for (before, step) in steps.iter_mut().enumerate() {
            match step {
                Step::Scalar(_, word)
                    if *word & 0xff000000 == 0x91000000 || *word & 0xff000000 == 0xd1000000 =>
                {
                    let rd = sp_register(*word & 31);
                    if let Some(index) = bases.iter().position(|b| b.guest == rd) {
                        if sp_register((*word >> 5) & 31) != rd {
                            return Ok(None);
                        }
                        let delta = (((*word >> 10) & 4095) as i64)
                            << if *word & (1 << 22) != 0 { 12 } else { 0 };
                        let delta = if *word & (1 << 30) != 0 {
                            -delta
                        } else {
                            delta
                        };
                        offsets[index] = offsets[index]
                            .checked_add(delta)
                            .ok_or_else(|| CpuFault::Host("affine trace offset overflow".into()))?;
                        *step = Step::Advance(*word, index);
                    }
                }
                Step::Early(_, index) => early[*index].offsets = offsets,
                Step::Memory(_, op, index) => {
                    if bases.iter().any(|b| {
                        b.guest == op.rt as u32 || op.second.is_some_and(|r| b.guest == r as u32)
                    }) {
                        return Ok(None);
                    }
                    let displacement = match op.address {
                        Address::Offset(n) | Address::Pre(n) => n as i64,
                        Address::Post(_) => 0,
                        _ => unreachable!(),
                    };
                    let at = offsets[*index]
                        .checked_add(displacement)
                        .ok_or_else(|| CpuFault::Host("affine trace offset overflow".into()))?;
                    bases[*index].low = bases[*index].low.min(at);
                    bases[*index].high = bases[*index].high.max(at + op.size as i64);
                    bases[*index].write |= !op.load;
                    bases[*index].read |= op.load;
                    // Share the original lowering/checked retry, including its RX owner.
                    let fault_op = (**op).clone();
                    faults.push(Fault {
                        operation: Box::new(fault_op),
                        before: before as u64,
                        offsets,
                    });
                    if let Address::Pre(n) | Address::Post(n) = op.address {
                        offsets[*index] += n as i64;
                    }
                }
                _ => {}
            }
        }
        for (i, base) in bases.iter_mut().enumerate() {
            base.stride = offsets[i];
        }
        if !early.is_empty()
            && (bases.iter().all(|b| b.stride == 0)
                || bases.iter().any(|b| b.stride.unsigned_abs() > 64))
        {
            return Ok(None);
        }
        let Some((bounded, used)) = generate(&steps, &bases, test, None, &faults)? else {
            return Ok(None);
        };
        let counter = match steps.last().filter(|_| early.is_empty()) {
            Some(Step::Scalar(_, word))
                if test & 0xff00001f == 0x54000001
                    && word & 0xfffffc00 == 0xf1000400
                    && word & 31 == (word >> 5) & 31
                    && word & 31 != 31 =>
            {
                Some(word & 31)
            }
            _ => None,
        };
        let complete = if let Some(counter) = counter.filter(|r| used[*r as usize] == 1) {
            generate(&steps, &bases, test, Some(counter), &faults)?.map(|(code, _)| (counter, code))
        } else {
            None
        };
        let control_only = complete.as_ref().is_some_and(|(counter, _)| {
            let mut scan = Assembler::new();
            scan.monitor = true;
            let bases: Vec<u32> = (0..bases.len()).map(|i| 19 + i as u32).collect();
            emit_steps(&mut scan, &steps[..steps.len() - 1], &bases);
            scan.preloads & ((1u64 << counter) | (1u64 << 63)) == 0
        });
        Ok(Some(Box::new(Self {
            start,
            next: last + 4,
            count: steps.len() as u64 + 1,
            accesses,
            bases,
            bounded,
            complete,
            control_only,
            faults,
            early,
        })))
    }
    pub fn execute(
        &self,
        cpu: &mut Cpu,
        memory: &mut impl CpuMemory,
        budget: u64,
        shared: bool,
    ) -> Result<Option<Run>, (u64, u64, CpuFault)> {
        // Span providers can deliberately decline page-TLB caching while
        // admitting bounded spans; do not confuse those distinct capabilities.
        let private = self.execute_kind::<false>(cpu, memory, budget)?;
        if private.is_some() || !shared || !memory.cpu_native_shared_available() {
            return Ok(private);
        }
        // Original resource protocol, bounded by both instruction credit and
        // common page windows, not a per-operation RMW or a whole-function lock.
        self.execute_kind::<true>(cpu, memory, budget.min(self.count * 4096).min(16_384))
    }
    fn execute_kind<const SHARED: bool>(
        &self,
        cpu: &mut Cpu,
        memory: &mut impl CpuMemory,
        budget: u64,
    ) -> Result<Option<Run>, (u64, u64, CpuFault)> {
        let mut iterations = budget / self.count;
        if iterations == 0 {
            return Ok(None);
        }
        let counter = self.complete.as_ref().map(|(r, _)| cpu.x(*r as usize));
        if let Some(n) = counter.filter(|n| *n != 0) {
            iterations = iterations.min(n);
        }
        for base in &self.bases {
            let width = (base.high - base.low) as u64;
            if width > MAX_SPAN {
                return Ok(None);
            }
            if base.stride != 0 {
                iterations = iterations.min((MAX_SPAN - width) / base.stride.unsigned_abs() + 1);
            }
        }
        if SHARED || !self.early.is_empty() {
            let mut window = iterations;
            let mut fits = true;
            for base in &self.bases {
                let value = if base.guest == 32 {
                    cpu.sp()
                } else {
                    cpu.x(base.guest as usize)
                };
                let value = (value & 0x00ff_ffff_ffff_ffff) as i128;
                let low = value + base.low as i128;
                let high = value + base.high as i128;
                if low < 0
                    || high > 1i128 << 56
                    || high <= low
                    || low / PAGE_SIZE as i128 != (high - 1) / PAGE_SIZE as i128
                {
                    fits = false;
                    break;
                }
                let first = low / PAGE_SIZE as i128 * PAGE_SIZE as i128;
                // New early-exit scans retain their one-page proof. A complete
                // affine iteration may use the original four-page union, split
                // cheaply across its bases; the provider verifies contiguity
                // and actual aliases with the same bounded stack protocol.
                let pages = if SHARED && self.early.is_empty() {
                    4 / self.bases.len()
                } else {
                    1
                } as i128;
                let available = if base.stride > 0 {
                    Some((first + pages * PAGE_SIZE as i128 - high) / base.stride as i128 + 1)
                } else if base.stride < 0 {
                    Some(
                        (low - (first - (pages - 1) * PAGE_SIZE as i128)) / -(base.stride as i128)
                            + 1,
                    )
                } else {
                    None
                };
                if let Some(n) = available {
                    window = window.min(n as u64);
                }
            }
            if fits {
                iterations = window;
            } else if !self.early.is_empty() {
                return Ok(None);
            } else {
                // Preserve original multi-page-per-iteration coverage. The
                // provider still unions/rejects at most four physical pages.
                iterations = iterations.min(256);
            }
        }
        if iterations == 0 {
            return Ok(None);
        }
        let mut original = [0u64; BASES];
        let mut ranges = [trames_memory::NativeBatchRange {
            address: 0,
            length: 0,
            read: false,
            write: false,
        }; BASES];
        let mut pointer_offsets = [0usize; BASES];
        let mut context = Context {
            frame: Frame {
                remaining: 0,
                blocks: 0,
                pc: 0,
                syscall: 0,
                last_slot: 0,
                links: std::ptr::null(),
                epochs: [std::ptr::null(); 3],
                expected: [0; 3],
                link_pcs: std::ptr::null(),
                sp: cpu.sp(),
                nzcv: (cpu.nzcv() as u64) << 28,
            },
            pointers: [0; BASES],
            remaining: iterations,
        };
        for (i, base) in self.bases.iter().enumerate() {
            let value = if base.guest == 32 {
                cpu.sp()
            } else {
                cpu.x(base.guest as usize)
            };
            original[i] = value;
            let clean = (value & 0x00ff_ffff_ffff_ffff) as i128;
            let delta = (iterations - 1) as i128 * base.stride as i128;
            let low = clean + base.low as i128 + delta.min(0);
            let high = clean + base.high as i128 + delta.max(0);
            if low < 0 || high > 1i128 << 56 {
                return Ok(None);
            }
            for fault in &self.faults {
                if fault.operation.base_register() != base.guest {
                    continue;
                }
                let op = &fault.operation;
                let off = match op.address {
                    Address::Offset(n) | Address::Pre(n) => n as i64,
                    Address::Post(_) => 0,
                    _ => unreachable!(),
                };
                let at = clean + fault.offsets[i] as i128 + off as i128;
                // This proves all iterations remain within individual guest
                // pages. Unaligned valid code keeps the original lowering.
                if at % op.size as i128 != 0 || base.stride % op.size as i64 != 0 {
                    return Ok(None);
                }
            }
            // SAFETY: no byte reference exists; all returned loans compose and
            // end at native return/decline before any checked provider access.
            if SHARED {
                ranges[i] = trames_memory::NativeBatchRange {
                    address: low as u64,
                    length: (high - low) as usize,
                    read: base.read,
                    write: base.write,
                };
                pointer_offsets[i] = (low - clean) as usize;
                continue;
            }
            let Some(pointer) = (unsafe {
                if base.read && base.write {
                    memory.cpu_direct_read_write_span(low as u64, (high - low) as usize)
                } else {
                    memory.cpu_direct_span(low as u64, (high - low) as usize, base.write)
                }
            }) else {
                return Ok(None);
            };
            context.pointers[i] = pointer.wrapping_sub((low - clean) as usize);
        }
        // A pure control counter can run an exact-budget chunk with its
        // original SUBS/B.NE, with no second counter/branch inside the loop.
        // Its original value/flags are restored before any observer or retry.
        let chunk =
            self.control_only && counter.is_some_and(|n| n > iterations && n <= i64::MAX as u64);
        let complete = counter == Some(iterations) || chunk;
        let code = if complete {
            &self.complete.as_ref().unwrap().1
        } else {
            &self.bounded
        };
        // SAFETY: the wrapper keeps x18/SP/callee-saved state, and every memory
        // operand remains inside its admitted protected span. Exact fault sites
        // publish the guest register bank before returning through the same ABI.
        let mut invoke = |pointers: Option<&[usize]>| {
            if let Some(pointers) = pointers {
                for (i, &pointer) in pointers.iter().enumerate() {
                    context.pointers[i] = pointer.wrapping_sub(pointer_offsets[i]);
                }
            }
            // Declining a shared lease must not change the original counter.
            if chunk {
                cpu.set_x(self.complete.as_ref().unwrap().0 as usize, iterations);
            }
            unsafe {
                let entry: unsafe extern "C" fn(*mut u64, *mut Context) -> u64 =
                    std::mem::transmute(code.pointer);
                entry(cpu.native_register_pointers().0, &mut context)
            }
        };
        let status = if SHARED {
            let Some(status) = (unsafe {
                memory.cpu_native_shared_batch(&ranges[..self.bases.len()], |p| invoke(Some(p)))
            }) else {
                return Ok(None);
            };
            status
        } else {
            invoke(None)
        };
        cpu.set_sp(context.frame.sp);
        cpu.set_nzcv((context.frame.nzcv >> 28) as u32);
        let done = if complete {
            iterations - cpu.x(self.complete.as_ref().unwrap().0 as usize)
        } else {
            iterations - context.remaining
        };
        if chunk {
            let remaining = counter.unwrap() - done;
            cpu.set_x(self.complete.as_ref().unwrap().0 as usize, remaining);
            if status == 0 {
                let flags: u64;
                // SAFETY: execute the original final subtraction on the true
                // positive remaining counter, outside the guest loop. No FP,
                // memory, TLS or callee-saved architectural state is touched.
                unsafe {
                    std::arch::asm!("subs xzr,{value},#1","mrs {flags},nzcv",value=in(reg) remaining+1,flags=lateout(reg) flags,options(nomem,nostack));
                }
                cpu.set_nzcv((flags >> 28) as u32);
                context.frame.pc = 0; // the actual guest backedge remains taken
            }
        }
        let early = (status as usize > self.faults.len())
            .then(|| &self.early[status as usize - self.faults.len() - 1]);
        let fault = (status != 0 && early.is_none()).then(|| &self.faults[status as usize - 1]);
        for (i, base) in self.bases.iter().enumerate() {
            let value = original[i]
                .wrapping_add((done as i64).wrapping_mul(base.stride) as u64)
                .wrapping_add(
                    early.map_or_else(|| fault.map_or(0, |f| f.offsets[i]), |e| e.offsets[i])
                        as u64,
                );
            if base.guest == 32 {
                cpu.set_sp(value);
            } else {
                cpu.set_x(base.guest as usize, value);
            }
        }
        let mut instructions = done * self.count;
        let mut accesses = done * self.accesses;
        let mut hardware = accesses;
        let mut staged = 0;
        if let Some(exit) = early {
            cpu.pc = exit.target;
            return Ok(Some(Run {
                instructions: instructions + exit.before + 1,
                accesses: accesses + exit.accesses,
                iterations: done + 1,
                hardware: hardware + exit.accesses,
                staged: 0,
            }));
        }
        if let Some(fault) = fault {
            instructions += fault.before;
            cpu.pc = fault.operation.pc();
            let direct = fault
                .operation
                .execute(cpu, memory)
                .map_err(|e| (instructions, done + u64::from(fault.before != 0), e))?;
            staged += u64::from(!direct);
            instructions += 1;
            accesses += self
                .faults
                .iter()
                .take_while(|f| f.before <= fault.before)
                .count() as u64;
            hardware = accesses - 1;
        } else {
            cpu.pc = if context.frame.pc != 0 {
                self.next
            } else {
                self.start
            };
        }
        Ok(Some(Run {
            instructions,
            accesses,
            iterations: done,
            hardware,
            staged,
        }))
    }
}

fn generate(
    steps: &[Step],
    bases: &[Base],
    test: u32,
    counter: Option<u32>,
    faults: &[Fault],
) -> Result<Option<(Code, [u32; 33])>, CpuFault> {
    let mut scan = Assembler::new();
    let mut mask = 0;
    scan.monitor = true;
    let mut base_hosts: Vec<u32> = (0..bases.len()).map(|i| 19 + i as u32).collect();
    emit_steps(&mut scan, steps, &base_hosts);
    if let Some(reg) = branch_register(test) {
        scan.read(reg, 0);
    }
    for (r, version) in scan.versions.iter().enumerate() {
        if *version != 0 {
            mask |= 1u64 << r;
        }
    }
    mask |= scan.preloads & !(1u64 << 63);
    if mask.count_ones() > 13 || bases.iter().any(|b| mask & (1 << b.guest) != 0) {
        return Ok(None);
    }
    let versions = scan.versions;
    let mut code = Assembler::new();
    code.binding_base = 0;
    code.register_bank = 23;
    // Reuse the guest register number for an unbound low address base. This
    // preserves the original instruction register roles without adding moves.
    let low_bases = bases.iter().filter(|b| b.guest < 13).count();
    if mask.count_ones() as usize + low_bases <= 12 {
        for (index, base) in bases.iter().enumerate() {
            if base.guest < 13 {
                base_hosts[index] = base.guest;
                code.reserved |= 1 << base.guest;
            }
        }
    }
    // Fixed whole-loop bindings make every fault prefix publish the preceding
    // iterations too, including values not yet overwritten in this iteration.
    for r in 0..33 {
        if mask & (1 << r) != 0 {
            code.read(r, 0);
        }
    }
    code.flags_read();
    let fixed_hosts = code.hosts;
    let header = code.words.len();
    code.monitor = true;
    let mut fixups = Vec::new();
    let mut prefixes = Vec::new();
    let mut early_recovery = Vec::new();
    for step in steps {
        if matches!(step, Step::Memory(..)) {
            let mut prefix = code.clone();
            prefix.words.clear();
            for b in prefix.bindings.iter_mut().flatten() {
                b.dirty = versions[b.guest as usize] != 0;
            }
            prefix.flags_dirty = true;
            prefix.flush();
            prefixes.push(prefix.words);
            fixups.push(code.words.len());
        }
        emit_step(&mut code, step, &base_hosts);
        if let Step::Early(word, index) = step {
            let at = code.words.len() - 1;
            let mut prefix = code.clone();
            prefix.words.clear();
            for b in prefix.bindings.iter_mut().flatten() {
                b.dirty = versions[b.guest as usize] != 0;
            }
            prefix.flags_dirty = true;
            prefix.flush();
            early_recovery.push((at, *word, *index, prefix.words));
        }
    }
    let branch_reg = branch_register(test).map(|r| code.read(r, 0));
    if code.window_spill || code.hosts != fixed_hosts {
        return Ok(None);
    }
    let mut branch_word = if let Some(r) = branch_reg {
        (test & !0x00ffffe0 & !31) | r
    } else {
        test & !0x00ffffe0
    };
    // TBZ/TBNZ have a 14-bit offset; retain their b5/b40 bits.
    if test & 0x7e000000 == 0x36000000 {
        branch_word = (test & !0x0007ffe0 & !31) | branch_reg.unwrap();
    }
    let mut full = vec![
        0xd503245f, 0xa9bd53f3, 0xa9015bf5, 0xf90013f7, 0xaa0003f7, 0xaa0103f0,
    ]; // save x19..x23; bank=x0, ctx=x1
    for (i, host) in base_hosts.iter().enumerate() {
        load(&mut full, *host, 16, POINTERS + i as u32 * 8);
    }
    if counter.is_none() {
        load(&mut full, 15, 16, REMAINING);
    }
    // Keep a short native loop in one instruction-cache line. Padding runs
    // only on entry, never on a backedge or a memory access.
    while (full.len() + header) % 16 != 0 {
        full.push(0xd503201f);
    }
    let body_start = full.len();
    full.extend_from_slice(&code.words);
    let loop_start = body_start + header;
    if counter.is_none() {
        full.push(0xd10005ef);
    } // sub x15,x15,#1, preserves NZCV
    if counter.is_some() {
        let again = full.len();
        full.push(branch_word);
        conditional_branch(&mut full, again, loop_start, test);
        constant(&mut full, 17, 1);
        store(&mut full, 17, 16);
    } else {
        let exit_branch = full.len();
        full.push(if branch_reg.is_some() {
            branch_word ^ (1 << 24)
        } else {
            branch_word ^ 1
        });
        let again = full.len();
        full.push(0xb500000f);
        branch(&mut full, again, loop_start);
        constant(&mut full, 17, 0);
        store(&mut full, 17, 16);
        let end_jump = full.len();
        full.push(0x14000000);
        let success = full.len();
        constant(&mut full, 17, 1);
        store(&mut full, 17, 16);
        conditional_branch(&mut full, exit_branch, success, test);
        let finish = full.len();
        full[end_jump] |= (finish - end_jump) as u32;
    }
    let mut flush = code.clone();
    flush.words.clear();
    flush.flags_dirty = true;
    flush.flush();
    full.extend_from_slice(&flush.words);
    if counter.is_none() {
        store(&mut full, 15, REMAINING);
    }
    constant(&mut full, 0, 0);
    epilogue(&mut full);
    let mut recovery = Vec::new();
    for (i, prefix) in prefixes.iter().enumerate() {
        let at = full.len();
        full.extend_from_slice(prefix);
        if counter.is_none() {
            store(&mut full, 15, REMAINING);
        }
        constant(&mut full, 0, i as u64 + 1);
        epilogue(&mut full);
        recovery.push(((body_start + fixups[i]) * 4, at * 4));
    }
    for (at, word, index, prefix) in early_recovery {
        let exit = full.len();
        conditional_branch(&mut full, body_start + at, exit, word);
        full.extend_from_slice(&prefix);
        store(&mut full, 15, REMAINING);
        constant(&mut full, 0, (faults.len() + index + 1) as u64);
        epilogue(&mut full);
    }
    debug_assert_eq!(faults.len(), recovery.len());
    let published = Code::publish_fixups(&full, &recovery)
        .map_err(|e| CpuFault::Host(format!("JIT affine-loop publication: {e}")))?;
    Ok(Some((published, versions)))
}
fn epilogue(words: &mut Vec<u32>) {
    words.extend_from_slice(&[0xf94013f7, 0xa9415bf5, 0xa8c353f3, 0xd65f03c0]);
}
fn emit_steps(code: &mut Assembler, steps: &[Step], base_hosts: &[u32]) {
    for step in steps {
        emit_step(code, step, base_hosts);
    }
}
fn emit_step(code: &mut Assembler, step: &Step, base_hosts: &[u32]) {
    match step {
        Step::Scalar(pc, word) => {
            assert!(scalar::emit(code, *word, *pc));
        }
        Step::Advance(word, index) => {
            let r = base_hosts[*index];
            code.words.push((word & !0x3ff) | (r << 5) | r);
        }
        Step::Jump => {}
        Step::Forward(word) => {
            // Preserve the original split. Removing this branch was measured
            // to reduce host throughput even with identical memory/registers.
            code.words.push(*word);
            code.words.extend(std::iter::repeat_n(
                0xd503201f,
                ((*word & 0x3ffffff) - 1) as usize,
            ));
        }
        Step::Early(word, _) => {
            let reg = branch_register(*word).map(|r| code.read(r, 0));
            code.flags_read();
            let mask = if word & 0x7e000000 == 0x36000000 {
                0x0007ffe0
            } else {
                0x00ffffe0
            };
            code.words.push(if let Some(reg) = reg {
                (word & !mask & !31) | reg
            } else {
                word & !mask
            });
        }
        Step::Memory(word, op, index) => {
            let rt = if op.load {
                code.output(op.rt as u32, 0)
            } else {
                code.read(op.rt as u32, 0)
            };
            let rt2 = op.second.map(|r| {
                if op.load {
                    code.output(r as u32, 1 << rt)
                } else {
                    code.read(r as u32, 1 << rt)
                }
            });
            let mut lowered = (word & !0x3ff) | (base_hosts[*index] << 5) | rt;
            if let Some(rt2) = rt2 {
                lowered = (lowered & !(31 << 10)) | (rt2 << 10);
            }
            code.words.push(lowered);
        }
    }
}

fn conditional_branch(words: &mut [u32], at: usize, target: usize, original: u32) {
    let mask = if original & 0x7e000000 == 0x36000000 {
        0x3fff
    } else {
        0x7ffff
    };
    words[at] |= (((target as i64 - at as i64) as u32) & mask) << 5;
}

#[cfg(test)]
#[path = "affine_loop_tests.rs"]
mod tests;
