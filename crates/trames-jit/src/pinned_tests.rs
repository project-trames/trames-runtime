// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::sync::atomic::AtomicU64;
use trames_memory::{Memory, Permissions};

fn memory() -> Memory {
    let mut m = Memory::default();
    m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    // ADD x0,x0,#1; ADC x16,x17,x18; SVC #0.
    for (i, word) in [0x91000400u32, 0x9a120230, 0xd4000001]
        .into_iter()
        .enumerate()
    {
        m.write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
            .unwrap();
    }
    m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    m
}
fn legacy(counter: &AtomicU64) -> super::super::Frame {
    super::super::Frame {
        remaining: 64,
        blocks: 0,
        pc: 0x1000,
        syscall: 0,
        last_slot: NO_SLOT,
        links: std::ptr::null(),
        link_pcs: std::ptr::null(),
        epochs: [counter, std::ptr::null(), std::ptr::null()],
        expected: [1, 0, 0],
        sp: 0,
        nzcv: 0,
    }
}
#[test]
fn hot_scalar_words_are_in_place_and_guards_never_touch_nzcv() {
    let mut e = Emit::new();
    for word in [0x8b020020, 0x9a040063, 0xeb0600bf] {
        assert!(scalar::emit(&mut e, word, 0x1000));
        e.finish_instruction();
        assert_eq!(e.words.last(), Some(&word));
    }
    assert_eq!(e.words.len(), 3);
    assert_eq!(
        (e.traffic.register_loads, e.traffic.register_stores),
        (0, 0)
    );
    let (words, _, _) = render(e, 0x1000, 3, 0, 15, End::Fixed(0x1000));
    assert!(words
        .windows(2)
        .any(|x| x[0] == 0xd1000f18 && x[1] & !0x7ffe0 == 0xb7f80018));
    assert!(!words
        .iter()
        .any(|&w| matches!(w & !31, 0xd53b4200 | 0xd51b4200)));
    let mut cold = Emit::new();
    // Four distinct cold architectural operands fit three temps: MADD reads
    // all sources before replacing the dead first input with its destination.
    assert!(scalar::emit(&mut cold, 0x9b114a18, 0x1000));
    cold.finish_instruction();
    assert_eq!(
        (cold.traffic.register_loads, cold.traffic.register_stores),
        (3, 1)
    );
    assert_eq!(cold.words.len(), 5);
}
#[test]
fn epoch_budget_and_normal_returns_preserve_the_complete_host_abi() {
    let mut m = memory();
    let mut cache = Cache::default();
    let checked = m.instruction_identity();
    let h = cache.lookup(&m, 0x1000, 64, 9, checked).unwrap();
    let entry = cache.node(h).unwrap().block.as_ref().unwrap().entry();
    for (epoch, budget, expected) in [(0, 64, 0), (1, 2, 0), (1, 64, 3)] {
        let counter = AtomicU64::new(epoch);
        let mut cpu = Cpu::new(0x1000, 0x12340);
        cpu.set_x(17, 7);
        cpu.set_x(18, 11);
        cpu.set_nzcv(0xf);
        let mut frame = prepare(&cache, &mut cpu, &mut m, budget, h, &legacy(&counter));
        assert_eq!(
            unsafe { trames_jit_pinned_canary((&mut frame as *mut Frame<Memory>).cast(), entry) },
            0
        );
        assert_eq!(budget - frame.remaining, expected);
        assert_eq!(frame.blocks, u64::from(expected != 0));
        assert_eq!(frame.nzcv, 0xf0000000);
        assert_eq!(frame.sp, 0x12340);
        assert_eq!(frame.pc, if expected == 0 { 0x1000 } else { 0x100c });
        assert_eq!(cpu.x(16), if expected == 0 { 0 } else { 19 });
    }
}
#[test]
fn persistent_pinned_slot_reuses_one_cache_line_and_erases_loans_on_unwind() {
    let mut m = memory();
    let mut cache = Cache::default();
    let checked = m.instruction_identity();
    let h = cache.lookup(&m, 0x1000, 64, 9, checked).unwrap();
    let counter = AtomicU64::new(1);
    let mut cpu = Cpu::new(0x1000, 0);
    let mut previous: *mut Frame<Memory> = std::ptr::null_mut();
    for unwind in [false, true, false] {
        let mut frame = prepare(&cache, &mut cpu, &mut m, 64, h, &legacy(&counter));
        frame.fault = Some(CpuFault::Host("owned fault drop".into()));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let loan = unsafe { session::Session::pinned_frame(&cache.cold.session, frame) };
            let p = loan.pointer();
            assert_eq!(p as usize % 64, 0);
            if !previous.is_null() {
                assert_eq!(p, previous);
            }
            previous = p;
            if unwind {
                panic!("synthetic frame unwind");
            }
        }));
        assert_eq!(result.is_err(), unwind);
        // Read only the projections that Drop explicitly reinitialized.
        unsafe {
            assert!((*previous).cpu.is_null());
            assert!((*previous).memory.is_null());
            assert!((*previous).registers.is_null());
            assert!((*previous).vectors.is_null());
            assert!((*previous).epochs.iter().all(|p| p.is_null()));
            assert!((*previous).links.is_null());
            assert!((*previous).operation.is_null());
        }
    }
}
#[test]
fn unsigned_large_budgets_keep_exact_retirement() {
    let mut m = memory();
    let mut cache = Cache::default();
    let mut cpu = Cpu::new(0x1000, 0);
    cpu.set_x(17, 7);
    cpu.set_x(18, 11);
    for budget in [i64::MAX as u64, (i64::MAX as u64) + 1, u64::MAX] {
        cpu.pc = 0x1000;
        let result = cache.execute(&mut cpu, &mut m, budget).unwrap();
        assert_eq!((result.instructions, result.blocks), (3, 1));
        assert!(result.exit == Exit::Syscall);
        assert_eq!(cpu.x(16), 18);
    }
}

#[test]
fn legacy_cold_continuations_never_enter_a_resident_entry() {
    let mut m = memory();
    m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    for (i, w) in [
        0xf9400020u32,
        0x14000007,
        0,
        0,
        0,
        0,
        0,
        0,
        0x91000400,
        0xd4000001,
    ]
    .into_iter()
    .enumerate()
    {
        m.write_array(0x1000 + i as u64 * 4, w.to_le_bytes())
            .unwrap();
    }
    m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    m.map(0x40000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write_array(0x40000, 7u64.to_le_bytes()).unwrap();
    let mut registry = Default::default();
    let mut view = m.parallel_view(&mut registry).unwrap();
    assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
    let checked = view.instruction_identity();
    let mut cache = Cache::default();
    let from = cache.lookup(&view, 0x1000, 64, 24, checked).unwrap();
    let to = cache.lookup(&view, 0x1020, 64, 24, checked).unwrap();
    let old = compile_body(
        &view,
        0x1000,
        64,
        from.slot,
        24,
        crate::features::profile().allowed,
        CompileContext {
            arena: Some(&cache.cold.code_arena),
            indirect: true,
            unified: true,
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();
    let node = cache.nodes[from.slot].as_mut().unwrap();
    node.block = Some(old.block);
    node.memory = old.memory;
    cache.active = Some((checked, 24));
    cache.connect(from, to, checked);
    assert_eq!(cache.links[from.slot], 0);
    let mut cpu = Cpu::new(0x1000, 0);
    cpu.set_x(1, 0x40000);
    let result = cache.execute(&mut cpu, &mut view, 64).unwrap();
    assert_eq!(
        (result.instructions, result.blocks, cpu.pc, cpu.x(0)),
        (2, 1, 0x1020, 7)
    );
    assert!(result.exit == Exit::Continue);
    let result = cache.execute(&mut cpu, &mut view, 64).unwrap();
    assert_eq!(
        (result.instructions, result.blocks, cpu.pc, cpu.x(0)),
        (2, 1, 0x1028, 8)
    );
    assert!(result.exit == Exit::Syscall);
}
#[test]
fn non_window_exclusive_blocks_keep_the_same_resident_entry() {
    let mut m = memory();
    m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    // LDAXR w16,[x1]; B target; target: MOV w0,#0; RET x30.
    for (i, w) in [
        0x885ffc30u32,
        0x14000007,
        0,
        0,
        0,
        0,
        0,
        0,
        0x52800000,
        0xd65f03c0,
        0xd4000001,
    ]
    .into_iter()
    .enumerate()
    {
        m.write_array(0x1000 + i as u64 * 4, w.to_le_bytes())
            .unwrap();
    }
    m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    m.map(0x40000, PAGE_SIZE, Permissions::RW).unwrap();
    m.write_array(0x40000, 7u32.to_le_bytes()).unwrap();
    let mut cache = Cache::default();
    let checked = m.instruction_identity();
    let a = cache.lookup(&m, 0x1000, 64, 24, checked).unwrap();
    let b = cache.lookup(&m, 0x1020, 64, 24, checked).unwrap();
    assert!(cache.node(a).unwrap().block.as_ref().unwrap().pinned);
    assert!(cache.node(b).unwrap().block.as_ref().unwrap().pinned);
    cache.active = Some((checked, 24));
    cache.connect(a, b, checked);
    let mut cpu = Cpu::new(0x1000, 0);
    cpu.set_x(1, 0x40000);
    cpu.set_x(30, 0x1028);
    let result = cache.execute(&mut cpu, &mut m, 64).unwrap();
    assert_eq!(
        (result.instructions, cpu.pc, cpu.x(0), cpu.x(16)),
        (4, 0x1028, 0, 7)
    );
    assert!(result.exit == Exit::Continue);
}
