// SPDX-License-Identifier: GPL-3.0-or-later
//! One worker-private, register-resident native ABI. All policy stays in the
//! existing decoder, epoch capability and canonical memory callbacks.
use super::*;
use scalar::Lower as _;

pub(super) const COLD: [u32; 8] = [16, 17, 18, 24, 25, 26, 27, 28];
const TEMPS: [u32; 3] = [16, 17, 30];
#[path = "pinned_registers.rs"]
mod registers;
use registers::RegMap;
#[repr(C, align(64))]
pub(super) struct Frame<M> {
    pub cold: [u64; 8],
    pub registers: *mut u64,
    pub vectors: *mut u128,
    pub cpu: *mut Cpu,
    pub memory: *mut M,
    pub tlb: *mut OperandPage,
    pub shared: *mut SharedOperandPage,
    pub shared_address: u64,
    pub shared_lock: [u64; 2],
    pub helper: usize,
    pub region_helper: usize,
    pub span_helper: usize,
    pub span_access: usize,
    pub span_access_bridge: usize,
    pub span_bridge: usize,
    pub span_plan: *const region::SpanPlan,
    pub span_entry: usize,
    pub overrun: u64,
    pub biases: [u64; 4],
    pub span_bases: [u64; 4],
    pub leave: usize,
    pub ensure_fp: usize,
    pub bridge: usize,
    pub region_bridge: usize,
    pub entry: usize,
    pub remaining: u64,
    pub pc: u64,
    pub nzcv: u64,
    pub sp: u64,
    pub blocks: u64,
    pub accesses: u64,
    pub slow: u64,
    pub staged: u64,
    pub last_slot: u64,
    pub syscall: u64,
    pub epochs: [*const std::sync::atomic::AtomicU64; 3],
    pub expected: [u64; 3],
    pub links: *const usize,
    pub fp_active: u64,
    pub guest_control: u64,
    pub guest_status: u64,
    pub host_control: u64,
    pub host_status: u64,
    pub host_saved: u64,
    pub operation: *const crate::memory_ops::Operation,
    pub after: u64,
    pub before: u64,
    pub before_memory: u64,
    pub resume: u64,
    pub session: *const session::Session,
    pub checked: Identity,
    pub stable: bool,
    pub shared_enabled: bool,
    pub fault: Option<CpuFault>,
}
macro_rules! offset {
    ($field:ident) => {
        std::mem::offset_of!(Frame<()>, $field) as u32
    };
}
#[path = "region.rs"]
pub(super) mod region;
const _: () = {
    assert!(offset!(cold) == 0);
    assert!(std::mem::align_of::<Frame<()>>() == 64);
    assert!(offset!(registers) == 64);
    assert!(offset!(accesses) == offset!(blocks) + 8);
    assert!(offset!(host_status) == offset!(host_control) + 8);
    assert!(offset!(guest_status) == offset!(guest_control) + 8);
};
std::arch::global_asm!(include_str!("pinned_abi.S"),
    registers=const offset!(registers), vectors=const offset!(vectors),
    remaining=const offset!(remaining), sp=const offset!(sp), nzcv=const offset!(nzcv),
    entry=const offset!(entry), tlb=const offset!(tlb),
    helper=const offset!(helper), region_helper=const offset!(region_helper),
    span_helper=const offset!(span_helper), span_access=const offset!(span_access),
    fp_active=const offset!(fp_active), guest_control=const offset!(guest_control),
    guest_status=const offset!(guest_status), host_control=const offset!(host_control),
    host_status=const offset!(host_status), host_saved=const offset!(host_saved),
);
unsafe extern "C" {
    #[cfg(not(test))]
    fn trames_jit_pinned_enter(frame: *mut libc::c_void, entry: usize);
    fn trames_jit_pinned_leave();
    fn trames_jit_pinned_fp_enter();
    fn trames_jit_pinned_helper();
    fn trames_jit_pinned_region_helper();
    fn trames_jit_pinned_span_helper();
    fn trames_jit_pinned_span_access();
}
#[cfg(test)]
std::arch::global_asm!(include_str!("pinned_canary.S"));
#[cfg(test)]
unsafe extern "C" {
    fn trames_jit_pinned_canary(frame: *mut libc::c_void, entry: usize) -> u64;
}
fn hot(guest: u32) -> Option<u32> {
    match guest {
        0..=15 | 19..=23 | 31 => Some(guest),
        29 => Some(27),
        30 => Some(28),
        32 => Some(29),
        _ => None,
    }
}
fn cold_offset(guest: u32) -> u32 {
    COLD.iter()
        .position(|&r| r == guest)
        .expect("cold architectural register") as u32
        * 8
}
fn put(words: &mut Vec<u32>, rt: u32, rn: u32, off: u32) {
    words.push(0xf9000000 | ((off / 8) << 10) | (rn << 5) | rt);
}
fn get(words: &mut Vec<u32>, rt: u32, off: u32) {
    load(words, rt, 25, off);
}
#[derive(Clone, Copy)]
struct Temp {
    guest: Option<u32>,
    dirty: bool,
}
struct Emit {
    words: Vec<u32>,
    temps: [Option<Temp>; 3],
    traffic: CompilationStats,
    floating: bool,
    reads: u64,
    writes: u64,
    clobbers: u32,
    sites: Vec<Site>,
    mapping: RegMap,
    shared_primary: bool,
}
impl Emit {
    fn new() -> Self {
        Self {
            words: Vec::new(),
            temps: [None; 3],
            traffic: Default::default(),
            floating: false,
            reads: 0,
            writes: 0,
            clobbers: 0,
            sites: Vec::new(),
            mapping: RegMap::default(),
            shared_primary: false,
        }
    }
    fn mapped(mapping: RegMap) -> Self {
        Self {
            mapping,
            ..Self::new()
        }
    }
    fn finish_instruction(&mut self) {
        for (i, temp) in self.temps.iter().enumerate() {
            if let Some(Temp {
                guest: Some(guest),
                dirty: true,
            }) = temp
            {
                put(&mut self.words, TEMPS[i], 25, cold_offset(*guest));
                self.traffic.register_stores += 1;
            }
        }
        self.temps = [None; 3];
    }
    fn operand(&mut self, guest: u32, avoid: u32, read: bool) -> u32 {
        if read {
            self.reads |= 1u64 << guest;
        } else {
            self.writes |= 1u64 << guest;
        }
        if let Some(reg) = self.mapping.hot(guest) {
            return reg;
        }
        if let Some(i) = self
            .temps
            .iter()
            .position(|t| t.is_some_and(|t| t.guest == Some(guest)))
        {
            self.temps[i].as_mut().unwrap().dirty |= !read;
            return TEMPS[i];
        }
        let i = self
            .temps
            .iter()
            .enumerate()
            .find_map(|(i, t)| (t.is_none() && avoid & (1 << TEMPS[i]) == 0).then_some(i))
            .or_else(|| {
                (!read).then(|| {
                    self.temps
                        .iter()
                        .position(|t| t.is_some_and(|t| !t.dirty))
                        .unwrap()
                })
            })
            .expect("three native operand temporaries");
        if read {
            get(&mut self.words, TEMPS[i], cold_offset(guest));
            self.traffic.register_loads += 1;
        }
        self.clobbers |= 1 << TEMPS[i];
        self.temps[i] = Some(Temp {
            guest: Some(guest),
            dirty: !read,
        });
        TEMPS[i]
    }
}
struct Site {
    misses: Vec<usize>,
    faults: Vec<usize>,
    resume: usize,
    op: *const crate::memory_ops::Operation,
    before: u64,
    before_memory: usize,
    shared: Option<SharedCode>,
    primary_fixups: Vec<(usize, usize)>,
    private: Option<Box<PrivateCode>>,
}
struct PrivateCode {
    words: Vec<u32>,
    misses: Vec<usize>,
    faults: Vec<usize>,
}
impl Site {
    fn private_retry(
        &mut self,
        words: &mut Vec<u32>,
        resume: usize,
        fixups: &mut Vec<(usize, usize)>,
    ) -> Option<usize> {
        let private = self.private.take()?;
        let base = words.len();
        words.extend_from_slice(&private.words);
        let at = words.len();
        words.push(0x14000000 | ((resume as i64 - at as i64) as u32 & 0x3ffffff));
        let retry = words.len();
        for at in private.misses {
            let at = base + at;
            if words[at] & 0x7c000000 == 0x14000000 {
                words[at] = 0x14000000 | ((retry as i64 - at as i64) as u32 & 0x3ffffff);
            } else {
                jump(words, at, retry);
            }
        }
        for at in private.faults {
            fixups.push(((base + at) * 4, retry * 4));
        }
        Some(retry)
    }
    fn relocate(&mut self, base: usize) {
        for at in self.misses.iter_mut().chain(&mut self.faults) {
            *at += base;
        }
        self.resume += base;
        for (at, to) in &mut self.primary_fixups {
            *at += base * 4;
            *to += base * 4;
        }
    }
}
struct SharedCode {
    words: Vec<u32>,
    faults: Vec<usize>,
    indexed: bool,
}
fn guest(words: &mut Vec<u32>, reg: u32, temp: u32) -> u32 {
    hot(reg).unwrap_or_else(|| {
        get(words, temp, cold_offset(reg));
        temp
    })
}
fn shared_release(words: &mut Vec<u32>) {
    words.push(0xa9400000 | ((offset!(shared_lock) / 8) << 15) | (17 << 10) | (25 << 5) | 30);
    words.push(0xf87113df); // LDCLRL x17,xzr,[x30]
}
/// Cold shared-RAM attempt. Private hits never execute this stream. Returns
/// the canonical retry label; private hardware faults skip the shared probe.
fn shared_access(
    words: &mut Vec<u32>,
    code: Option<&SharedCode>,
    op: &crate::memory_ops::Operation,
    resume: usize,
    fixups: &mut Vec<(usize, usize)>,
) -> usize {
    shared_attempt(words, code, op, resume, fixups).0
}
fn shared_attempt(
    words: &mut Vec<u32>,
    code: Option<&SharedCode>,
    op: &crate::memory_ops::Operation,
    resume: usize,
    fixups: &mut Vec<(usize, usize)>,
) -> (usize, Option<usize>) {
    let Some(code) = code else {
        return (words.len(), None);
    };
    let mut misses = Vec::new();
    words.extend([0xca502611, 0xd34c5231]);
    get(words, 30, offset!(shared));
    words.push(0x8b111bda); // ADD x26,x30,x17,LSL #6
    if !op.load {
        words.push(0x9140235a);
    } // write bank +32 KiB
    words.extend([0xf940035e, 0xcb1e021e]); // tag; address - tag
    if op.size > 1 {
        words.push(0x9240fbde);
        words.push(0x910003de | (((op.size - 1) as u32) << 10));
    }
    words.push(0xd34cffde);
    misses.push(words.len());
    words.push(0xb500001e);
    if op.size > 1 {
        words.push(0x9240161e); // page offset low six bits
        words.push(0x910003de | (((op.size - 1) as u32) << 10));
        misses.push(words.len());
        words.push(0x3730001e); // TBNZ bit 6
    }
    words.extend([0xd3462e11, 0xd280003e, 0x9ad123d1]); // region mask x17
    words.extend([0xf940075e, 0x8b1003d0]); // bias -> full raw address
    put(words, 16, 25, offset!(shared_address));
    words.push(0xf9400b5e); // held pointer
    words.push(0xf9401750); // LDR x16,[x26,#40]: optional stripe base
    words.push(0xb40000b0); // CBZ x16,+20: original single-word backend
    words.push(0xaa1003fe); // MOV x30,x16
    words.push(0xdac01230); // CLZ x16,x17: reverse region index
    words.push(0x92400a10); // AND x16,x16,#7
    words.push(0x8b101fde); // ADD x30,x30,x16,LSL #7
    words.push(0xa9000000 | ((offset!(shared_lock) / 8) << 15) | (17 << 10) | (25 << 5) | 30);
    if !op.load {
        words.push(0xf9400f5a);
    } // unmonitored pointer
    words.push(0xf8b133d0); // LDSETA x17,x16,[x30]
    words.push(0x8a110210);
    misses.push(words.len());
    words.push(0xb5000010);
    let monitored = if !op.load {
        words.push(0x3940035a); // plain atomic-byte load, under held acquire
        let at = words.len();
        words.push(0xb400001a);
        Some(at)
    } else {
        None
    };
    get(words, 16, offset!(shared_address));
    if code.indexed {
        words.extend([0xaa1003fe, 0xaa1f03f0]);
    }
    let body = words.len();
    words.extend_from_slice(&code.words);
    shared_release(words);
    get(words, 26, offset!(tlb));
    let success = words.len();
    words.push(0x14000000 | ((resume as i64 - success as i64) as u32 & 0x3ffffff));
    let release = words.len();
    if let Some(at) = monitored {
        jump(words, at, release);
    }
    for &at in &code.faults {
        fixups.push(((body + at) * 4, release * 4));
    }
    shared_release(words);
    let retry = words.len();
    for at in misses {
        jump(words, at, retry);
    }
    get(words, 26, offset!(tlb));
    (retry, Some(success))
}
fn add_offset(words: &mut Vec<u32>, dest: u32, base: u32, value: u64, temp: u32) {
    let signed = value as i64;
    let magnitude = signed.unsigned_abs();
    let shifted = magnitude > 4095 && magnitude & 4095 == 0;
    let immediate = if shifted { magnitude >> 12 } else { magnitude };
    if immediate <= 4095 {
        words.push(
            (if signed < 0 { 0xd1000000 } else { 0x91000000 })
                | ((shifted as u32) << 22)
                | ((immediate as u32) << 10)
                | (base << 5)
                | dest,
        );
    } else {
        constant(words, temp, value);
        words.push(0x8b000000 | (temp << 16) | (base << 5) | dest);
    }
}
impl Emit {
    fn release_input(&mut self, reg: u32) {
        if let Some(i) = TEMPS.iter().position(|&r| r == reg) {
            debug_assert!(self.temps[i].is_some_and(|t| !t.dirty));
            self.temps[i] = None;
        }
    }
    fn compatibility(&mut self, word: u32, pc: u64) -> Option<Option<End>> {
        let (rd, rn, rm) = (word & 31, (word >> 5) & 31, (word >> 16) & 31);
        if word & 0xffffe000 == 0xdac10000 || word & 0xffffe3e0 == 0xdac123e0 {
            // The existing guest profile disables authentication, never host keys.
        } else if matches!(word & 0xffffffe0, 0xdac143e0 | 0xdac147e0) {
            if rd != 31 {
                let src = self.read(rd, 0);
                let dst = self.output(rd, 1 << src);
                self.words.push(0xd340bc00 | (src << 5) | dst);
            }
        } else if word & 0xffe0fc00 == 0x9ac03000 {
            self.constant(rd, 0);
        } else if matches!(
            word & 0xfffffc00,
            0xd71f0800 | 0xd71f0c00 | 0xd73f0800 | 0xd73f0c00
        ) || matches!(
            word & 0xfffffc1f,
            0xd61f081f | 0xd61f0c1f | 0xd63f081f | 0xd63f0c1f
        ) || matches!(word, 0xd65f0bff | 0xd65f0fff)
        {
            return Some(Some(End::Register {
                reg: if word & 0xfffffbff == 0xd65f0bff {
                    30
                } else {
                    rn
                },
                link: (word & (1 << 21) != 0).then_some(pc.wrapping_add(4)),
                masked: true,
            }));
        } else if matches!(
            word & 0xffe0fc00,
            0x9ac01000 | 0x9ac01400 | 0x9ac00000 | 0xbac00000
        ) {
            let key = word & 0xffe0fc00;
            if rd == 31 && matches!(key, 0x9ac01400 | 0x9ac00000) {
                return Some(None);
            }
            let lhs = self.read(sp_register(rn), 0);
            if key == 0x9ac01000 {
                let dst = self.output(sp_register(rd), 1 << lhs);
                self.words.push(0xd340bc00 | (lhs << 5) | dst);
            } else {
                let rhs = self.read(
                    if key == 0x9ac01400 {
                        rm
                    } else {
                        sp_register(rm)
                    },
                    1 << lhs,
                );
                if key == 0x9ac01400 {
                    let tag = self.scratch((1 << lhs) | (1 << rhs));
                    self.words.push(0xd378ec00 | (lhs << 5) | tag);
                    if lhs != rhs {
                        self.release_input(lhs);
                    }
                    let bit = self.scratch((1 << rhs) | (1 << tag));
                    self.words.push(0xd2800020 | bit);
                    self.words.push(0x9ac02000 | (tag << 16) | (bit << 5) | bit);
                    self.release(tag);
                    let dst = self.output(rd, (1 << rhs) | (1 << bit));
                    self.words.push(0xaa000000 | (bit << 16) | (rhs << 5) | dst);
                    self.release(bit);
                } else {
                    let signed_rhs = self.scratch((1 << lhs) | (1 << rhs));
                    self.words.push(0x9340dc00 | (rhs << 5) | signed_rhs);
                    if rhs != lhs {
                        self.release_input(rhs);
                    }
                    let value = if rd == 31 {
                        self.scratch((1 << lhs) | (1 << signed_rhs))
                    } else {
                        self.output(rd, (1 << lhs) | (1 << signed_rhs))
                    };
                    self.words.push(0x9340dc00 | (lhs << 5) | value);
                    self.words.push(
                        (if key == 0xbac00000 {
                            0xeb000000
                        } else {
                            0xcb000000
                        }) | (signed_rhs << 16)
                            | (value << 5)
                            | if rd == 31 { 31 } else { value },
                    );
                    self.release(signed_rhs);
                    if rd == 31 {
                        self.release(value);
                    }
                }
            }
        } else if matches!(word & 0xffc0c000, 0x91800000 | 0xd1800000) {
            let src = self.read(sp_register(rn), 0);
            let dst = self.output(sp_register(rd), 1 << src);
            self.words.push(0xd340bc00 | (src << 5) | dst);
            let offset = ((word >> 16) & 63) * 16;
            if offset != 0 {
                self.words.push(
                    (if word & (1 << 30) != 0 {
                        0xd1000000
                    } else {
                        0x91000000
                    }) | (offset << 10)
                        | (dst << 5)
                        | dst,
                );
            }
        } else {
            return None;
        }
        Some(None)
    }
    fn scratch(&mut self, avoid: u32) -> u32 {
        let i = self
            .temps
            .iter()
            .enumerate()
            .find_map(|(i, t)| (t.is_none() && avoid & (1 << TEMPS[i]) == 0).then_some(i))
            .expect("three native scratch registers");
        self.clobbers |= 1 << TEMPS[i];
        self.temps[i] = Some(Temp {
            guest: None,
            dirty: false,
        });
        TEMPS[i]
    }
    fn release(&mut self, reg: u32) {
        if let Some(i) = TEMPS.iter().position(|&r| r == reg) {
            debug_assert!(self.temps[i].is_some_and(|t| t.guest.is_none()));
            self.temps[i] = None;
        }
    }
    fn field(&mut self, value: u32, offset: i64, write: bool, wide: bool) {
        let ptr = self.scratch(1 << value);
        get(&mut self.words, ptr, offset!(registers));
        let scale = if wide { 8 } else { 4 };
        let op = match (wide, write) {
            (true, false) => 0xf9400000,
            (true, true) => 0xf9000000,
            (false, false) => 0xb9400000,
            (false, true) => 0xb9000000,
        };
        if offset >= 0 && offset % scale == 0 && offset / scale < 4096 {
            self.words
                .push(op | (((offset / scale) as u32) << 10) | (ptr << 5) | value);
        } else if (-256..256).contains(&offset) {
            self.words
                .push((op & !0x01000000) | (((offset as u32) & 511) << 12) | (ptr << 5) | value);
        } else {
            let temp = self.scratch((1 << value) | (1 << ptr));
            constant(&mut self.words, temp, offset as u64);
            self.words
                .push(0x8b000000 | (temp << 16) | (ptr << 5) | ptr);
            self.words.push(op | (ptr << 5) | value);
            self.release(temp);
        }
        self.release(ptr);
    }
    fn vector(&mut self, word: u32, op: crate::vector_ops::Operation) {
        use crate::vector_ops::Form;
        self.floating = true;
        let emitted = match op.form {
            Form::FromGpr { .. } => {
                let source = self.read((word >> 5) & 31, 0);
                (word & !0x3e0) | (source << 5)
            }
            Form::ToGpr | Form::ToGprFlags => {
                let dest = self.output(word & 31, 0);
                (word & !31) | dest
            }
            _ => word,
        };
        self.words.push(emitted);
    }
    fn system(&mut self, word: u32, op: crate::system_ops::Register) {
        use crate::system_ops::Register::*;
        use trames_interpreter::NativeSystemRegister as R;
        self.floating |= crate::system_ops::floating(op);
        let rd = word & 31;
        match op {
            Constant(value) => self.constant(rd, value),
            Counter { synchronized } => {
                let dest = self.output(rd, 0);
                if synchronized {
                    self.words.push(0xd5033fdf);
                }
                self.words.push(0xd53be040 | dest);
            }
            Random => {
                let dest = self.output(rd, 0);
                self.words.push((word & !31) | dest);
            }
            ClearExclusive => {
                self.field(31, Cpu::native_exclusive_size_offset(), true, true);
                self.words.push(word);
            }
            Read(R::Tls | R::Tls2 | R::Fpcr) => {
                let Read(reg) = op else { unreachable!() };
                let dest = self.output(rd, 0);
                self.field(
                    dest,
                    Cpu::native_system_offset(reg),
                    false,
                    !matches!(reg, R::Fpcr),
                );
            }
            Write(R::Tls | R::Tls2) => {
                let Write(reg) = op else { unreachable!() };
                let source = self.read(rd, 0);
                self.field(source, Cpu::native_system_offset(reg), true, true);
            }
            Read(R::Fpsr) => {
                let dest = if rd == 31 {
                    self.scratch(0)
                } else {
                    self.output(rd, 0)
                };
                let old = self.scratch(1 << dest);
                self.field(old, Cpu::native_system_offset(R::Fpsr), false, false);
                let mask = self.scratch((1 << dest) | (1 << old));
                constant(&mut self.words, mask, 0x0800009f);
                self.words.push(0xd53b4420 | dest);
                self.words
                    .push(0x0a000000 | (mask << 16) | (dest << 5) | dest);
                self.words
                    .push(0x2a000000 | (old << 16) | (dest << 5) | dest);
                self.release(old);
                self.release(mask);
                self.field(dest, Cpu::native_system_offset(R::Fpsr), true, false);
                if rd == 31 {
                    self.release(dest);
                }
            }
            Write(R::Fpcr | R::Fpsr) => {
                let Write(reg) = op else { unreachable!() };
                let source = self.read(rd, 0);
                let value = self.scratch(1 << source);
                let mask = self.scratch((1 << source) | (1 << value));
                constant(
                    &mut self.words,
                    mask,
                    if matches!(reg, R::Fpcr) {
                        0x07c80000
                    } else {
                        0x0800009f
                    },
                );
                self.words
                    .push(0x0a000000 | (mask << 16) | (source << 5) | value);
                self.release(mask);
                self.field(value, Cpu::native_system_offset(reg), true, false);
                self.words.push(if matches!(reg, R::Fpcr) {
                    0xd51b4400 | value
                } else {
                    0xd51b4420 | value
                });
                self.release(value);
            }
        }
    }

    fn instruction(&mut self, word: u32, pc: u64, memory: &impl CpuMemory) -> Option<Option<End>> {
        let next = pc.wrapping_add(4);
        let mut end = End::Fixed(next);
        let terminal = if let Some(branch) = self.compatibility(word, pc) {
            if let Some(branch) = branch {
                end = branch;
                true
            } else {
                false
            }
        } else if let Some(op) = crate::vector_ops::decode(word) {
            self.vector(word, op);
            false
        } else if let Some(op) = crate::system_ops::register(word) {
            self.system(word, op);
            false
        } else if scalar::emit(self, word, pc)
            || crate::system_ops::hint(word)
            || word == 0xd503201f
        {
            false
        } else if crate::system_ops::barrier(word) && memory.cpu_hardware_ordering() {
            self.words.push(word);
            false
        } else if word & 0x7c000000 == 0x14000000 {
            if word >> 31 != 0 {
                self.constant(30, next);
            }
            end = End::Fixed(pc.wrapping_add(signed((word & 0x3ffffff) as u64, 26) << 2));
            true
        } else if matches!(word & 0xfffffc1f, 0xd61f0000 | 0xd63f0000 | 0xd65f0000) {
            end = End::Register {
                reg: (word >> 5) & 31,
                link: (word & 0xfffffc1f == 0xd63f0000).then_some(next),
                masked: false,
            };
            true
        } else if word & 0xff000000 == 0x54000000 {
            end = End::Choice {
                word,
                fall: next,
                taken: pc.wrapping_add(signed(((word >> 5) & 0x7ffff) as u64, 19) << 2),
            };
            true
        } else if word & 0x7e000000 == 0x34000000 || word & 0x7e000000 == 0x36000000 {
            let bit = word & 0x7e000000 == 0x36000000;
            let off = if bit {
                signed(((word >> 5) & 0x3fff) as u64, 14)
            } else {
                signed(((word >> 5) & 0x7ffff) as u64, 19)
            };
            end = End::Choice {
                word,
                fall: next,
                taken: pc.wrapping_add(off << 2),
            };
            true
        } else if let Some(c) = trames_interpreter::control::CompareBranch::decode(word) {
            end = End::Choice {
                word,
                fall: next,
                taken: pc.wrapping_add(c.offset as i64 as u64),
            };
            true
        } else if word & 0xffe0001f == 0xd4000001 {
            end = End::Syscall(next);
            true
        } else {
            return None;
        };
        Some(terminal.then_some(end))
    }
    fn memory(
        &mut self,
        op: &crate::memory_ops::Operation,
        before: u64,
        before_memory: usize,
        hardware: bool,
        shared: bool,
    ) {
        use crate::memory_ops::{Address, Atomic, Maintenance};
        let mapping = self.mapping;
        self.floating |= op.vector;
        let w = &mut self.words;
        let mut site = Site {
            misses: Vec::new(),
            faults: Vec::new(),
            resume: 0,
            op,
            before,
            before_memory,
            shared: None,
            primary_fixups: Vec::new(),
            private: None,
        };
        let cas_pair = matches!(op.atomic, Some(Atomic::Cas { pair: true, .. }));
        let pair_fits = |reg: usize| {
            mapping
                .hot(reg as u32)
                .zip(mapping.hot((reg + 1) as u32))
                .is_some_and(|(a, b)| a % 2 == 0 && b == a + 1)
        };
        let inline = hardware
            && op.opcode.is_some()
            && (!cas_pair
                || matches!(op.atomic,Some(Atomic::Cas{compare,..})if pair_fits(compare)&&pair_fits(op.rt)));
        if !inline {
            site.misses.push(w.len());
            w.push(0x14000000);
        } else {
            let private_start = w.len();
            match op.address {
                Address::Literal(address) => constant(w, 16, address),
                Address::CacheLine => {
                    let base = mapping.guest(w, op.base_register(), 16);
                    w.push(0x927ae400 | (base << 5) | 16);
                }
                Address::Offset(offset) | Address::Pre(offset) => {
                    let base = mapping.guest(w, op.base_register(), 16);
                    add_offset(w, 16, base, offset, 17);
                }
                Address::Post(_) | Address::PostRegister(_) => {
                    let base = mapping.guest(w, op.base_register(), 16);
                    if base != 16 {
                        w.push(0xaa0003f0 | (base << 16));
                    }
                }
                Address::Register { reg, option, shift } => {
                    let base = mapping.guest(w, op.base_register(), 16);
                    let index = mapping.guest(w, reg as u32, 17);
                    w.push(
                        0x8b200000
                            | (index << 16)
                            | (option << 13)
                            | (shift << 10)
                            | (base << 5)
                            | 16,
                    );
                }
                Address::Pointer { offset, mode } => {
                    let base = mapping.guest(w, op.base_register(), 16);
                    w.push(0xd340bc00 | (base << 5) | 16);
                    if mode != 1 && offset != 0 {
                        add_offset(w, 16, 16, offset, 17);
                    }
                }
            }
            w.push(0xd3400000 | (55 << 10) | (16 << 5) | 16);
            let address_end = w.len();
            w.push(0xca400000 | (16 << 16) | (9 << 10) | (16 << 5) | 17);
            w.push(0xd3400000 | (12 << 16) | (20 << 10) | (17 << 5) | 17);
            w.push(0x8b000000 | (17 << 16) | (4 << 10) | (26 << 5) | 17);
            if !op.load {
                w.push(0x91400a31);
            }
            w.push(0xa9407a31); // tag x17, bias x30
            w.push(0xcb110211);
            if op.size > 1 {
                w.push(0x9240fa31);
                w.push(0x91000231 | (((op.size - 1) as u32) << 10));
            }
            w.push(0xd34cfe31);
            site.misses.push(w.len());
            w.push(0xb5000011);
            if op.maintenance == Some(Maintenance::TagZero) {
                w.push(0x92400e11);
                site.misses.push(w.len());
                w.push(0xb5000011);
            }
            let indexed = op.atomic.is_none()
                && op.second.is_none()
                && op.structure.is_none()
                && op.maintenance.is_none()
                && !op.ordered
                && op.opcode.is_some_and(|x| x & 0x3b000000 == 0x39000000);
            if !indexed {
                w.push(0x8b1003d0);
            } // x16 = full host alias, freeing x30
            let native_start = w.len();
            let mut outputs = Vec::new();
            let native = if op.vector {
                if let Some(second) = op.second {
                    (op.opcode.unwrap() & !0x7fff)
                        | ((second as u32) << 10)
                        | (16 << 5)
                        | op.rt as u32
                } else if indexed {
                    (op.opcode.unwrap() & 0xffc00000 & !(1 << 24))
                        | 0x00206800
                        | (16 << 16)
                        | (30 << 5)
                        | op.rt as u32
                } else {
                    (op.opcode.unwrap() & !0x3ff) | (16 << 5) | op.rt as u32
                }
            } else if let Some(atomic) = op.atomic {
                match atomic {
                    Atomic::Rmw { source } => {
                        let source = mapping.guest(w, source as u32, 17);
                        let dest = mapping.hot(op.rt as u32).unwrap_or(17);
                        outputs.push((op.rt as u32, dest));
                        op.opcode.unwrap() | (source << 16) | (16 << 5) | dest
                    }
                    Atomic::Cas {
                        compare,
                        pair: false,
                    } => {
                        let compare_reg = mapping.guest(w, compare as u32, 17);
                        let source = if op.rt == compare {
                            compare_reg
                        } else {
                            mapping.guest(w, op.rt as u32, if compare_reg == 17 { 30 } else { 17 })
                        };
                        outputs.push((compare as u32, compare_reg));
                        op.opcode.unwrap() | (compare_reg << 16) | (16 << 5) | source
                    }
                    Atomic::Cas {
                        compare,
                        pair: true,
                    } => {
                        op.opcode.unwrap()
                            | (mapping.hot(compare as u32).unwrap() << 16)
                            | (16 << 5)
                            | mapping.hot(op.rt as u32).unwrap()
                    }
                    Atomic::RmwPair => {
                        let first = mapping.guest(w, op.rt as u32, 17);
                        let second = mapping.guest(
                            w,
                            op.second.unwrap() as u32,
                            if first == 17 { 30 } else { 17 },
                        );
                        outputs.push((op.rt as u32, first));
                        outputs.push((op.second.unwrap() as u32, second));
                        op.opcode.unwrap() | (second << 16) | (16 << 5) | first
                    }
                }
            } else {
                let first = if op.load {
                    mapping.hot(op.rt as u32).unwrap_or(17)
                } else {
                    mapping.guest(w, op.rt as u32, 17)
                };
                if op.load {
                    outputs.push((op.rt as u32, first));
                }
                if let Some(second) = op.second {
                    let second_reg = if op.load {
                        mapping
                            .hot(second as u32)
                            .unwrap_or(if first == 17 { 30 } else { 17 })
                    } else {
                        mapping.guest(w, second as u32, if first == 17 { 30 } else { 17 })
                    };
                    if op.load {
                        outputs.push((second as u32, second_reg));
                    }
                    (op.opcode.unwrap() & !0x7fff) | (second_reg << 10) | (16 << 5) | first
                } else if indexed {
                    (op.opcode.unwrap() & 0xffc00000 & !(1 << 24))
                        | 0x00206800
                        | (16 << 16)
                        | (30 << 5)
                        | first
                } else {
                    (op.opcode.unwrap() & !0x3ff) | (16 << 5) | first
                }
            };
            if matches!(
                op.maintenance,
                Some(Maintenance::Zero | Maintenance::TagZero)
            ) {
                for i in 0..op.size / 16 {
                    site.faults.push(w.len());
                    w.push(0xa9007e1f | ((i as u32 * 2) << 15));
                }
            } else {
                site.faults.push(w.len());
                w.push(native);
            }
            for (reg, phys) in outputs {
                mapping.output(w, reg, phys);
            }
            // Guest writeback is deliberately after the successful memory word.
            match op.address {
                Address::Pre(offset) | Address::Post(offset) => {
                    let reg = op.base_register();
                    let base = mapping.guest(w, reg, 17);
                    let dest = mapping.hot(reg).unwrap_or(17);
                    add_offset(w, dest, base, offset, 30);
                    mapping.output(w, reg, dest);
                }
                Address::PostRegister(index) => {
                    let reg = op.base_register();
                    let base = mapping.guest(w, reg, 17);
                    let index = mapping.guest(w, index as u32, 30);
                    let dest = mapping.hot(reg).unwrap_or(17);
                    w.push(0x8b000000 | (index << 16) | (base << 5) | dest);
                    mapping.output(w, reg, dest);
                }
                Address::Pointer {
                    offset,
                    mode: 1 | 3,
                } => {
                    let reg = op.base_register();
                    let base = mapping.guest(w, reg, 17);
                    let dest = mapping.hot(reg).unwrap_or(17);
                    w.push(0xd340bc00 | (base << 5) | dest);
                    add_offset(w, dest, dest, offset, 30);
                    mapping.output(w, reg, dest);
                }
                _ => {}
            }
            if shared
                && !trames_memory::NATIVE_THREAD_SANITIZER
                && op.atomic.is_none()
                && op.exclusive.is_none()
                && !op.ordered
                && op.structure.is_none()
                && op.maintenance.is_none()
                && op.size <= 64
                && crate::features::profile().allowed.hwcap & (1 << 8) != 0
            {
                let code = SharedCode {
                    words: w[native_start..].to_vec(),
                    faults: site.faults.iter().map(|&at| at - native_start).collect(),
                    indexed,
                };
                if self.shared_primary {
                    // Guarded providers may still export immutable direct
                    // constants; shared-primary must keep a private fallback.
                    site.private = Some(Box::new(PrivateCode {
                        words: w[private_start..].to_vec(),
                        misses: site.misses.iter().map(|&at| at - private_start).collect(),
                        faults: site.faults.iter().map(|&at| at - private_start).collect(),
                    }));
                    w.truncate(address_end);
                    site.misses.clear();
                    site.faults.clear();
                    let (_, success) =
                        shared_attempt(w, Some(&code), op, 0, &mut site.primary_fixups);
                    site.misses.push(w.len());
                    w.push(0x14000000); // original canonical Rust retry
                    let resume = w.len();
                    let at = success.unwrap();
                    w[at] = 0x14000000 | ((resume as i64 - at as i64) as u32 & 0x3ffffff);
                } else {
                    site.shared = Some(code);
                }
            }
        }
        site.resume = w.len();
        self.sites.push(site);
    }
}
impl scalar::Lower for Emit {
    fn words(&mut self) -> &mut Vec<u32> {
        &mut self.words
    }
    fn read(&mut self, guest: u32, avoid: u32) -> u32 {
        self.operand(guest, avoid, true)
    }
    fn output(&mut self, guest: u32, avoid: u32) -> u32 {
        self.operand(guest, avoid, false)
    }
    fn constant(&mut self, guest: u32, value: u64) {
        if guest != 31 {
            let rt = self.output(guest, 0);
            super::constant(&mut self.words, rt, value);
        }
    }
    fn flags_read(&mut self) {}
    fn flags_written(&mut self) {}
}
#[derive(Clone, Copy)]
enum End {
    Fixed(u64),
    Syscall(u64),
    Choice {
        word: u32,
        fall: u64,
        taken: u64,
    },
    Register {
        reg: u32,
        link: Option<u64>,
        masked: bool,
    },
}
fn jump(words: &mut [u32], at: usize, to: usize) {
    let d = (to as i64 - at as i64) as u32;
    let mask = if words[at] & 0x7e000000 == 0x36000000 {
        0x3fff
    } else if trames_interpreter::control::CompareBranch::decode(words[at]).is_some() {
        0x1ff
    } else {
        0x7ffff
    };
    words[at] |= (d & mask) << 5;
}
fn leave(words: &mut Vec<u32>, pc: Option<u64>, slot: u64, syscall: bool) {
    if let Some(pc) = pc {
        constant(words, 16, pc);
        put(words, 16, 25, offset!(pc));
    }
    constant(words, 16, slot);
    put(words, 16, 25, offset!(last_slot));
    if syscall {
        constant(words, 16, 1);
        put(words, 16, 25, offset!(syscall));
    }
    get(words, 16, offset!(leave));
    words.push(0xd61f0200);
}
fn link(words: &mut Vec<u32>, slot: usize, edge: usize, pc: u64, source: u64) {
    get(words, 16, offset!(links));
    super::link_load(words, 16, 16, slot + edge * CACHE_LIMIT);
    let miss = words.len();
    words.push(0xb4000010);
    words.push(0xd61f0200);
    let end = words.len();
    jump(words, miss, end);
    leave(words, Some(pc), source, false);
}
fn counters(words: &mut Vec<u32>, memory: usize) {
    if memory == 0 {
        get(words, 16, offset!(blocks));
        words.push(0x91000610);
        put(words, 16, 25, offset!(blocks));
    } else {
        words.push(0xa9400000 | ((offset!(blocks) / 8) << 15) | (17 << 10) | (25 << 5) | 16);
        words.push(0x91000610);
        words.push(0x91000231 | ((memory as u32) << 10));
        words.push(0xa9000000 | ((offset!(blocks) / 8) << 15) | (17 << 10) | (25 << 5) | 16);
    }
}
fn render(
    mut e: Emit,
    start: u64,
    count: u64,
    slot: usize,
    mode: u8,
    end: End,
    statistics: bool,
) -> (Vec<u32>, CompilationStats, Vec<(usize, usize)>) {
    let mut words = vec![0xd50324df];
    if e.floating {
        get(&mut words, 16, offset!(ensure_fp));
        words.push(0xd63f0200);
    }
    let guard = words.len();
    let mut epochs = Vec::new();
    for i in 0..3 {
        if mode & (1 << i) == 0 {
            continue;
        }
        get(&mut words, 16, offset!(epochs) + i * 8);
        words.push(if i == 0 { 0xc8dffe11 } else { 0xf9400211 });
        get(&mut words, 16, offset!(expected) + i * 8);
        words.push(0xca110210); // eor x16,x16,x17, preserving guest NZCV
        epochs.push(words.len());
        words.push(0xb5000010);
    }
    words.push(0xd1000318 | ((count as u32) << 10)); // sub x24,x24,#count
    let budget = words.len();
    words.push(0xb7f80018); // tbnz x24,#63
    let body = words.len();
    words.append(&mut e.words);
    if statistics {
        counters(&mut words, e.sites.len());
    }
    match end {
        End::Fixed(pc) => {
            if pc == start {
                let at = words.len();
                words.push(0x14000000 | ((guard as i64 - at as i64) as u32 & 0x3ffffff));
            } else {
                link(&mut words, slot, 0, pc, slot as u64)
            }
        }
        End::Syscall(pc) => leave(&mut words, Some(pc), slot as u64, true),
        End::Choice { word, fall, taken } => {
            let mut tail = Emit::new();
            let test = if let Some(c) = trames_interpreter::control::CompareBranch::decode(word) {
                let lhs = tail.read(c.register as u32, 0);
                let mut op = (word & !0x3fff) | lhs;
                if !c.immediate() {
                    let rhs = tail.read(c.operand as u32, 1 << lhs);
                    op = (op & !(31 << 16)) | (rhs << 16);
                }
                op
            } else if word & 0xff000000 == 0x54000000 {
                word & !0xffffe0
            } else {
                let r = tail.read(word & 31, 0);
                (word
                    & if word & 0x7e000000 == 0x36000000 {
                        !0x7ffff
                    } else {
                        !0xffffff
                    })
                    | r
            };
            words.append(&mut tail.words);
            let choice = words.len();
            words.push(test);
            link(&mut words, slot, 0, fall, slot as u64);
            let target = words.len();
            jump(&mut words, choice, target);
            if taken == start {
                let at = words.len();
                words.push(0x14000000 | ((guard as i64 - at as i64) as u32 & 0x3ffffff));
            } else {
                link(&mut words, slot, 1, taken, slot as u64);
            }
        }
        End::Register {
            reg,
            link: ret,
            masked,
        } => {
            let mut tail = Emit::new();
            let src = tail.read(reg, 0);
            if masked {
                tail.words.push(0xd340bc00 | (src << 5) | 16);
            } else if src != 16 {
                tail.words.push(0xaa0003f0 | (src << 16));
            }
            if let Some(ret) = ret {
                constant(&mut tail.words, 28, ret);
            }
            words.append(&mut tail.words);
            put(&mut words, 16, 25, offset!(pc));
            // Three temporaries only: EA/PC x16, tag/index x17, entry x30.
            words.push(0xd3422a11);
            get(&mut words, 30, offset!(links));
            let off = (IBTC_BASE + 2 * IBTC_SLOTS * 2) * 8;
            words.push(0x914003de | (((off / 4096) as u32) << 10));
            words.push(0x8b1113d1);
            words.push(0xa9407a31);
            words.push(0xca110211);
            let miss = words.len();
            words.push(0xb5000011);
            let empty = words.len();
            words.push(0xb400001e);
            words.push(0xd61f03c0);
            let target = words.len();
            jump(&mut words, miss, target);
            jump(&mut words, empty, target);
            leave(&mut words, None, slot as u64, false);
        }
    }
    let short = words.len();
    words.push(0x91000318 | ((count as u32) << 10)); // undo failed predebit
    let stale = words.len();
    leave(&mut words, Some(start), NO_SLOT, false);
    jump(&mut words, budget, short);
    for at in epochs {
        jump(&mut words, at, stale);
    }
    let mut fixups = Vec::new();
    for mut site in e.sites {
        fixups.extend(
            site.primary_fixups
                .iter()
                .map(|&(at, to)| (at + body * 4, to + body * 4)),
        );
        let cold = words.len();
        for at in site.misses.drain(..) {
            if words[body + at] & 0x7c000000 == 0x14000000 {
                words[body + at] |= (cold as u32 - (body + at) as u32) & 0x3ffffff;
            } else {
                jump(&mut words, body + at, cold);
            }
        }
        let retry = site
            .private_retry(&mut words, body + site.resume, &mut fixups)
            .unwrap_or_else(|| {
                shared_access(
                    &mut words,
                    site.shared.as_ref(),
                    unsafe { &*site.op },
                    body + site.resume,
                    &mut fixups,
                )
            });
        for at in site.faults {
            fixups.push(((body + at) * 4, retry * 4));
        }
        for (field, value) in [
            (offset!(operation), site.op as usize as u64),
            (offset!(after), count - site.before),
            (offset!(before), site.before),
            (offset!(before_memory), site.before_memory as u64),
        ] {
            constant(&mut words, 16, value);
            put(&mut words, 16, 25, field);
        }
        get(&mut words, 16, offset!(bridge));
        words.push(0xd63f0200);
        get(&mut words, 16, offset!(resume));
        let stopped = words.len();
        words.push(0xb4000010);
        let at = words.len();
        words
            .push(0x14000000 | ((body as i64 + site.resume as i64 - at as i64) as u32 & 0x3ffffff));
        let stop = words.len();
        jump(&mut words, stopped, stop);
        get(&mut words, 16, offset!(leave));
        words.push(0xd61f0200);
    }
    e.traffic.host_words = words.len() as u64;
    (words, e.traffic, fixups)
}
fn fast_body(source: &[u32], start: u64, end: End) -> Option<(Vec<u32>, CompilationStats, bool)> {
    if !matches!(end, End::Fixed(_) | End::Syscall(_)) {
        return None;
    }
    let mut code = Assembler::new();
    for (i, &word) in source.iter().enumerate() {
        let pc = start.wrapping_add(i as u64 * 4);
        if let Some(branch) = compatibility::register(&mut code, word, pc) {
            if branch {
                return None;
            }
        } else if let Some(op) = crate::system_ops::register(word) {
            code.system(word, op);
        } else if scalar::emit(&mut code, word, pc)
            || crate::system_ops::hint(word)
            || word == 0xd503201f
            || word & 0xffe0001f == 0xd4000001
        {
        } else if crate::system_ops::barrier(word) {
            code.words.push(word);
        } else if word & 0x7c000000 == 0x14000000 {
            if word >> 31 != 0 {
                code.constant(30, pc.wrapping_add(4));
            }
        } else {
            return None;
        }
    }
    Some(code.finish())
}
#[allow(clippy::too_many_arguments)]
pub(super) fn compile(
    memory: &impl CpuMemory,
    start: u64,
    limit: u64,
    slot: usize,
    mode: u8,
    arena: &CodeArena,
    statistics: bool,
    shared: bool,
) -> Result<Option<Compiled>, CpuFault> {
    if mode & 8 == 0 {
        return Ok(None);
    }
    let mut e = Emit::new();
    e.shared_primary = mode & SHARED_PRIMARY != 0;
    let mut count = 0;
    let mut pc = start;
    let mut end = End::Fixed(start);
    let mut ops = Vec::new();
    let mut source = Vec::new();
    for _ in 0..limit {
        let Ok(word) = memory.fetch_u32(pc) else {
            break;
        };
        if !crate::features::permits(crate::features::profile().allowed, word) {
            if count == 0 {
                return Err(CpuFault::Instruction {
                    pc,
                    instruction: word,
                });
            }
            break;
        }
        let next = pc.wrapping_add(4);
        let terminal = if let Some(decoded) = e.instruction(word, pc, memory) {
            if let Some(branch) = decoded {
                end = branch;
                true
            } else {
                false
            }
        } else if let Some(op) = crate::memory_ops::Operation::compile(memory, pc)? {
            if (op.ordered || op.atomic.is_some()) && !memory.cpu_hardware_ordering() {
                break;
            }
            let op = Box::new(op);
            e.memory(
                &op,
                count,
                ops.len(),
                mode & 16 != 0,
                shared && memory.cpu_native_shared_available(),
            );
            ops.push(op);
            false
        } else {
            break;
        };
        source.push(word);
        count += 1;
        e.finish_instruction();
        pc = next;
        if terminal {
            break;
        }
        end = End::Fixed(pc);
    }
    if count == 0 {
        return Ok(None);
    }
    let (next, flow) = match end {
        End::Fixed(pc) => (pc, Flow::Fixed),
        End::Syscall(pc) => (pc, Flow::Syscall),
        End::Choice { fall, taken, .. } => (fall, Flow::Choice(taken)),
        End::Register { .. } => (pc, Flow::Register),
    };
    let floating = e.floating;
    let fast = if ops.is_empty() && !floating {
        fast_body(&source, start, end)
    } else {
        None
    };
    let (mut words, mut traffic, fixups) = render(e, start, count, slot, mode, end, statistics);
    let (mut fast_offset, mut tail_offset, mut context) = (0, 0, true);
    if let Some((body, stats, uses_context)) = fast {
        fast_offset = words.len() * 4;
        context = uses_context;
        words.push(0xd50324df);
        if context {
            words.push(0xaa0103f0);
        }
        words.extend_from_slice(&body);
        words.push(0xd65f03c0);
        tail_offset = words.len() * 4;
        words.extend_from_slice(&[0xd503245f, 0xaa0103f0]);
        words.extend_from_slice(&body);
        super::link_load(&mut words, 17, 16, slot);
        words.push(0xd61f0220);
        traffic.register_loads += stats.register_loads;
        traffic.register_stores += stats.register_stores;
        traffic.host_words = words.len() as u64;
    }
    let code = unsafe { arena.publish(&words, &fixups) }
        .map_err(|e| CpuFault::Host(format!("JIT pinned publication: {e}")))?;
    Ok(Some(Compiled {
        memory: (!ops.is_empty()).then(|| Box::new(MemoryOps::Fused(ops))),
        block: Block {
            code,
            has_memory: true,
            has_vector: floating,
            has_hardware: mode & 16 != 0,
            counts_memory: true,
            unified: true,
            pinned: true,
            instructions: count,
            next_pc: next,
            syscall: matches!(flow, Flow::Syscall),
            traffic,
            fast_offset,
            tail_offset,
            context,
            flow,
        },
    }))
}
unsafe extern "C" fn access<
    M: CpuMemory,
    const HARDWARE: bool,
    const STATISTICS: bool,
    const DEFERRED: bool,
>(
    pointer: *mut Frame<M>,
) {
    let f = unsafe { &mut *pointer };
    let cpu = unsafe { &mut *f.cpu };
    let memory = unsafe { &mut *f.memory };
    let op = unsafe { &*f.operation };
    cpu.pc = op.pc();
    cpu.set_sp(f.sp);
    cpu.set_nzcv((f.nzcv >> 28) as u32);
    cpu.fpsr |= f.guest_status as u32 & 0x0800009f;
    if HARDWARE && (!f.stable || op.exclusive.is_some()) {
        unsafe { &*f.session }.invalidate();
    }
    let address = if HARDWARE {
        op.operand(cpu).0 & 0x00ff_ffff_ffff_ffff
    } else {
        0
    };
    f.resume = match op.execute(cpu, memory) {
        Ok(direct) => {
            if STATISTICS {
                f.slow += 1;
                f.staged += u64::from(!direct);
            }
            if memory.instruction_identity() == f.checked {
                if HARDWARE
                    && op.opcode.is_some()
                    && op.size as u64 <= PAGE_SIZE - address % PAGE_SIZE
                {
                    if let Some(page) = unsafe { memory.cpu_direct_page(address, !op.load) } {
                        unsafe { &*f.session }.admit(page);
                    } else if let Some(page) = unsafe {
                        f.shared_enabled
                            .then(|| memory.cpu_native_shared_page(address, !op.load))
                            .flatten()
                    } {
                        unsafe { &*f.session }.admit_shared(page);
                    }
                }
                1
            } else {
                unsafe { &*f.session }.invalidate();
                if STATISTICS {
                    f.accesses += f.before_memory + 1;
                    f.blocks += 1;
                }
                if DEFERRED {
                    debit(f, f.before + 1);
                } else {
                    f.remaining += f.after - 1;
                }
                0
            }
        }
        Err(error) => {
            if STATISTICS {
                f.accesses += f.before_memory;
                f.blocks += u64::from(f.before != 0);
            }
            if DEFERRED {
                debit(f, f.before);
            } else {
                f.remaining += f.after;
            }
            f.fault = Some(error);
            0
        }
    };
    if f.resume == 0 {
        f.pc = cpu.pc;
        f.last_slot = NO_SLOT;
    }
    f.sp = cpu.sp();
    f.cold = COLD.map(|r| cpu.x(r as usize));
    f.guest_status = (cpu.fpsr & 0x0800009f) as u64;
    let (registers, vectors) = cpu.native_register_pointers();
    f.registers = registers;
    f.vectors = vectors;
}
unsafe extern "C" fn access_spans<M: CpuMemory>(pointer: *mut Frame<M>) {
    unsafe { access::<M, true, false, true>(pointer) };
    let f = unsafe { &mut *pointer };
    if f.resume == 0 {
        return;
    }
    let cpu = unsafe { &mut *f.cpu };
    let memory = unsafe { &mut *f.memory };
    let plan = unsafe { &*f.span_plan };
    if let Some((_, biases)) = plan.cached_borrow(cpu, memory, unsafe { &*f.session }) {
        f.biases = biases;
        f.span_bases = plan.host_bases(cpu, biases);
    } else {
        f.resume = 2;
        f.biases = [0; 4];
        f.span_bases = [0; 4];
        if !f.stable {
            unsafe { &*f.session }.invalidate();
        }
    }
    f.cold = COLD.map(|r| cpu.x(r as usize));
    let (registers, vectors) = cpu.native_register_pointers();
    f.registers = registers;
    f.vectors = vectors;
}
unsafe extern "C" fn admit_spans<M: CpuMemory>(pointer: *mut Frame<M>) {
    let f = unsafe { &mut *pointer };
    let cpu = unsafe { &mut *f.cpu };
    let memory = unsafe { &mut *f.memory };
    let plan = unsafe { &*f.span_plan };
    #[cfg(test)]
    plan.bridges.set(plan.bridges.get() + 1);
    cpu.pc = plan.pc;
    cpu.set_sp(f.sp);
    cpu.set_nzcv((f.nzcv >> 28) as u32);
    cpu.fpsr |= f.guest_status as u32 & 0x0800009f;
    if let Some((entry, biases)) = plan.cached_borrow(cpu, memory, unsafe { &*f.session }) {
        f.span_entry = entry;
        f.biases = biases;
        f.span_bases = plan.host_bases(cpu, biases);
    } else {
        f.span_entry = 0;
        f.biases = [0; 4];
        f.span_bases = [0; 4];
        if !f.stable {
            unsafe { &*f.session }.invalidate();
        }
    }
    f.cold = COLD.map(|r| cpu.x(r as usize));
    let (registers, vectors) = cpu.native_register_pointers();
    f.registers = registers;
    f.vectors = vectors;
}
fn debit<M>(f: &mut Frame<M>, amount: u64) {
    f.overrun += amount.saturating_sub(f.remaining);
    f.remaining = f.remaining.saturating_sub(amount);
}
fn prepare<M: CpuMemory>(
    cache: &Cache,
    cpu: &mut Cpu,
    memory: &mut M,
    remaining: u64,
    handle: Handle,
    legacy: &super::Frame,
) -> Frame<M> {
    let checked = cache.node(handle).unwrap().checked;
    let cold = COLD.map(|r| cpu.x(r as usize));
    let (pc, nzcv, sp, control, status) = (
        cpu.pc,
        (cpu.nzcv() as u64) << 28,
        cpu.sp(),
        cpu.fpcr,
        cpu.fpsr,
    );
    let cpu_pointer = cpu as *mut Cpu;
    let (registers, vectors) = cpu.native_register_pointers();
    Frame {
        cold,
        registers,
        vectors,
        cpu: cpu_pointer,
        memory: memory as *mut M,
        tlb: cache.cold.session.pages(),
        // A cached block may have been compiled with shared admission even if
        // this provider only offers private exports. Empty rows remain a safe
        // cold miss; no runtime capability branch enters the memory stream.
        shared: cache
            .cold
            .session
            .shared_pages(cache.shared_options.0 && memory.cpu_native_shared_available()),
        shared_enabled: cache.shared_options.0,
        shared_address: 0,
        shared_lock: [0; 2],
        helper: match (
            cache.node(handle).unwrap().key.2 & 16 != 0,
            cache.statistics,
        ) {
            (true, true) => access::<M, true, true, false> as *const () as usize,
            (true, false) => access::<M, true, false, false> as *const () as usize,
            (false, true) => access::<M, false, true, false> as *const () as usize,
            (false, false) => access::<M, false, false, false> as *const () as usize,
        },
        region_helper: access::<M, true, false, true> as *const () as usize,
        span_helper: admit_spans::<M> as *const () as usize,
        span_access: access_spans::<M> as *const () as usize,
        span_access_bridge: trames_jit_pinned_span_access as *const () as usize,
        span_bridge: trames_jit_pinned_span_helper as *const () as usize,
        span_plan: std::ptr::null(),
        span_entry: 0,
        overrun: 0,
        biases: [0; 4],
        span_bases: [0; 4],
        leave: trames_jit_pinned_leave as *const () as usize,
        ensure_fp: trames_jit_pinned_fp_enter as *const () as usize,
        bridge: trames_jit_pinned_helper as *const () as usize,
        region_bridge: trames_jit_pinned_region_helper as *const () as usize,
        entry: 0,
        remaining,
        pc,
        nzcv,
        sp,
        blocks: 0,
        accesses: 0,
        slow: 0,
        staged: 0,
        last_slot: NO_SLOT,
        syscall: 0,
        epochs: legacy.epochs,
        expected: legacy.expected,
        links: cache.links.as_ptr(),
        fp_active: 0,
        guest_control: (control & 0x07c80000) as u64,
        guest_status: (status & 0x0800009f) as u64,
        host_control: 0,
        host_status: 0,
        host_saved: 0,
        operation: std::ptr::null(),
        after: 0,
        before: 0,
        before_memory: 0,
        resume: 0,
        session: Rc::as_ptr(&cache.cold.session),
        checked,
        stable: memory.cpu_native_stable(),
        fault: None,
    }
}
pub(super) fn execute<M: CpuMemory>(
    cache: &mut Cache,
    cpu: &mut Cpu,
    memory: &mut M,
    budget: u64,
    handle: Handle,
    legacy: &super::Frame,
) -> Result<Executed, CpuFault> {
    let chunk = budget.min(i64::MAX as u64);
    let checked = cache.node(handle).unwrap().checked;
    let frame = prepare(cache, cpu, memory, chunk, handle, legacy);
    let loan = unsafe { session::Session::pinned_frame(&cache.cold.session, frame) };
    let p = loan.pointer();
    let mut current = handle;
    let mut entries = 0;
    loop {
        let entry = cache.entry(current);
        unsafe {
            #[cfg(not(test))]
            trames_jit_pinned_enter(p.cast(), entry);
            #[cfg(test)]
            assert_eq!(
                trames_jit_pinned_canary(p.cast(), entry),
                0,
                "pinned host ABI"
            );
        }
        entries += 1;
        let frame = unsafe { &mut *p };
        if frame.fault.is_some()
            || frame.syscall != 0
            || frame.remaining == 0
            || frame.last_slot == NO_SLOT
            || !frame.stable
        {
            break;
        }
        // A cold unlinked edge may already have a checked compiled successor.
        // Warm that edge without dropping the slice's page loans or compiling
        // through a borrowed CPU. Subsequent traversals stay entirely native.
        let memory = unsafe { &*frame.memory };
        if memory.instruction_identity() != checked {
            break;
        }
        let source = cache.handle(frame.last_slot as usize);
        let key = (
            frame.pc,
            BLOCK_LIMIT.min((PAGE_SIZE - (frame.pc & (PAGE_SIZE - 1))) / 4),
            cache.node(source).unwrap().key.2,
            checked.0,
        );
        let Some(slot) = cache.cold.index.get(&key).copied() else {
            break;
        };
        let next = cache.handle(slot);
        if !cache.node(next).is_some_and(|n| {
            n.checked == checked
                && n.block
                    .as_ref()
                    .is_some_and(|b| b.pinned && b.instructions <= frame.remaining)
        }) {
            break;
        }
        cache.connect(source, next, checked);
        cache.referenced[next.slot].set(true);
        // leave saved the complete vector bank and restored host FP state.
        // A fresh native entry activates the saved guest bank lazily again.
        frame.fp_active = 0;
        current = next;
    }
    let frame = unsafe { &mut *p };
    let cpu = unsafe { &mut *frame.cpu };
    cpu.pc = frame.pc;
    cpu.set_sp(frame.sp);
    cpu.set_nzcv((frame.nzcv >> 28) as u32);
    cpu.fpsr |= frame.guest_status as u32 & 0x0800009f;
    if cache.statistics {
        cache.links_stats.entries += entries;
        cache.links_stats.linked_blocks += frame.blocks.saturating_sub(entries);
        cache.cold.memory.instructions += frame.accesses;
        cache.cold.memory.hardware += frame.accesses - frame.slow;
        cache.cold.memory.direct += frame.accesses - frame.slow;
        cache.cold.memory.staged += frame.staged;
        cache.cold.memory.fused_entries += entries;
        cache.cold.memory.fused_blocks += frame.blocks;
    }
    let instructions = chunk - frame.remaining + frame.overrun;
    if frame.last_slot < NO_SLOT {
        cache.last = Some(cache.handle(frame.last_slot as usize));
    }
    if let Some(error) = frame.fault.take() {
        cache.cold.fault_progress = (instructions, frame.blocks);
        return Err(error);
    }
    let exit = if frame.syscall != 0 {
        cache.cold.session.invalidate();
        Exit::Syscall
    } else if instructions == 0 {
        Exit::Retry
    } else {
        Exit::Continue
    };
    Ok(Executed {
        instructions,
        blocks: frame.blocks,
        exit,
    })
}

#[cfg(test)]
#[path = "pinned_tests.rs"]
mod tests;
