// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_memory::{Memory, Permissions};
fn memory(words: &[u32]) -> Memory {
    let mut m = Memory::default();
    m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    for (i, word) in words.iter().enumerate() {
        m.write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
            .unwrap();
    }
    m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    let length = 4 * (PAGE_SIZE as usize).max(trames_memory::host_mapping_granule());
    m.map(0x40000, length as u64, Permissions::RW).unwrap();
    m.write(0x40000, &vec![0x19; length]).unwrap();
    m
}
fn compare(words: &[u32], counter: u64, budgets: &[u64]) {
    let mut a = memory(words);
    let mut b = memory(words);
    let trace = Loop::compile(&a, 0x1000, 64, 24)
        .unwrap()
        .expect("admitted loop");
    let mut actual = Cpu::new(0x1000, 0x42000);
    actual.set_x(1, 0x40f00);
    actual.set_x(2, counter);
    actual.set_x(3, 0x42f00);
    actual.set_nzcv(13);
    let mut expected = actual.clone();
    for budget in budgets {
        let Some(run) = trace.execute(&mut actual, &mut a, *budget, true).unwrap() else {
            panic!("resident affine operands declined");
        };
        assert!(run.instructions > 0 && run.instructions <= *budget);
        expected.run_slice(&mut b, run.instructions);
        assert_eq!(
            actual.architectural_state(),
            expected.architectural_state(),
            "budget={budget}"
        );
        assert_eq!(
            a.read_array::<16384>(0x40000).unwrap(),
            b.read_array::<16384>(0x40000).unwrap()
        );
        if actual.pc != 0x1000 {
            break;
        }
    }
}
#[test]
fn affine_full_and_budget_limited_traces_match_every_architectural_field() {
    for words in [
        vec![
            0xf9400020, 0x8b020000, 0xf9000020, 0xf1000442, 0x54ffff81, 0xd4000001,
        ],
        vec![
            0xf9400020, 0x91000400, 0xf9000020, 0xf1000442, 0x54ffff81, 0xd4000001,
        ],
        vec![
            0xf9400020, 0x91000400, 0xf8008420, 0xf1000442, 0x54ffff81, 0xd4000001,
        ],
        vec![
            0xf85f8420, 0x91000400, 0xf81f8460, 0xf1000442, 0x54ffff81, 0xd4000001,
        ],
        vec![
            0xf9400020, 0xf9000060, 0x91002021, 0xd1002063, 0xf1000442, 0x54ffff61, 0xd4000001,
        ],
        vec![
            0xf8408c20, 0x91000400, 0xf8008460, 0xf1000442, 0x54ffff81, 0xd4000001,
        ],
        vec![
            0xf9400020, 0x91000400, 0xf9000020, 0x14000005, 0xd503201f, 0xd503201f, 0xd503201f,
            0xd503201f, 0xf9400060, 0x91000c00, 0xf9000060, 0xf1000442, 0x54fffe81, 0xd4000001,
        ],
    ] {
        compare(&words, 17, &[4096]);
        compare(&words, 17, &[17, 31, 61, 4096]);
    }
}
#[test]
fn affine_conditional_and_high_bit_test_branches_keep_guest_flags() {
    for test in [
        0xb5ffff82,
        0xb4ffff82,
        0x54ffff80,
        0x54ffff81,
        0xb7400002 | (((-4i32 as u32) & 0x3fff) << 5),
    ] {
        let words = [
            0xf9400020, 0x91000400, 0xf9000020, 0xf1000442, test, 0xd4000001,
        ];
        compare(&words, (1 << 40) + 2, &[35]);
        compare(&words, 3, &[4096]);
    }
}
#[test]
fn complete_native_loop_bodies_have_only_the_original_instructions() {
    for (words, length) in [
        (
            vec![0xf9400020, 0x91000400, 0xf8008420, 0xf1000442, 0x54ffff81],
            5,
        ),
        (
            vec![
                0xf9400020, 0x91000400, 0xf9000020, 0x14000005, 0xd503201f, 0xd503201f, 0xd503201f,
                0xd503201f, 0xf9400060, 0x91000c00, 0xf9000060, 0xf1000442, 0x54fffe81,
            ],
            13,
        ),
    ] {
        let original = words.clone();
        let m = memory(&words);
        let trace = Loop::compile(&m, 0x1000, 64, 24).unwrap().unwrap();
        let code = &trace.complete.as_ref().unwrap().1;
        let words = unsafe {
            std::slice::from_raw_parts(code.pointer.cast::<u32>(), code.word_count() as usize)
        };
        let (index, word) = words
            .iter()
            .enumerate()
            .find(|(_, w)| **w & 0xff00001f == 0x54000001)
            .unwrap();
        let delta = ((((word >> 5) & 0x7ffff) as i64) << 45) >> 45;
        assert_eq!(-delta + 1, length);
        assert!(index as i64 + delta >= 0);
        assert_eq!(&words[(index as i64 + delta) as usize..=index], original);
    }
}
#[test]
fn read_write_permission_and_unaligned_operands_decline_without_retirement() {
    let words = [0xf9400020, 0xf9000020, 0xf1000442, 0x54ffffa1];
    for permission in [
        Permissions::R,
        Permissions {
            read: false,
            write: true,
            execute: false,
        },
    ] {
        let mut m = memory(&words);
        m.protect(0x40000, PAGE_SIZE, permission).unwrap();
        let trace = Loop::compile(&m, 0x1000, 64, 24).unwrap().unwrap();
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(1, 0x40000);
        cpu.set_x(2, 3);
        let before = cpu.architectural_state();
        assert!(trace
            .execute(&mut cpu, &mut m, 4096, true)
            .unwrap()
            .is_none());
        assert_eq!(cpu.architectural_state(), before);
    }
    let mut m = memory(&words);
    let trace = Loop::compile(&m, 0x1000, 64, 24).unwrap().unwrap();
    let mut cpu = Cpu::new(0x1000, 0);
    cpu.set_x(1, 0x40003);
    cpu.set_x(2, 3);
    assert!(trace
        .execute(&mut cpu, &mut m, 4096, true)
        .unwrap()
        .is_none());
    for mode in [0, 8, 9, 25, 26, 28] {
        assert!(Loop::compile(&m, 0x1000, 64, mode).unwrap().is_none());
    }
}

#[test]
fn real_alias_faults_after_completed_iterations_publish_precise_state() {
    use std::cell::Cell;
    use trames_memory::{Access, InstructionEpochs, MemoryError};
    struct Revoked {
        memory: Memory,
        alias: Cell<usize>,
        restored: Cell<bool>,
        store: bool,
        fail: bool,
    }
    impl Revoked {
        fn restore(&self) {
            let alias = self.alias.get();
            if alias != 0 {
                // SAFETY: the test owns this live CPU alias; native execution
                // has returned before the canonical retry observes it.
                assert_eq!(
                    unsafe {
                        libc::mprotect(
                            alias as *mut _,
                            trames_memory::host_mapping_granule(),
                            libc::PROT_READ | libc::PROT_WRITE,
                        )
                    },
                    0
                );
                self.alias.set(0);
                self.restored.set(true);
            }
        }
    }
    impl Drop for Revoked {
        fn drop(&mut self) {
            self.restore();
        }
    }
    impl CpuMemory for Revoked {
        fn atomic_update<T>(
            &mut self,
            a: u64,
            n: usize,
            f: impl FnOnce(&mut [u8]) -> (T, bool),
        ) -> Result<T, MemoryError> {
            self.restore();
            self.memory.atomic_update(a, n, f)
        }
        fn exclusive_read(&mut self, a: u64, o: &mut [u8]) -> Result<u128, MemoryError> {
            self.restore();
            self.memory.exclusive_read(a, o)
        }
        fn exclusive_write(
            &mut self,
            a: u64,
            b: &[u8],
            t: Option<u128>,
        ) -> Result<bool, MemoryError> {
            self.restore();
            self.memory.exclusive_write(a, b, t)
        }
        fn mapped_at_or_after(&self, a: u64) -> bool {
            self.memory.mapped_at_or_after(a)
        }
        fn read(&self, a: u64, o: &mut [u8]) -> Result<(), MemoryError> {
            let revoked = self.alias.get() != 0;
            self.restore();
            if self.fail && revoked {
                return Err(MemoryError::Unmapped(a));
            }
            self.memory.read(a, o)
        }
        fn write(&mut self, a: u64, b: &[u8]) -> Result<(), MemoryError> {
            let revoked = self.alias.get() != 0;
            self.restore();
            if self.fail && revoked {
                return Err(MemoryError::Unmapped(a));
            }
            self.memory.write(a, b)
        }
        fn check(&self, a: u64, n: usize, k: Access) -> Result<(), MemoryError> {
            self.memory.check(a, n, k)
        }
        fn check_translation(&self, a: u64) -> Result<(), MemoryError> {
            self.memory.check_translation(a)
        }
        fn fetch_u32(&self, a: u64) -> Result<u32, MemoryError> {
            self.memory.fetch_u32(a)
        }
        fn instruction_identity(&self) -> (u64, u64, u64) {
            self.memory.instruction_identity()
        }
        fn instruction_page_identity(&self, a: u64) -> Result<(u64, u64, u64), MemoryError> {
            self.memory.instruction_page_identity(a)
        }
        fn instruction_epochs(&self) -> Option<InstructionEpochs<'_>> {
            self.memory.instruction_epochs()
        }
        unsafe fn cpu_native_read_write_span(&mut self, a: u64, n: usize) -> Option<usize> {
            let pointer = unsafe { self.memory.cpu_native_read_write_span(a, n) }?;
            let granule = trames_memory::host_mapping_granule();
            let alias = (pointer & !(granule - 1)) + granule;
            self.alias.set(alias);
            // Revoke the second host granule, after two complete iterations.
            assert_eq!(
                unsafe {
                    libc::mprotect(
                        alias as *mut _,
                        granule,
                        if self.store {
                            libc::PROT_READ
                        } else {
                            libc::PROT_NONE
                        },
                    )
                },
                0
            );
            Some(pointer)
        }
    }
    let words = [
        0xf9400020, 0x91000400, 0xf8008420, 0xf1000442, 0x54ffff81, 0xd4000001,
    ];
    for fail in [false, true] {
        for store in [false, true] {
            for budget in [20, 4096] {
                let mut actual = Revoked {
                    memory: memory(&words),
                    alias: Cell::new(0),
                    restored: Cell::new(false),
                    store,
                    fail,
                };
                let mut reference = memory(&words);
                let trace = Loop::compile(&actual, 0x1000, 64, 24).unwrap().unwrap();
                let mut cpu = Cpu::new(0x1000, 0);
                cpu.set_x(
                    1,
                    0x40000 + trames_memory::host_mapping_granule() as u64 - 16,
                );
                cpu.set_x(2, 8);
                cpu.set_nzcv(13);
                let mut expected = cpu.clone();
                let result = trace.execute(&mut cpu, &mut actual, budget, true);
                assert!(actual.restored.get());
                let retired = if fail {
                    let (retired, blocks, fault) = result.unwrap_err();
                    assert_eq!(retired, if store { 12 } else { 10 });
                    assert_eq!(blocks, if store { 3 } else { 2 });
                    assert!(matches!(fault, CpuFault::Memory { .. }));
                    retired
                } else {
                    let run = result.unwrap().unwrap();
                    assert_eq!(run.instructions, if store { 13 } else { 11 });
                    run.instructions
                };
                expected.run_slice(&mut reference, retired);
                assert_eq!(cpu.architectural_state(), expected.architectural_state());
                let length = 4 * (PAGE_SIZE as usize).max(trames_memory::host_mapping_granule());
                let mut a = vec![0; length];
                let mut b = a.clone();
                actual.read(0x40000, &mut a).unwrap();
                reference.read(0x40000, &mut b).unwrap();
                assert_eq!(a, b);
            }
        }
    }
}

#[test]
fn affine_entries_preserve_callee_registers_and_stack_on_all_returns() {
    let words = [0xf9400020, 0x91000400, 0xf9000020, 0xf1000442, 0x54ffff81];
    for path in 0..3 {
        let mut m = memory(&words);
        let trace = Loop::compile(&m, 0x1000, 64, 24).unwrap().unwrap();
        let alias = unsafe { m.cpu_native_read_write_span(0x40000, 8) }.unwrap();
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(1, 0x40000);
        cpu.set_x(2, 3);
        // SAFETY: Context contains only integer and nullable raw-pointer fields.
        // This entry uses the supplied pointer, remaining count and NZCV only.
        let mut context: Context = unsafe { std::mem::zeroed() };
        context.pointers[0] = alias;
        context.remaining = if path == 1 { 1 } else { 3 };
        let code = if path == 1 {
            &trace.bounded
        } else {
            &trace.complete.as_ref().unwrap().1
        };
        let granule = trames_memory::host_mapping_granule();
        let page = alias & !(granule - 1);
        if path == 2 {
            assert_eq!(
                unsafe { libc::mprotect(page as *mut _, granule, libc::PROT_READ) },
                0
            );
        }
        let mut observed = [19u64, 20, 21, 22, 23];
        let status: usize;
        // SAFETY: exact generated C ABI and finite admitted operands. The outer
        // asm preserves host x19/LR/SP; the other five bindings are explicit
        // canaries, including the register-bank owner on a real alias fault.
        unsafe {
            std::arch::asm!(
            "stp x19,x30,[sp,#-16]!","mov x19,#19","blr x9",
            "str x19,[x24]","ldp x19,x30,[sp],#16",
            in("x9") code.pointer,inlateout("x0") cpu.native_register_pointers().0=>status,
            in("x1") &mut context,in("x24") observed.as_mut_ptr(),
            inlateout("x20") observed[1],inlateout("x21") observed[2],
            inlateout("x22") observed[3],inlateout("x23") observed[4],clobber_abi("C"));
        }
        if path == 2 {
            assert_eq!(
                unsafe {
                    libc::mprotect(page as *mut _, granule, libc::PROT_READ | libc::PROT_WRITE)
                },
                0
            );
        }
        assert_eq!(observed, [19, 20, 21, 22, 23]);
        assert_eq!(status, if path == 2 { 2 } else { 0 });
    }
}

#[test]
#[ignore = "manual release measurement; run alone without compilers or other benchmarks"]
fn profile_native_heap_alias_and_entry_costs() {
    use std::{
        hint::black_box,
        time::{Duration, Instant},
    };
    let words = [
        0xf9400020, 0x91000400, 0xf9000020, 0x14000005, 0xd503201f, 0xd503201f, 0xd503201f,
        0xd503201f, 0xf9400060, 0x91000c00, 0xf9000060, 0xf1000442, 0x54fffe81,
    ];
    let mut m = memory(&words);
    let trace = Loop::compile(&m, 0x1000, 64, 24).unwrap().unwrap();
    let code = &trace.complete.as_ref().unwrap().1;
    let raw = unsafe {
        std::slice::from_raw_parts(code.pointer.cast::<u32>(), code.word_count() as usize)
    };
    eprintln!("complete_code_words={raw:08x?}");
    let mut heap = vec![0u64; 64];
    for lane in ["same-code-heap", "same-code-alias", "product-trace-entry"] {
        let mut samples = Vec::new();
        let warmed = Instant::now() + Duration::from_millis(250);
        while samples.len() < 20 {
            let mut cpu = Cpu::new(0x1000, 0);
            cpu.set_x(1, 0x40000);
            cpu.set_x(3, 0x40100);
            cpu.set_x(2, 65536);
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
                    sp: 0,
                    nzcv: 0,
                },
                pointers: [0; BASES],
                remaining: 65536,
            };
            if lane != "product-trace-entry" {
                let pointer = if lane == "same-code-heap" {
                    heap.as_mut_ptr() as usize
                } else {
                    unsafe { m.cpu_native_read_write_span(0x40000, 512) }.unwrap()
                };
                context.pointers[0] = pointer;
                context.pointers[1] = pointer + 256;
            }
            let measured = Instant::now() >= warmed;
            let begin = Instant::now();
            if lane == "product-trace-entry" {
                assert!(trace
                    .execute(&mut cpu, &mut m, 1_000_000, true)
                    .unwrap()
                    .is_some());
            } else {
                let entry: unsafe extern "C" fn(*mut u64, *mut Context) -> u64 =
                    unsafe { std::mem::transmute(code.pointer) };
                assert_eq!(
                    unsafe { entry(cpu.native_register_pointers().0, &mut context) },
                    0
                );
            }
            let ns = begin.elapsed().as_nanos();
            black_box((&heap, &cpu));
            if measured {
                samples.push(ns);
            }
        }
        let raw = samples.clone();
        samples.sort_unstable();
        eprintln!("lane={lane} median_ns={} samples_ns={raw:?}", samples[10]);
    }
    // Identical memory/count separates instruction layout/register choices
    // from alias and product-entry effects.
    for split in [false, true] {
        for (r0, r1, data) in [(1, 3, 0), (19, 20, 0), (19, 20, 1)] {
            let saved = r0 == 19;
            let mut words = if saved {
                vec![0xa9bf53f3, 0xaa0003f3, 0xaa0103f4]
            } else {
                vec![0xaa0103e3, 0xaa0003e1]
            };
            while words.len() % 16 != 0 {
                words.push(0xd503201f);
            }
            let start = words.len();
            for (rn, increment) in [(r0, 1), (r1, 3)] {
                words.extend_from_slice(&[
                    0xf9400000 | (rn << 5) | data,
                    0x91000000 | (increment << 10) | (data << 5) | data,
                    0xf9000000 | (rn << 5) | data,
                ]);
                if split && rn == r0 {
                    words.extend_from_slice(&[
                        0x14000005, 0xd503201f, 0xd503201f, 0xd503201f, 0xd503201f,
                    ]);
                }
            }
            words.push(0xf1000442);
            let at = words.len();
            words.push(0x54000001);
            branch(&mut words, at, start);
            if saved {
                words.push(0xa8c153f3);
            }
            words.push(0xd65f03c0);
            let code = Code::publish(&words).unwrap();
            // SAFETY: this finite fixture touches only its supplied u64s,
            // preserves callee registers/SP, and neither calls nor traps.
            let entry: unsafe extern "C" fn(*mut u64, *mut u64, u64) =
                unsafe { std::mem::transmute(code.pointer) };
            let mut samples = Vec::new();
            let warmed = Instant::now() + Duration::from_millis(250);
            while samples.len() < 20 {
                let pointer = heap.as_mut_ptr();
                let measured = Instant::now() >= warmed;
                let begin = Instant::now();
                unsafe { entry(pointer, pointer.add(32), 65536) };
                let ns = begin.elapsed().as_nanos();
                black_box(&heap);
                if measured {
                    samples.push(ns);
                }
            }
            samples.sort_unstable();
            eprintln!("control_split={split} base={r0}/{r1} data={data} median_ns={} samples_ns={samples:?}",samples[10]);
        }
    }
}

#[test]
fn page_windows_with_multiple_early_exits_match_every_architectural_field() {
    // Two postincrement byte streams, early mismatch and zero exits.
    let words = [
        0x38401420, 0x38401464, 0x6b04001f, 0x54000081, 0x34000060, 0xf1000442, 0x54ffff41,
        0xd4000001,
    ];
    compare(&words, 1000, &[96, 4096, 4096]);
    let reverse = [
        0x385ff420, 0x385ff464, 0x6b04001f, 0x54000061, 0xf1000442, 0x54ffff61, 0xd4000001,
    ];
    compare(&reverse, 1000, &[96, 4096, 4096]);
    for mismatch in [0, 3, 255, 260] {
        let mut a = memory(&words);
        let mut b = memory(&words);
        for m in [&mut a, &mut b] {
            m.write_array(0x42f00 + mismatch, [0xfe]).unwrap();
        }
        let trace = Loop::compile(&a, 0x1000, 64, 24).unwrap().unwrap();
        assert_eq!(trace.early.len(), 2);
        assert!(trace.complete.is_none());
        let mut actual = Cpu::new(0x1000, 0x42000);
        actual.set_x(1, 0x40f00);
        actual.set_x(3, 0x42f00);
        actual.set_x(2, 1000);
        actual.set_nzcv(13);
        let mut expected = actual.clone();
        loop {
            let run = trace
                .execute(&mut actual, &mut a, 8192, false)
                .unwrap()
                .unwrap();
            assert!(run.instructions > 0 && run.instructions <= 8192);
            expected.run_slice(&mut b, run.instructions);
            assert_eq!(
                actual.architectural_state(),
                expected.architectural_state(),
                "mismatch={mismatch}"
            );
            if actual.pc != 0x1000 {
                break;
            }
        }
        assert_eq!(actual.pc, 0x101c);
        assert_eq!(actual.x(1), 0x40f00 + mismatch + 1);
        assert_eq!(actual.x(3), 0x42f00 + mismatch + 1);
    }
}

#[test]
fn a_window_never_requires_the_unmapped_page_after_a_real_early_exit() {
    let words = [
        0x38401420, 0x38401464, 0x6b04001f, 0x54000061, 0xf1000442, 0x54ffff61, 0xd4000001,
    ];
    let mut a = memory(&words);
    let mut b = memory(&words);
    for m in [&mut a, &mut b] {
        m.unmap(0x41000, PAGE_SIZE * 3).unwrap();
        m.write_array(0x40ff3, [0xfe]).unwrap();
    }
    let trace = Loop::compile(&a, 0x1000, 64, 24).unwrap().unwrap();
    let mut actual = Cpu::new(0x1000, 0x40000);
    actual.set_x(1, 0x40ff8);
    actual.set_x(3, 0x40ff0);
    actual.set_x(2, 1_000_000);
    let mut expected = actual.clone();
    let run = trace
        .execute(&mut actual, &mut a, 8192, false)
        .unwrap()
        .unwrap();
    assert_eq!(run.instructions, 22);
    expected.run_slice(&mut b, run.instructions);
    assert_eq!(actual.architectural_state(), expected.architectural_state());
    assert_eq!(actual.pc, 0x1018);
}

#[test]
fn an_internal_diamond_or_large_recurrence_keeps_the_canonical_compiler() {
    // Early branch into the loop body has path-dependent execution; decline.
    let m = memory(&[0x38401420, 0x34000040, 0x91000400, 0xf1000442, 0x54ffff81]);
    assert!(Loop::compile(&m, 0x1000, 64, 24).unwrap().is_none());
    // A 4096-byte update is not a bounded small-stride window.
    let m = memory(&[
        0x39400020, 0x34000080, 0x91400421, 0xf1000442, 0x54ffff81, 0xd4000001,
    ]);
    assert!(Loop::compile(&m, 0x1000, 64, 24).unwrap().is_none());
}

#[test]
fn consumed_page_window_declines_before_an_unmapped_load_without_retirement() {
    let words = [
        0x38401420, 0x38401464, 0x6b04001f, 0x54000061, 0xf1000442, 0x54ffff61, 0xd4000001,
    ];
    let mut a = memory(&words);
    let mut b = memory(&words);
    for m in [&mut a, &mut b] {
        m.unmap(0x41000, PAGE_SIZE * 3).unwrap();
    }
    let trace = Loop::compile(&a, 0x1000, 64, 24).unwrap().unwrap();
    let mut actual = Cpu::new(0x1000, 0x40000);
    actual.set_x(1, 0x40ff8);
    actual.set_x(3, 0x40ff0);
    actual.set_x(2, 1_000_000);
    let mut expected = actual.clone();
    let run = trace
        .execute(&mut actual, &mut a, 8192, false)
        .unwrap()
        .unwrap();
    assert_eq!(run.instructions, 48);
    expected.run_slice(&mut b, run.instructions);
    assert_eq!(actual.architectural_state(), expected.architectural_state());
    let before = actual.architectural_state();
    assert!(trace
        .execute(&mut actual, &mut a, 8192, false)
        .unwrap()
        .is_none());
    assert_eq!(actual.architectural_state(), before);
    assert!(matches!(
        actual.run_slice(&mut a, 1),
        trames_engine::SliceOutcome::Fault(_)
    ));
    assert_eq!(actual.architectural_state(), before);
    assert!(Loop::compile_with_windows(&a, 0x1000, 64, 24, false)
        .unwrap()
        .is_none());
    let old = memory(&[0xf9400020, 0xf9000060, 0xf1000442, 0x54ffffa1]);
    assert!(Loop::compile_with_windows(&old, 0x1000, 64, 24, false)
        .unwrap()
        .is_some());
}

#[test]
fn shared_multi_exit_windows_match_exact_state_across_pages_and_reverse_scans() {
    for reverse in [false, true] {
        for mismatch in [0u64, 3, 255, 260, 999] {
            let (first, second) = if reverse {
                (0x385ff420, 0x385ff464)
            } else {
                (0x38401420, 0x38401464)
            };
            let words = [
                first, second, 0x6b04001f, 0x54000081, 0x34000060, 0xf1000442, 0x54ffff41,
                0xd4000001,
            ];
            let mut root = memory(&words);
            let mut reference = memory(&words);
            let delta = if reverse {
                -(mismatch as i64)
            } else {
                mismatch as i64
            };
            for m in [&mut root, &mut reference] {
                m.write_array((0x42f00i64 + delta) as u64, [0xfe]).unwrap();
            }
            let mut view = root.parallel_view(&mut Default::default()).unwrap();
            let code = Loop::compile(&view, 0x1000, 64, 24 | SHARED_PRIMARY)
                .unwrap()
                .unwrap();
            let mut actual = Cpu::new(0x1000, 0x43000);
            actual.set_x(1, 0x40f00);
            actual.set_x(3, 0x42f00);
            actual.set_x(2, 1000);
            actual.set_nzcv(13);
            let mut expected = actual.clone();
            let before = actual.architectural_state();
            assert!(code
                .execute(&mut actual, &mut view, 8192, false)
                .unwrap()
                .is_none());
            assert_eq!(
                actual.architectural_state(),
                before,
                "disabled batch retires nothing"
            );
            while actual.pc == 0x1000 {
                let run = code
                    .execute(&mut actual, &mut view, 8192, true)
                    .unwrap()
                    .expect("qualified shared window");
                assert!(run.instructions > 0 && run.instructions <= 8192);
                expected.run_slice(&mut reference, run.instructions);
                assert_eq!(
                    actual.architectural_state(),
                    expected.architectural_state(),
                    "reverse={reverse}, mismatch={mismatch}"
                );
            }
            assert_eq!(actual.pc, 0x101c);
            assert_eq!(
                actual.x(1),
                (0x40f00i64 + delta + if reverse { -1 } else { 1 }) as u64
            );
        }
    }
}

#[test]
fn shared_cfg_lease_excludes_an_opaque_atomic_partial_payload() {
    let words = [
        0xf9400020, 0xf9400064, 0xeb04001f, 0x540000a1, 0x384014a6, 0xf1000442, 0x54ffff41,
        0xd4000001, 0xd4000001,
    ];
    let mut root = memory(&words);
    let mut a = root.parallel_view(&mut Default::default()).unwrap();
    let mut b = a.clone();
    // SAFETY: complete idle set, source remains idle until both Views finish.
    assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut a, &mut b]) });
    let code = Loop::compile(&a, 0x1000, 64, 24).unwrap().unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let active = stop.clone();
    let (send, receive) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || {
        send.send(()).unwrap();
        for i in 0..100_000 {
            if active.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            b.atomic_update(0x40000, 16, |bytes| {
                bytes[..8].fill((i & 255) as u8);
                std::thread::yield_now();
                bytes[8..].fill((i & 255) as u8);
                ((), true)
            })
            .unwrap();
        }
    });
    receive.recv().unwrap();
    for _ in 0..128 {
        let mut cpu = Cpu::new(0x1000, 0x43000);
        cpu.set_x(1, 0x40000);
        cpu.set_x(3, 0x40008);
        cpu.set_x(5, 0x41000);
        cpu.set_x(2, 512);
        let run = code.execute(&mut cpu, &mut a, 8192, true).unwrap().unwrap();
        assert_eq!(run.instructions, 512 * 7);
        assert_eq!(
            cpu.pc, 0x101c,
            "a held batch mask cannot expose a partial opaque transaction"
        );
        assert_eq!(cpu.x(0), cpu.x(4));
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.join().unwrap();
}
