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
        let words = match fetch_words(memory, pc) {
            Ok(words) => words,
            Err(error) => {
                cpu.fault_retired = retired;
                return SliceOutcome::Fault(CpuFault::Memory { pc, error });
            }
        };
        let block = if let Some(block) = engine.native.cache.get(pc, &words) {
            Ok(block)
        } else {
            let batch = compile_batch(&engine.native.cache, memory, pc, &words);
            engine.native.cache.publish_batch(batch)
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
                        let index = fault_source_index(context.pc, pc);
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

fn fault_source_index(pc: u64, block_start: u64) -> usize {
    (pc.wrapping_sub(block_start) / 4) as usize
}

fn fetch_words(memory: &impl CpuMemory, pc: u64) -> Result<Vec<u32>, trames_memory::MemoryError> {
    let mut words = Vec::with_capacity(64);
    for i in 0..64 {
        match memory.fetch_u32(pc.wrapping_add(i * 4)) {
            Ok(word) => {
                words.push(word);
                if emit::ends_block(word) {
                    break;
                }
            }
            Err(error) if i == 0 => return Err(error),
            Err(_) => break,
        }
    }
    Ok(words)
}

fn compile_batch(
    cache: &code_cache::Cache,
    memory: &impl CpuMemory,
    pc: u64,
    words: &[u32],
) -> Vec<code_cache::Compiled> {
    use std::collections::{HashSet, VecDeque};
    let translation = emit::compile(pc, words);
    let limit = cache.publication_size(&translation.words);
    let mut used = code_cache::aligned_bytes(&translation.words);
    let mut pending: VecDeque<_> = translation.successors.iter().copied().collect();
    let mut seen = HashSet::from([pc]);
    let mut fetched = words.len();
    let mut batch = vec![code_cache::Compiled {
        pc,
        source: words.to_vec(),
        translation,
    }];
    // Bounded synchronous lookahead, with no compiler/service thread and no
    // code execution before publication. Unreached fetch faults are discarded.
    // Never precompile an unbounded run of zero/UDF/padding after a real block.
    while batch.len() < 32 && fetched <= 512 - 64 {
        let Some(pc) = pending.pop_front() else {
            break;
        };
        if !seen.insert(pc) {
            continue;
        }
        let Ok(source) = fetch_words(memory, pc) else {
            continue;
        };
        fetched += source.len();
        if cache.get(pc, &source).is_some() {
            continue;
        }
        let translation = emit::compile(pc, &source);
        if translation.translated == 0 {
            continue;
        }
        let bytes = code_cache::aligned_bytes(&translation.words);
        if used + bytes > limit {
            continue;
        }
        used += bytes;
        pending.extend(translation.successors.iter().copied());
        batch.push(code_cache::Compiled {
            pc,
            source,
            translation,
        });
    }
    batch
}

#[cfg(test)]
mod tests {
    use super::*;
    // Linux permits ordinary Rust callees to use x18. Check the actual assembly
    // entry, with no compiler-generated Rust between the two observations.
    // Android must retain the real SCS pointer even in this test wrapper.
    std::arch::global_asm!(r#"
        .text
        .p2align 4
        .global trames_jit2_test_x18
        .hidden trames_jit2_test_x18
        .type trames_jit2_test_x18, %function
    trames_jit2_test_x18:
        hint #34
        stp x18, x30, [sp, #-32]!
        .if {linux}
        mov x18, #0x6818
        .endif
        str x18, [sp, #16]
        bl trames_jit2_enter
        ldr x1, [sp, #16]
        eor x0, x18, x1
        ldp x18, x30, [sp], #32
        ret
        .size trames_jit2_test_x18, .-trames_jit2_test_x18
    "#, linux = const cfg!(target_os = "linux") as u32);
    unsafe extern "C" {
        fn trames_jit2_test_x18(context: *mut Context, entry: usize) -> u64;
    }
    #[test]
    fn static_successors_share_one_published_page() {
        use trames_memory::{Memory, Permissions, PAGE_SIZE};
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        // B +8; padding; ADD x0,x0,#1; B +4; SVC.
        for (i, word) in [0x14000002u32, 0, 0x91000400, 0x14000001, 0xd4000001]
            .into_iter()
            .enumerate()
        {
            memory
                .write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let cache = code_cache::Cache::default();
        let first = fetch_words(&memory, 0x1000).unwrap();
        let batch = compile_batch(&cache, &memory, 0x1000, &first);
        assert_eq!(
            batch.iter().map(|b| b.pc).collect::<Vec<_>>(),
            [0x1000, 0x1008, 0x1010]
        );
        let block = cache.publish_batch(batch).unwrap();
        let granule = trames_memory::host_mapping_granule();
        for pc in [0x1008, 0x1010] {
            let successor = cache.get(pc, &fetch_words(&memory, pc).unwrap()).unwrap();
            assert_eq!(block.entry / granule, successor.entry / granule);
        }
    }
    #[test]
    fn assembly_entry_preserves_platform_x18_with_cold_guest_x18_and_fp() {
        let source = vec![0x91000652, 0x1e622820, 0xd4000001];
        let cache = code_cache::Cache::default();
        let block = cache
            .publish_batch(vec![code_cache::Compiled {
                pc: 0x1000,
                translation: emit::compile(0x1000, &source),
                source,
            }])
            .unwrap();
        let mut state = Aarch64State::default();
        let mut context = Context {
            gpr: state.registers.as_mut_ptr(),
            vectors: state.vectors.as_mut_ptr(),
            leave: trames_jit2_leave as *const () as usize,
            ensure_fp: trames_jit2_ensure_fp as *const () as usize,
            ..Context::default()
        };
        assert_eq!(
            unsafe { trames_jit2_test_x18(&mut context, block.entry) },
            0
        );
        assert_eq!(state.registers[18], 1);
        assert_eq!(context.fp_active, 1);
    }
    #[test]
    fn static_indirect_entries_have_bti_landing_pads() {
        for (entry, expected) in [
            (trames_jit2_enter as *const (), 0xd503245fu32),
            (trames_jit2_ensure_fp as *const (), 0xd503245f),
            (trames_jit2_leave as *const (), 0xd503249f),
        ] {
            // Linked assembly symbols point at live, aligned instruction words.
            assert_eq!(unsafe { entry.cast::<u32>().read() }, expected);
        }
    }
    #[test]
    fn fault_source_index_wraps_with_guest_pc() {
        let first = u64::MAX - 7;
        assert_eq!(fault_source_index(0, first), 2);
        let translated = emit::compile(first, &[0xd503201f, 0xd503201f, 0xf9400000]);
        assert_eq!(translated.faults.len(), 1);
        assert_eq!(translated.successors, [4]);
    }
}
