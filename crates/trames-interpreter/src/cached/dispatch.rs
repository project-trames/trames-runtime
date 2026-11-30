// SPDX-License-Identifier: GPL-3.0-or-later
//! One static interpreter dispatcher: sequential pointers count the open trace.
use super::compact::PAGE_END;
use super::*;
pub(super) enum TailExit {
    Page(u64),
    Stop(SliceOutcome),
}
struct State<'a, M: CpuMemory> {
    memory: &'a mut M,
    page: &'a mut CodePage,
    stats: &'a mut super::super::DecodeStats,
    data: Option<&'a DataTlb>,
    retired: u64,
    cooperative: bool,
}
// Raw CPU/row pointers are confined to this synchronous call. State holds no
// competing Cpu reference; no pointer is retained on return or across slices.
pub(super) fn run<M: CpuMemory>(
    cpu: &mut Cpu,
    memory: &mut M,
    page: &mut CodePage,
    stats: &mut super::super::DecodeStats,
    quota: (u64, u64),
    data: Option<&DataTlb>,
    cooperative: bool,
) -> TailExit {
    let (credit, retired) = quota;
    let slot = (cpu.pc as usize & 4095) / 4;
    let inst = page.instructions.as_mut_ptr().wrapping_add(slot);
    let generation = page.generation;
    let (kind, left, right) = cpu.condition_flags.parts();
    let mut state = State {
        memory,
        page,
        stats,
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
fn trace_len(inst: *const CompactInst, start: *const CompactInst) -> u64 {
    // Both pointers denote rows of the same live 1025-slot allocation.
    (inst.addr().wrapping_sub(start.addr()) >> 4) as u64
}
#[inline(always)]
fn pc<M: CpuMemory>(state: &State<'_, M>, inst: *const CompactInst) -> u64 {
    state
        .page
        .base
        .wrapping_add(trace_len(inst, state.page.instructions.as_ptr()) * 4)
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
        match row.tag {
            0 => become tail_op::<M, 0>($c, next, $start, $s, $rem, $gen, kind, left, right),
            1 => become tail_op::<M, 1>($c, next, $start, $s, $rem, $gen, kind, left, right),
            2 => become tail_op::<M, 2>($c, next, $start, $s, $rem, $gen, kind, left, right),
            3 => become tail_op::<M, 3>($c, next, $start, $s, $rem, $gen, kind, left, right),
            4 => become tail_op::<M, 4>($c, next, $start, $s, $rem, $gen, kind, left, right),
            5 => become tail_op::<M, 5>($c, next, $start, $s, $rem, $gen, kind, left, right),
            6 => become tail_op::<M, 6>($c, next, $start, $s, $rem, $gen, kind, left, right),
            7 => become tail_op::<M, 7>($c, next, $start, $s, $rem, $gen, kind, left, right),
            8 => become tail_op::<M, 8>($c, next, $start, $s, $rem, $gen, kind, left, right),
            9 => become tail_op::<M, 9>($c, next, $start, $s, $rem, $gen, kind, left, right),
            10 => become tail_op::<M, 10>($c, next, $start, $s, $rem, $gen, kind, left, right),
            11 => become tail_op::<M, 11>($c, next, $start, $s, $rem, $gen, kind, left, right),
            12 => become tail_op::<M, 12>($c, next, $start, $s, $rem, $gen, kind, left, right),
            13 => become tail_op::<M, 13>($c, next, $start, $s, $rem, $gen, kind, left, right),
            14 => become tail_op::<M, 14>($c, next, $start, $s, $rem, $gen, kind, left, right),
            15 => become tail_op::<M, 15>($c, next, $start, $s, $rem, $gen, kind, left, right),
            16 => become tail_op::<M, 16>($c, next, $start, $s, $rem, $gen, kind, left, right),
            17 => become tail_op::<M, 17>($c, next, $start, $s, $rem, $gen, kind, left, right),
            18 => become tail_op::<M, 18>($c, next, $start, $s, $rem, $gen, kind, left, right),
            19 => become tail_op::<M, 19>($c, next, $start, $s, $rem, $gen, kind, left, right),
            20 => become tail_op::<M, 20>($c, next, $start, $s, $rem, $gen, kind, left, right),
            21 => become tail_op::<M, 21>($c, next, $start, $s, $rem, $gen, kind, left, right),
            22 => {
                become tail_checked::<M, 22, false>(
                    $c, next, $start, $s, $rem, $gen, kind, left, right,
                )
            }
            23 => {
                become tail_checked::<M, 23, false>(
                    $c, next, $start, $s, $rem, $gen, kind, left, right,
                )
            }
            24 => {
                become tail_checked::<M, 24, false>(
                    $c, next, $start, $s, $rem, $gen, kind, left, right,
                )
            }
            25 => {
                become tail_checked::<M, 25, false>(
                    $c, next, $start, $s, $rem, $gen, kind, left, right,
                )
            }
            26 => become tail_op::<M, 26>($c, next, $start, $s, $rem, $gen, kind, left, right),
            27 => become tail_op::<M, 27>($c, next, $start, $s, $rem, $gen, kind, left, right),
            28 => {
                become tail_memory::<M, 1, false>(
                    $c, next, $start, $s, $rem, $gen, kind, left, right,
                )
            }
            29 => {
                become tail_memory::<M, 2, false>(
                    $c, next, $start, $s, $rem, $gen, kind, left, right,
                )
            }
            30 => {
                become tail_memory::<M, 4, false>(
                    $c, next, $start, $s, $rem, $gen, kind, left, right,
                )
            }
            31 => {
                become tail_memory::<M, 8, false>(
                    $c, next, $start, $s, $rem, $gen, kind, left, right,
                )
            }
            32 => {
                become tail_memory::<M, 16, false>(
                    $c, next, $start, $s, $rem, $gen, kind, left, right,
                )
            }
            33 => {
                become tail_memory::<M, 1, true>(
                    $c, next, $start, $s, $rem, $gen, kind, left, right,
                )
            }
            34 => {
                become tail_memory::<M, 2, true>(
                    $c, next, $start, $s, $rem, $gen, kind, left, right,
                )
            }
            35 => {
                become tail_memory::<M, 4, true>(
                    $c, next, $start, $s, $rem, $gen, kind, left, right,
                )
            }
            36 => {
                become tail_memory::<M, 8, true>(
                    $c, next, $start, $s, $rem, $gen, kind, left, right,
                )
            }
            37 => {
                become tail_memory::<M, 16, true>(
                    $c, next, $start, $s, $rem, $gen, kind, left, right,
                )
            }
            38 => {
                become tail_pair::<M, 8, false>($c, next, $start, $s, $rem, $gen, kind, left, right)
            }
            39 => {
                become tail_pair::<M, 16, false>(
                    $c, next, $start, $s, $rem, $gen, kind, left, right,
                )
            }
            40 => {
                become tail_pair::<M, 32, false>(
                    $c, next, $start, $s, $rem, $gen, kind, left, right,
                )
            }
            41 => {
                become tail_pair::<M, 8, true>($c, next, $start, $s, $rem, $gen, kind, left, right)
            }
            42 => {
                become tail_pair::<M, 16, true>($c, next, $start, $s, $rem, $gen, kind, left, right)
            }
            43 => {
                become tail_pair::<M, 32, true>($c, next, $start, $s, $rem, $gen, kind, left, right)
            }
            PAGE_END => become tail_end($c, next, $start, $s, $rem, $gen, kind, left, right),
            // SAFETY: only pack/sentinel publish a row after its generation.
            _ => unsafe { std::hint::unreachable_unchecked() },
        }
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
extern "rust-preserve-none" fn tail_enter<M: CpuMemory>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_, M>,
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
extern "rust-preserve-none" fn tail_op<M: CpuMemory, const TAG: usize>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_, M>,
    rem: u64,
    generation: u16,
    kind: u32,
    left: u64,
    right: u64,
) -> TailExit {
    let state = unsafe { &mut *s };
    let cpu = unsafe { &mut *c };
    let mut flags = ConditionFlags::from_parts(kind, left, right);
    if TAG == 7 {
        let ins = unsafe { (*i).expand::<7>(0) };
        // A fast trace begins with >=1024 exact credit (or cooperative credit).
        // A fused row cannot occupy the last page slot, so both words fit.
        // Produce flags first; the separate tail consumes the branch condition.
        let _ = cpu.execute_decoded::<M, 7>(&ins, state.memory, 0, &mut flags, 0);
        let (kind, left, right) = flags.parts();
        become tail_flags_branch(c, i, start, s, rem, generation, kind, left, right);
    }
    if TAG == 11 {
        let ins = unsafe { (*i).expand::<11>(0) };
        let Op::Select { condition, .. } = ins.op else {
            unsafe { std::hint::unreachable_unchecked() }
        };
        if flags.condition(condition as u32) {
            become tail_select::<M, true>(c, i, start, s, rem, generation, kind, left, right);
        } else {
            become tail_select::<M, false>(c, i, start, s, rem, generation, kind, left, right);
        }
    }
    let current_pc = pc(state, i);
    let ins = unsafe { (*i).expand::<TAG>(0) };
    let remaining = u64::MAX;
    let (count, target) = result!(
        cpu.execute_decoded::<M, TAG>(&ins, state.memory, remaining, &mut flags, current_pc),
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
        cpu.pc = target;
        become tail_boundary(c, after, start, s, rem, generation, kind, left, right);
    }
    trace_next!(c, after, start, s, rem, generation, flags)
}
#[inline(never)]
extern "rust-preserve-none" fn tail_flags_branch<M: CpuMemory>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_, M>,
    rem: u64,
    generation: u16,
    kind: u32,
    left: u64,
    right: u64,
) -> TailExit {
    let flags = ConditionFlags::from_parts(kind, left, right);
    let ins = unsafe { (*i).expand::<7>(0) };
    let Op::FlagsBranch {
        condition, offset, ..
    } = ins.op
    else {
        unsafe { std::hint::unreachable_unchecked() }
    };
    if flags.condition(condition as u32) {
        let state = unsafe { &*s };
        unsafe {
            (*c).pc = pc(state, i).wrapping_add(4).wrapping_add(offset);
        }
        become tail_boundary(
            c,
            i.wrapping_add(2),
            start,
            s,
            rem,
            generation,
            kind,
            left,
            right,
        );
    }
    trace_next!(c, i.wrapping_add(2), start, s, rem, generation, flags)
}
#[inline(never)]
extern "rust-preserve-none" fn tail_select<M: CpuMemory, const CHOOSE_LEFT: bool>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_, M>,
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
#[cold]
#[inline(never)]
extern "rust-preserve-none" fn tail_boundary<M: CpuMemory>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_, M>,
    rem: u64,
    generation: u16,
    kind: u32,
    left: u64,
    right: u64,
) -> TailExit {
    let target = unsafe { (*c).pc };
    let state = unsafe { &mut *s };
    let cpu = unsafe { &mut *c };
    let count = trace_len(i, start);
    state.retired = state.retired.wrapping_add(count);
    let next_rem = rem.saturating_sub(count);
    let flags = ConditionFlags::from_parts(kind, left, right);
    let external = target & !4095 != state.page.base;
    let backward = target <= pc(state, i).wrapping_sub(4);
    if (!state.cooperative || backward || external) && count >= rem {
        cpu.pc = target;
        cpu.condition_flags = flags;
        return TailExit::Stop(SliceOutcome::Yield {
            instructions: state.retired,
        });
    }
    if external || target & 3 != 0 {
        cpu.pc = target;
        cpu.condition_flags = flags;
        return TailExit::Page(state.retired);
    }
    let next = state
        .page
        .instructions
        .as_mut_ptr()
        .wrapping_add((target as usize & 4095) / 4);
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
extern "rust-preserve-none" fn tail_end<M: CpuMemory>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_, M>,
    rem: u64,
    generation: u16,
    kind: u32,
    left: u64,
    right: u64,
) -> TailExit {
    let state = unsafe { &*s };
    let target = state.page.base.wrapping_add(4096);
    unsafe {
        (*c).pc = target;
    }
    become tail_boundary(c, i, start, s, rem, generation, kind, left, right);
}
#[cold]
#[inline(never)]
extern "rust-preserve-none" fn tail_decode<M: CpuMemory>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_, M>,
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
    if let Err(error) = state
        .page
        .decode_slot(state.memory, slot, current_pc, state.stats)
    {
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
    // Refresh the byte-access grant after the cold mutable code-page borrow.
    let next = state.page.instructions.as_mut_ptr().wrapping_add(slot);
    let flags = ConditionFlags::from_parts(kind, left, right);
    trace_next!(c, next, start, s, rem, generation, flags)
}
#[inline(never)]
extern "rust-preserve-none" fn tail_memory<M: CpuMemory, const N: usize, const WRITE: bool>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_, M>,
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
    let Some(pointer) = data.lookup::<N, WRITE>(address) else {
        if data.declined(address, WRITE) {
            become tail_checked::<M, 22, false>(c, i, start, s, rem, generation, kind, left, right)
        }
        become tail_checked::<M, 22, true>(c, i, start, s, rem, generation, kind, left, right)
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
        let raw = unsafe { load_value::<N>(pointer) };
        if N == 16 || vector {
            unsafe {
                *cpu.vectors.get_unchecked_mut(rd) = raw;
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
extern "rust-preserve-none" fn tail_pair<M: CpuMemory, const N: usize, const WRITE: bool>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_, M>,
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
    let Some(pointer) = data.lookup::<N, WRITE>(address) else {
        if data.declined(address, WRITE) {
            become tail_checked::<M, 23, false>(c, i, start, s, rem, generation, kind, left, right)
        }
        become tail_checked::<M, 23, true>(c, i, start, s, rem, generation, kind, left, right)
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
        let (first, other) = unsafe {
            match N {
                8 => (load_value::<4>(pointer), load_value::<4>(pointer.add(4))),
                16 => (load_value::<8>(pointer), load_value::<8>(pointer.add(8))),
                32 => (load_value::<16>(pointer), load_value::<16>(pointer.add(16))),
                // SAFETY: the static handler tables are selected only for the
                // matching validated private decoded operation/constant width.
                _ => std::hint::unreachable_unchecked(),
            }
        };
        if N == 32 || vector {
            unsafe {
                *cpu.vectors.get_unchecked_mut(rd) = first;
            }
            unsafe {
                *cpu.vectors.get_unchecked_mut(second) = other;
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
extern "rust-preserve-none" fn tail_checked<M: CpuMemory, const TAG: usize, const FILL: bool>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_, M>,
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
        (*i).expand::<TAG>(if TAG == 24 || TAG == 25 {
            state.page.words[slot]
        } else {
            0
        })
    };
    if let Some(data) = state.data {
        if TAG == 24 || TAG == 25 {
            data.clear();
        } else {
            data.before_checked();
        }
    }
    let remaining = if state.cooperative {
        u64::MAX
    } else {
        rem.wrapping_sub(trace_len(i, start))
    };
    let loan_address = if FILL { memory_address(cpu, &ins).0 } else { 0 };
    let (count, target) = result!(
        cpu.execute_decoded::<M, TAG>(&ins, state.memory, remaining, &mut flags, current_pc),
        cpu,
        state,
        i,
        start,
        flags,
        current_pc
    );
    if ins.may_write_code() && state.memory.instruction_identity() != state.page.checked {
        cpu.pc = target;
        cpu.condition_flags = flags;
        return TailExit::Page(state.retired + trace_len(i, start) + count);
    }
    if FILL {
        let address = loan_address;
        let (write, size) = match ins.op {
            Op::MemoryImmediate {
                size, opc, vector, ..
            } => (if vector { opc & 1 == 0 } else { opc == 0 }, size as usize),
            Op::Pair { size, load, .. } => (!load, size as usize * 2),
            _ => unsafe { std::hint::unreachable_unchecked() },
        };
        // A new LDXR clears write rows. Until its matching SC/CLREX ends the
        // local reservation, every write must keep precise granule invalidation.
        // Whole-page admission would otherwise invalidate unrelated granules or
        // allow a later cached store to bypass this active monitor.
        if size <= (4096 - (address & 4095)) as usize && (!write || cpu.exclusive.size == 0) {
            let data = unsafe { state.data.unwrap_unchecked() };
            if let Some(page) = unsafe { state.memory.interpreter_page(address, write) } {
                data.admit(page);
            } else {
                data.decline(address, write);
            }
        }
    }
    let after = i.wrapping_add(count as usize);
    if TAG == 24 || TAG == 25 {
        let (kind, left, right) = flags.parts();
        cpu.pc = target;
        become tail_boundary(c, after, start, s, rem, generation, kind, left, right);
    }
    trace_next!(c, after, start, s, rem, generation, flags)
}
// The exact final credit uses this bounded cold loop over the same decoded
// operations, not a second CPU engine. No executable memory is allocated.
#[cold]
#[inline(never)]
extern "rust-preserve-none" fn tail_exact_drain<M: CpuMemory>(
    c: *mut Cpu,
    i: *const CompactInst,
    start: *const CompactInst,
    s: *mut State<'_, M>,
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
        if next_pc & !4095 != state.page.base || next_pc & 3 != 0 {
            return TailExit::Page(state.retired);
        }
        let slot = (next_pc as usize & 4095) / 4;
        if state.page.instructions[slot].generation != generation {
            if let Err(error) = state
                .page
                .decode_slot(state.memory, slot, next_pc, state.stats)
            {
                return TailExit::Stop(
                    cpu.slice_fault(CpuFault::Memory { pc: next_pc, error }, state.retired),
                );
            }
        }
        let row = state.page.instructions[slot];
        let ins = row.expand::<255>(state.page.words[slot]);
        let i = state.page.instructions.as_ptr().wrapping_add(slot);
        let start = i;
        let (count, target) = result!(
            execute_cold(
                cpu,
                &ins,
                row.tag,
                state.memory,
                remaining,
                &mut flags,
                next_pc
            ),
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
        if ins.may_write_code() && state.memory.instruction_identity() != state.page.checked {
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
#[inline(never)]
fn execute_cold<M: CpuMemory>(
    cpu: &mut Cpu,
    ins: &Instruction,
    tag: u8,
    memory: &mut M,
    remaining: u64,
    flags: &mut ConditionFlags,
    pc: u64,
) -> Result<(Event, u64, u64), CpuFault> {
    match tag {
        0 => cpu.execute_decoded::<M, 0>(ins, memory, remaining, flags, pc),
        1 => cpu.execute_decoded::<M, 1>(ins, memory, remaining, flags, pc),
        2 => cpu.execute_decoded::<M, 2>(ins, memory, remaining, flags, pc),
        3 => cpu.execute_decoded::<M, 3>(ins, memory, remaining, flags, pc),
        4 => cpu.execute_decoded::<M, 4>(ins, memory, remaining, flags, pc),
        5 => cpu.execute_decoded::<M, 5>(ins, memory, remaining, flags, pc),
        6 => cpu.execute_decoded::<M, 6>(ins, memory, remaining, flags, pc),
        7 => cpu.execute_decoded::<M, 7>(ins, memory, remaining, flags, pc),
        8 => cpu.execute_decoded::<M, 8>(ins, memory, remaining, flags, pc),
        9 => cpu.execute_decoded::<M, 9>(ins, memory, remaining, flags, pc),
        10 => cpu.execute_decoded::<M, 10>(ins, memory, remaining, flags, pc),
        11 => cpu.execute_decoded::<M, 11>(ins, memory, remaining, flags, pc),
        12 => cpu.execute_decoded::<M, 12>(ins, memory, remaining, flags, pc),
        13 => cpu.execute_decoded::<M, 13>(ins, memory, remaining, flags, pc),
        14 => cpu.execute_decoded::<M, 14>(ins, memory, remaining, flags, pc),
        15 => cpu.execute_decoded::<M, 15>(ins, memory, remaining, flags, pc),
        16 => cpu.execute_decoded::<M, 16>(ins, memory, remaining, flags, pc),
        17 => cpu.execute_decoded::<M, 17>(ins, memory, remaining, flags, pc),
        18 => cpu.execute_decoded::<M, 18>(ins, memory, remaining, flags, pc),
        19 => cpu.execute_decoded::<M, 19>(ins, memory, remaining, flags, pc),
        20 => cpu.execute_decoded::<M, 20>(ins, memory, remaining, flags, pc),
        21 => cpu.execute_decoded::<M, 21>(ins, memory, remaining, flags, pc),
        22 | 28..=37 => cpu.execute_decoded::<M, 22>(ins, memory, remaining, flags, pc),
        23 | 38..=43 => cpu.execute_decoded::<M, 23>(ins, memory, remaining, flags, pc),
        24 => cpu.execute_decoded::<M, 24>(ins, memory, remaining, flags, pc),
        25 => cpu.execute_decoded::<M, 25>(ins, memory, remaining, flags, pc),
        26 => cpu.execute_decoded::<M, 26>(ins, memory, remaining, flags, pc),
        27 => cpu.execute_decoded::<M, 27>(ins, memory, remaining, flags, pc),
        _ => unsafe { std::hint::unreachable_unchecked() },
    }
}
