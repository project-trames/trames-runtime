// SPDX-License-Identifier: GPL-3.0-or-later
mod abi;
mod asm;
mod code_cache;
mod emit;
mod fallback;
mod fastmem;
use super::*;
use abi::Context;
use std::mem::offset_of;

std::arch::global_asm!(include_str!("trampoline.S"),
    host_sp = const offset_of!(Context, host_sp),
    gpr = const offset_of!(Context, gpr),
    sp_guest = const offset_of!(Context, sp_guest),
    membase = const offset_of!(Context, membase),
    nzcv = const offset_of!(Context, nzcv),
    fp_active = const offset_of!(Context, fp_active),
    vectors = const offset_of!(Context, vectors),
    fpcr = const offset_of!(Context, fpcr),
    fpsr = const offset_of!(Context, fpsr),
    host_fpcr = const offset_of!(Context, host_fpcr),
    host_fpsr = const offset_of!(Context, host_fpsr),
);
unsafe extern "C" {
    fn trames_jit2_enter(context: *mut Context, entry: usize);
    fn trames_jit2_leave();
    fn trames_jit2_ensure_fp();
}

#[derive(Default)]
pub struct Engine {
    cache: code_cache::Cache,
    arena: Option<fastmem::Arena>,
    arena_attempted: bool,
}

pub fn run(
    cpu: &mut Cpu,
    engine: &mut super::Engine,
    memory: &mut impl CpuMemory,
    budget: u64,
) -> SliceOutcome {
    let mut retired = 0;
    let mut pending: Option<(u64, u64, bool)> = None;
    if !engine.native.arena_attempted {
        engine.native.arena_attempted = true;
        engine.native.arena = fastmem::Arena::new().ok();
    }
    while retired < budget {
        if engine
            .interrupt
            .as_ref()
            .is_some_and(|stop| stop.0.load(Ordering::Acquire) != 0)
            || engine
                .deadline
                .is_some_and(|d| std::time::Instant::now() >= d)
        {
            break;
        }
        let pc = cpu.inner.pc;
        if engine
            .native
            .arena
            .as_ref()
            .and_then(fastmem::Arena::base)
            .is_none()
        {
            if let Some(outcome) = fallback::step(cpu, engine, memory, &mut retired) {
                return outcome;
            }
            continue;
        }
        // Until page-index invalidation/linking is installed, validate source
        // at every dispatch, including code written through a retained alias.
        // Fetching ahead never reports an unreached fault to the guest.
        let mut words = Vec::with_capacity(64);
        for i in 0..64 {
            match memory.fetch_u32(pc.wrapping_add(i * 4)) {
                Ok(word) => {
                    words.push(word);
                    if emit::ends_block(word) {
                        break;
                    }
                }
                Err(error) if i == 0 => {
                    cpu.fault_retired = retired;
                    return SliceOutcome::Fault(CpuFault::Memory { pc, error });
                }
                Err(_) => break,
            }
        }
        let block = if let Some(block) = engine.native.cache.get(pc, &words) {
            Ok(block)
        } else {
            let translation = emit::compile(pc, &words);
            engine
                .native
                .cache
                .publish(pc, words.clone(), &translation.words, &translation.faults)
        };
        let block = match block {
            Ok(block) => block,
            Err(error) => {
                cpu.fault_retired = retired;
                return SliceOutcome::Fault(CpuFault::Host(format!(
                    "JIT code publication: {error}"
                )));
            }
        };
        let prepared = pending.take();
        if let Some((_, address, write)) = prepared {
            if !engine
                .native
                .arena
                .as_mut()
                .unwrap()
                .project(memory, address, write)
            {
                if let Some(outcome) = fallback::step(cpu, engine, memory, &mut retired) {
                    return outcome;
                }
                continue;
            }
            if engine.statistics {
                engine.stats.fastmem_projections += 1;
            }
        }
        let mut context = Context {
            membase: engine.native.arena.as_ref().unwrap().base().unwrap(),
            pc,
            nzcv: (cpu.inner.nzcv() as u64) << 28,
            sp_guest: cpu.inner.sp(),
            tpidr_el0: cpu.inner.tpidr_el0,
            tpidr2_el0: cpu.inner.tpidr2_el0,
            fpcr: cpu.inner.fpcr as u64,
            fpsr: cpu.inner.fpsr as u64,
            leave: trames_jit2_leave as *const () as usize,
            ensure_fp: trames_jit2_ensure_fp as *const () as usize,
            ..Context::default()
        };
        (context.gpr, context.vectors) = cpu.inner.native_register_pointers();
        // SAFETY: code is validated, immutable RX; Block pins its mapping. The
        // unique CPU borrow stays suspended until assembly saves all registers.
        // No Rust byte references or guest pointers enter generated arithmetic.
        unsafe {
            trames_jit2_enter(&mut context, block.entry);
        }
        engine.native.arena.as_mut().unwrap().clear();
        cpu.inner.pc = context.pc;
        cpu.inner.set_sp(context.sp_guest);
        cpu.inner.set_nzcv((context.nzcv >> 28) as u32);
        cpu.inner.tpidr_el0 = context.tpidr_el0;
        cpu.inner.tpidr2_el0 = context.tpidr2_el0;
        cpu.inner.fpcr = context.fpcr as u32;
        cpu.inner.fpsr = context.fpsr as u32;
        retired += context.retired;
        if engine.statistics {
            engine.stats.native_entries += 1;
            engine.stats.native_instructions += context.retired;
        }
        match context.exit {
            abi::SYSCALL => {
                return SliceOutcome::Syscall {
                    instructions: retired,
                }
            }
            abi::MEMORY | abi::BAIL => {
                if retired >= budget {
                    break;
                }
                if context.exit == abi::MEMORY {
                    if engine.statistics {
                        engine.stats.fastmem_faults += 1;
                    }
                    if prepared.is_none_or(|(site, _, _)| site != context.pc) {
                        let index = ((context.pc - pc) / 4) as usize;
                        let op =
                            emit::MemoryOp::decode(words[index]).expect("registered memory site");
                        pending = Some((context.pc, op.address(&cpu.inner), op.write));
                        continue;
                    }
                }
                if let Some(outcome) = fallback::step(cpu, engine, memory, &mut retired) {
                    return outcome;
                }
            }
            abi::NEXT => (),
            _ => unreachable!("validated exit"),
        }
    }
    SliceOutcome::Yield {
        instructions: retired,
    }
}
