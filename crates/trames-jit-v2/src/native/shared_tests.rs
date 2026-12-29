// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_memory::{Memory, Permissions};
fn memory(words: &[u32]) -> Memory {
    let mut memory = Memory::default();
    memory.map(0x10000, 16384, Permissions::RW).unwrap();
    memory.map(0x20000, 16384, Permissions::RW).unwrap();
    for (i, word) in words.iter().enumerate() {
        memory
            .write_array(0x10000 + i as u64 * 4, word.to_le_bytes())
            .unwrap();
    }
    memory.protect(0x10000, 16384, Permissions::RX).unwrap();
    memory
}
fn concurrent_increment(words: &[u32], native: bool) {
    let mut memory = memory(words);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let views: Vec<_> = (0..4)
        .map(|_| {
            let mut view = memory.parallel_view(&mut registry).unwrap();
            Cpu::bind_access(&mut view);
            view
        })
        .collect();
    let barrier = std::sync::Barrier::new(4);
    let engines = std::thread::scope(|scope| {
        let workers: Vec<_> = views
            .into_iter()
            .map(|mut view| {
                let barrier = &barrier;
                scope.spawn(move || {
                    let mut engine = super::super::Engine::default();
                    engine.set_statistics(true);
                    let mut cpu = Cpu::new(0x10000, 0x23ff0);
                    cpu.set_x(0, 0x20000);
                    cpu.set_x(3, 1000);
                    barrier.wait();
                    assert!(matches!(
                        cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
                        SliceOutcome::Syscall { .. }
                    ));
                    if native {
                        assert_eq!(engine.stats.fallback_instructions, 0);
                    }
                    engine
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().unwrap())
            .collect::<Vec<_>>()
    });
    for engine in &engines[1..] {
        assert!(Arc::ptr_eq(
            engine.native.arena.as_ref().unwrap(),
            engines[0].native.arena.as_ref().unwrap()
        ));
        assert!(Arc::ptr_eq(&engine.native.cache, &engines[0].native.cache));
        assert_ne!(
            engine.native.ibtc.0.as_ptr(),
            engines[0].native.ibtc.0.as_ptr()
        );
    }
    memory.publish_joined().unwrap();
    assert_eq!(
        u64::from_le_bytes(memory.read_array(0x20000).unwrap()),
        4000
    );
}
#[test]
fn a_checked_peer_withdrawing_a_direct_window_preserves_native_updates() {
    if trames_memory::host_mapping_granule() != 4096 {
        return;
    }
    const BASE: u64 = 4 << 20;
    const AT: u64 = BASE + (3 << 20);
    const STEPS: u64 = 2_000_000;
    let mut memory = memory(&[
        // Fill two regions with str/add/subs/b.ne. The second is direct.
        0xf9000001, 0x91400400, 0xf1000463, 0x54ffffa1, 0xd4000001,
        // A sole writer increments one word while a checked peer takes
        // a different page of the same extent through its ordinary View.
        0xf9400002, 0x91000442, 0xf9000002, 0xf1000463, 0x54ffff81, 0xd4000001,
    ]);
    memory.map(BASE, 4 << 20, Permissions::RW).unwrap();
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let vm = memory.execution_state::<shared::Vm>().unwrap();
    let mut native = memory.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut native);
    let checked = memory.parallel_view(&mut registry).unwrap();
    let mut engine = super::super::Engine::default();
    engine.set_statistics(true);
    let mut cpu = Cpu::new(0x10000, 0x23ff0);
    cpu.set_x(0, BASE);
    cpu.set_x(1, 17);
    cpu.set_x(3, 1024);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut native, u64::MAX),
        SliceOutcome::Syscall { .. }
    ));
    assert!(engine.stats.fastmem_projections < 32);
    cpu.set_pc(0x10014);
    cpu.set_x(0, AT);
    cpu.set_x(3, STEPS);
    std::thread::scope(|scope| {
        let worker = scope.spawn(move || {
            loop {
                match cpu.run_cooperative(&mut engine, &mut native, u64::MAX) {
                    SliceOutcome::Syscall { .. } => break,
                    SliceOutcome::Yield { .. } => continue,
                    other => panic!("{other:?}"),
                }
            }
            assert_eq!(cpu.x(2), STEPS + 17);
        });
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while vm.active_workers() == 0 && !worker.is_finished() && std::time::Instant::now() < until
        {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(
            checked.read_array::<8>(AT + 4096).unwrap(),
            17u64.to_le_bytes()
        );
        worker.join().unwrap();
    });
    drop(checked);
    memory.publish_joined().unwrap();
    assert_eq!(
        memory.read_array::<8>(AT).unwrap(),
        (STEPS + 17).to_le_bytes()
    );
}

#[test]
fn four_workers_share_arena_and_code_with_native_llsc() {
    concurrent_increment(
        &[
            0xc85f7c01, 0x91000421, 0xc8027c01, 0x35ffffa2, 0xd1000463, 0xb5ffff63, 0xd4000001,
        ],
        true,
    );
}
#[test]
fn four_workers_share_arena_and_code_with_native_lse() {
    if !std::arch::is_aarch64_feature_detected!("lse") {
        return;
    }
    concurrent_increment(
        &[0xd2800021, 0xf8210002, 0xd1000463, 0xb5ffffc3, 0xd4000001],
        true,
    );
}
#[test]
fn host_borrow_parks_all_faulting_workers_and_wakes_each_once() {
    host_borrow_waits(false);
}
#[test]
fn wrapped_hardware_wait_keeps_original_borrow_wakeup() {
    host_borrow_waits(true);
}
fn host_borrow_waits(wrapped: bool) {
    let mut memory = memory(&[0xf9400001, 0xd4000001]);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut view);
    let mut cpu = Cpu::new(0x10000, 0x23ff0);
    cpu.set_x(0, 0x20000);
    let mut a = super::super::Engine::default();
    cpu.run_cooperative(&mut a, &mut view, u64::MAX);
    let (owner, _) = view.retained_hardware_page(0x20000).unwrap();
    owner.begin_host_access();
    let mut b = super::super::Engine::default();
    let waits: Vec<_> = [&mut a, &mut b]
        .into_iter()
        .map(|engine| {
            cpu.set_pc(0x10000);
            assert!(matches!(
                cpu.run_cooperative(engine, &mut view, u64::MAX),
                SliceOutcome::Yield { .. }
            ));
            let wait = Cpu::take_hardware_wait(engine)
                .expect("revoke parks instead of interpreting blocked bytes");
            assert!(!wait.ready());
            if wrapped {
                wait.retaining(())
            } else {
                wait
            }
        })
        .collect();
    let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for wait in &waits {
        let wakes = wakes.clone();
        wait.subscribe(move || {
            wakes.fetch_add(1, Ordering::Relaxed);
        });
    }
    unsafe {
        owner.pointer().cast::<u64>().write(42);
    }
    owner.end_host_access();
    assert_eq!(wakes.load(Ordering::Relaxed), 2);
    assert!(waits.iter().all(|w| w.ready()));
    for engine in [&mut a, &mut b] {
        cpu.set_pc(0x10000);
        assert!(matches!(
            cpu.run_cooperative(engine, &mut view, u64::MAX),
            SliceOutcome::Syscall { .. }
        ));
        assert_eq!(cpu.x(1), 42);
    }
}

#[test]
fn six_workers_leave_native_loops_on_one_invalidation() {
    invalidate_six_workers(&[0x91000442, 0x17ffffff]);
    // A leading CBZ selects a side target, then an internal backedge spins
    // entirely inside the trace. Both must keep the same cooperative stop.
    invalidate_six_workers(&[0xb4000040, 0x91000421, 0x91000442, 0x17ffffff]);
}

fn invalidate_six_workers(words: &[u32]) {
    let mut memory = memory(words);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let vm = memory.execution_state::<shared::Vm>().unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let mut cancel = Vec::new();
    let mut workers = Vec::new();
    for _ in 0..6 {
        let mut view = memory.parallel_view(&mut registry).unwrap();
        Cpu::bind_access(&mut view);
        let mut engine = super::super::Engine::default();
        cancel.push(Cpu::begin_execution(&mut engine).unwrap().unwrap());
        let send = send.clone();
        workers.push(std::thread::spawn(move || {
            let mut cpu = Cpu::new(0x10000, 0x23ff0);
            let outcome = cpu.run_cooperative(&mut engine, &mut view, u64::MAX);
            send.send(outcome).unwrap();
        }));
    }
    let limit = std::time::Duration::from_secs(5);
    let deadline = std::time::Instant::now() + limit;
    while (vm.active_workers() != 6 || vm.caches[1].active(0x10000).is_none())
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let active = vm.active_workers();
    vm.invalidate();
    let exited =
        (0..6).all(|_| matches!(receive.recv_timeout(limit), Ok(SliceOutcome::Yield { .. })));
    for handle in cancel {
        handle.request_exit();
    }
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(active, 6);
    assert!(exited);
    assert_eq!(vm.active_workers(), 0);
}

#[test]
fn shared_code_write_stops_a_peer_running_old_direct_links() {
    let mut memory = memory(&[0x91000442, 0x17ffffff]); // ADD x2,#1; B loop
    memory
        .protect(
            0x10000,
            16384,
            Permissions {
                read: true,
                write: true,
                execute: true,
            },
        )
        .unwrap();
    memory
        .write_array(0x11000, 0xb9000001u32.to_le_bytes())
        .unwrap();
    memory
        .write_array(0x11004, 0xd4000001u32.to_le_bytes())
        .unwrap();
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let mut peer_view = memory.parallel_view(&mut registry).unwrap();
    let mut writer_view = memory.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut peer_view);
    Cpu::bind_access(&mut writer_view);
    let shared = shared::acquire(peer_view.instruction_identity().0);
    let mut peer_engine = super::super::Engine::default();
    let cancel = Cpu::begin_execution(&mut peer_engine).unwrap().unwrap();
    let (sent, received) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut cpu = Cpu::new(0x10000, 0x23ff0);
        let outcome = cpu.run_cooperative(&mut peer_engine, &mut peer_view, u64::MAX);
        sent.send(outcome).unwrap();
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while shared.caches[1].active(0x10000).is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let mut cpu = Cpu::new(0x11000, 0x23ff0);
    cpu.set_x(0, 0x10000);
    cpu.set_x(1, 0x91000842); // ADD x2,#2
    let mut writer = super::super::Engine::default();
    let outcome = cpu.run_cooperative(&mut writer, &mut writer_view, u64::MAX);
    let peer = received.recv_timeout(std::time::Duration::from_secs(5));
    cancel.request_exit(); // Cleanup on failure, after observing invalidation.
    worker.join().unwrap();
    assert!(matches!(
        outcome,
        SliceOutcome::Syscall { .. } | SliceOutcome::Yield { .. }
    ));
    assert!(matches!(peer, Ok(SliceOutcome::Yield { .. })));
    assert_eq!(writer_view.fetch_u32(0x10000).unwrap(), 0x91000842);
}

#[test]
fn checked_exclusive_revokes_existing_native_aliases() {
    let mut memory = memory(&[0xf9000001, 0xd4000001]);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let mut native_view = memory.parallel_view(&mut registry).unwrap();
    let mut checked_view = memory.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut native_view);
    Cpu::bind_access(&mut checked_view);
    let mut cpu = Cpu::new(0x10000, 0x23ff0);
    cpu.set_x(0, 0x20000);
    let mut engine = super::super::Engine::default();
    cpu.run_cooperative(&mut engine, &mut native_view, u64::MAX);
    let token = checked_view.exclusive_read(0x20000, &mut [0; 8]).unwrap();
    cpu.set_pc(0x10000);
    cpu.set_x(1, 42);
    cpu.run_cooperative(&mut engine, &mut native_view, u64::MAX);
    assert!(!checked_view
        .exclusive_write(0x20000, &7u64.to_le_bytes(), Some(token))
        .unwrap());
    assert_eq!(
        u64::from_le_bytes(checked_view.read_array(0x20000).unwrap()),
        42
    );
}

#[test]
fn completed_software_exclusives_do_not_poison_native_stack_pages() {
    let mut memory = memory(&[0xf9400001, 0xd4000001]);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let mut native = memory.parallel_view(&mut registry).unwrap();
    let mut checked = memory.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut native);
    Cpu::bind_access(&mut checked);
    let mut cpu = Cpu::new(0x10000, 0x23ff0);
    cpu.set_x(0, 0x20000);
    let mut engine = super::super::Engine::default();
    engine.set_statistics(true);
    for expected in 0..100 {
        let token = checked.exclusive_read(0x20000, &mut [0; 8]).unwrap();
        cpu.set_pc(0x10000);
        engine.stats = Default::default();
        assert!(matches!(
            cpu.run_cooperative(&mut engine, &mut native, u64::MAX),
            SliceOutcome::Syscall { .. }
        ));
        assert_eq!(cpu.x(1), expected);
        assert_eq!(engine.stats.fallback_instructions, 0);
        // Even a read-only native handoff invalidates the old software token.
        assert!(!checked
            .exclusive_write(0x20000, &999u64.to_le_bytes(), Some(token))
            .unwrap());
        let token = checked.exclusive_read(0x20000, &mut [0; 8]).unwrap();
        assert!(checked
            .exclusive_write(0x20000, &(expected + 1).to_le_bytes(), Some(token))
            .unwrap());
    }
    cpu.set_pc(0x10000);
    cpu.run_cooperative(&mut engine, &mut native, u64::MAX);
    assert_eq!(cpu.x(1), 100);
    let faults = engine.stats.fastmem_faults;
    for _ in 0..100 {
        cpu.set_pc(0x10000);
        cpu.run_cooperative(&mut engine, &mut native, u64::MAX);
    }
    assert_eq!(
        engine.stats.fastmem_faults, faults,
        "resident page must stay native"
    );
    assert_eq!(engine.stats.fallback_instructions, 0);
}

#[test]
fn shared_publication_and_llsc_stress_1000_cohorts() {
    for _ in 0..1000 {
        concurrent_increment(
            &[
                0xc85ffc01, 0x91000421, 0xc802fc01, 0x35ffffa2, 0xd1000463, 0xb5ffff63, 0xd4000001,
            ],
            true,
        );
    }
}

#[test]
fn four_workers_reacquire_private_pages_in_different_shards_after_fork() {
    // Read first on both sides of the fork. Existing write-ready
    // private pages may share a read/write alias. A retained fork origin
    // must still trap a write and preserve the child's bytes.
    let mut memory = memory(&[0xf9400002, 0xf9000001, 0xd4000001]); // LDR; STR; SVC
    let addresses = [0x20000, 0x200000, 0x400000, 0x600000];
    for &address in &addresses[1..] {
        memory.map(address, 16384, Permissions::RW).unwrap();
    }
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let mut wave = |value: u64| {
        let barrier = std::sync::Barrier::new(addresses.len());
        std::thread::scope(|scope| {
            for address in addresses {
                let mut view = memory.parallel_view(&mut registry).unwrap();
                Cpu::bind_access(&mut view);
                let barrier = &barrier;
                scope.spawn(move || {
                    let mut engine = super::super::Engine::default();
                    let mut cpu = Cpu::new(0x10000, 0x23ff0);
                    cpu.set_x(0, address);
                    cpu.set_x(1, value + address);
                    barrier.wait();
                    let outcome = cpu.run_cooperative(&mut engine, &mut view, u64::MAX);
                    assert_eq!(cpu.x(2), if value == 1 { 0 } else { value - 1 + address });
                    assert!(
                        matches!(outcome, SliceOutcome::Syscall { .. }),
                        "{outcome:?}"
                    );
                });
            }
        });
        memory.publish_joined().unwrap();
        memory.try_fork().unwrap()
    };
    let child = wave(1);
    let updated = wave(2);
    for address in addresses {
        assert_eq!(child.read_array(address), Ok((address + 1).to_le_bytes()));
        assert_eq!(updated.read_array(address), Ok((address + 2).to_le_bytes()));
    }
}

#[test]
fn fork_protect_unmap_stress_1000_joined_epochs() {
    let mut memory = memory(&[0xf9000001, 0xd4000001]);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let mut cpu = Cpu::new(0x10000, 0x23ff0);
    cpu.set_x(0, 0x20000);
    let mut engine = super::super::Engine::default();
    let mut run = |memory: &mut Memory, value| {
        let mut view = memory.parallel_view(&mut registry).unwrap();
        Cpu::bind_access(&mut view);
        cpu.set_pc(0x10000);
        cpu.set_x(1, value);
        let outcome = cpu.run_cooperative(&mut engine, &mut view, u64::MAX);
        drop(view);
        memory.publish_joined().unwrap();
        outcome
    };
    for i in 0..1000 {
        assert!(matches!(run(&mut memory, i), SliceOutcome::Syscall { .. }));
        let child = memory.try_fork().unwrap();
        assert!(matches!(
            run(&mut memory, i + 1),
            SliceOutcome::Syscall { .. }
        ));
        assert_eq!(u64::from_le_bytes(child.read_array(0x20000).unwrap()), i);
        memory
            .protect(
                0x20000,
                16384,
                Permissions {
                    read: true,
                    write: false,
                    execute: false,
                },
            )
            .unwrap();
        assert!(matches!(run(&mut memory, 9999), SliceOutcome::Fault(_)));
        memory.unmap(0x20000, 16384).unwrap();
        memory.map(0x20000, 16384, Permissions::RW).unwrap();
        assert_eq!(u64::from_le_bytes(memory.read_array(0x20000).unwrap()), 0);
    }
}

#[test]
fn smc_stress_1000_peer_invalidations() {
    for _ in 0..1000 {
        shared_code_write_stops_a_peer_running_old_direct_links();
    }
}

#[test]
fn fallback_inside_exclusive_loop_does_not_make_every_sc_fail() {
    let mut memory = memory(&[
        0xc85f7c01, 0xd503233f, 0x91000421, 0xc8027c01, 0x35ffff82, 0xd4000001,
    ]);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut view);
    let mut cpu = Cpu::new(0x10000, 0x23ff0);
    cpu.set_x(0, 0x20000);
    let mut engine = super::super::Engine::default();
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut view, 1000),
        SliceOutcome::Syscall { .. }
    ));
    assert_eq!(u64::from_le_bytes(view.read_array(0x20000).unwrap()), 1);
}

#[test]
fn invalidation_during_lock_free_compile_rejects_stale_publication() {
    let cache = code_cache::Cache::default();
    let epoch = cache.generation();
    let words = vec![0xd4000001];
    let compiled = code_cache::Compiled {
        pc: 0x1000,
        translation: emit::compile_mode(0x1000, &words, true),
        source: words,
    };
    cache.reset();
    assert_eq!(
        cache
            .publish_generation(vec![compiled], epoch.id)
            .err()
            .unwrap()
            .kind(),
        std::io::ErrorKind::Interrupted
    );
    assert!(cache.active(0x1000).is_none());
}

#[test]
fn fastmem_handoff_preserves_warm_local_reads_writes_and_fork() {
    // ldr x1,[x0]; add x1,x1,#1; str x1,[x0]; svc #0
    let mut mm = memory(&[0xf9400001, 0x91000421, 0xf9000001, 0xd4000001]);
    // Beyond the eager small-mapping threshold. The local store leaves a
    // cached CPU translation to the coordinator's original RAM window.
    let page = 0x3_fffc_0000;
    mm.map(page, 0x20000, Permissions::RW).unwrap();
    mm.write_array(page, 41u64.to_le_bytes()).unwrap();
    assert_eq!(mm.read_array(page), Ok(41u64.to_le_bytes()));
    let mut registry = Cpu::memory_context();
    let mut engine = super::super::Engine::default();
    engine.set_statistics(true);
    let mut increment = |memory: &mut Memory, expected: u64| {
        Cpu::initialize_mm(memory).unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        Cpu::bind_access(&mut view);
        let mut cpu = Cpu::new(0x10000, 0x23ff0);
        cpu.set_x(0, page);
        let outcome = cpu.run_cooperative(&mut engine, &mut view, u64::MAX);
        assert!(
            matches!(outcome, SliceOutcome::Syscall { .. }),
            "{outcome:?}"
        );
        assert_eq!(cpu.x(1), expected);
        Cpu::finish_execution(&mut engine);
        drop(view);
        memory.publish_joined().unwrap();
        assert_eq!(memory.read_array(page), Ok(expected.to_le_bytes()));
    };
    increment(&mut mm, 42);
    mm.write_array(page, 83u64.to_le_bytes()).unwrap();
    increment(&mut mm, 84);
    let mut child = mm.try_fork().unwrap();
    increment(&mut child, 85);
    assert_eq!(mm.read_array(page), Ok(84u64.to_le_bytes()));
    increment(&mut mm, 85);
    increment(&mut mm, 86);
    assert_eq!(child.read_array(page), Ok(85u64.to_le_bytes()));
    if trames_memory::host_mapping_granule() == 4096 {
        assert!(engine.stats.fastmem_projections > 0);
    }
}

#[test]
fn rotating_live_mms_keep_native_execution_and_private_data() {
    // Run with a 512 GiB host AS limit to exercise the 39-bit budget on
    // wide development machines. Both guards and alignment leave seven residents.
    let mut registry = Cpu::memory_context();
    let mut engine = super::super::Engine::default();
    engine.set_statistics(true);
    let mut spaces: Vec<_> = (0..12u64)
        .map(|index| {
            // ldr x1,[x0]; add x1,x1,#1; str x1,[x0]; svc #0
            let mut mm = memory(&[0xf9400001, 0x91000421, 0xf9000001, 0xd4000001]);
            mm.write_array(0x20000, index.to_le_bytes()).unwrap();
            Cpu::initialize_mm(&mut mm).unwrap();
            mm
        })
        .collect();
    let first = spaces[0].execution_state::<shared::Vm>().unwrap();
    let pinned = first.lease().unwrap();
    for pass in 1..=3u64 {
        for (i, mm) in spaces.iter_mut().enumerate() {
            let mut view = mm.parallel_view(&mut registry).unwrap();
            Cpu::bind_access(&mut view);
            let mut cpu = Cpu::new(0x10000, 0x23ff0);
            cpu.set_x(0, 0x20000);
            assert!(matches!(
                cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
                SliceOutcome::Syscall { .. }
            ));
            assert_eq!(engine.stats.fallback_instructions, 0, "mm {i}");
            Cpu::finish_execution(&mut engine);
            drop(view);
            mm.publish_joined().unwrap();
            assert_eq!(mm.read_array(0x20000), Ok((i as u64 + pass).to_le_bytes()));
        }
        assert!(Arc::ptr_eq(&pinned, &first.lease().unwrap()));
        for (i, mm) in spaces.iter().enumerate() {
            let owner = mm.execution_state::<shared::Vm>().unwrap();
            assert_eq!(
                owner.caches[1].validation_calls(),
                1 + usize::from(i == 0 && pass == 3),
                "mm {i} pass {pass}"
            );
        }
        if pass == 2 {
            first.caches[1].reset();
        }
    }
}

#[test]
fn dormant_workers_release_exited_vms_but_live_memory_retains_code() {
    let mut dormant = Vec::new();
    for _ in 0..12 {
        let mut memory = memory(&[0xf9400001, 0xd4000001]);
        let mut registry = Cpu::memory_context();
        Cpu::initialize_mm(&mut memory).unwrap();
        let owner = memory.execution_state::<shared::Vm>().unwrap();
        assert_ne!(owner.lease().unwrap().membase.load(Ordering::Relaxed), 0);
        let weak = Arc::downgrade(&owner);
        drop(owner);
        let mut view = memory.parallel_view(&mut registry).unwrap();
        Cpu::bind_access(&mut view);
        let mut cpu = Cpu::new(0x10000, 0x23ff0);
        cpu.set_x(0, 0x20000);
        let mut engine = super::super::Engine::default();
        engine.set_statistics(true);
        assert!(matches!(
            cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
            SliceOutcome::Syscall { .. }
        ));
        Cpu::finish_execution(&mut engine);
        assert!(weak.upgrade().is_some());
        let lookups = engine.stats.cache_lookups;
        cpu.set_pc(0x10000);
        assert!(matches!(
            cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
            SliceOutcome::Syscall { .. }
        ));
        assert_eq!(
            engine.stats.cache_lookups, lookups,
            "live Memory preserves worker reentry"
        );
        Cpu::finish_execution(&mut engine);
        drop(view);
        drop(memory);
        assert!(
            weak.upgrade().is_none(),
            "idle Engine must not own exited VM"
        );
        dormant.push(engine);
    }
}

#[test]
fn unchanged_vm_sync_and_active_lookup_do_not_take_mutation_locks() {
    let mut memory = memory(&[0xd4000001]);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut view);
    let vm = memory.execution_state::<shared::Vm>().unwrap();
    vm.lease().unwrap().sync(&mut view);
    let pinned = vm.lease().unwrap();
    let guard = pinned.editor.lock().unwrap();
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let vm = vm.clone();
        let thread = scope.spawn(move || {
            vm.lease().unwrap().sync(&mut view);
            send.send(()).unwrap();
        });
        let completed = recv.recv_timeout(std::time::Duration::from_secs(1)).is_ok();
        drop(guard);
        thread.join().unwrap();
        assert!(completed, "unchanged View must skip Arena mutex");
    });
}

#[test]
fn persistent_writable_fastmem_renews_once_per_join_without_remapping() {
    let mut memory = memory(&[0xd4000001]);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let vm = memory.execution_state::<shared::Vm>().unwrap();
    let arena = vm.lease().unwrap();
    let mut previous = None;
    for i in 1..=4 {
        let mut view = memory.parallel_view(&mut registry).unwrap();
        Cpu::bind_access(&mut view);
        let before = memory.revision();
        vm.lease().unwrap().sync(&mut view);
        vm.lease().unwrap().sync(&mut view);
        assert_eq!(arena.sync_calls.load(Ordering::Relaxed), i);
        if i == 1 {
            assert!(arena.project(&mut view, 0x20000, true));
        }
        let address = arena.membase.load(Ordering::Relaxed) + 0x20000;
        let now = (
            view.mm().hardware_generation(),
            view.fastmem_write_round(),
            address,
        );
        if let Some((generation, round, base)) = previous {
            assert_eq!(generation, now.0);
            assert_ne!(round, now.1);
            assert_eq!(base, now.2);
        }
        previous = Some(now);
        // SAFETY: this is the only executor. The initial writable fastmem
        // projection remains admitted across data-only joins.
        unsafe {
            (address as *mut u8).write_volatile(i as u8);
        }
        drop(view);
        memory.publish_joined().unwrap();
        assert!(memory.revision() > before);
        assert_eq!(memory.read_array::<1>(0x20000), Ok([i as u8]));
    }
}
#[test]
fn concurrent_sync_rechecks_the_published_version_after_the_mutex() {
    let mut memory = memory(&[0xd4000001]);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let views: Vec<_> = (0..6)
        .map(|_| {
            let mut view = memory.parallel_view(&mut registry).unwrap();
            Cpu::bind_access(&mut view);
            view
        })
        .collect();
    let vm = memory.execution_state::<shared::Vm>().unwrap();
    let pinned = vm.lease().unwrap();
    let guard = pinned.editor.lock().unwrap();
    let barrier = std::sync::Barrier::new(7);
    std::thread::scope(|scope| {
        let threads: Vec<_> = views
            .into_iter()
            .map(|mut view| {
                let vm = &vm;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    vm.lease().unwrap().sync(&mut view);
                })
            })
            .collect();
        barrier.wait();
        drop(guard);
        for thread in threads {
            thread.join().unwrap();
        }
    });
    assert_eq!(pinned.sync_calls.load(Ordering::Relaxed), 1);
}

#[test]
fn data_load_from_code_keeps_the_instruction_observer() {
    use trames_engine::Cpu as _;
    // ldr w1,[x0] / svc #0 / literal in the same RX granule.
    let mut memory = memory(&[0xb9400001, 0xd4000001, 0x12345678]);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut view);
    assert_eq!(view.fetch_u32(0x10000).unwrap(), 0xb9400001);
    let token = view.instruction_sharing_identity(0x10000).unwrap();
    let mut engine = super::super::Engine::default();
    let mut cpu = Cpu::new(0x10000, 0x23ff0);
    cpu.set_x(0, 0x10008);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
        SliceOutcome::Syscall { .. }
    ));
    assert_eq!(cpu.x(1), 0x12345678);
    assert_eq!(view.instruction_sharing_identity(0x10000), Some(token));
    assert!(view.write_array(0x10008, [0u8; 4]).is_err());
}

#[test]
fn a_hot_literal_read_observes_replaced_instructions_and_data() {
    if trames_memory::host_mapping_granule() != 4096 {
        return;
    }
    use trames_engine::Cpu as _;
    let mut memory = memory(&[0xb9400001, 0xd4000001, 0x12345678]);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let mut engine = super::super::Engine::default();
    let mut cpu = Cpu::new(0x10000, 0x23ff0);
    cpu.set_x(0, 0x10008);
    {
        let mut view = memory.parallel_view(&mut registry).unwrap();
        Cpu::bind_access(&mut view);
        assert_eq!(view.fetch_u32(0x10000), Ok(0xb9400001));
        let before = view.instruction_identity();
        assert!(view.instruction_sharing_identity(0x10000).is_some());
        for _ in 0..(8 * 4096 + 64) {
            cpu.set_pc(0x10000);
            cpu.set_x(1, 0);
            assert!(matches!(
                cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
                SliceOutcome::Syscall { .. }
            ));
            assert_eq!(cpu.x(1), 0x12345678);
            if view.instruction_identity() != before {
                break;
            }
        }
        assert_ne!(view.instruction_identity(), before);
        assert!(view.instruction_sharing_identity(0x10000).is_none());
    }
    memory.publish_joined().unwrap();
    memory.protect(0x10000, 4096, Permissions::RW).unwrap();
    // Change both the destination register and the literal in the old page.
    memory
        .write_array(0x10000, 0xb9400002u32.to_le_bytes())
        .unwrap();
    memory
        .write_array(0x10008, 0xabcdef01u32.to_le_bytes())
        .unwrap();
    memory.protect(0x10000, 4096, Permissions::RX).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut view);
    cpu.set_pc(0x10000);
    cpu.set_x(1, 0);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
        SliceOutcome::Syscall { .. }
    ));
    assert_eq!(cpu.x(1), 0);
    assert_eq!(cpu.x(2), 0xabcdef01);
}

#[test]
fn deferred_execution_promotes_only_after_repeated_checked_visits() {
    let mut memory = memory(&[0x91000421, 0x91000421, 0xd4000001]);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let cache = memory.execution_state::<shared::Vm>().unwrap().caches[1].clone();
    for _ in 0..64 {
        cache.reset();
    }
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut view);
    let mut engine = super::super::Engine::default();
    engine.set_statistics(true);
    let mut cpu = Cpu::new(0x10000, 0x23ff0);
    for visit in 1..=32 {
        cpu.set_pc(0x10000);
        assert!(matches!(
            cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
            SliceOutcome::Syscall { instructions: 0 }
        ));
        assert_eq!(cpu.x(1), 2 * visit);
        assert!(!cache.has_active(0x10000));
    }
    assert_eq!(engine.stats.fallback_instructions, 64);
    assert_eq!(cache.validation_calls(), 0);
    cpu.set_pc(0x10000);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
        SliceOutcome::Syscall { instructions: 0 }
    ));
    assert_eq!(cpu.x(1), 66);
    assert_eq!(engine.stats.fallback_instructions, 64);
    assert_eq!(cache.validation_calls(), 1);
    assert!(cache.has_active(0x10000));

    // A bounded cooperative call still executes whole blocks and reports
    // their credit in its independent native cache.
    let bounded = memory.execution_state::<shared::Vm>().unwrap().caches[0].clone();
    cpu.set_pc(0x10000);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut view, 3),
        SliceOutcome::Syscall { instructions: 3 }
    ));
    assert_eq!(cpu.x(1), 68);
    assert!(bounded.has_active(0x10000));
    cpu.single_step = true;
    cpu.set_pc(0x10000);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut view, 1),
        SliceOutcome::Yield { instructions: 1 }
    ));
    assert_eq!(cpu.x(1), 69);
    assert_eq!(cpu.pc(), 0x10004);
}

#[test]
fn persistent_source_proof_survives_syscalls_and_assignment_returns() {
    use trames_engine::Cpu as _;
    let mut memory = memory(&[0x91000421, 0xd4000001]);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut view);
    let mut engine = super::super::Engine::default();
    let mut cpu = Cpu::new(0x10000, 0x23ff0);
    let cache = memory.execution_state::<shared::Vm>().unwrap().caches[1].clone();
    for _ in 0..100 {
        Cpu::begin_execution(&mut engine).unwrap();
        cpu.set_pc(0x10000);
        assert!(matches!(
            cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
            SliceOutcome::Syscall { .. }
        ));
        Cpu::finish_execution(&mut engine);
    }
    assert_eq!(cpu.x(1), 100);
    assert_eq!(
        cache.validation_calls(),
        1,
        "unchanged View must retain its proof across assignments"
    );
    cache.reset();
    Cpu::begin_execution(&mut engine).unwrap();
    cpu.set_pc(0x10000);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
        SliceOutcome::Syscall { .. }
    ));
    assert_eq!(
        cache.validation_calls(),
        2,
        "a new code generation requires a fresh proof"
    );
    Cpu::finish_execution(&mut engine);
}

#[test]
fn data_vmas_keep_code_proofs_but_execute_changes_and_ic_do_not() {
    use trames_engine::Cpu as _;
    let mut memory = memory(&[0x91000421, 0xd4000001]);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let cache = memory.execution_state::<shared::Vm>().unwrap().caches[1].clone();
    let mut engine = super::super::Engine::default();
    let mut run = |memory: &mut Memory| {
        let mut view = memory.parallel_view(&mut registry).unwrap();
        Cpu::bind_access(&mut view);
        let mut cpu = Cpu::new(0x10000, 0x23ff0);
        Cpu::begin_execution(&mut engine).unwrap();
        let result = cpu.run_cooperative(&mut engine, &mut view, u64::MAX);
        Cpu::finish_execution(&mut engine);
        (result, cpu.x(1))
    };
    let call = |(result, value): (_, u64), expected| {
        assert!(matches!(result, SliceOutcome::Syscall { .. }));
        assert_eq!(value, expected);
    };
    call(run(&mut memory), 1);
    assert_eq!(cache.validation_calls(), 1);
    let original = memory.instruction_revision();
    memory.map(0x40000, 16384, Permissions::RW).unwrap();
    call(run(&mut memory), 1);
    memory.discard(0x40000, 16384).unwrap();
    call(run(&mut memory), 1);
    memory.protect(0x40000, 16384, Permissions::NONE).unwrap();
    call(run(&mut memory), 1);
    memory.unmap(0x40000, 16384).unwrap();
    call(run(&mut memory), 1);
    assert_ne!(memory.instruction_revision(), original);
    assert_eq!(cache.validation_calls(), 1);

    memory.protect(0x10000, 16384, Permissions::RW).unwrap();
    memory
        .write_array(0x10000, 0x91000821u32.to_le_bytes())
        .unwrap();
    memory.protect(0x10000, 16384, Permissions::RX).unwrap();
    memory.map(0x40000, 16384, Permissions::RW).unwrap();
    call(run(&mut memory), 2);
    assert_eq!(cache.validation_calls(), 2);
    memory.invalidate_instruction_cache();
    call(run(&mut memory), 2);
    assert_eq!(cache.validation_calls(), 3);
    // Revoke X as part of a larger range starting on a data page.
    // A successful read must not allow entry to the previously linked code.
    memory.map(0xc000, 16384, Permissions::RW).unwrap();
    memory.protect(0xc000, 32768, Permissions::R).unwrap();
    assert_eq!(
        memory.read_array::<4>(0x10000).unwrap(),
        0x91000821u32.to_le_bytes()
    );
    assert!(matches!(run(&mut memory).0, SliceOutcome::Fault(_)));
    assert_eq!(cache.validation_calls(), 4);
    memory.protect(0x10000, 16384, Permissions::RX).unwrap();
    call(run(&mut memory), 2);
    assert_eq!(cache.validation_calls(), 5);
    memory.unmap(0x10000, 16384).unwrap();
    assert!(matches!(run(&mut memory).0, SliceOutcome::Fault(_)));
    assert_eq!(cache.validation_calls(), 6);
}

#[test]
fn hardware_checked_atomics_and_ordered_access_preserve_resident_alias() {
    use trames_memory::AtomicOp;
    let mut memory = memory(&[0xf9000001, 0xd4000001]);
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut view);
    let mut cpu = Cpu::new(0x10000, 0x23ff0);
    cpu.set_x(0, 0x20000);
    cpu.set_x(1, 7);
    let mut engine = super::super::Engine::default();
    engine.set_statistics(true);
    cpu.run_cooperative(&mut engine, &mut view, u64::MAX);
    let faults = engine.stats.fastmem_faults;
    assert_eq!(view.atomic_op(0x20000, 8, AtomicOp::Add(1)).unwrap(), 7);
    let (value, _) = view
        .cpu_acquire_chunk(0x20000, 8, |s| u64::from_le_bytes(s.try_into().unwrap()))
        .unwrap();
    assert_eq!(value, 8);
    view.cpu_release_chunk(0x20000, 8, |s| s.copy_from_slice(&9u64.to_le_bytes()))
        .unwrap();
    cpu.set_pc(0x10000);
    cpu.run_cooperative(&mut engine, &mut view, u64::MAX);
    assert_eq!(
        engine.stats.fastmem_faults, faults,
        "checked atomics must leave native alias active"
    );
}

#[test]
fn unaligned_cross_page_access_projects_actual_fault_page_once() {
    let mut memory = memory(&[0x3dc00000, 0xd4000001]); // LDR q0,[x0]
    memory.write(0x20ff8, &[0x71; 16]).unwrap();
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut view);
    let mut cpu = Cpu::new(0x10000, 0x23ff0);
    cpu.set_x(0, 0x20ff8);
    let mut engine = super::super::Engine::default();
    engine.set_statistics(true);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
        SliceOutcome::Syscall { .. }
    ));
    assert_eq!(
        cpu.architectural_state().vectors[0],
        u128::from_le_bytes([0x71; 16])
    );
    assert_eq!(engine.stats.fastmem_faults, 2);
    assert_eq!(engine.stats.fastmem_projections, 2);
    assert_eq!(engine.stats.fallback_instructions, 0);
    cpu.set_pc(0x10000);
    cpu.run_cooperative(&mut engine, &mut view, u64::MAX);
    assert_eq!(engine.stats.fastmem_faults, 2);
}

#[test]
fn ic_ivau_invalidates_code_written_through_rw_alias() {
    check_code_alias(false);
}

#[test]
fn imported_rx_table_keeps_read_only_protection_and_observes_rw_code_updates() {
    if trames_memory::host_mapping_granule() == trames_memory::PAGE_SIZE as usize {
        check_code_alias(true);
    }
}

fn check_code_alias(import: bool) {
    use trames_memory::{MemoryError, PageBacking, SharedPage, PAGE_SIZE};
    struct Alias(Arc<SharedPage>);
    impl PageBacking for Alias {
        fn writable(&self) -> bool {
            true
        }
        fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
            Err(MemoryError::InvalidRange)
        }
        fn parallel_key(&self) -> Option<(u64, u64)> {
            Some((Arc::as_ptr(&self.0) as u64, 0))
        }
        fn shared_page(&self) -> Option<Arc<SharedPage>> {
            Some(self.0.clone())
        }
        fn check(&self, _: u64) -> Result<(), MemoryError> {
            Ok(())
        }
        fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
            self.0
                .with_read(offset, out.len(), |s| out.copy_from_slice(s));
            Ok(())
        }
        fn write(&self, offset: usize, bytes: &[u8]) -> Result<(), MemoryError> {
            self.0
                .with_write(offset, bytes.len(), |s| s.copy_from_slice(bytes));
            Ok(())
        }
        fn publish_write(&self, _: usize, _: usize) -> Result<(), MemoryError> {
            Ok(())
        }
        fn sync(&self) -> Result<(), MemoryError> {
            Ok(())
        }
        fn version(&self) -> u64 {
            self.0.revision()
        }
    }
    let mut memory = memory(&[
        0xb9000001, 0xd4000001, 0xd50b7520, 0xd4000001, 0xb9400002, 0xd4000001,
    ]);
    let mut code = [0; PAGE_SIZE as usize];
    code[..4].copy_from_slice(&0x910004a5u32.to_le_bytes());
    code[4..8].copy_from_slice(&0xd4000001u32.to_le_bytes());
    let pages: Vec<Arc<dyn PageBacking>> = (0..4)
        .map(|_| {
            let page = if import {
                let file = trames_shared::SharedFile::anonymous().unwrap();
                file.set_len(PAGE_SIZE as usize).unwrap();
                let mapping = file.map(0, PAGE_SIZE as usize).unwrap();
                // SAFETY: the mapping retains the file, which is never truncated.
                let page = unsafe { SharedPage::from_file_mapping(mapping) };
                page.with_write(0, code.len(), |bytes| bytes.copy_from_slice(&code));
                page
            } else {
                Arc::new(SharedPage::new(code))
            };
            Arc::new(Alias(page)) as Arc<dyn PageBacking>
        })
        .collect();
    memory
        .map_backed(0x30000, pages.clone(), true, Permissions::RW, false)
        .unwrap();
    memory
        .map_backed(0x40000, pages, true, Permissions::RX, false)
        .unwrap();
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut memory).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut view);
    let mut cpu = Cpu::new(0x40000, 0x23ff0);
    let mut engine = super::super::Engine::default();
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
        SliceOutcome::Syscall { .. }
    ));
    assert_eq!(cpu.x(5), 1);
    if import {
        engine.set_statistics(true);
        cpu.set_pc(0x10010); // ldr w2, [x0]
        cpu.set_x(0, 0x40000);
        assert!(matches!(
            cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
            SliceOutcome::Syscall { .. }
        ));
        assert_eq!(cpu.x(2), 0x910004a5);
        assert_eq!(engine.stats.fastmem_projections, 1);
        assert_eq!(engine.stats.fastmem_projection_failures, 0);
        cpu.set_pc(0x10000); // str w1, [x0] into the RX mapping
        cpu.set_x(1, 0);
        assert!(matches!(
            cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
            SliceOutcome::Fault(CpuFault::Memory { pc: 0x10000, .. })
        ));
        assert_eq!(view.fetch_u32(0x40000), Ok(0x910004a5));
    }
    cpu.set_pc(0x10000);
    cpu.set_x(0, 0x30000);
    cpu.set_x(1, 0x910008a5);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
        SliceOutcome::Syscall { .. }
    ));
    let before = view.instruction_identity();
    cpu.set_pc(0x10008);
    cpu.set_x(0, 0x40000);
    // IC publication requests this assignment to stop, so resume once if needed.
    cpu.run_cooperative(&mut engine, &mut view, u64::MAX);
    assert_ne!(view.instruction_identity(), before);
    Cpu::finish_execution(&mut engine);
    Cpu::begin_execution(&mut engine).unwrap();
    cpu.set_pc(0x40000);
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
        SliceOutcome::Syscall { .. }
    ));
    assert_eq!(cpu.x(5), 3);
}

#[test]
fn four_workers_keep_conditional_exclusive_windows_and_stack_spills_native() {
    concurrent_increment(
        &[
            0xc85ffc01, 0xeb01003f, 0x54000101, 0xf90003e4, 0xf94003e4, 0x91000421, 0xc802fc01,
            0x35ffff22, 0xd1000463, 0xb5fffee3, 0xd4000001,
        ],
        true,
    );
}

#[test]
fn resident_cross_page_pair_and_structure_reads_never_bail() {
    for word in [
        0xa9400801, 0x29400801, 0x69400801, 0xad407c1e, 0x6d407c1e, 0x2d407c1e, 0x4c40201e,
        0x4c40801f,
    ] {
        let mut memory = memory(&[word, 0xd4000001]);
        let granule = trames_memory::host_mapping_granule() as u64;
        if granule > 4096 {
            memory.map(0x24000, 16384, Permissions::RW).unwrap();
        }
        let address = 0x20000 + granule - 4;
        memory.write(address, &[0x5b; 64]).unwrap();
        let mut reference_memory = memory.clone();
        let mut reference = trames_interpreter::Cpu::new(0x10000, 0x23ff0);
        reference.set_x(0, address);
        let expected = reference.run_slice(&mut reference_memory, 100);
        assert!(matches!(expected, SliceOutcome::Syscall { .. }));
        let mut registry = Cpu::memory_context();
        Cpu::initialize_mm(&mut memory).unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        Cpu::bind_access(&mut view);
        let mut cpu = Cpu::new(0x10000, 0x23ff0);
        cpu.set_x(0, address);
        let mut engine = super::super::Engine::default();
        engine.set_statistics(true);
        assert!(matches!(
            cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
            SliceOutcome::Syscall { .. }
        ));
        assert_eq!(
            cpu.architectural_state(),
            reference.architectural_state(),
            "{word:08x}"
        );
        assert_eq!(engine.stats.fallback_instructions, 0, "{word:08x}");
        assert_eq!(engine.stats.fastmem_projections, 2, "{word:08x}");
        let faults = engine.stats.fastmem_faults;
        cpu.set_pc(0x10000);
        cpu.run_cooperative(&mut engine, &mut view, u64::MAX);
        assert_eq!(engine.stats.fastmem_faults, faults, "resident {word:08x}");
        assert_eq!(engine.stats.fallback_instructions, 0, "resident {word:08x}");
    }
}

#[test]
fn resident_split_stores_preserve_tags_operands_and_writeback() {
    let granule = trames_memory::host_mapping_granule() as u64;
    let boundary = 0x20000 + granule;
    let start = boundary - 1;
    for (word, adjust) in [
        (0xa900480c, 0),   // STP x12,x18,[x0]
        (0x29817c01, 8),   // STP w1,wzr,[x0,#8]!
        (0xa8bf3fe2, 0),   // STP x2,x15,[sp],#-16
        (0xac3f9003, -16), // STNP q3,q4,[x0,#-16]
        (0x6d81001f, 16),  // STP d31,d0,[x0,#16]!
        (0x2c813007, 0),   // STP s7,s12,[x0],#8
        (0xad000400, 0),   // STP q0,q1,[x0]
        (0x4c9f201f, 0),   // ST1 {v31.16b-v2.16b},[x0],#64
        (0x4c8c881f, 0),   // ST2 {v31.4s,v0.4s},[x0],x12
        (0x4c9f441f, 0),   // ST3 {v31.8h-v1.8h},[x0],#48
        (0x0c00001e, 0),   // ST4 {v30.8b-v1.8b},[x0]
        (0x0dbf581f, 0),   // ST2 {v31.h,v0.h}[3],[x0],#4
        (0x4d8c3800, 0),   // ST3 {v0.b-v2.b}[14],[x0],x12
        (0x4dbfa01e, 0),   // ST4 {v30.s-v1.s}[2],[x0],#16
        (0x4d00841f, 0),   // ST1 {v31.d}[1],[x0]
        (0x0d9fa41e, 0),   // ST3 {v30.d-v0.d}[0],[x0],#24
    ] {
        // Reach each granule by a separate ordinary store before the pair.
        let mut mem = memory(&[0x39000317, 0x39000337, word, 0xd4000001]);
        if granule > 4096 {
            mem.map(0x24000, 16384, Permissions::RW).unwrap();
        }
        mem.write(start - 8, &[0x67; 80]).unwrap();
        let mut copy = mem.clone();
        let tagged = start | 0xa700_0000_0000_0000;
        let mut reference = trames_interpreter::Cpu::new(0x10000, tagged);
        for i in 0..32 {
            reference.set_x(i, 0x91ab_cdef_1234_5650 + i as u64);
            reference.set_vector(
                i,
                u128::from_le_bytes(std::array::from_fn(|j| (17 * i + j) as u8)),
            );
        }
        reference.set_x(0, tagged.wrapping_add_signed(-adjust));
        reference.set_x(12, 87);
        reference.set_x(24, boundary - 8);
        reference.set_x(25, boundary + 64);
        let mut cpu = Cpu::new(0, 0);
        cpu.restore_architectural_state(&reference.architectural_state());
        assert!(matches!(
            reference.run_slice(&mut copy, 100),
            SliceOutcome::Syscall { .. }
        ));
        let mut registry = Cpu::memory_context();
        Cpu::initialize_mm(&mut mem).unwrap();
        let mut view = mem.parallel_view(&mut registry).unwrap();
        Cpu::bind_access(&mut view);
        let mut engine = super::super::Engine::default();
        engine.set_statistics(true);
        assert!(matches!(
            cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
            SliceOutcome::Syscall { .. }
        ));
        assert_eq!(
            cpu.architectural_state(),
            reference.architectural_state(),
            "{word:08x}"
        );
        assert_eq!(
            view.read_array::<80>(start - 8).unwrap(),
            copy.read_array::<80>(start - 8).unwrap(),
            "{word:08x}"
        );
        assert_eq!(engine.stats.fallback_instructions, 0, "{word:08x}");
    }
}

#[test]
fn split_store_cannot_change_the_first_page_or_base_on_a_denied_second_page() {
    let granule = trames_memory::host_mapping_granule() as u64;
    let boundary = 0x20000 + granule;
    let mut mem = memory(&[0x39000317, 0x39400337, 0xa981480c, 0xd4000001]);
    if granule > 4096 {
        mem.map(0x24000, 16384, Permissions::RW).unwrap();
    }
    mem.write(boundary - 8, &[0x32; 16]).unwrap();
    mem.protect(boundary, granule, Permissions::R).unwrap();
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut mem).unwrap();
    let mut view = mem.parallel_view(&mut registry).unwrap();
    Cpu::bind_access(&mut view);
    let mut cpu = Cpu::new(0x10000, 0x23ff0);
    cpu.set_x(0, boundary - 24);
    cpu.set_x(12, 0x8181);
    cpu.set_x(18, 0x9284);
    cpu.set_x(24, boundary - 32);
    cpu.set_x(25, boundary + 32);
    let mut engine = super::super::Engine::default();
    assert!(matches!(
        cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
        SliceOutcome::Fault(CpuFault::Memory { pc: 0x10008, .. })
    ));
    assert_eq!(cpu.inner.pc, 0x10008);
    assert_eq!(cpu.inner.x(0), boundary - 24);
    assert_eq!(view.read_array::<16>(boundary - 8).unwrap(), [0x32; 16]);
}

#[test]
fn first_split_store_projects_only_its_two_pages_and_preserves_fork_bytes() {
    if trames_memory::host_mapping_granule() != 4096 {
        return;
    }
    let mut mem = memory(&[0xa881380d, 0xd4000001]); // STP x13,x14,[x0],#16
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut mem).unwrap();
    let mut engine = super::super::Engine::default();
    engine.set_statistics(true);
    let mut store = |mem: &mut Memory, value: u64| {
        let mut cpu = Cpu::new(0x10000, 0x23ff0);
        cpu.set_x(0, 0x20ff8);
        cpu.set_x(13, value);
        cpu.set_x(14, !value);
        {
            let mut view = mem.parallel_view(&mut registry).unwrap();
            Cpu::bind_access(&mut view);
            assert!(matches!(
                cpu.run_cooperative(&mut engine, &mut view, u64::MAX),
                SliceOutcome::Syscall { .. }
            ));
            assert_eq!(cpu.inner.x(0), 0x21008);
            assert!(view.retained_hardware_page(0x22000).is_none());
            if value == 7 {
                assert_eq!(engine.stats.fallback_instructions, 0);
                for at in [0x20000, 0x21000] {
                    assert!(view.retained_hardware_page(at).is_some());
                }
            }
        }
        mem.publish_joined().unwrap();
    };
    store(&mut mem, 7);
    let child = mem.try_fork().unwrap();
    store(&mut mem, 11);
    for (m, value) in [(&child, 7u64), (&mem, 11u64)] {
        assert_eq!(m.read_array(0x20ff8), Ok(value.to_le_bytes()));
        assert_eq!(m.read_array(0x21000), Ok((!value).to_le_bytes()));
    }
}
