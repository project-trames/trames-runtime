// SPDX-License-Identifier: GPL-3.0-or-later
//! One static interpreter dispatcher: sequential pointers count the open trace.
use super::*;
pub(super) enum TailExit {
    Page(u64),
    Stop(SliceOutcome),
}
// The provider loan is owned by run(); erased callbacks reborrow it only for
// their synchronous call. Neither State nor the callbacks retain guest pointers.
struct State<'a> {
    memory: *mut (),
    ops: &'static MemoryVtable,
    // Cache owns the allocation. This pointer is used only until the next
    // page lookup; that lookup may reuse the current box. No old row/trace
    // pointer is accessed after switching, and nothing escapes run().
    page: *mut CodePage,
    // Current row allocation; PC calculation need not select CodeRows storage.
    origin: *const CompactInst,
    cache: &'a mut Cache,
    hot: [u16; 32],
    data: Option<&'a DataTlb>,
    retired: u64,
    cooperative: bool,
}
type CheckedResult = Result<(Event, u64, u64), CpuFault>;
type Checked =
    unsafe fn(&mut Cpu, &Instruction, *mut (), u64, &mut ConditionFlags, u64) -> CheckedResult;
type PageLookup = unsafe fn(
    *mut (),
    &mut Cache,
    u64,
    bool,
    bool,
    bool,
) -> Result<*mut CodePage, trames_memory::MemoryError>;
struct MemoryVtable {
    checked: [Checked; 15],
    execute: unsafe fn(
        &mut Cpu,
        &Instruction,
        u8,
        *mut (),
        u64,
        &mut ConditionFlags,
        u64,
    ) -> CheckedResult,
    decode: unsafe fn(
        *mut (),
        &mut CodePage,
        usize,
        u64,
        &mut super::super::DecodeStats,
    ) -> Result<(), trames_memory::MemoryError>,
    page: PageLookup,
    identity: unsafe fn(*mut ()) -> (u64, u64, u64),
    admit: unsafe fn(*mut (), u64, bool) -> Option<trames_memory::InterpreterPage>,
    read: unsafe fn(*mut (), u64) -> Option<trames_memory::InterpreterRead>,
}
struct Provider<M>(std::marker::PhantomData<M>);
impl<M: CpuMemory> Provider<M> {
    const OPS: MemoryVtable = MemoryVtable {
        checked: [
            Self::checked::<22>,
            Self::checked::<23>,
            Self::checked::<24>,
            Self::checked::<25>,
            Self::checked::<44>,
            Self::checked::<45>,
            Self::checked::<46>,
            Self::checked::<47>,
            Self::checked::<48>,
            Self::checked::<49>,
            Self::checked::<50>,
            Self::checked::<51>,
            Self::checked::<52>,
            Self::checked::<54>,
            Self::checked::<55>,
        ],
        execute: Self::execute,
        decode: Self::decode,
        page: Self::page,
        identity: Self::identity,
        admit: Self::admit,
        read: Self::read,
    };
    #[inline(never)]
    unsafe fn checked<const TAG: usize>(
        cpu: &mut Cpu,
        ins: &Instruction,
        memory: *mut (),
        remaining: u64,
        flags: &mut ConditionFlags,
        pc: u64,
    ) -> CheckedResult {
        cpu.execute_decoded::<M, TAG>(
            ins,
            unsafe { &mut *memory.cast::<M>() },
            remaining,
            flags,
            pc,
        )
    }
    unsafe fn execute(
        cpu: &mut Cpu,
        ins: &Instruction,
        tag: u8,
        memory: *mut (),
        remaining: u64,
        flags: &mut ConditionFlags,
        pc: u64,
    ) -> CheckedResult {
        execute_cold(
            cpu,
            ins,
            tag,
            unsafe { &mut *memory.cast::<M>() },
            remaining,
            flags,
            pc,
        )
    }
    unsafe fn decode(
        memory: *mut (),
        page: &mut CodePage,
        slot: usize,
        pc: u64,
        stats: &mut super::super::DecodeStats,
    ) -> Result<(), trames_memory::MemoryError> {
        page.decode_slot(unsafe { &mut *memory.cast::<M>() }, slot, pc, stats)
    }
    unsafe fn page(
        memory: *mut (),
        cache: &mut Cache,
        pc: u64,
        fast: bool,
        extensions: bool,
        fusion: bool,
    ) -> Result<*mut CodePage, trames_memory::MemoryError> {
        cache
            .page(
                unsafe { &*memory.cast::<M>() },
                pc,
                fast,
                extensions,
                fusion,
            )
            .map(|(page, _)| std::ptr::from_mut(page))
    }
    unsafe fn identity(memory: *mut ()) -> (u64, u64, u64) {
        unsafe { &*memory.cast::<M>() }.instruction_identity()
    }
    unsafe fn admit(
        memory: *mut (),
        address: u64,
        write: bool,
    ) -> Option<trames_memory::InterpreterPage> {
        unsafe { (&mut *memory.cast::<M>()).interpreter_page(address, write) }
    }
    unsafe fn read(memory: *mut (), address: u64) -> Option<trames_memory::InterpreterRead> {
        unsafe { (&mut *memory.cast::<M>()).interpreter_read(address) }
    }
}
type Handler = for<'a> extern "rust-preserve-none" fn(
    *mut Cpu,
    *const CompactInst,
    *const CompactInst,
    *mut State<'a>,
    u64,
    u16,
    u32,
    u64,
    u64,
) -> TailExit;
static ALL: [Handler; 64] = [
    tail_op::<0>,                    // 0
    tail_op::<1>,                    // 1
    tail_op::<2>,                    // 2
    tail_op::<3>,                    // 3
    tail_op::<4>,                    // 4
    tail_op::<5>,                    // 5
    tail_op::<6>,                    // 6
    tail_flags_branch::<7>,          // 7
    tail_op::<8>,                    // 8
    tail_op::<9>,                    // 9
    tail_op::<10>,                   // 10
    tail_op::<11>,                   // 11
    tail_op::<12>,                   // 12
    tail_op::<13>,                   // 13
    tail_op::<14>,                   // 14
    tail_op::<15>,                   // 15
    tail_op::<16>,                   // 16
    tail_op::<17>,                   // 17
    tail_op::<18>,                   // 18
    tail_op::<19>,                   // 19
    tail_op::<20>,                   // 20
    tail_op::<21>,                   // 21
    tail_checked::<22, false>,       // 22
    tail_checked::<23, false>,       // 23
    tail_checked::<24, false>,       // 24
    tail_checked::<25, false>,       // 25
    tail_op::<26>,                   // 26
    tail_op::<27>,                   // 27
    tail_memory::<1, false, false>,  // 28
    tail_memory::<2, false, false>,  // 29
    tail_memory::<4, false, false>,  // 30
    tail_memory::<8, false, false>,  // 31
    tail_memory::<16, false, false>, // 32
    tail_memory::<1, true, false>,   // 33
    tail_memory::<2, true, false>,   // 34
    tail_memory::<4, true, false>,   // 35
    tail_memory::<8, true, false>,   // 36
    tail_memory::<16, true, false>,  // 37
    tail_pair::<8, false, false>,    // 38
    tail_pair::<16, false, false>,   // 39
    tail_pair::<32, false, false>,   // 40
    tail_pair::<8, true, false>,     // 41
    tail_pair::<16, true, false>,    // 42
    tail_pair::<32, true, false>,    // 43
    tail_op::<44>,                   // 44
    tail_checked::<45, false>,       // 45
    tail_op::<46>,                   // 46
    tail_op::<47>,                   // 47
    tail_op::<48>,                   // 48
    tail_op::<49>,                   // 49
    tail_op::<50>,                   // 50
    tail_op::<51>,                   // 51
    tail_checked::<52, false>,       // 52
    tail_flags_branch::<53>,         // 53
    tail_op::<54>,                   // 54
    tail_op::<55>,                   // 55
    tail_checked::<51, false>,       // 56
    tail_checked::<50, false>,       // 57
    tail_checked::<54, false>,       // 58
    tail_checked::<55, false>,       // 59
    tail_op::<60>,                   // 60
    tail_op::<61>,                   // 61
    tail_invalid,                    // 62
    tail_end,                        // 63
];
// Raw CPU/row pointers are confined to this synchronous call. State holds no
// competing Cpu reference; no pointer is retained on return or across slices.
pub(super) fn run<M: CpuMemory>(
    cpu: &mut Cpu,
    memory: &mut M,
    page: *mut CodePage,
    cache: &mut Cache,
    quota: (u64, u64),
    data: Option<&DataTlb>,
    cooperative: bool,
) -> TailExit {
    let (credit, retired) = quota;
    let slot = (cpu.pc as usize & 4095) / 4;
    let inst = unsafe { (&*page).instructions.as_ptr().cast_mut() }.wrapping_add(slot);
    let generation = unsafe { (*page).generation };
    let (kind, left, right) = cpu.condition_flags.parts();
    let mut hot = [u16::MAX; 32];
    hot[hot_slot(cpu.pc)] = cache.last_slot;
    let mut state = State {
        memory: std::ptr::from_mut(memory).cast(),
        ops: &Provider::<M>::OPS,
        page,
        origin: unsafe { (&*page).instructions.as_ptr() },
        cache,
        hot,
        data,
        retired,
        cooperative,
    };
    if !cooperative && credit < 1024 {
        tail_exact_drain(
            cpu, inst, inst, &mut state, credit, generation, kind, left, right,
        )
    } else {
        tail_enter(
            cpu, inst, inst, &mut state, credit, generation, kind, left, right,
        )
    }
}
#[inline(always)]
fn hot_slot(address: u64) -> usize {
    (((address >> 12) ^ (address >> 17)) & 31) as usize
}
#[inline(always)]
fn trace_len(inst: *const CompactInst, start: *const CompactInst) -> u64 {
    // Both pointers denote rows of the same live 1025-slot allocation.
    (inst.addr().wrapping_sub(start.addr()) >> 4) as u64
}
#[inline(always)]
fn pc(state: &State<'_>, inst: *const CompactInst) -> u64 {
    unsafe { (*state.page).base }.wrapping_add(trace_len(inst, state.origin) * 4)
}
macro_rules! trace_next {
    ($c:ident, $i:expr, $start:ident, $s:ident, $rem:ident, $gen:ident, $flags:ident) => {{
        let next: *const CompactInst = $i;
        let (kind, left, right) = $flags.parts();
        // SAFETY: sequential advance is at most one past the last guest word,
        // the initialized sentinel. Targets are range/alignment checked once.
        let row = unsafe { &*next };
        if row.generation != $gen {
            become tail_decode($c, next, $start, $s, $rem, $gen, kind, left, right);
        }
        // SAFETY: pack() admits tags below 64, and empty generations cannot
        // reach dispatch. Guest words never contain or edit these host pointers.
        let handler = unsafe { *(&ALL).get_unchecked(row.tag as usize) };
        become handler($c, next, $start, $s, $rem, $gen, kind, left, right);
    }};
}
// Private boundary-only argument convention: target bits, after-row pointer,
// and a u16 trace length. Target bits are never dereferenced as a host pointer.
// This keeps the compiler-required identical tail signature without a PC store.
macro_rules! boundary {
    ($c:ident, $after:expr, $start:ident, $s:ident, $rem:ident, $kind:ident, $left:ident, $right:ident, $target:expr) => {{
        let after = $after;
        let count = trace_len(after, $start);
        debug_assert!(count <= 1024);
        let target = std::ptr::without_provenance::<CompactInst>($target as usize);
        become tail_boundary(
            $c,
            target,
            after,
            $s,
            $rem,
            count as u16,
            $kind,
            $left,
            $right,
        );
    }};
}
macro_rules! result {
    ($result:expr, $cpu:ident, $state:ident, $i:ident, $start:ident, $flags:ident, $pc:ident) => {{
        match $result {
            Ok((Event::Continue, count, next)) => (count, next),
            Ok((Event::Syscall, count, next)) => {
                $cpu.pc = next;
                $cpu.condition_flags = $flags;
                return TailExit::Stop(SliceOutcome::Syscall {
                    instructions: $state
                        .retired
                        .wrapping_add(trace_len($i, $start))
                        .wrapping_add(count),
                });
            }
            Ok((Event::Yield, _, next)) => {
                $cpu.pc = next;
                $cpu.condition_flags = $flags;
                return TailExit::Stop(SliceOutcome::Yield {
                    instructions: $state.retired.wrapping_add(trace_len($i, $start)),
                });
            }
            Ok((
                Event::NativeCall {
                    pc,
                    module,
                    function,
                },
                _,
                _,
            )) => {
                $cpu.pc = pc;
                $cpu.condition_flags = $flags;
                return TailExit::Stop(SliceOutcome::NativeCall {
                    instructions: $state.retired.wrapping_add(trace_len($i, $start)),
                    pc,
                    module,
                    function,
                });
            }
            Err(error) => {
                $cpu.pc = $pc;
                $cpu.condition_flags = $flags;
                return TailExit::Stop(
                    $cpu.slice_fault(error, $state.retired.wrapping_add(trace_len($i, $start))),
                );
            }
        }
    }};
}

#[inline(never)]
extern "rust-preserve-none" fn tail_invalid(
    _c: *mut Cpu,
    _i: *const CompactInst,
    _start: *const CompactInst,
    _s: *mut State<'_>,
    _rem: u64,
    _generation: u16,
    _kind: u32,
    _left: u64,
    _right: u64,
) -> TailExit {
    // SAFETY: unused table slots are unreachable from admitted host metadata.
    unsafe { std::hint::unreachable_unchecked() }
}
#[inline(never)]
extern "rust-preserve-none" fn tail_enter(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_>,
    rem: u64,
    generation: u16,
    kind: u32,
    left: u64,
    right: u64,
) -> TailExit {
    let flags = ConditionFlags::from_parts(kind, left, right);
    trace_next!(c, i, start, s, rem, generation, flags)
}
#[inline(never)]
extern "rust-preserve-none" fn tail_op<const TAG: usize>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_>,
    rem: u64,
    generation: u16,
    kind: u32,
    left: u64,
    right: u64,
) -> TailExit {
    let state = unsafe { &mut *s };
    let cpu = unsafe { &mut *c };
    let mut flags = ConditionFlags::from_parts(kind, left, right);
    if TAG == 61 {
        if cpu.execution.native_stub_fusion && rem.saturating_sub(trace_len(i, start)) >= 3 {
            let (module, function) = unsafe { (*i).stub_target() };
            cpu.set_x(16, module);
            cpu.set_x(17, function);
            trace_next!(c, i.wrapping_add(3), start, s, rem, generation, flags)
        }
        become tail_op::<2>(c, i, start, s, rem, generation, kind, left, right);
    }
    if TAG == 54 {
        let ins = unsafe { (*i).expand::<54>(0) };
        let Op::LoadBranch(form) = ins.op else {
            unsafe { std::hint::unreachable_unchecked() }
        };
        let data = unsafe { state.data.unwrap_unchecked() };
        if let Some(value) = fusion::load_fast::<false>(cpu, &ins, form, data) {
            if fusion::load_taken(value, form) {
                boundary!(
                    c,
                    i.wrapping_add(2),
                    start,
                    s,
                    rem,
                    kind,
                    left,
                    right,
                    pc(state, i).wrapping_add(4).wrapping_add(form.branch)
                );
            }
            trace_next!(c, i.wrapping_add(2), start, s, rem, generation, flags)
        }
        let address = cpu.slot_read(ins.rn.index()).wrapping_add(form.offset);
        if data.declined(address, false) {
            become tail_checked::<54, false>(c, i, start, s, rem, generation, kind, left, right);
        }
        become tail_read_op::<54>(c, i, start, s, rem, generation, kind, left, right);
    }
    if TAG == 55 {
        let ins = unsafe { (*i).expand::<55>(0) };
        let Op::Pair2(form) = ins.op else {
            unsafe { std::hint::unreachable_unchecked() }
        };
        let data = unsafe { state.data.unwrap_unchecked() };
        if fusion::pair_fast::<false>(cpu, &ins, form, data).is_some() {
            trace_next!(c, i.wrapping_add(2), start, s, rem, generation, flags)
        }
        let address =
            cpu.slot_read(ins.rn.index())
                .wrapping_add(if form.post() { 0 } else { form.offset });
        if data.declined(address, !form.load()) {
            become tail_checked::<55, false>(c, i, start, s, rem, generation, kind, left, right);
        }
        if form.load() {
            become tail_read_op::<55>(c, i, start, s, rem, generation, kind, left, right);
        }
        become tail_checked::<55, true>(c, i, start, s, rem, generation, kind, left, right);
    }
    if TAG == 49 {
        let ins = unsafe { (*i).expand::<49>(0) };
        let Op::Vector(form) = ins.op else {
            unsafe { std::hint::unreachable_unchecked() }
        };
        if simd::fast(cpu, &ins, form).is_none() {
            become tail_checked::<49, false>(c, i, start, s, rem, generation, kind, left, right);
        }
        trace_next!(c, i.wrapping_add(1), start, s, rem, generation, flags)
    }
    if matches!(TAG, 50 | 51 | 60) {
        let ins = unsafe { (*i).expand::<TAG>(0) };
        let data = unsafe { state.data.unwrap_unchecked() };
        let completed = match ins.op {
            Op::Structure(form) if TAG == 60 => {
                memory_extensions::structure_fast::<true, false>(cpu, &ins, form, data)
            }
            Op::Structure(form) => {
                memory_extensions::structure_fast::<false, false>(cpu, &ins, form, data)
            }
            Op::Ordered(form) => memory_extensions::ordered_fast(cpu, &ins, form, data),
            _ => unsafe { std::hint::unreachable_unchecked() },
        };
        if completed.is_none() {
            let (address, write) = match ins.op {
                Op::Structure(form) => (cpu.slot_read(ins.rn.index()), !form.load),
                Op::Ordered(form) => (
                    memory_extensions::address(cpu, &ins, form.offset),
                    form.opc == 0,
                ),
                _ => unsafe { std::hint::unreachable_unchecked() },
            };
            if TAG == 60 {
                if data.declined(address, false) {
                    become tail_checked::<50, false>(
                        c, i, start, s, rem, generation, kind, left, right,
                    );
                }
                become tail_read_op::<60>(c, i, start, s, rem, generation, kind, left, right);
            }
            if data.declined(address, write) {
                become tail_checked::<TAG, false>(
                    c, i, start, s, rem, generation, kind, left, right,
                );
            }
            become tail_checked::<TAG, true>(c, i, start, s, rem, generation, kind, left, right);
        }
        trace_next!(c, i.wrapping_add(1), start, s, rem, generation, flags)
    }
    if matches!(TAG, 46..=48) {
        let ins = unsafe { (*i).expand::<TAG>(0) };
        let completed = match ins.op {
            Op::FloatScalar(form) => floating::scalar_fast(cpu, &ins, form),
            Op::FloatCompare(form) => floating::compare_fast(cpu, &ins, form, &mut flags),
            Op::FloatConvert(form) => floating::convert_fast(cpu, &ins, form),
            _ => unsafe { std::hint::unreachable_unchecked() },
        };
        if completed.is_none() {
            become tail_checked::<TAG, false>(c, i, start, s, rem, generation, kind, left, right);
        }
        trace_next!(c, i.wrapping_add(1), start, s, rem, generation, flags)
    }
    if TAG == 44 {
        let ins = unsafe { (*i).expand::<44>(0) };
        let Op::SystemRead(register) = ins.op else {
            unsafe { std::hint::unreachable_unchecked() }
        };
        if matches!(register, 4 | 7) {
            become tail_checked::<44, false>(c, i, start, s, rem, generation, kind, left, right);
        }
        let value = extensions::system_value::<false>(cpu, &flags, register);
        cpu.slot_write(ins.rd.index(), value);
        trace_next!(c, i.wrapping_add(1), start, s, rem, generation, flags)
    }
    if TAG == 11 {
        let ins = unsafe { (*i).expand::<11>(0) };
        let Op::Select { condition, .. } = ins.op else {
            unsafe { std::hint::unreachable_unchecked() }
        };
        if flags.condition(condition as u32) {
            become tail_select::<true>(c, i, start, s, rem, generation, kind, left, right);
        } else {
            become tail_select::<false>(c, i, start, s, rem, generation, kind, left, right);
        }
    }
    let current_pc = pc(state, i);
    let ins = unsafe { (*i).expand::<TAG>(0) };
    let remaining = u64::MAX;
    let (count, target) = result!(
        cpu.execute_decoded::<PureMemory, TAG>(
            &ins,
            &mut PureMemory,
            remaining,
            &mut flags,
            current_pc
        ),
        cpu,
        state,
        i,
        start,
        flags,
        current_pc
    );
    let after = i.wrapping_add(count as usize);
    if matches!(TAG, 7 | 17..=21 | 26) && target != current_pc.wrapping_add(count * 4) {
        let (kind, left, right) = flags.parts();
        boundary!(c, after, start, s, rem, kind, left, right, target);
    }
    trace_next!(c, after, start, s, rem, generation, flags)
}
#[inline(never)]
extern "rust-preserve-none" fn tail_flags_branch<const TAG: usize>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_>,
    rem: u64,
    generation: u16,
    kind: u32,
    left: u64,
    right: u64,
) -> TailExit {
    let mut flags = ConditionFlags::from_parts(kind, left, right);
    let ins = unsafe { (*i).expand::<TAG>(0) };
    let cpu = unsafe { &mut *c };
    // This fast entry has ample credit; both fused words fit before the page
    // sentinel. Exact final credit still uses execute_pure_cold.
    let _ = cpu.execute_decoded::<PureMemory, TAG>(&ins, &mut PureMemory, 0, &mut flags, 0);
    let (kind, left, right) = flags.parts();
    let (condition, offset) = match ins.op {
        Op::FlagsBranch {
            condition, offset, ..
        } => (condition, offset),
        Op::TestFlagsBranch(form) => (form.condition, form.offset),
        _ => unsafe { std::hint::unreachable_unchecked() },
    };
    if flags.condition(condition as u32) {
        let state = unsafe { &*s };
        boundary!(
            c,
            i.wrapping_add(2),
            start,
            s,
            rem,
            kind,
            left,
            right,
            pc(state, i).wrapping_add(4).wrapping_add(offset)
        );
    }
    trace_next!(c, i.wrapping_add(2), start, s, rem, generation, flags)
}
#[inline(never)]
extern "rust-preserve-none" fn tail_select<const CHOOSE_LEFT: bool>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_>,
    rem: u64,
    generation: u16,
    kind: u32,
    left: u64,
    right: u64,
) -> TailExit {
    let cpu = unsafe { &mut *c };
    let ins = unsafe { (*i).expand::<11>(0) };
    let Op::Select {
        invert, increment, ..
    } = ins.op
    else {
        unsafe { std::hint::unreachable_unchecked() }
    };
    let value = if CHOOSE_LEFT {
        cpu.slot_read(ins.rn.index())
    } else {
        let value = cpu.slot_read(ins.rm.index());
        let value = if invert { !value } else { value };
        value.wrapping_add(increment as u64)
    };
    cpu.slot_put(ins.rd.index(), value, ins.wide, false);
    let flags = ConditionFlags::from_parts(kind, left, right);
    trace_next!(c, i.wrapping_add(1), start, s, rem, generation, flags)
}
#[inline(never)]
extern "rust-preserve-none" fn tail_boundary(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_>,
    rem: u64,
    generation: u16,
    kind: u32,
    left: u64,
    right: u64,
) -> TailExit {
    let target = i.addr() as u64;
    let state = unsafe { &mut *s };
    let cpu = unsafe { &mut *c };
    let count = generation as u64;
    state.retired = state.retired.wrapping_add(count);
    let next_rem = rem.saturating_sub(count);
    let flags = ConditionFlags::from_parts(kind, left, right);
    let external = target & !4095 != unsafe { (*state.page).base };
    let backward = target <= pc(state, start).wrapping_sub(4);
    if (!state.cooperative || backward || external) && count >= rem {
        cpu.pc = target;
        cpu.condition_flags = flags;
        return TailExit::Stop(SliceOutcome::Yield {
            instructions: state.retired,
        });
    }
    if target & 3 != 0 {
        cpu.pc = target;
        cpu.condition_flags = flags;
        return TailExit::Page(state.retired);
    }
    if external {
        become tail_external(c, i, start, s, next_rem, 0, kind, left, right);
    }
    let generation = unsafe { (*state.page).generation };
    let next = state.origin.wrapping_add((target as usize & 4095) / 4);
    if !state.cooperative && next_rem < 1024 {
        become tail_exact_drain(c, next, next, s, next_rem, generation, kind, left, right);
    }
    // New trace starts after settling the taken branch. Forward-only production
    // traces need no credit test; the page sentinel bounds every such run.
    let start = next;
    let rem = next_rem;
    trace_next!(c, next, start, s, rem, generation, flags)
}
#[cold]
#[inline(never)]
extern "rust-preserve-none" fn tail_external(
    c: *mut Cpu,
    i: *const CompactInst,
    _start: *const CompactInst,
    s: *mut State<'_>,
    rem: u64,
    _generation: u16,
    kind: u32,
    left: u64,
    right: u64,
) -> TailExit {
    let target = i.addr() as u64;
    let state = unsafe { &mut *s };
    let cpu = unsafe { &mut *c };
    let flags = ConditionFlags::from_parts(kind, left, right);
    if let Some(data) = state.data {
        data.before_checked();
    }
    // Keep indices, not persistent raw pointers: a normal cache lookup can
    // reborrow/reuse any CodePage. Derive a fresh pointer only after its tag
    // and the canonical instruction identity have matched. All entries in
    // this per-run table were selected with the same execution options.
    let hot = hot_slot(target);
    let slot = state.hot[hot];
    let hit = if slot != u16::MAX {
        let checked = unsafe { (state.ops.identity)(state.memory) };
        state.cache.slots[slot as usize]
            .as_deref_mut()
            .and_then(|page| {
                if page.base == target & !4095 && page.checked == checked {
                    page.adopt_shared();
                    Some(std::ptr::from_mut(page))
                } else {
                    None
                }
            })
    } else {
        None
    };
    if let Some(page) = hit {
        state.cache.recent[slot as usize / WAYS] = (slot as usize % WAYS) as u8;
        state.cache.stats.lookups += 1;
        state.page = page;
    } else {
        // Settle the old trace before the cache can evict its page. Misses
        // retain the original execute-permission/page-identity checks.
        match unsafe {
            (state.ops.page)(
                state.memory,
                state.cache,
                target,
                state.data.is_some(),
                cpu.execution.interpreter_cached_extensions,
                cpu.execution.interpreter_fusion,
            )
        } {
            Ok(page) => {
                state.page = page;
                state.hot[hot] = state.cache.last_slot;
            }
            Err(error) => {
                cpu.pc = target;
                cpu.condition_flags = flags;
                return TailExit::Stop(
                    cpu.slice_fault(CpuFault::Memory { pc: target, error }, state.retired),
                );
            }
        }
    }
    state.origin = unsafe { (&*state.page).instructions.as_ptr() };
    let generation = unsafe { (*state.page).generation };
    let next = state.origin.wrapping_add((target as usize & 4095) / 4);
    if !state.cooperative && rem < 1024 {
        become tail_exact_drain(c, next, next, s, rem, generation, kind, left, right);
    }
    trace_next!(c, next, next, s, rem, generation, flags)
}
#[cold]
#[inline(never)]
extern "rust-preserve-none" fn tail_end(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_>,
    rem: u64,
    _generation: u16,
    kind: u32,
    left: u64,
    right: u64,
) -> TailExit {
    let state = unsafe { &*s };
    let target = unsafe { (*state.page).base }.wrapping_add(4096);
    boundary!(c, i, start, s, rem, kind, left, right, target);
}
#[cold]
#[inline(never)]
extern "rust-preserve-none" fn tail_decode(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_>,
    rem: u64,
    generation: u16,
    kind: u32,
    left: u64,
    right: u64,
) -> TailExit {
    let state = unsafe { &mut *s };
    let cpu = unsafe { &mut *c };
    let current_pc = pc(state, i);
    let slot = (current_pc as usize & 4095) / 4;
    if let Some(data) = state.data {
        data.before_checked();
    }
    if let Err(error) = unsafe {
        (state.ops.decode)(
            state.memory,
            &mut *state.page,
            slot,
            current_pc,
            &mut state.cache.stats,
        )
    } {
        cpu.pc = current_pc;
        cpu.condition_flags = ConditionFlags::from_parts(kind, left, right);
        return TailExit::Stop(cpu.slice_fault(
            CpuFault::Memory {
                pc: current_pc,
                error,
            },
            state.retired + trace_len(i, start),
        ));
    }
    // A shared immutable publication may replace this worker's local rows.
    // Settle old pointers before dropping that allocation and starting anew.
    if unsafe { (*state.page).sharing.as_ref() }.is_some_and(|ticket| ticket.rows.get().is_some()) {
        let count = trace_len(i, start);
        state.retired = state.retired.wrapping_add(count);
        let rem = rem.saturating_sub(count);
        unsafe {
            (*state.page).adopt_shared();
        }
        state.origin = unsafe { (&*state.page).instructions.as_ptr() };
        let generation = unsafe { (*state.page).generation };
        let next = state.origin.wrapping_add(slot);
        if !state.cooperative && rem < 1024 {
            become tail_exact_drain(c, next, next, s, rem, generation, kind, left, right);
        }
        let flags = ConditionFlags::from_parts(kind, left, right);
        trace_next!(c, next, next, s, rem, generation, flags)
    }
    // Refresh the byte-access grant after the cold mutable code-page borrow.
    let next = state.origin.wrapping_add(slot);
    let flags = ConditionFlags::from_parts(kind, left, right);
    trace_next!(c, next, start, s, rem, generation, flags)
}
// Separate tail entries keep guarded-reader buffers and ordinary Rust calls out
// of the anonymous/raw hot handlers' register allocation and stack frames.
#[inline(never)]
extern "rust-preserve-none" fn tail_read_op<const TAG: usize>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_>,
    rem: u64,
    generation: u16,
    kind: u32,
    left: u64,
    right: u64,
) -> TailExit {
    let state = unsafe { &mut *s };
    let cpu = unsafe { &mut *c };
    let ins = unsafe { (*i).expand::<TAG>(0) };
    let data = unsafe { state.data.unwrap_unchecked() };
    let flags = ConditionFlags::from_parts(kind, left, right);
    let (done, count, target) = match ins.op {
        Op::LoadBranch(form) => {
            let value = fusion::load_fast::<true>(cpu, &ins, form, data);
            let target = value
                .filter(|&v| fusion::load_taken(v, form))
                .map(|_| pc(state, i).wrapping_add(4).wrapping_add(form.branch));
            (value.is_some(), 2, target)
        }
        Op::Pair2(form) => (
            fusion::pair_fast::<true>(cpu, &ins, form, data).is_some(),
            2,
            None,
        ),
        Op::Structure(form) => (
            memory_extensions::structure_fast::<true, true>(cpu, &ins, form, data).is_some(),
            1,
            None,
        ),
        _ => unsafe { std::hint::unreachable_unchecked() },
    };
    if !done {
        if TAG == 60 {
            become tail_checked::<50, true>(c, i, start, s, rem, generation, kind, left, right);
        }
        become tail_checked::<TAG, true>(c, i, start, s, rem, generation, kind, left, right);
    }
    if let Some(target) = target {
        boundary!(
            c,
            i.wrapping_add(count),
            start,
            s,
            rem,
            kind,
            left,
            right,
            target
        );
    }
    trace_next!(c, i.wrapping_add(count), start, s, rem, generation, flags)
}
#[inline(never)]
extern "rust-preserve-none" fn tail_memory<
    const N: usize,
    const WRITE: bool,
    const READER: bool,
>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_>,
    rem: u64,
    generation: u16,
    kind: u32,
    left: u64,
    right: u64,
) -> TailExit {
    let state = unsafe { &mut *s };
    let cpu = unsafe { &mut *c };
    let flags = ConditionFlags::from_parts(kind, left, right);
    let ins = unsafe { &(*i).expand::<22>(0) };
    let Op::MemoryImmediate { opc, vector, .. } = ins.op else {
        // SAFETY: only MemoryImmediate dispatch selects this handler.
        unsafe { std::hint::unreachable_unchecked() }
    };
    let (address, writeback) = memory_address(cpu, ins);
    // This handler is selected only by the enabled, loan-owning table.
    let data = unsafe { state.data.unwrap_unchecked() };
    let cached = if READER {
        match data.with_read(address, N, |pointer| unsafe {
            if N == 16 || vector {
                load_vector::<N>(pointer, cpu.vectors.as_mut_ptr().add(ins.rd.index()));
                0
            } else {
                load_value::<N>(pointer.cast_mut())
            }
        }) {
            Some(value) => value,
            None => {
                become tail_checked::<22, true>(c, i, start, s, rem, generation, kind, left, right)
            }
        }
    } else {
        0
    };
    let pointer = if READER {
        std::ptr::null_mut()
    } else if let Some(pointer) = data.lookup::<N, WRITE>(address) {
        pointer
    } else {
        if data.declined(address, WRITE) {
            become tail_checked::<22, false>(c, i, start, s, rem, generation, kind, left, right)
        }
        if !WRITE {
            become tail_memory::<N, false, true>(c, i, start, s, rem, generation, kind, left, right)
        }
        become tail_checked::<22, true>(c, i, start, s, rem, generation, kind, left, right)
    };
    let rd = ins.rd.index();
    if WRITE {
        let value = if N == 16 || vector {
            unsafe { *cpu.vectors.get_unchecked(rd) }
        } else {
            cpu.slot_read(rd) as u128
        };
        unsafe { store_value::<N>(pointer, value) };
    } else {
        let raw = if READER {
            cached
        } else {
            unsafe { load_value::<N>(pointer) }
        };
        if N == 16 || vector {
            unsafe {
                if !READER {
                    *cpu.vectors.get_unchecked_mut(rd) = raw;
                }
            }
        } else {
            let value = if opc >= 2 {
                sign_extend(raw as u64, N as u32 * 8)
            } else {
                raw as u64
            };
            cpu.slot_write(rd, if opc == 3 { value as u32 as u64 } else { value });
        }
    }
    if let Some(value) = writeback {
        cpu.slot_put(ins.rn.index(), value, true, true);
    }
    trace_next!(c, i.wrapping_add(1), start, s, rem, generation, flags)
}
#[inline(never)]
extern "rust-preserve-none" fn tail_pair<const N: usize, const WRITE: bool, const READER: bool>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_>,
    rem: u64,
    generation: u16,
    kind: u32,
    left: u64,
    right: u64,
) -> TailExit {
    let state = unsafe { &mut *s };
    let cpu = unsafe { &mut *c };
    let flags = ConditionFlags::from_parts(kind, left, right);
    let ins = unsafe { &(*i).expand::<23>(0) };
    let Op::Pair {
        second,
        vector,
        signed,
        ..
    } = ins.op
    else {
        // SAFETY: only Pair dispatch selects this handler.
        unsafe { std::hint::unreachable_unchecked() }
    };
    let (address, writeback) = memory_address(cpu, ins);
    let data = unsafe { state.data.unwrap_unchecked() };
    let read = |pointer: *const u8| unsafe {
        match N {
            8 => (
                load_value::<4>(pointer.cast_mut()),
                load_value::<4>(pointer.add(4).cast_mut()),
            ),
            16 => (
                load_value::<8>(pointer.cast_mut()),
                load_value::<8>(pointer.add(8).cast_mut()),
            ),
            32 => (
                load_value::<16>(pointer.cast_mut()),
                load_value::<16>(pointer.add(16).cast_mut()),
            ),
            _ => std::hint::unreachable_unchecked(),
        }
    };
    let cached = if READER {
        match data.with_read(address, N, |pointer| unsafe {
            if N == 32 || vector {
                let first = cpu.vectors.as_mut_ptr().add(ins.rd.index());
                let other = cpu.vectors.as_mut_ptr().add(second.index());
                match N {
                    8 => {
                        load_vector::<4>(pointer, first);
                        load_vector::<4>(pointer.add(4), other);
                    }
                    16 => {
                        load_vector::<8>(pointer, first);
                        load_vector::<8>(pointer.add(8), other);
                    }
                    32 => {
                        load_vector::<16>(pointer, first);
                        load_vector::<16>(pointer.add(16), other);
                    }
                    _ => std::hint::unreachable_unchecked(),
                }
                (0, 0)
            } else {
                read(pointer)
            }
        }) {
            Some(values) => values,
            None => {
                become tail_checked::<23, true>(c, i, start, s, rem, generation, kind, left, right)
            }
        }
    } else {
        (0, 0)
    };
    let pointer = if READER {
        std::ptr::null_mut()
    } else if let Some(pointer) = data.lookup::<N, WRITE>(address) {
        pointer
    } else {
        if data.declined(address, WRITE) {
            become tail_checked::<23, false>(c, i, start, s, rem, generation, kind, left, right)
        }
        if !WRITE {
            become tail_pair::<N, false, true>(c, i, start, s, rem, generation, kind, left, right)
        }
        become tail_checked::<23, true>(c, i, start, s, rem, generation, kind, left, right)
    };
    let rd = ins.rd.index();
    let second = second.index();
    if WRITE {
        let first = if N == 32 || vector {
            unsafe { *cpu.vectors.get_unchecked(rd) }
        } else {
            cpu.slot_read(rd) as u128
        };
        let other = if N == 32 || vector {
            unsafe { *cpu.vectors.get_unchecked(second) }
        } else {
            cpu.slot_read(second) as u128
        };
        unsafe {
            match N {
                8 => {
                    store_value::<4>(pointer, first);
                    store_value::<4>(pointer.add(4), other);
                }
                16 => {
                    store_value::<8>(pointer, first);
                    store_value::<8>(pointer.add(8), other);
                }
                32 => {
                    store_value::<16>(pointer, first);
                    store_value::<16>(pointer.add(16), other);
                }
                // SAFETY: the static handler tables are selected only for the
                // matching validated private decoded operation/constant width.
                _ => std::hint::unreachable_unchecked(),
            }
        }
    } else {
        let (first, other) = if READER { cached } else { read(pointer) };
        if N == 32 || vector {
            unsafe {
                if !READER {
                    *cpu.vectors.get_unchecked_mut(rd) = first;
                }
            }
            unsafe {
                if !READER {
                    *cpu.vectors.get_unchecked_mut(second) = other;
                }
            }
        } else {
            cpu.slot_write(
                rd,
                if signed {
                    sign_extend(first as u64, 32)
                } else {
                    first as u64
                },
            );
            cpu.slot_write(
                second,
                if signed {
                    sign_extend(other as u64, 32)
                } else {
                    other as u64
                },
            );
        }
    }
    if let Some(value) = writeback {
        cpu.slot_put(ins.rn.index(), value, true, true);
    }
    trace_next!(c, i.wrapping_add(1), start, s, rem, generation, flags)
}

#[cold]
#[inline(never)]
extern "rust-preserve-none" fn tail_checked<const TAG: usize, const FILL: bool>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_>,
    rem: u64,
    generation: u16,
    kind: u32,
    left: u64,
    right: u64,
) -> TailExit {
    let state = unsafe { &mut *s };
    let cpu = unsafe { &mut *c };
    let mut flags = ConditionFlags::from_parts(kind, left, right);
    let current_pc = pc(state, i);
    let slot = (current_pc as usize & 4095) / 4;
    let ins = unsafe {
        (*i).expand::<TAG>(if matches!(TAG, 24 | 25 | 52) {
            (&*state.page).words[slot]
        } else {
            0
        })
    };
    #[cfg(feature = "cache-stats")]
    if TAG == 52 {
        *state.cache.fallback_words.entry(ins.word).or_default() += 1;
    }
    #[cfg(feature = "cache-stats")]
    if matches!(TAG, 24 | 25) {
        state.cache.checked_kinds[TAG - 24] += 1;
    }
    if let Some(data) = state.data {
        if TAG == 25 {
            data.clear();
        } else if matches!(TAG, 22 | 23 | 24 | 50 | 51 | 54 | 55)
            || matches!(ins.op, Op::FallbackPure { memory: true, .. })
        {
            data.before_checked();
        }
    }
    let remaining = if state.cooperative {
        u64::MAX
    } else {
        rem.wrapping_sub(trace_len(i, start))
    };
    let loan = if FILL {
        match ins.op {
            Op::MemoryImmediate {
                size, opc, vector, ..
            } => (
                memory_address(cpu, &ins).0,
                if vector { opc & 1 == 0 } else { opc == 0 },
                size as usize,
            ),
            Op::Pair { size, load, .. } => (memory_address(cpu, &ins).0, !load, size as usize * 2),
            Op::LoadBranch(form) => (
                cpu.slot_read(ins.rn.index()).wrapping_add(form.offset),
                false,
                form.size as usize,
            ),
            Op::Pair2(form) => (
                cpu.slot_read(ins.rn.index()).wrapping_add(if form.post() {
                    0
                } else {
                    form.offset
                }),
                !form.load(),
                16,
            ),
            Op::Structure(form) => (
                cpu.slot_read(ins.rn.index()),
                !form.load,
                form.bytes as usize * form.vectors as usize,
            ),
            Op::Ordered(form) => (
                memory_extensions::address(cpu, &ins, form.offset),
                form.opc == 0,
                form.size as usize,
            ),
            _ => unsafe { std::hint::unreachable_unchecked() },
        }
    } else {
        (0, false, 0)
    };
    let (count, target) = result!(
        unsafe {
            (state.ops.checked[checked_index(TAG)])(
                cpu,
                &ins,
                state.memory,
                remaining,
                &mut flags,
                current_pc,
            )
        },
        cpu,
        state,
        i,
        start,
        flags,
        current_pc
    );
    if matches!(
        ins.op,
        Op::FallbackPure {
            code_sync: true,
            ..
        }
    ) {
        // ISB/instruction-cache maintenance are real fetch-coherence boundaries.
        // Re-enter the code cache once, rather than querying identity after every
        // otherwise pure fallback instruction.
        cpu.pc = target;
        cpu.condition_flags = flags;
        return TailExit::Page(state.retired + trace_len(i, start) + count);
    }
    if ins.may_write_code()
        && unsafe { (state.ops.identity)(state.memory) } != unsafe { (*state.page).checked }
    {
        cpu.pc = target;
        cpu.condition_flags = flags;
        return TailExit::Page(state.retired + trace_len(i, start) + count);
    }
    if FILL {
        let (address, write, size) = loan;
        // A new LDXR clears write rows. Until its matching SC/CLREX ends the
        // local reservation, every write must keep precise granule invalidation.
        // Whole-page admission would otherwise invalidate unrelated granules or
        // allow a later cached store to bypass this active monitor.
        if size <= (4096 - (address & 4095)) as usize && (!write || cpu.exclusive.size == 0) {
            let data = unsafe { state.data.unwrap_unchecked() };
            if write || !data.has_read(address) {
                let admitted = unsafe { (state.ops.admit)(state.memory, address, write) }
                    .is_some_and(|page| data.admit(page));
                if !admitted {
                    if let Some(reader) = (!write)
                        .then(|| unsafe { (state.ops.read)(state.memory, address) })
                        .flatten()
                    {
                        data.admit_read(address, reader);
                    } else {
                        data.decline(address, write);
                    }
                }
            }
        }
    }
    let after = i.wrapping_add(count as usize);
    // Pure fallbacks include compatibility branches. Only sequential results
    // may stay in the trace; code-sync exits were handled above.
    // TAG 24 is only a PC-relative literal load/prefetch. Like other ordinary
    // loads it preserves stable loans and always continues sequentially.
    if TAG == 25 || (matches!(TAG, 52 | 54) && target != current_pc.wrapping_add(count * 4)) {
        let (kind, left, right) = flags.parts();
        boundary!(c, after, start, s, rem, kind, left, right, target);
    }
    trace_next!(c, after, start, s, rem, generation, flags)
}
// The exact final credit uses this bounded cold loop over the same decoded
// operations, not a second CPU engine. No executable memory is allocated.
#[cold]
#[inline(never)]
extern "rust-preserve-none" fn tail_exact_drain(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_>,
    rem: u64,
    generation: u16,
    kind: u32,
    left: u64,
    right: u64,
) -> TailExit {
    let _ = start;
    let state = unsafe { &mut *s };
    let cpu = unsafe { &mut *c };
    let mut flags = ConditionFlags::from_parts(kind, left, right);
    let mut next_pc = pc(state, i);
    let mut remaining = rem;
    if let Some(data) = state.data {
        data.clear();
    }
    loop {
        cpu.pc = next_pc;
        cpu.condition_flags = flags;
        if remaining == 0 {
            return TailExit::Stop(SliceOutcome::Yield {
                instructions: state.retired,
            });
        }
        if next_pc & !4095 != unsafe { (*state.page).base } || next_pc & 3 != 0 {
            return TailExit::Page(state.retired);
        }
        let slot = (next_pc as usize & 4095) / 4;
        if unsafe { &mut *state.page }.instructions[slot].generation != generation {
            if let Err(error) = unsafe {
                (state.ops.decode)(
                    state.memory,
                    &mut *state.page,
                    slot,
                    next_pc,
                    &mut state.cache.stats,
                )
            } {
                return TailExit::Stop(
                    cpu.slice_fault(CpuFault::Memory { pc: next_pc, error }, state.retired),
                );
            }
        }
        let row = unsafe { &mut *state.page }.instructions[slot];
        let ins = row.expand_cold(unsafe { &*state.page }.words[slot]);
        let i = unsafe { &mut *state.page }
            .instructions
            .as_ptr()
            .wrapping_add(slot);
        let start = i;
        let (count, target) = result!(
            unsafe {
                (state.ops.execute)(
                    cpu,
                    &ins,
                    row.tag,
                    state.memory,
                    remaining,
                    &mut flags,
                    next_pc,
                )
            },
            cpu,
            state,
            i,
            start,
            flags,
            next_pc
        );
        state.retired += count;
        remaining -= count;
        next_pc = target;
        if matches!(
            ins.op,
            Op::FallbackPure {
                code_sync: true,
                ..
            }
        ) || (ins.may_write_code()
            && unsafe { (state.ops.identity)(state.memory) } != unsafe { (*state.page).checked })
        {
            cpu.pc = next_pc;
            cpu.condition_flags = flags;
            if remaining == 0 {
                return TailExit::Stop(SliceOutcome::Yield {
                    instructions: state.retired,
                });
            }
            return TailExit::Page(state.retired);
        }
    }
}
// Only pure const-tag tails use this valid zero-sized provider. Any accidental
// byte operation fails immediately, rather than dereferencing an invalid object.
struct PureMemory;
impl CpuMemory for PureMemory {
    fn mapped_at_or_after(&self, _: u64) -> bool {
        unreachable!("pure tail memory")
    }
    fn read(&self, _: u64, _: &mut [u8]) -> Result<(), trames_memory::MemoryError> {
        unreachable!("pure tail memory")
    }
    fn write(&mut self, _: u64, _: &[u8]) -> Result<(), trames_memory::MemoryError> {
        unreachable!("pure tail memory")
    }
    fn check(
        &self,
        _: u64,
        _: usize,
        _: trames_memory::Access,
    ) -> Result<(), trames_memory::MemoryError> {
        unreachable!("pure tail memory")
    }
    fn check_translation(&self, _: u64) -> Result<(), trames_memory::MemoryError> {
        unreachable!("pure tail memory")
    }
    fn fetch_u32(&self, _: u64) -> Result<u32, trames_memory::MemoryError> {
        unreachable!("pure tail memory")
    }
    fn instruction_identity(&self) -> (u64, u64, u64) {
        unreachable!("pure tail memory")
    }
    fn instruction_page_identity(
        &self,
        _: u64,
    ) -> Result<(u64, u64, u64), trames_memory::MemoryError> {
        unreachable!("pure tail memory")
    }
    fn atomic_update<T>(
        &mut self,
        _: u64,
        _: usize,
        _: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<T, trames_memory::MemoryError> {
        unreachable!("pure tail memory")
    }
    fn exclusive_read(&mut self, _: u64, _: &mut [u8]) -> Result<u128, trames_memory::MemoryError> {
        unreachable!("pure tail memory")
    }
    fn exclusive_write(
        &mut self,
        _: u64,
        _: &[u8],
        _: Option<u128>,
    ) -> Result<bool, trames_memory::MemoryError> {
        unreachable!("pure tail memory")
    }
}
const fn checked_index(tag: usize) -> usize {
    match tag {
        22 => 0,
        23 => 1,
        24 => 2,
        25 => 3,
        44 => 4,
        45 => 5,
        46 => 6,
        47 => 7,
        48 => 8,
        49 => 9,
        50 => 10,
        51 => 11,
        52 => 12,
        54 => 13,
        55 => 14,
        _ => panic!("non-checked tag"),
    }
}
#[inline(never)]
fn execute_cold<M: CpuMemory>(
    cpu: &mut Cpu,
    ins: &Instruction,
    tag: u8,
    memory: &mut M,
    remaining: u64,
    flags: &mut ConditionFlags,
    pc: u64,
) -> CheckedResult {
    let memory = std::ptr::from_mut(memory).cast();
    match tag {
        22 | 28..=37 => unsafe {
            Provider::<M>::checked::<22>(cpu, ins, memory, remaining, flags, pc)
        },
        23 | 38..=43 => unsafe {
            Provider::<M>::checked::<23>(cpu, ins, memory, remaining, flags, pc)
        },
        24 => unsafe { Provider::<M>::checked::<24>(cpu, ins, memory, remaining, flags, pc) },
        25 => unsafe { Provider::<M>::checked::<25>(cpu, ins, memory, remaining, flags, pc) },
        44 => unsafe { Provider::<M>::checked::<44>(cpu, ins, memory, remaining, flags, pc) },
        45 => unsafe { Provider::<M>::checked::<45>(cpu, ins, memory, remaining, flags, pc) },
        46 => unsafe { Provider::<M>::checked::<46>(cpu, ins, memory, remaining, flags, pc) },
        47 => unsafe { Provider::<M>::checked::<47>(cpu, ins, memory, remaining, flags, pc) },
        48 => unsafe { Provider::<M>::checked::<48>(cpu, ins, memory, remaining, flags, pc) },
        49 => unsafe { Provider::<M>::checked::<49>(cpu, ins, memory, remaining, flags, pc) },
        50 | 57 | 60 => unsafe {
            Provider::<M>::checked::<50>(cpu, ins, memory, remaining, flags, pc)
        },
        51 | 56 => unsafe { Provider::<M>::checked::<51>(cpu, ins, memory, remaining, flags, pc) },
        52 => unsafe { Provider::<M>::checked::<52>(cpu, ins, memory, remaining, flags, pc) },
        54 | 58 => unsafe { Provider::<M>::checked::<54>(cpu, ins, memory, remaining, flags, pc) },
        55 | 59 => unsafe { Provider::<M>::checked::<55>(cpu, ins, memory, remaining, flags, pc) },
        _ => execute_pure_cold(cpu, ins, tag, remaining, flags, pc),
    }
}
// Exact-credit pure operations share one body too, rather than re-emitting the
// arithmetic switch for each actual byte provider.
#[inline(never)]
fn execute_pure_cold(
    cpu: &mut Cpu,
    ins: &Instruction,
    tag: u8,
    remaining: u64,
    flags: &mut ConditionFlags,
    pc: u64,
) -> CheckedResult {
    match tag {
        0 => cpu.execute_decoded::<PureMemory, 0>(ins, &mut PureMemory, remaining, flags, pc),
        1 => cpu.execute_decoded::<PureMemory, 1>(ins, &mut PureMemory, remaining, flags, pc),
        2 | 61 => cpu.execute_decoded::<PureMemory, 2>(ins, &mut PureMemory, remaining, flags, pc),
        3 => cpu.execute_decoded::<PureMemory, 3>(ins, &mut PureMemory, remaining, flags, pc),
        4 => cpu.execute_decoded::<PureMemory, 4>(ins, &mut PureMemory, remaining, flags, pc),
        5 => cpu.execute_decoded::<PureMemory, 5>(ins, &mut PureMemory, remaining, flags, pc),
        6 => cpu.execute_decoded::<PureMemory, 6>(ins, &mut PureMemory, remaining, flags, pc),
        7 => cpu.execute_decoded::<PureMemory, 7>(ins, &mut PureMemory, remaining, flags, pc),
        8 => cpu.execute_decoded::<PureMemory, 8>(ins, &mut PureMemory, remaining, flags, pc),
        9 => cpu.execute_decoded::<PureMemory, 9>(ins, &mut PureMemory, remaining, flags, pc),
        10 => cpu.execute_decoded::<PureMemory, 10>(ins, &mut PureMemory, remaining, flags, pc),
        11 => cpu.execute_decoded::<PureMemory, 11>(ins, &mut PureMemory, remaining, flags, pc),
        12 => cpu.execute_decoded::<PureMemory, 12>(ins, &mut PureMemory, remaining, flags, pc),
        13 => cpu.execute_decoded::<PureMemory, 13>(ins, &mut PureMemory, remaining, flags, pc),
        14 => cpu.execute_decoded::<PureMemory, 14>(ins, &mut PureMemory, remaining, flags, pc),
        15 => cpu.execute_decoded::<PureMemory, 15>(ins, &mut PureMemory, remaining, flags, pc),
        16 => cpu.execute_decoded::<PureMemory, 16>(ins, &mut PureMemory, remaining, flags, pc),
        17 => cpu.execute_decoded::<PureMemory, 17>(ins, &mut PureMemory, remaining, flags, pc),
        18 => cpu.execute_decoded::<PureMemory, 18>(ins, &mut PureMemory, remaining, flags, pc),
        19 => cpu.execute_decoded::<PureMemory, 19>(ins, &mut PureMemory, remaining, flags, pc),
        20 => cpu.execute_decoded::<PureMemory, 20>(ins, &mut PureMemory, remaining, flags, pc),
        21 => cpu.execute_decoded::<PureMemory, 21>(ins, &mut PureMemory, remaining, flags, pc),
        26 => cpu.execute_decoded::<PureMemory, 26>(ins, &mut PureMemory, remaining, flags, pc),
        27 => cpu.execute_decoded::<PureMemory, 27>(ins, &mut PureMemory, remaining, flags, pc),
        53 => cpu.execute_decoded::<PureMemory, 53>(ins, &mut PureMemory, remaining, flags, pc),
        _ => unreachable!("invalid cold pure tag"),
    }
}
