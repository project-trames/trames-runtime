// SPDX-License-Identifier: GPL-3.0-or-later
pub(super) mod abi;
mod asm;
mod code_cache;
mod emit;
mod fallback;
mod fastmem;
pub(super) mod features;
mod flow;
pub(super) mod shared;
#[cfg(test)]
mod shared_tests;
use super::*;
use abi::Context;
use std::mem::offset_of;

std::arch::global_asm!(include_str!("trampoline.S"),
    host_sp = const offset_of!(Context, host_sp),
    ras_base = const offset_of!(Context, ras_base),
    ibtc = const offset_of!(Context, ibtc),
    stop_flag = const offset_of!(super::Stop, flag),
    pc = const offset_of!(Context, pc),
    exit = const offset_of!(Context, exit),
    leave = const offset_of!(Context, leave),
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
    fn trames_jit2_ras_miss();
    fn trames_jit2_ensure_fp();
}

#[derive(Default)]
pub struct Engine {
    cache: Arc<code_cache::Cache>,
    arena: Option<Arc<fastmem::Arena>>,
    shared: Option<shared::Binding>,
    local_stop: Option<Arc<Stop>>,
    // Dormant/private IBTC metadata must not retain an entire retired RX pool.
    // A strong generation owner exists only around an actual native entry.
    generation: Option<std::sync::Weak<code_cache::Generation>>,
    cache_epoch: usize,
    validation: code_cache::Validation,
    source_proof: Option<SourceProof>,
    parked: std::collections::HashMap<u64, Parked>,
    wait: Option<Arc<trames_memory::HardwareWait>>,
    arena_attempted: bool,
    linked: bool,
    fast: bool,
    ibtc: Ibtc,
}
#[derive(Clone, Copy, PartialEq, Eq)]
struct SourceProof {
    identity: (u64, u64, u64),
    epochs: [Option<u64>; 4],
    cache_epoch: usize,
}
// A worker may alternate between many live mms. Keep its page proofs local
// and weak, without pinning any mm, arena, code generation or worker slot.
struct Parked {
    owner: std::sync::Weak<shared::Vm>,
    fast: bool,
    validation: code_cache::Validation,
    proof: Option<SourceProof>,
}
impl Engine {
    fn rebind(&mut self, vm: u64, shared: &Arc<shared::Vm>, fast: bool) {
        let restored = self
            .parked
            .remove(&vm)
            .filter(|old| old.owner.as_ptr() == Arc::as_ptr(shared) && old.fast == fast);
        if restored.is_none() {
            self.parked.retain(|_, old| old.owner.strong_count() != 0);
        }
        if let Some(old) = self.shared.take().filter(|old| old.vm.strong_count() != 0) {
            self.parked.insert(
                old.id,
                Parked {
                    owner: old.vm,
                    fast: self.fast,
                    validation: std::mem::take(&mut self.validation),
                    proof: self.source_proof,
                },
            );
        }
        // run_inner still checks the current generation and executable epochs,
        // and rechecks all published pages without a byte observer.
        self.source_proof = restored.as_ref().and_then(|old| old.proof);
        self.validation = restored.map(|old| old.validation).unwrap_or_default();
        self.shared = Some(shared.bind(vm));
    }

    pub fn finish(&mut self) {
        self.cache = Arc::default();
        self.arena = None;
        self.arena_attempted = false;
    }

    pub fn take_wait(&mut self) -> Option<Arc<trames_memory::HardwareWait>> {
        self.wait.take()
    }
}

// Keep the original 4096-row layout, hash and primary lookup for the
// return sentinel. Pair adjacent rows as two ways without adding any RAM.
// The native miss path toggles bit 4 of a row address within this pair.
#[repr(C, align(32))]
#[derive(Clone, Copy)]
struct Bucket([[u64; 2]; 2]);
const _: () = assert!(std::mem::size_of::<Bucket>() == 32);
struct Ibtc(Box<[Bucket]>, Box<[bool]>);
impl Default for Ibtc {
    fn default() -> Self {
        let invalid = [u64::MAX, trames_jit2_ras_miss as *const () as u64];
        Self(
            vec![Bucket([invalid; 2]); 2048].into_boxed_slice(),
            vec![false; 4096].into_boxed_slice(),
        )
    }
}
impl Ibtc {
    fn clear(&mut self) {
        let invalid = [u64::MAX, trames_jit2_ras_miss as *const () as u64];
        self.0.fill(Bucket([invalid; 2]));
    }
    fn index(pc: u64) -> usize {
        (((pc >> 2) ^ (pc >> 14)) & 4095) as usize
    }
    fn get(&self, pc: u64) -> Option<(usize, bool)> {
        if pc == u64::MAX {
            return None;
        }
        let primary = Self::index(pc);
        let pair = &self.0[primary >> 1].0;
        for index in [primary, primary ^ 1] {
            let [tag, entry] = pair[index & 1];
            if tag == pc {
                return Some((entry as usize, self.1[index]));
            }
        }
        None
    }
    fn insert(&mut self, pc: u64, entry: usize, fallback: bool) {
        let index = Self::index(pc);
        let way = index & 1;
        let pair = &mut self.0[index >> 1].0;
        // A displaced row is already the older of two collisions.
        // Evict it first if this is a new entry with the opposite hash.
        let victim = pair[way][0];
        if victim != pc && victim != u64::MAX && Self::index(victim) == index {
            pair[way ^ 1] = pair[way];
            self.1[index ^ 1] = self.1[index];
        }
        pair[way] = [pc, entry as u64];
        self.1[index] = fallback;
    }
}
#[test]
fn ibtc_keeps_colliding_fallback_flags_with_their_generation() {
    let mut cache = Ibtc::default();
    let a = 0x1018;
    let b = 0x501c;
    assert_eq!(Ibtc::index(a), Ibtc::index(b));
    assert_eq!(cache.0.as_ptr() as usize & 31, 0);
    cache.insert(a, 100, true);
    cache.insert(b, 200, false);
    assert_eq!(cache.get(a), Some((100, true)));
    assert_eq!(cache.get(b), Some((200, false)));
    cache.insert(a + 4, 300, true);
    assert_eq!(cache.get(a), None);
    assert_eq!(cache.get(a + 4), Some((300, true)));
    assert_eq!(cache.get(b), Some((200, false)));
    cache.clear();
    for pc in [a, b, a + 4, u64::MAX] {
        assert_eq!(cache.get(pc), None);
    }
}

pub fn run(
    cpu: &mut Cpu,
    engine: &mut super::Engine,
    memory: &mut impl CpuMemory,
    budget: u64,
) -> SliceOutcome {
    #[cfg(feature = "profile-fallbacks")]
    {
        engine.statistics = true;
    }
    let persistent = memory.fastmem_view().is_some();
    let vm = memory.instruction_identity().0;
    let fast = budget == u64::MAX && engine.deadline.is_none();
    let _shared_owner = if persistent {
        let previous = engine
            .native
            .shared
            .as_ref()
            .filter(|binding| binding.id == vm)
            .and_then(|binding| binding.vm.upgrade());
        let rebind = previous.is_none();
        let shared = previous
            .or_else(|| memory.fastmem_view()?.mm().execution_state::<shared::Vm>())
            .unwrap_or_else(|| shared::acquire(vm));
        if rebind {
            engine.native.rebind(vm, &shared, fast);
        } else if engine.native.fast != fast {
            engine.native.source_proof = None;
        }
        if rebind || engine.native.fast != fast {
            engine.native.ibtc.clear();
            engine.native.generation = None;
        }
        // Remember the selected proof domain even on an early/fallback exit.
        engine.native.fast = fast;
        engine.native.cache = shared.caches[fast as usize].clone();
        if rebind || !engine.native.arena_attempted {
            engine.native.arena = None;
            engine.native.arena = shared.lease();
            engine.native.arena_attempted = true;
        }
        Some(shared)
    } else {
        if engine.native.shared.take().is_some() {
            engine.native.ibtc.clear();
            engine.native.generation = None;
            engine.native.source_proof = None;
            engine.native.finish();
        }
        if !engine.native.arena_attempted {
            engine.native.arena_attempted = true;
            engine.native.arena = fastmem::Arena::new().ok().map(Arc::new);
        }
        None
    };
    // Only custom CpuMemory providers retain entry-scoped loans. A shared VM
    // owns persistent hardware bindings; this guard never clears those aliases.
    struct Loans(Option<Arc<fastmem::Arena>>);
    impl Drop for Loans {
        fn drop(&mut self) {
            if let Some(arena) = &self.0 {
                arena.clear();
            }
        }
    }
    if let (Some(view), Some(arena)) = (memory.fastmem_view(), &engine.native.arena) {
        arena.sync(view);
    }
    let _loans = Loans((!persistent).then(|| engine.native.arena.clone()).flatten());
    engine.native.wait = None;
    let mut result = run_inner(cpu, engine, memory, budget);
    if budget == u64::MAX && engine.deadline.is_none() {
        // Cooperative execution has no retirement counter, including fallback
        // instructions. Do not expose the latter as a misleading partial count.
        cpu.fault_retired = 0;
        match &mut result {
            SliceOutcome::Syscall { instructions }
            | SliceOutcome::NativeCall { instructions, .. }
            | SliceOutcome::Yield { instructions } => {
                *instructions = 0;
            }
            SliceOutcome::Fault(_) => (),
        }
    }
    result
}
fn run_inner(
    cpu: &mut Cpu,
    engine: &mut super::Engine,
    memory: &mut impl CpuMemory,
    budget: u64,
) -> SliceOutcome {
    let mut retired = 0;
    let mut pending: Option<(u64, u64, bool)> = None;
    let fast = budget == u64::MAX && engine.deadline.is_none();
    let token = engine.interrupt.clone().unwrap_or_else(|| {
        // Direct cooperative calls have no externally retained interrupt.
        // Reuse their context, preserving a separate stop lifetime per call.
        let local = engine
            .native
            .local_stop
            .get_or_insert_with(Default::default);
        local.flag.store(0, Ordering::Relaxed);
        local.clone()
    });
    let _execution = engine
        .native
        .shared
        .as_mut()
        .map(|binding| binding.enter(&token));
    let guard = stack_guard();
    let mut validate = true;
    let mut identity = None;
    let executable = memory
        .fastmem_view()
        .map(|v| v.fastmem_executable_revision());
    let persistent = executable.is_some();
    let mut epochs = None;
    while retired < budget {
        if token.flag.load(Ordering::Acquire) != 0
            || engine
                .deadline
                .is_some_and(|d| std::time::Instant::now() >= d)
        {
            break;
        }
        let pc = cpu.inner.pc;
        // An exceptional unprojectable page uses the original software monitor
        // through its SC/CLREX. Do not mix that reservation with host LL/SC.
        if cpu.inner.has_exclusive() {
            validate = true;
            if let Some(outcome) = fallback::step(cpu, engine, memory, &mut retired) {
                return outcome;
            }
            continue;
        }
        let membase = engine
            .native
            .arena
            .as_ref()
            .map_or(0, |a| a.membase.load(Ordering::Relaxed));
        if membase == 0 {
            if let Some(outcome) = fallback::step(cpu, engine, memory, &mut retired) {
                return outcome;
            }
            continue;
        }
        // This path consumes no translated bytes. Leave cache validation
        // until the next actual native dispatch. A stale IBTC hint can only
        // bypass deferral, it cannot bypass that validation. Never defer a
        // pending Fastmem retry or a precise/deadline-limited execution.
        if persistent
            && fast
            && pending.is_none()
            && engine.native.ibtc.get(pc).is_none()
            && engine.native.cache.defer(pc)
        {
            validate = true;
            if let Some(outcome) = fallback::prefix(cpu, engine, memory, &mut retired, &token) {
                return outcome;
            }
            continue;
        }
        if validate {
            // A present epoch is a version to compare, not a reason to disable
            // linking. Recheck on cold dispatch and after checked execution.
            let linked = (persistent || memory.cpu_native_available())
                && memory.instruction_epochs().is_some();
            let current_epochs = memory.instruction_epochs().map(|epochs| {
                epochs
                    .0
                    .map(|epoch| epoch.map(|e| e.load(Ordering::Acquire)))
            });
            let current = memory.instruction_identity();
            let proof = current_epochs
                .zip(executable)
                .map(|(epochs, revision)| SourceProof {
                    // Frozen Views carry a separate executable mapping stamp.
                    // A live content epoch change still requires validation.
                    identity: (current.0, revision, current.2),
                    epochs,
                    cache_epoch: engine.native.cache.epoch(),
                });
            let needs_validation = if persistent {
                proof.is_none() || proof != engine.native.source_proof
            } else {
                identity.is_none()
            };
            // A content epoch may belong to an unrelated process. Validate
            // the same sources as on reentry instead of discarding every
            // translation in the middle of a frozen View. Custom providers
            // keep the conservative reset on every identity change.
            let reset = if persistent {
                identity.is_some_and(|(id, revision, _)| id != current.0 || revision != current.1)
            } else {
                fast != engine.native.fast
                    || linked != engine.native.linked
                    || identity.is_some_and(|old| old != current)
                    || epochs.is_some_and(|old| Some(old) != current_epochs)
            };
            if reset
                || needs_validation
                    && !engine
                        .native
                        .cache
                        .validate(memory, &mut engine.native.validation)
                || !needs_validation
                    && persistent
                    && !engine
                        .native
                        .cache
                        .validate_unproven(memory, &mut engine.native.validation)
            {
                engine.native.ibtc.clear();
                engine.native.cache.reset();
                engine.native.source_proof = proof.map(|proof| SourceProof {
                    cache_epoch: engine.native.cache.epoch(),
                    ..proof
                });
            } else {
                // Numeric epochs cover the complete persistent View instruction
                // scope. Keep this weak-owner-free proof across syscall/yield
                // returns, but never grant it to providers lacking that contract.
                engine.native.source_proof = proof;
            }
            engine.native.linked = linked;
            engine.native.fast = fast;
            identity = Some(current);
            epochs = current_epochs;
            validate = false;
        }
        let linked = engine.native.linked;
        let epoch = engine.native.cache.epoch();
        if engine.native.cache_epoch != epoch {
            engine.native.ibtc.clear();
            engine.native.cache_epoch = epoch;
        }
        let generation = engine
            .native
            .generation
            .as_ref()
            .and_then(std::sync::Weak::upgrade);
        let cached = if linked && generation.as_ref().is_some_and(|g| g.id == epoch) {
            engine.native.ibtc.get(pc)
        } else {
            None
        };
        let (entry, first_fallback, generation) = if let Some((entry, fallback)) = cached {
            if engine.statistics {
                engine.stats.ibtc_hits += 1;
            }
            (entry, fallback, generation.unwrap())
        } else {
            drop(generation);
            if engine.statistics {
                engine.stats.cache_lookups += 1;
            }
            let block = if linked {
                engine.native.cache.active(pc)
            } else {
                None
            };
            let block = match block {
                Some(block) => Ok(block),
                None => {
                    let old = engine.native.cache.epoch();
                    let words = match fetch_words(memory, pc, fast && linked) {
                        Ok(words) => words,
                        Err(error) => {
                            cpu.fault_retired = retired;
                            return SliceOutcome::Fault(CpuFault::Memory { pc, error });
                        }
                    };
                    if let Some(block) = engine.native.cache.get(pc, &words) {
                        Ok(block)
                    } else {
                        let batch = compile_batch_mode(
                            &engine.native.cache,
                            memory,
                            pc,
                            &words,
                            linked,
                            fast,
                        );
                        // Generation IDs reject stale lock-free compilation
                        // without retaining a retired RX pool while compiling.
                        let result = engine.native.cache.publish_generation(batch, old);
                        if old != engine.native.cache.epoch() {
                            engine.native.ibtc.clear();
                        }
                        result
                    }
                }
            };
            let block = match block {
                Ok(block) => block,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                    validate = true;
                    continue;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    // Another mm or a retiring generation can own the last
                    // chunk. Execute this instruction without waiting for it
                    // or making code-cache pressure a guest fault.
                    pending = None;
                    validate = true;
                    if !persistent {
                        engine.native.arena.as_ref().unwrap().clear();
                    }
                    if let Some(outcome) = fallback::step(cpu, engine, memory, &mut retired) {
                        return outcome;
                    }
                    continue;
                }
                Err(error) => {
                    cpu.fault_retired = retired;
                    return SliceOutcome::Fault(CpuFault::Host(format!(
                        "JIT code publication: {error}"
                    )));
                }
            };
            // Each private entry is owned by this exact code generation,
            // including zero-instruction BAIL stubs. Generated lookups retain
            // their original 64 KiB two-word layout; Rust adds one flag/slot.
            if engine
                .native
                .generation
                .as_ref()
                .is_none_or(|old| old.as_ptr() != Arc::as_ptr(&block.generation))
            {
                engine.native.ibtc.clear();
                engine.native.generation = Some(Arc::downgrade(&block.generation));
            }
            engine.native.cache_epoch = block.generation.id;
            engine.native.ibtc.insert(pc, block.entry, block.fallback);
            (block.entry, block.fallback, block.generation.clone())
        };
        if first_fallback {
            drop(generation);
            // No guest instruction precedes this BAIL. The architectural state
            // is already in Cpu, so avoid an empty trampoline round trip.
            pending = None;
            validate = true;
            if !persistent {
                engine.native.arena.as_ref().unwrap().clear();
            }
            if let Some(outcome) = fallback::step(cpu, engine, memory, &mut retired) {
                return outcome;
            }
            continue;
        }
        let prepared = pending.take();
        if let Some((fault_pc, address, write)) = prepared {
            if !engine
                .native
                .arena
                .as_ref()
                .unwrap()
                .project(memory, address, write)
            {
                if engine.statistics {
                    engine.stats.fastmem_projection_failures += 1;
                }
                #[cfg(feature = "profile-fallbacks")]
                {
                    let page = address & !(trames_memory::PAGE_SIZE - 1);
                    let flags = memory
                        .fastmem_view()
                        .and_then(|view| view.hardware_page_info(page).ok())
                        .map_or(0, |info| {
                            32 | u8::from(info.permissions.read)
                                | (u8::from(info.permissions.write) << 1)
                                | (u8::from(info.permissions.execute) << 2)
                                | (u8::from(info.writable) << 3)
                                | (u8::from(info.exclusive) << 4)
                        });
                    *engine
                        .projection_failures
                        .entry((fault_pc, page, write, flags))
                        .or_default() += 1;
                }
                #[cfg(not(feature = "profile-fallbacks"))]
                let _ = fault_pc;
                if persistent {
                    engine.native.wait = engine
                        .native
                        .arena
                        .as_ref()
                        .unwrap()
                        .wait_for_access(memory, address);
                    if engine.native.wait.is_some() {
                        break;
                    }
                }
                if !persistent {
                    engine.native.arena.as_ref().unwrap().clear();
                }
                validate = true;
                drop(generation);
                if let Some(outcome) = fallback::step(cpu, engine, memory, &mut retired) {
                    return outcome;
                }
                continue;
            }
            if engine.statistics {
                engine.stats.fastmem_projections += 1;
            }
        }
        let prepared_context = Context {
            membase,
            pc,
            nzcv: (cpu.inner.nzcv() as u64) << 28,
            sp_guest: cpu.inner.sp(),
            tpidr_el0: cpu.inner.tpidr_el0,
            tpidr2_el0: cpu.inner.tpidr2_el0,
            fpcr: cpu.inner.fpcr as u64,
            fpsr: cpu.inner.fpsr as u64,
            leave: trames_jit2_leave as *const () as usize,
            ensure_fp: trames_jit2_ensure_fp as *const () as usize,
            stop: &token.flag,
            ibtc: engine.native.ibtc.0.as_ptr() as usize,
            sp_guard_min: guard,
            budget: (budget - retired).min(i64::MAX as u64) - 1,
            deadline: deadline_counter(engine.deadline),
            ..Context::default()
        };
        // Context is worker-owned; asynchronous tokens access only the atomic
        // flag directly after it. No Rust mutable borrow overlaps that flag.
        let context = unsafe { &mut *token.context.get() };
        *context = prepared_context;
        (context.gpr, context.vectors) = cpu.inner.native_register_pointers();
        // SAFETY: the immutable entry pins every linked target/table in its
        // generation; the private IBTC is untouched until assembly returns.
        unsafe {
            trames_jit2_enter(context, entry);
        }
        // Assembly has returned from every linked target and recovery stub.
        // The cache owns its current generation; old ones may now retire even
        // while this worker waits, interprets, or keeps stale private IBTC rows.
        drop(generation);
        if !linked && !persistent {
            engine.native.arena.as_ref().unwrap().clear();
        }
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
            abi::YIELD => break,
            abi::MEMORY | abi::BAIL => {
                if retired >= budget {
                    break;
                }
                // The only BAIL carrying an operand is a split store. A
                // successful resident write is equivalent to its native
                // counterpart, including its existing publication grant.
                if fast
                    && persistent
                    && context.exit == abi::BAIL
                    && context.fault_instruction != 0
                    && emit::MemoryOp::decode(context.fault_instruction as u32).is_some_and(|op| {
                        op.complete_split(
                            &mut cpu.inner,
                            engine.native.arena.as_ref().unwrap(),
                            memory.fastmem_view().unwrap(),
                        )
                    })
                {
                    continue;
                }
                if context.exit == abi::MEMORY {
                    if engine.statistics {
                        engine.stats.fastmem_faults += 1;
                    }
                    // A linked loop can fault at the same instruction on a
                    // different page. Compare the operand too, not only its PC.
                    {
                        let word = context.fault_instruction as u32;
                        let (address, write) = if let Some(op) = emit::MemoryOp::decode(word) {
                            (context.fault_address.wrapping_sub(membase as u64), op.write)
                        } else {
                            let op = emit::AtomicOp::decode(word).expect("registered memory site");
                            (
                                context.fault_address.wrapping_sub(membase as u64),
                                op.write(),
                            )
                        };
                        let request = (context.pc, address, write);
                        #[cfg(feature = "profile-fallbacks")]
                        {
                            let page = address & !(trames_memory::PAGE_SIZE - 1);
                            *engine
                                .faults
                                .entry((context.pc, page, word, write))
                                .or_default() += 1;
                        }
                        if prepared != Some(request) {
                            pending = Some(request);
                            continue;
                        }
                    }
                }
                if !persistent {
                    engine.native.arena.as_ref().unwrap().clear();
                }
                validate = true;
                if let Some(outcome) = fallback::step(cpu, engine, memory, &mut retired) {
                    return outcome;
                }
            }
            abi::NEXT => validate = !persistent,
            _ => unreachable!("validated exit"),
        }
    }
    SliceOutcome::Yield {
        instructions: retired,
    }
}
fn deadline_counter(deadline: Option<std::time::Instant>) -> u64 {
    let Some(deadline) = deadline else {
        return 0;
    };
    let (now, frequency): (u64, u64);
    unsafe {
        std::arch::asm!("mrs {now}, cntvct_el0", "mrs {freq}, cntfrq_el0", now = out(reg) now, freq = out(reg) frequency, options(nomem, nostack, preserves_flags));
    }
    let ticks = (deadline
        .saturating_duration_since(std::time::Instant::now())
        .as_nanos()
        * frequency as u128
        / 1_000_000_000)
        .min(i64::MAX as u128) as u64;
    now.wrapping_add(ticks).max(1)
}
fn stack_guard() -> usize {
    let sp: usize;
    unsafe {
        std::arch::asm!("mov {}, sp", out(reg) sp, options(nomem, nostack, preserves_flags));
    }
    // A Session runs on the task's stack. Its position relative to the
    // pthread stack is unspecified, including after a worker migration.
    if let Some(bounds) = trames_shared::kernel_stack::current_bounds() {
        return ras_limit(sp, bounds);
    }
    // Standalone calls normally use the pthread stack. Unknown stacks
    // cannot safely allocate recursive native return frames.
    unsafe {
        let mut attr = std::mem::MaybeUninit::<libc::pthread_attr_t>::uninit();
        if libc::pthread_getattr_np(libc::pthread_self(), attr.as_mut_ptr()) != 0 {
            return sp;
        }
        let mut attr = attr.assume_init();
        let mut base = std::ptr::null_mut();
        let mut len = 0;
        let result = libc::pthread_attr_getstack(&attr, &mut base, &mut len);
        libc::pthread_attr_destroy(&mut attr);
        if result != 0 {
            return sp;
        }
        let start = base as usize;
        ras_limit(sp, start..start.saturating_add(len))
    }
}

fn ras_limit(sp: usize, bounds: std::ops::Range<usize>) -> usize {
    if !bounds.contains(&sp) {
        return sp;
    }
    // Bound native recursion independently of the guest SP and leave
    // room for signal delivery and cold helpers below the last frame.
    bounds
        .start
        .saturating_add(64 * 1024)
        .max(sp.saturating_sub(128 * 1024))
}

#[test]
fn return_frames_require_the_current_stack_and_leave_headroom() {
    let bounds = 0x10_0000..0x90_0000;
    for sp in [0xf_0000, 0x90_0000, 0xa0_0000] {
        assert_eq!(ras_limit(sp, bounds.clone()), sp);
    }
    assert!(ras_limit(0x10_f000, bounds.clone()) >= 0x10_f000);
    assert_eq!(ras_limit(0x11_1000, bounds.clone()), 0x11_0000);
    assert_eq!(ras_limit(0x80_0000, bounds), 0x7e_0000);
}

#[cfg(test)]
fn fault_source_index(pc: u64, block_start: u64) -> usize {
    (pc.wrapping_sub(block_start) / 4) as usize
}

fn fetch_words(
    memory: &impl CpuMemory,
    pc: u64,
    stitch: bool,
) -> Result<Vec<u32>, trames_memory::MemoryError> {
    let mut words = Vec::with_capacity(80);
    let mut prefix = [0u32; 80];
    let mut filled = 0;
    let mut exclusive = None;
    let mut blocks = 1;
    let mut resume = 0;
    for i in 0..80usize {
        let here = pc.wrapping_add(i as u64 * 4);
        if blocks > 1 && (i >= 64 || (pc ^ here) >= trames_memory::PAGE_SIZE) {
            // Leave a crossing exclusive window for the normal standalone
            // path, which may still extend a single block by up to 16 words.
            if let Some(start) = exclusive {
                words.truncate(start);
            }
            break;
        }
        if i >= 64 && exclusive.is_none_or(|start| i >= start + 17) {
            break;
        }
        // Only the provider may offer a longer side-effect-free prefix.
        // Writable, external and custom sources can still return one word.
        if i == filled {
            let tail = &mut prefix[i..];
            match memory.fetch_instruction_words(here, tail) {
                Ok(count) if count != 0 && count <= tail.len() => filled += count,
                Ok(_) => match memory.fetch_u32(here) {
                    Ok(word) => {
                        tail[0] = word;
                        filled += 1;
                    }
                    Err(error) if i == 0 => return Err(error),
                    Err(_) => break,
                },
                Err(error) if i == 0 => return Err(error),
                Err(_) => break,
            }
        }
        let word = prefix[i];
        words.push(word);
        // Keep a contiguous byte proof even over skipped instructions.
        // Padding cannot open an exclusive window or terminate the trace.
        if i < resume {
            continue;
        }
        if let Some(op) = emit::AtomicOp::decode(word) {
            if op.load_exclusive() {
                exclusive = Some(i);
            }
            if op.store_exclusive() {
                exclusive = None;
            }
        }
        if !emit::ends_block(word) {
            continue;
        }
        if exclusive.is_some_and(|start| i - start <= 16)
            && flow::conditional_target(word, here).is_some()
        {
            continue;
        }
        if stitch && blocks < flow::MAX_BLOCKS && exclusive.is_none() {
            if let Some(step) = flow::forward_step(word, here, pc, blocks, |at| {
                prefix[..filled]
                    .get((at.wrapping_sub(pc) / 4) as usize)
                    .copied()
            }) {
                let next = here.wrapping_add(step as u64 * 4);
                if i + step < 64 && (pc ^ next) < trames_memory::PAGE_SIZE {
                    blocks += 1;
                    resume = i + step;
                    continue;
                }
            }
        }
        break;
    }
    Ok(words)
}

#[cfg(test)]
fn compile_batch(
    cache: &code_cache::Cache,
    memory: &impl CpuMemory,
    pc: u64,
    words: &[u32],
) -> Vec<code_cache::Compiled> {
    compile_batch_mode(cache, memory, pc, words, false, false)
}
fn compile_batch_mode(
    cache: &code_cache::Cache,
    memory: &impl CpuMemory,
    pc: u64,
    words: &[u32],
    linked: bool,
    fast: bool,
) -> Vec<code_cache::Compiled> {
    use std::collections::{HashSet, VecDeque};
    let translation = emit::compile_execution(pc, words, linked, fast);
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
    while batch.len() < 32 && fetched <= 512 - 80 {
        let Some(pc) = pending.pop_front() else {
            break;
        };
        // Speculation only. An already published successor is resolved
        // under the normal publication lock, with all source proofs intact.
        if !seen.insert(pc) || (linked && cache.has_active(pc)) {
            continue;
        }
        let Ok(source) = fetch_words(memory, pc, fast && linked) else {
            continue;
        };
        fetched += source.len();
        if !linked && cache.get(pc, &source).is_some() {
            continue;
        }
        let translation = emit::compile_execution(pc, &source, linked, fast);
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
    #[test]
    fn forward_exit_to_short_loop_tail_keeps_a_local_backedge() {
        use trames_memory::{Memory, Permissions, PAGE_SIZE};
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut body = [0xd503201fu32; 16];
        body[0] = 0xb4000181; // CBZ x1, +48
        body[1] = 0xd4000001;
        body[12] = 0xf1000400;
        body[13] = 0x54fffe61; // B.NE -52
        body[14] = 0xd4000001;
        for (i, word) in body.into_iter().enumerate() {
            m.write_array(0x1000 + 4 * i as u64, word.to_le_bytes())
                .unwrap();
        }
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let words = fetch_words(&m, 0x1000, true).unwrap();
        assert_eq!(words, body[..14]);
        let code = emit::compile_execution(0x1000, &words, true, true);
        assert_eq!(code.translated, 3);
        assert_eq!(code.successors, [0x1038, 0x1000, 0x1004]);
        assert_eq!(code.words[code.body / 4 + 1] & 0xff00001f, 0xb5000001);
        assert_eq!(fetch_words(&m, 0x1000, false).unwrap(), body[..1]);
    }

    #[test]
    fn traces_bound_forward_edges_source_pages_and_exclusive_windows() {
        use trames_memory::{Memory, Permissions, PAGE_SIZE};
        let mut m = Memory::default();
        m.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        for (pc, source) in [
            (0x1000, vec![0xb4000040; 12]),
            (
                0x1100,
                vec![0x14000003, 0xd4200060, 0xc85f7d84, 0x10000006, 0xd4000001],
            ),
            (0x1200, vec![0x14000009, 0xd4000001]),
            (0x1300, vec![0x5400004e, 0xd4000001]),
            (0x1400, [vec![0xb4000040], vec![0xd503201f; 80]].concat()),
            (
                0x1600,
                [
                    vec![0xb4000040],
                    vec![0xd503201f; 61],
                    vec![0xc85ffc01, 0x91000084, 0xc802fc01],
                ]
                .concat(),
            ),
            (
                0x1ff0,
                vec![0xb4000040, 0xd503201f, 0xd503201f, 0xd503201f, 0xd4000001],
            ),
        ] {
            for (i, word) in source.into_iter().enumerate() {
                m.write_array(pc + 4 * i as u64, u32::to_le_bytes(word))
                    .unwrap();
            }
        }
        m.protect(0x1000, 2 * PAGE_SIZE, Permissions::RX).unwrap();
        for (pc, len) in [
            (0x1000, flow::MAX_BLOCKS),
            (0x1100, 5),
            (0x1200, 1),
            (0x1300, 1),
            (0x1400, 64),
            (0x1600, 62),
            (0x1ff0, 4),
            (0x1ffc, 2),
        ] {
            assert_eq!(fetch_words(&m, pc, true).unwrap().len(), len, "{pc:x}");
        }
        assert_eq!(fetch_words(&m, 0x1000, false).unwrap().len(), 1);
        let jump = fetch_words(&m, 0x1100, true).unwrap();
        let code = emit::compile_execution(0x1100, &jump, true, true);
        assert_eq!(code.translated, 3);
        assert!(code.links.is_empty());
    }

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
    fn idle_worker_releases_retired_rx_generation_and_rebuilds_private_ibtc() {
        use trames_engine::Cpu as _;
        use trames_execution::Registers;
        use trames_memory::{Memory, Permissions, PAGE_SIZE};
        let mut memory = Memory::default();
        memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.map(0x20000, PAGE_SIZE, Permissions::RW).unwrap();
        for (i, word) in [0xf9400020u32, 0xd4000001].into_iter().enumerate() {
            memory
                .write_array(0x10000 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        memory.protect(0x10000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut cpu = Cpu::new(0x10000, 0x20ff0);
        cpu.set_x(1, 0x20000);
        let mut engine = super::super::Engine::default();
        engine.set_statistics(true);
        for value in 0..32u64 {
            memory.write_array(0x20000, value.to_le_bytes()).unwrap();
            cpu.set_pc(0x10000);
            cpu.set_x(0, u64::MAX);
            assert!(matches!(
                cpu.run_cooperative(&mut engine, &mut memory, u64::MAX),
                SliceOutcome::Syscall { .. }
            ));
            assert_eq!(cpu.x(0), value);
            let old = Arc::downgrade(&engine.native.cache.generation());
            assert!(old.upgrade().is_some());
            engine.native.cache.reset();
            assert!(
                old.upgrade().is_none(),
                "a parked worker must not retain retired recovery tables"
            );
            assert!(engine
                .native
                .generation
                .as_ref()
                .unwrap()
                .upgrade()
                .is_none());
        }
        assert!(engine.stats.native_entries >= 32);
        assert_eq!(engine.stats.fallback_instructions, 0);
    }
    #[test]
    fn retained_entry_pins_linked_code_and_recovery_tables_across_chunks() {
        let cache = code_cache::Cache::default();
        let root = cache
            .publish_batch(vec![code_cache::Compiled {
                pc: 0x1000,
                source: vec![0x14000400],
                translation: emit::compile_mode(0x1000, &[0x14000400], true),
            }])
            .unwrap();
        cache
            .publish_batch(vec![code_cache::Compiled {
                pc: 0x100000,
                source: vec![0],
                translation: emit::Translation {
                    cold: Default::default(),
                    words: vec![0xd503201f; 768 * 1024 / 4],
                    faults: vec![],
                    successors: vec![],
                    translated: 0,
                    links: vec![],
                    body: 0,
                    loop_entry: None,
                },
            }])
            .unwrap();
        let source = vec![0xd28009a0, 0xf9400041, 0xd4000001];
        cache
            .publish_batch(vec![code_cache::Compiled {
                pc: 0x2000,
                translation: emit::compile_mode(0x2000, &source, true),
                source,
            }])
            .unwrap();
        cache.reset();
        let reservation = trames_memory::FastmemReservation::new(34).unwrap();
        assert_eq!(reservation.base() % reservation.size(), 0);
        let mut state = Aarch64State::default();
        let mut context = Context {
            gpr: state.registers.as_mut_ptr(),
            vectors: state.vectors.as_mut_ptr(),
            membase: reservation.base(),
            leave: trames_jit2_leave as *const () as usize,
            ensure_fp: trames_jit2_ensure_fp as *const () as usize,
            ..Context::default()
        };
        unsafe {
            trames_jit2_enter(&mut context, root.entry);
        }
        assert_eq!(context.exit, abi::MEMORY);
        assert_eq!(context.pc, 0x2004);
        assert_eq!(context.fault_instruction, 0xf9400041);
        assert_eq!(context.retired, 2);
        assert_eq!(state.registers[0], 77);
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
        let first = fetch_words(&memory, 0x1000, false).unwrap();
        let batch = compile_batch(&cache, &memory, 0x1000, &first);
        assert_eq!(
            batch.iter().map(|b| b.pc).collect::<Vec<_>>(),
            [0x1000, 0x1008, 0x1010]
        );
        let block = cache.publish_batch(batch).unwrap();
        let granule = trames_memory::host_mapping_granule();
        for pc in [0x1008, 0x1010] {
            let successor = cache
                .get(pc, &fetch_words(&memory, pc, false).unwrap())
                .unwrap();
            assert_eq!(block.entry / granule, successor.entry / granule);
        }
    }
    #[test]
    fn block_tail_extends_only_through_a_bounded_exclusive_window() {
        use trames_memory::{Memory, Permissions, PAGE_SIZE};
        for start in 50..64 {
            let mut words = vec![0x91000084u32; start];
            words.push(0xc85ffc01);
            words.extend([0x91000084; 15]);
            words.push(0xc802fc01);
            words.push(0xd4000001);
            let mut memory = Memory::default();
            memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
            for (i, word) in words.iter().enumerate() {
                memory
                    .write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
                    .unwrap();
            }
            memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
            let fetched = fetch_words(&memory, 0x1000, false).unwrap();
            assert_eq!(fetched.len(), start + 17);
            assert_eq!(fetched.last(), Some(&0xc802fc01));
            let translation = emit::compile_execution(0x1000, &fetched, true, true);
            assert_eq!(translation.translated, fetched.len());
            assert!(fetched.len() <= 80);
        }
    }
    #[test]
    fn packed_traces_relocate_recovery_vector_resume_and_late_links() {
        use trames_memory::{Memory, Permissions, PAGE_SIZE};
        if trames_memory::host_mapping_granule() != PAGE_SIZE as usize {
            return;
        }
        let make = |pc, source: Vec<u32>| code_cache::Compiled {
            pc,
            translation: emit::compile_execution(pc, &source, true, true),
            source,
        };
        // TBZ w9,#0,0x2000; LDP q0,q1,[x0]; ADD x1,x1,#1; SVC
        let head = make(0x1000, vec![0x36008009, 0xad400400, 0x91000421, 0xd4000001]);
        let hot = head.translation.cold.start.unwrap();
        let original_bytes = code_cache::aligned_bytes(&head.translation.words);
        let step = code_cache::aligned_bytes(&head.translation.words[..hot]);
        assert!(step < original_bytes);
        let cache = code_cache::Cache::default();
        let first = cache
            .publish_batch(vec![head, make(0x3000, vec![0xf9400085, 0xd4000001])])
            .unwrap();
        let second = cache.active(0x3000).unwrap();
        assert_eq!(second.entry, first.entry + step);
        let mut memory = Memory::default();
        memory.map(0x2000, PAGE_SIZE * 2, Permissions::RW).unwrap();
        memory.write_array(0x2ff0, 11u128.to_le_bytes()).unwrap();
        memory.write_array(0x3000, 22u128.to_le_bytes()).unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_fastmem();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_fastmem();
        let arena = fastmem::Arena::new().unwrap();
        arena.sync(&mut view);
        assert!(arena.project(&mut view, 0x2000, false));
        let run = |entry, x0, branch| {
            let mut state = Aarch64State::default();
            state.registers[0] = x0;
            state.registers[4] = 0x6000;
            state.registers[9] = branch;
            state.vectors[0] = 77;
            let mut token = Stop::default();
            let context = token.context.get_mut();
            *context = Context {
                gpr: state.registers.as_mut_ptr(),
                vectors: state.vectors.as_mut_ptr(),
                membase: arena.base().unwrap(),
                leave: trames_jit2_leave as *const () as usize,
                ensure_fp: trames_jit2_ensure_fp as *const () as usize,
                ..Default::default()
            };
            // SAFETY: both entries pin the same live publication. The
            // register bank, reservation and assignment outlive this call.
            unsafe {
                trames_jit2_enter(context, entry);
            }
            ((context.exit, context.pc, context.fault_instruction), state)
        };
        // First take the relocated side stub while unresolved. Then fill
        // its mutable link slot from a later publication and take it again.
        assert_eq!(run(first.entry, 0, 0).0, (abi::NEXT, 0x2000, 0));
        cache
            .publish_batch(vec![make(0x2000, vec![0xd4000001])])
            .unwrap();
        assert_eq!(run(first.entry, 0, 0).0, (abi::SYSCALL, 0x2004, 0));
        assert_eq!(run(second.entry, 0, 1).0, (abi::MEMORY, 0x3000, 0xf9400085));
        assert_eq!(run(first.entry, 1 << 34, 1).0, (abi::BAIL, 0x1004, 0));
        // Fault once at the hot transfer and once at its cold page probe.
        for address in [0x6000, 0x2ff0] {
            let (result, state) = run(first.entry, address, 1);
            assert_eq!(result, (abi::MEMORY, 0x1004, 0xad400400));
            assert_eq!(state.vectors[0], 77);
            assert_eq!(state.registers[1], 0);
        }
        assert!(arena.project(&mut view, 0x3000, false));
        let (result, state) = run(first.entry, 0x2ff0, 1);
        assert_eq!(result, (abi::SYSCALL, 0x1010, 0));
        assert_eq!(&state.vectors[..2], &[11, 22]);
        assert_eq!(state.registers[1], 1);
    }
    #[test]
    fn cold_vector_transfer_fault_restores_its_saved_lanes_and_stack() {
        use trames_memory::{Memory, Permissions, PAGE_SIZE};
        if trames_memory::host_mapping_granule() != PAGE_SIZE as usize {
            return;
        }
        let source = vec![0xad400400, 0xd4000001]; // LDP q0,q1,[x0]
        let mut translation = emit::compile(0x1000, &source);
        // Deterministically pass the probe on page one, then fault the actual
        // transfer on page two. This exercises its distinct recovery table row
        // even on hosts that commit a first vector before the abort.
        let probe = translation
            .faults
            .iter()
            .find(|fault| {
                translation.words[fault.instruction as usize / 4] & 0xffc003ff == 0x39400210
            })
            .unwrap()
            .instruction as usize
            / 4;
        translation.words[probe] = 0x39400210;
        let cache = code_cache::Cache::default();
        let block = cache
            .publish_batch(vec![code_cache::Compiled {
                pc: 0x1000,
                source,
                translation,
            }])
            .unwrap();
        let mut memory = Memory::default();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_fastmem();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_fastmem();
        let arena = fastmem::Arena::new().unwrap();
        arena.sync(&mut view);
        assert!(arena.project(&mut view, 0x2000, false));
        let mut state = Aarch64State::default();
        state.registers[0] = 0x2ff0;
        state.vectors[0] = 0x123456789abcdef;
        state.vectors[1] = 0xfedcba987654321;
        let original = state.vectors;
        let mut context = Context {
            gpr: state.registers.as_mut_ptr(),
            vectors: state.vectors.as_mut_ptr(),
            membase: arena.base().unwrap(),
            pc: 0x1000,
            leave: trames_jit2_leave as *const () as usize,
            ensure_fp: trames_jit2_ensure_fp as *const () as usize,
            ..Context::default()
        };
        unsafe {
            trames_jit2_enter(&mut context, block.entry);
        }
        assert_eq!(context.exit, abi::MEMORY);
        assert_eq!(context.pc, 0x1000);
        assert_eq!(context.fault_instruction, 0xad400400);
        assert_eq!(state.vectors, original);
    }
    #[test]
    fn assembly_entry_preserves_platform_x18_with_cold_guest_x18_and_fp() {
        // A symmetric mistake on entry and exit can survive an identity
        // round trip. Give every GPR and SP a distinct addend before FP use.
        let mut source: Vec<u32> = (0..32)
            .map(|i| 0x9100_0000 | ((i + 1) << 10) | (i << 5) | i)
            .collect();
        source.extend([0x1e622820, 0xd4000001]);
        let cache = code_cache::Cache::default();
        let block = cache
            .publish_batch(vec![code_cache::Compiled {
                pc: 0x1000,
                translation: emit::compile(0x1000, &source),
                source,
            }])
            .unwrap();
        let initial = std::array::from_fn(|i| (i as u64 + 1) * 0x0101_0101_0101_0101);
        let mut state = Aarch64State {
            registers: initial,
            ..Aarch64State::default()
        };
        let mut context = Context {
            sp_guest: 0x2000,
            nzcv: 0xb000_0000,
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
        for (i, value) in initial.into_iter().enumerate() {
            assert_eq!(state.registers[i], value + i as u64 + 1, "guest x{i}");
        }
        assert_eq!(context.sp_guest, 0x2020);
        assert_eq!(context.nzcv, 0xb000_0000);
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
