// SPDX-License-Identifier: GPL-3.0-or-later

    use super::*;

    #[test]
    fn dynamic_library_working_set_stays_compiled_after_warmup() {
        const BLOCKS: usize = 512;
        let mut memory = trames_memory::Memory::default();
        memory
            .map(0x1000, (BLOCKS * 8) as u64, trames_memory::Permissions::RW)
            .unwrap();
        for index in 0..BLOCKS {
            memory
                .write_array(0x1000 + index as u64 * 8, 0x91000400u32.to_le_bytes())
                .unwrap();
            memory
                .write_array(0x1004 + index as u64 * 8, 0xd4000001u32.to_le_bytes())
                .unwrap();
        }
        memory
            .protect(0x1000, (BLOCKS * 8) as u64, trames_memory::Permissions::RX)
            .unwrap();
        let mut cpu = Cpu::new(0x1000, 0);
        let mut cache = Cache::default();
        for _ in 0..3 {
            for index in 0..BLOCKS {
                cpu.pc = 0x1000 + index as u64 * 8;
                let run = cache.execute(&mut cpu, &mut memory, 64).unwrap();
                assert_eq!(run.instructions, 2);
                assert!(run.exit == Exit::Syscall);
            }
            assert_eq!(cache.compilation_stats().blocks, BLOCKS as u64);
        }
        assert_eq!(cpu.x(0), (3 * BLOCKS) as u64);
    }

    #[test]
    fn cold_code_stream_does_not_evict_a_repeatedly_used_block() {
        let blocks = CACHE_LIMIT + 32;
        let length = ((blocks + 1) * 8).div_ceil(PAGE_SIZE as usize) as u64 * PAGE_SIZE;
        let mut memory = trames_memory::Memory::default();
        memory
            .map(0x1000, length, trames_memory::Permissions::RW)
            .unwrap();
        for index in 0..=blocks {
            memory
                .write_array(0x1000 + index as u64 * 8, 0x91000400u32.to_le_bytes())
                .unwrap();
            memory
                .write_array(0x1004 + index as u64 * 8, 0xd4000001u32.to_le_bytes())
                .unwrap();
        }
        memory
            .protect(0x1000, length, trames_memory::Permissions::RX)
            .unwrap();
        let mut cpu = Cpu::new(0x1000, 0);
        let mut cache = Cache::default();
        cache.execute(&mut cpu, &mut memory, 64).unwrap();
        for index in 1..=blocks {
            cpu.pc = 0x1000 + index as u64 * 8;
            cache.execute(&mut cpu, &mut memory, 64).unwrap();
            if index % 16 == 0 {
                let before = cache.compilation_stats().blocks;
                cpu.pc = 0x1000;
                cache.execute(&mut cpu, &mut memory, 64).unwrap();
                assert_eq!(
                    cache.compilation_stats().blocks,
                    before,
                    "hot block at cold entry {index}"
                );
            }
        }
    }

    #[test]
    fn scheduling_prefixes_keep_exact_retirement_without_polluting_the_working_set() {
        const BLOCKS: usize = 80;
        let length = (BLOCKS * 256) as u64;
        let mut memory = trames_memory::Memory::default();
        memory
            .map(0x1000, length, trames_memory::Permissions::RW)
            .unwrap();
        for index in 0..BLOCKS * 64 {
            memory
                .write_array(0x1000 + index as u64 * 4, 0x91000400u32.to_le_bytes())
                .unwrap();
        }
        memory
            .protect(0x1000, length, trames_memory::Permissions::RX)
            .unwrap();
        let mut cpu = Cpu::new(0x1000, 0);
        let mut cache = Cache::default();
        let mut retired = 0;
        for index in 0..BLOCKS {
            let base = 0x1000 + index as u64 * 256;
            cpu.pc = base;
            assert_eq!(
                cache
                    .execute(&mut cpu, &mut memory, 64)
                    .unwrap()
                    .instructions,
                64
            );
            retired += 64;
            for budget in [1, 2, 7, 31, 63] {
                cpu.pc = base;
                assert_eq!(
                    cache
                        .execute(&mut cpu, &mut memory, budget)
                        .unwrap()
                        .instructions,
                    budget
                );
                assert_eq!(cpu.pc, base + budget * 4);
                retired += budget;
            }
        }
        assert_eq!(cpu.x(0), retired);
        assert!(cache.cold.index.len() <= BLOCKS + 1);
    }

    #[test]
    fn high_cache_slots_preserve_dynamic_links_and_syscall_tails() {
        for first in [0x14000004, 0xd61f0000] {
            let mut memory = memory(&[first, 0, 0, 0, 0xd4000001]);
            let mut cpu = Cpu::new(0x1000, 0);
            cpu.set_x(0, 0x1010);
            let mut cache = Cache::default();
            cache.cold.victim = PREFIX_SLOT - 2;
            cache.execute(&mut cpu, &mut memory, 64).unwrap();
            let source = cache.hot.unwrap();
            assert!(source.slot > 4095);
            assert!(cache.execute(&mut cpu, &mut memory, 64).unwrap().exit == Exit::Syscall);
            cpu.pc = 0x1000;
            let run = cache.execute(&mut cpu, &mut memory, 64).unwrap();
            assert_eq!(run.instructions, 2);
            assert!(run.exit == Exit::Syscall);
            assert_eq!(cpu.pc, 0x1014);
        }
    }

    #[test]
    fn identical_memory_helpers_share_rx_ownership_and_retire_after_last_user() {
        let words = [0xd503245f, 0xf9400000, 0xd65f03c0];
        let first = Code::shared(&words).unwrap();
        let pointer = first.pointer;
        let retained = Rc::downgrade(&first);
        let second = Code::shared(&words).unwrap();
        assert!(Rc::ptr_eq(&first, &second));
        drop(first);
        assert_eq!(second.pointer, pointer);
        drop(second);
        assert!(retained.upgrade().is_none());
    }

    #[test]
    fn structure_register_groups_reuse_packed_bindings_without_emitted_traffic() {
        let mut v = Vectors::new();
        let mut words = Vec::new();
        let mut traffic = CompilationStats::default();
        let host = v.group(&mut words, &mut traffic, 31, 4, false);
        assert!((16..=28).contains(&host));
        assert!(words.is_empty()); // Full loads do not read old destinations.
        for i in 0..4 {
            v.bindings[Vectors::slot(host) + i].as_mut().unwrap().dirty = true;
        }
        assert_eq!(v.group(&mut words, &mut traffic, 31, 4, true), host);
        assert!(words.is_empty()); // A following store/lane read uses live values.
        assert_eq!((traffic.register_loads, traffic.register_stores), (0, 0));
        for i in 0..4 {
            assert_eq!(
                Vectors::host(v.hosts[(31 + i) & 31] as usize),
                host + i as u32
            );
        }
    }

    #[test]
    fn fp_blocks_preserve_aapcs64_callee_vector_registers() {
        let mut words: Vec<_> = (0..32)
            .map(|r| 0x4ea01c00 | (r << 16) | (r << 5) | r)
            .collect();
        words.extend_from_slice(&[0x1e622820, 0xd4000001]);
        let m = memory(&words);
        let b = compile(&m, 0x1000, 64, 0, 8).unwrap().unwrap();
        assert!(b.block.has_vector);
        let links = [0usize; CACHE_LIMIT * 2];
        let mut vectors = [0u128; 32];
        vectors[1] = 2f64.to_bits() as u128;
        vectors[2] = 3f64.to_bits() as u128;
        let mut f = VectorFrame {
            frame: frame(&links),
        };
        f.frame.link_pcs = vectors.as_mut_ptr().cast();
        let mut registers = [0u64; 31];
        let before = [0x8123456789abcdefu64; 8];
        let mut after = [0u64; 8];
        let _scope = trames_host_compute::Scope::new(0, 0);
        // Explicit callee-register inputs survive the generated C call. LLVM
        // owns saving the host's original d8..d15 around this test's asm.
        unsafe {
            std::arch::asm!(
                "ldp d8,d9,[x23]","ldp d10,d11,[x23,#16]","ldp d12,d13,[x23,#32]","ldp d14,d15,[x23,#48]",
                "mov x0,x21","mov x1,x22","blr x20",
                "stp d8,d9,[x24]","stp d10,d11,[x24,#16]","stp d12,d13,[x24,#32]","stp d14,d15,[x24,#48]",
                in("x20") b.block.code.pointer,in("x21") registers.as_mut_ptr(),in("x22") &mut f,
                in("x23") before.as_ptr(),in("x24") after.as_mut_ptr(),
                out("v8") _,out("v9") _,out("v10") _,out("v11") _,out("v12") _,out("v13") _,out("v14") _,out("v15") _,
                clobber_abi("C"),
            );
        }
        assert_eq!(after, before);
        assert_eq!(vectors[0], 5f64.to_bits() as u128);
        assert_eq!((f.frame.remaining, f.frame.syscall), (30, 1));
    }

    #[test]
    fn vector_register_bindings_are_reused_inside_the_compiled_block() {
        let mut words = vec![0x1e612800; 31];
        words.push(0xd4000001);
        let m = memory(&words);
        let c = compile(&m, 0x1000, 64, 0, 8).unwrap().unwrap();
        assert!(c.block.has_vector);
        assert!(!c.block.has_hardware);
        assert_eq!(c.block.traffic.register_loads, 2);
        assert_eq!(c.block.traffic.register_stores, 1);
        assert!(c.block.traffic.host_words < 100);
    }

    #[test]
    fn lse_and_rcpc_lower_to_one_original_hardware_instruction() {
        let host = crate::features::profile().allowed;
        for word in [
            0xf8240020, 0xf824803f, 0xc8a27c24, 0x48227c24, 0xf8bfc020, 0xd9400020, 0x99800020,
            0xd9000020,
        ] {
            if !crate::features::permits(host, word) {
                continue;
            }
            let m = memory(&[word, 0xd4000001]);
            let op = crate::memory_ops::Operation::compile(&m, 0x1000)
                .unwrap()
                .unwrap();
            let compiled = compile(&m, 0x1000, 64, 0, 8 | 16 | 1).unwrap().unwrap();
            assert_eq!(compiled.block.instructions, 2);
            let words = unsafe {
                std::slice::from_raw_parts(
                    compiled.block.code.pointer.cast::<u32>(),
                    compiled.block.traffic.host_words as usize,
                )
            };
            let mask = if op.atomic.is_some() {
                !0x1f03ff
            } else {
                !0x3ff
            };
            let sites: Vec<_> = words
                .iter()
                .filter(|&&w| w & mask == op.opcode.unwrap() & mask)
                .collect();
            assert_eq!(sites.len(), 1, "{word:08x}");
            if matches!(
                op.atomic,
                Some(crate::memory_ops::Atomic::Cas { pair: true, .. })
            ) {
                assert_eq!((sites[0] >> 16) & 1, 0);
                assert_eq!(sites[0] & 1, 0);
            }
        }
    }

    #[test]
    fn pair_ordered_and_barrier_lowerings_preserve_hardware_opcodes() {
        for word in [
            0xa9400820, 0xa9000820, 0x69400820, 0x28400820, 0xa8000820, 0x08dffc20, 0x489ffc20,
            0x88dffc20, 0xc89ffc20,
        ] {
            let m = memory(&[word, 0xd4000001]);
            let op = crate::memory_ops::Operation::compile(&m, 0x1000)
                .unwrap()
                .unwrap();
            let compiled = compile(&m, 0x1000, 64, 0, 8 | 16 | 1).unwrap().unwrap();
            assert_eq!(compiled.block.instructions, 2);
            let words = unsafe {
                std::slice::from_raw_parts(
                    compiled.block.code.pointer.cast::<u32>(),
                    compiled.block.traffic.host_words as usize,
                )
            };
            let mask = if op.second.is_some() { !0x7fff } else { !0x3ff };
            assert_eq!(
                words
                    .iter()
                    .filter(|&&w| w & mask == op.opcode.unwrap() & mask && (w >> 5) & 31 == 17)
                    .count(),
                1,
                "{word:08x}"
            );
        }
        for base in [0xd50330bf, 0xd503309f] {
            for option in [1, 2, 3, 5, 6, 7, 9, 10, 11, 13, 14, 15] {
                let barrier = base | (option << 8);
                let m = memory(&[barrier, 0xd5033fdf, 0xd4000001]);
                let compiled = compile(&m, 0x1000, 64, 0, 8 | 1).unwrap().unwrap();
                assert_eq!(compiled.block.instructions, 3);
                let words = unsafe {
                    std::slice::from_raw_parts(
                        compiled.block.code.pointer.cast::<u32>(),
                        compiled.block.traffic.host_words as usize,
                    )
                };
                assert!(words.contains(&barrier));
                assert_eq!(
                    words.iter().filter(|&&w| w == barrier).count(),
                    words.iter().filter(|&&w| w == 0xd5033fdf).count()
                );
            }
        }
    }

    #[test]
    fn relaxed_counter_reads_do_not_acquire_implicit_instruction_barriers() {
        for word in [0xd53be020, 0xd53be040, 0xd53be0a0, 0xd53be0c0] {
            let m = memory(&[word, 0xd4000001]);
            let compiled = compile(&m, 0x1000, 64, 0, 8 | 1).unwrap().unwrap();
            let words = unsafe {
                std::slice::from_raw_parts(
                    compiled.block.code.pointer.cast::<u32>(),
                    compiled.block.traffic.host_words as usize,
                )
            };
            assert!(words.iter().any(|w| w & !31 == 0xd53be040));
            assert_eq!(
                words.contains(&0xd5033fdf),
                matches!(word, 0xd53be0a0 | 0xd53be0c0)
            );
        }
    }

    #[test]
    fn direct_entries_preserve_native_callee_registers_on_every_return() {
        for path in 0..3 {
            let mut m = memory(&[0xf9400020, 0x91000400, 0xd4000001]);
            m.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
            m.write_array(0x2000, 42u64.to_le_bytes()).unwrap();
            let compiled = compile(&m, 0x1000, 64, 0, 8 | 16 | 1).unwrap().unwrap();
            let counter = AtomicU64::new(1);
            let links = [0usize; CACHE_LIMIT * 2];
            let mut cpu = Cpu::new(0x1000, 0);
            cpu.set_x(1, 0x2000);
            let checked = m.instruction_identity();
            let cpu_pointer = &mut cpu as *mut Cpu;
            let registers = unsafe { (*cpu_pointer).native_register_pointers().0 };
            let mut f = frame(&links);
            f.epochs[0] = &counter;
            f.expected[0] = u64::from(path != 0);
            if path == 1 {
                f.remaining = 0;
            }
            let session = Rc::new(session::Session::default());
            let _loan = session::Session::borrow(&session);
            let mut fused = MemoryFrame {
                frame: f,
                helper: memory_access::<Memory, true, false> as *const () as usize,
                cpu: cpu_pointer,
                memory: &mut m,
                registers,
                hits: 0,
                pages: session.pages(),
                session: Rc::as_ptr(&session),
                stable: false,
                checked,
                fault: None,
                stats: crate::MemoryStats::default(),
                fp_active: 0,
                fp_resume: 0,
            };
            let mut observed = [19u64, 20, 21, 22, 23];
            // SAFETY: exact generated entry/frame ABI, original code and all
            // epoch/data owners remain live. Explicit canaries verify all new
            // callee-saved registers, including epoch/budget early exits and a
            // normal helper-bearing return. The asm balances the host stack.
            unsafe {
                std::arch::asm!(
                "stp x19,x30,[sp,#-16]!", "mov x19,#19", "blr x9",
                "str x19,[x24]", "ldp x19,x30,[sp],#16",
                in("x9") compiled.code.pointer, in("x0") registers, in("x1") &mut fused,
                in("x24") observed.as_mut_ptr(), inlateout("x20") observed[1],
                inlateout("x21") observed[2], inlateout("x22") observed[3],
                inlateout("x23") observed[4], clobber_abi("C"));
            }
            assert_eq!(observed, [19, 20, 21, 22, 23]);
            assert!(fused.fault.is_none());
            assert_eq!(fused.frame.blocks, u64::from(path == 2));
            assert_eq!(fused.frame.pc, if path == 2 { 0x100c } else { 0x1000 });
            if path == 2 {
                assert_eq!(cpu.x(0), 43);
            }
        }
    }

    #[test]
    fn hardware_admission_preserves_scalar_syscall_tail_cells() {
        let mut m = memory(&[0x91000400, 0xd4000001, 0x17fffffe]);
        assert!(m.cpu_native_available());
        let mut cpu = Cpu::new(0x1008, 0);
        let mut cache = Cache::default();
        for _ in 0..8 {
            let mut retired = 0;
            loop {
                let result = cache.execute(&mut cpu, &mut m, 64).unwrap();
                retired += result.instructions;
                if result.exit == Exit::Syscall {
                    break;
                }
            }
            assert_eq!(retired, 3);
        }
        assert!(cache.tails.iter().any(|&entry| entry != 0));
        assert!(cache.active.is_some_and(|(_, mode)| mode & 16 != 0));
    }
    use std::sync::atomic::AtomicU64;
    use trames_memory::{Memory, Permissions};
    fn memory(words: &[u32]) -> Memory {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        for (i, w) in words.iter().enumerate() {
            m.write_array(0x1000 + i as u64 * 4, w.to_le_bytes())
                .unwrap();
        }
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        m
    }
    fn frame(links: &[usize; CACHE_LIMIT * 2]) -> Frame {
        Frame {
            remaining: 64,
            blocks: 0,
            pc: 0x1000,
            syscall: 0,
            last_slot: NO_SLOT,
            links: links.as_ptr(),
            epochs: [std::ptr::null(); 3],
            expected: [0; 3],
            link_pcs: std::ptr::null(),
            sp: 0,
            nzcv: 0,
        }
    }
    #[test]
    fn guarded_entries_reject_changed_epochs_without_retirement_or_host_svc() {
        let m = memory(&[0x91000400, 0xd4000001]);
        let links = [0usize; CACHE_LIMIT * 2];
        for index in 0..3 {
            let block = compile(&m, 0x1000, 64, 0, 8 | (1 << index))
                .unwrap()
                .unwrap();
            let counter = AtomicU64::new(1);
            let mut f = frame(&links);
            f.epochs[index] = &counter;
            let mut regs = [0u64; 31];
            regs[0] = 123;
            unsafe {
                block.code.call(regs.as_mut_ptr(), &mut f);
            }
            assert_eq!((f.blocks, f.remaining, f.pc, regs[0]), (0, 64, 0x1000, 123));
            f.expected[index] = 1;
            unsafe {
                block.code.call(regs.as_mut_ptr(), &mut f);
            }
            assert_eq!(
                (f.blocks, f.remaining, f.pc, f.syscall, regs[0]),
                (1, 62, 0x1008, 1, 124)
            );
            let words = unsafe {
                std::slice::from_raw_parts(
                    block.code.pointer.cast::<u32>(),
                    block.traffic.host_words as usize,
                )
            };
            assert!(!words.iter().any(|word| word & 0xffe0001f == 0xd4000001));
        }
    }
    #[test]
    fn eviction_revokes_native_edges_before_rx_unmap_and_generations_reject_reuse() {
        let mut m = memory(&[0x14000004, 0, 0, 0, 0xd4000001]);
        let mut cpu = Cpu::new(0x1000, 0);
        let mut cache = Cache::default();
        cache.execute(&mut cpu, &mut m, 64).unwrap();
        let source = cache.hot.unwrap();
        assert!(cache.execute(&mut cpu, &mut m, 64).unwrap().exit == Exit::Syscall);
        let target = cache.hot.unwrap();
        cpu.pc = 0x1000;
        let hit = cache.execute(&mut cpu, &mut m, 64).unwrap();
        assert_eq!(
            (hit.blocks, hit.instructions, hit.exit == Exit::Syscall),
            (2, 2, true)
        );
        assert_ne!(cache.links[source.slot], 0);
        cache.remove(target.slot);
        cache.cold.victim = target.slot; // exercise reuse independently of replacement policy
        assert_eq!(cache.links[source.slot], 0);
        assert!(cache.node(target).is_none());
        cpu.pc = 0x1000;
        let miss = cache.execute(&mut cpu, &mut m, 64).unwrap();
        assert_eq!(
            (miss.blocks, miss.exit == Exit::Syscall, cpu.pc),
            (1, false, 0x1010)
        );
        assert!(cache.execute(&mut cpu, &mut m, 64).unwrap().exit == Exit::Syscall);
        let replacement = cache.hot.unwrap();
        assert_eq!(target.slot, replacement.slot);
        assert_ne!(target.generation, replacement.generation);
        cpu.pc = 0x1000;
        assert_eq!(cache.execute(&mut cpu, &mut m, 64).unwrap().blocks, 2);
    }
    #[test]
    fn memory_runner_keeps_native_scalar_edges_and_uses_the_actual_returning_block() {
        let mut words = vec![
            0xf9400002, 0x91000442, 0x14000006, 0xd503201f, 0xf9400403, 0xf1000421, 0x54ffff41,
            0xd4000001, 0x91000529, 0x14000001, 0x9100054a, 0x17fffff9,
        ];
        words.resize(17, 0xd503201f);
        words[16] = 0xd4000001;
        let mut memory = memory(&words);
        memory.map_anonymous_live(0x40000, PAGE_SIZE).unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        // SAFETY: one CPU owns these private bytes for this whole view.
        assert!(unsafe { view.try_exclusive_private() });
        view.write_array(0x40000, 11u64.to_le_bytes()).unwrap();
        view.write_array(0x40008, 23u64.to_le_bytes()).unwrap();
        let mut cache = Cache::default();
        let mut cpu = Cpu::new(0x1020, 0);
        assert_eq!(
            cache.execute(&mut cpu, &mut view, 2).unwrap().instructions,
            2
        );
        let scalar = cache.hot.unwrap();
        assert_eq!(
            cache.execute(&mut cpu, &mut view, 2).unwrap().instructions,
            2
        );
        let native_edge = cache.links[scalar.slot];
        assert_ne!(native_edge, 0);
        let (checked, mode) = cache.active.unwrap();
        let target = cache.lookup(&view, 0x1010, 64, mode, checked).unwrap();
        cache.lookup(&view, 0x101c, 64, mode, checked).unwrap();
        cpu.pc = 0x1000;
        cpu.set_x(0, 0x40000);
        cpu.set_x(1, 1000);
        cpu.set_x(9, 0);
        cpu.set_x(10, 0);
        // The linked scalar successor does not fit: the native ABI returns
        // NO_SLOT after a nonempty prefix. The remaining unit of budget belongs
        // to the outer exact-prefix path, not a remembered source edge.
        let partial = cache.execute(&mut cpu, &mut view, 6).unwrap();
        assert!(partial.exit == Exit::Continue);
        assert_eq!((partial.instructions, cpu.pc), (5, 0x1028));
        let exact = cache.execute(&mut cpu, &mut view, 1).unwrap();
        assert_eq!((exact.instructions, cpu.pc, cpu.x(10)), (1, 0x102c, 1));
        cpu.pc = 0x1000;
        cpu.set_x(1, 1000);
        cpu.set_x(9, 0);
        cpu.set_x(10, 0);
        let run = cache.execute(&mut cpu, &mut view, 20000).unwrap();
        assert!(run.exit == Exit::Syscall);
        assert_eq!(
            (run.instructions, cpu.x(2), cpu.x(3), cpu.x(9), cpu.x(10)),
            (10001, 12, 23, 1000, 1000)
        );
        assert_eq!(cache.links[scalar.slot], native_edge);
        let source = cache.handle(cache.cold.index[&(0x1000, 64, mode, view.instruction_identity().0)]);
        assert_eq!(
            cache
                .node(source)
                .unwrap()
                .next
                .map(|h| cache.node(h).unwrap().key.0),
            Some(0x1020)
        );
        // An evicted target can be reused for unrelated code in the same view.
        // The remembered handle must not execute that replacement generation.
        cache.remove(target.slot);
        cache.cold.victim = target.slot;
        cpu.pc = 0x1040;
        assert!(cache.execute(&mut cpu, &mut view, 64).unwrap().exit == Exit::Syscall);
        assert_eq!(cache.hot.unwrap().slot, target.slot);
        cpu.pc = 0x1000;
        cpu.set_x(1, 1);
        let run = cache.execute(&mut cpu, &mut view, 100).unwrap();
        assert!(run.exit == Exit::Continue);
        assert_eq!((run.instructions, cpu.pc), (7, 0x1010));
        let run = cache.execute(&mut cpu, &mut view, 100).unwrap();
        assert!(run.exit == Exit::Syscall);
        assert_eq!((run.instructions, cpu.x(3)), (4, 23));
    }

    #[test]
    fn hardware_scalar_edges_to_memory_chain_and_reject_evicted_generations() {
        let mut m = memory(&[0x14000004, 0, 0, 0, 0xf9400020]);
        m.map(0x2000, PAGE_SIZE, trames_memory::Permissions::RW)
            .unwrap();
        m.write_array(0x2000, 99u64.to_le_bytes()).unwrap();
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(1, 0x2000);
        let mut cache = Cache::default();
        cache.execute(&mut cpu, &mut m, 64).unwrap();
        let source = cache.hot.unwrap();
        cache.execute(&mut cpu, &mut m, 64).unwrap();
        let target = cache.hot.unwrap();
        assert!(
            cache
                .node(target)
                .unwrap()
                .block
                .as_ref()
                .unwrap()
                .has_memory
        );
        assert_eq!(cache.node(source).unwrap().next, Some(target));
        assert_ne!(cache.links[source.slot], 0);
        cache.remove(target.slot);
        cache.cold.victim = target.slot;
        assert!(cache.node(target).is_none());
        cpu.pc = 0x1000;
        let branch = cache.execute(&mut cpu, &mut m, 64).unwrap();
        assert_eq!((branch.instructions, branch.blocks, cpu.pc), (1, 1, 0x1010));
        cache.execute(&mut cpu, &mut m, 64).unwrap();
        let replacement = cache.hot.unwrap();
        assert_eq!(replacement.slot, target.slot);
        assert_ne!(replacement.generation, target.generation);
        assert_eq!((cpu.x(0), cpu.pc), (99, 0x1014));
        assert_ne!(cache.links[source.slot], 0);
    }
