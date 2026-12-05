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
    let mut registry = trames_memory::parallel::Registry::default();
    Cpu::prepare_hardware_memory(&mut memory, &mut registry).unwrap();
    let views: Vec<_> = (0..4)
        .map(|_| {
            let mut view = memory.parallel_view(&mut registry).unwrap();
            Cpu::prepare_hardware_view(&mut view);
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
    memory.commit_parallel().unwrap();
    assert_eq!(
        u64::from_le_bytes(memory.read_array(0x20000).unwrap()),
        4000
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
    let mut registry = trames_memory::parallel::Registry::default();
    Cpu::prepare_hardware_memory(&mut memory, &mut registry).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::prepare_hardware_view(&mut view);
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
    let mut registry = trames_memory::parallel::Registry::default();
    Cpu::prepare_hardware_memory(&mut memory, &mut registry).unwrap();
    let mut peer_view = memory.parallel_view(&mut registry).unwrap();
    let mut writer_view = memory.parallel_view(&mut registry).unwrap();
    Cpu::prepare_hardware_view(&mut peer_view);
    Cpu::prepare_hardware_view(&mut writer_view);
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
    let mut registry = trames_memory::parallel::Registry::default();
    Cpu::prepare_hardware_memory(&mut memory, &mut registry).unwrap();
    let mut native_view = memory.parallel_view(&mut registry).unwrap();
    let mut checked_view = memory.parallel_view(&mut registry).unwrap();
    Cpu::prepare_hardware_view(&mut native_view);
    Cpu::prepare_hardware_view(&mut checked_view);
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
    let mut registry = trames_memory::parallel::Registry::default();
    Cpu::prepare_hardware_memory(&mut memory, &mut registry).unwrap();
    let mut native = memory.parallel_view(&mut registry).unwrap();
    let mut checked = memory.parallel_view(&mut registry).unwrap();
    Cpu::prepare_hardware_view(&mut native);
    Cpu::prepare_hardware_view(&mut checked);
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
fn fork_protect_unmap_stress_1000_joined_epochs() {
    let mut memory = memory(&[0xf9000001, 0xd4000001]);
    let mut registry = trames_memory::parallel::Registry::default();
    Cpu::prepare_hardware_memory(&mut memory, &mut registry).unwrap();
    let mut cpu = Cpu::new(0x10000, 0x23ff0);
    cpu.set_x(0, 0x20000);
    let mut engine = super::super::Engine::default();
    let mut run = |memory: &mut Memory, value| {
        let mut view = memory.parallel_view(&mut registry).unwrap();
        Cpu::prepare_hardware_view(&mut view);
        cpu.set_pc(0x10000);
        cpu.set_x(1, value);
        let outcome = cpu.run_cooperative(&mut engine, &mut view, u64::MAX);
        drop(view);
        memory.commit_parallel().unwrap();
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
    let mut registry = trames_memory::parallel::Registry::default();
    Cpu::prepare_hardware_memory(&mut memory, &mut registry).unwrap();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    Cpu::prepare_hardware_view(&mut view);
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
