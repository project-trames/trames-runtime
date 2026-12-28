// SPDX-License-Identifier: GPL-3.0-or-later
// Exercise the native Cpu's session and retirement types at the same
// trait-solver depth as the library.
#![recursion_limit = "1024"]
extern crate alloc;
#[path = "../src/run_queue/preemption.rs"]
mod preemption;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use trames_kernel::placement::CpuSet;
#[derive(Default)]
struct Interrupt(AtomicUsize);
impl trames_engine::ExecutionInterrupt for Interrupt {
    fn request_exit(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}
enum ExecutionRequest {
    Control(Arc<dyn trames_engine::ExecutionInterrupt>),
}
// The standalone harness mirrors the real caller: collect under custody and
// dispatch physical interrupts only after the planning method returns.
fn service(
    slots: &mut preemption::Slots,
    now: Instant,
    ready: impl Iterator<Item = CpuSet>,
    active: &CpuSet,
    maintenance: bool,
) -> Option<Instant> {
    let mut exits = Vec::new();
    let maintenance = maintenance.then(|| slots.oldest(active)).flatten();
    let next = slots.service(now, ready, active, maintenance, |interrupt| {
        exits.push(ExecutionRequest::Control(interrupt.clone()));
    });
    for ExecutionRequest::Control(interrupt) in exits {
        interrupt.request_exit();
    }
    next
}
#[test]
fn demand_interrupts_only_needed_eligible_expired_assignments() {
    let now = Instant::now();
    let old = now - Duration::from_secs(1);
    let tokens: [Arc<Interrupt>; 3] = std::array::from_fn(|_| Arc::default());
    let active = CpuSet::possible(tokens.len());
    let mut slots = preemption::Slots::new(tokens.len());
    for (slot, token) in tokens.iter().enumerate() {
        slots.bind(slot, old, token.clone());
    }
    assert!(service(&mut slots, now, std::iter::empty(), &active, false).is_none());
    assert!(tokens.iter().all(|t| t.0.load(Ordering::Relaxed) == 0));
    service(
        &mut slots,
        now,
        std::iter::once(active.clone()),
        &active,
        false,
    );
    assert_eq!(
        tokens
            .iter()
            .map(|t| t.0.load(Ordering::Relaxed))
            .sum::<usize>(),
        1
    );
    service(
        &mut slots,
        now,
        std::iter::once(active.clone()),
        &active,
        false,
    );
    assert_eq!(
        tokens
            .iter()
            .map(|t| t.0.load(Ordering::Relaxed))
            .sum::<usize>(),
        1,
        "one inflight return covers one waiter"
    );
    assert!(slots.unbind(0).is_some());
    service(
        &mut slots,
        now,
        std::iter::once(active.clone()),
        &active,
        false,
    );
    assert_eq!(
        tokens
            .iter()
            .map(|t| t.0.load(Ordering::Relaxed))
            .sum::<usize>(),
        1,
        "idle capacity covers the waiter"
    );
    service(
        &mut slots,
        now,
        std::iter::once(CpuSet::one(0)),
        &active.without(&CpuSet::one(0)),
        false,
    );
    assert_eq!(
        tokens
            .iter()
            .map(|t| t.0.load(Ordering::Relaxed))
            .sum::<usize>(),
        1,
        "affinity excludes busy slots"
    );
}
#[test]
fn only_the_eligible_high_cpu_is_interrupted() {
    let now = Instant::now();
    let mut slots = preemption::Slots::new(65);
    let low = Arc::new(Interrupt::default());
    let high = Arc::new(Interrupt::default());
    slots.bind(0, now - Duration::from_secs(2), low.clone());
    slots.bind(64, now - Duration::from_secs(1), high.clone());
    let active = CpuSet::one(64).union(&CpuSet::one(0));
    service(
        &mut slots,
        now,
        std::iter::once(CpuSet::one(64)),
        &active,
        false,
    );
    assert_eq!(low.0.load(Ordering::Relaxed), 0);
    assert_eq!(high.0.load(Ordering::Relaxed), 1);
}
#[test]
fn quantum_deadline_is_demand_driven_and_maintenance_is_one_shot() {
    let now = Instant::now();
    let token = Arc::new(Interrupt::default());
    let active = CpuSet::possible(1);
    let mut slots = preemption::Slots::new(1);
    slots.bind(0, now, token.clone());
    let at = service(
        &mut slots,
        now,
        std::iter::once(active.clone()),
        &active,
        false,
    )
    .unwrap();
    assert_eq!(
        at,
        now + Duration::from_nanos(trames_kernel::scheduling::FAIR_QUANTUM_NS)
    );
    assert_eq!(token.0.load(Ordering::Relaxed), 0);
    service(
        &mut slots,
        at,
        std::iter::once(active.clone()),
        &active,
        false,
    );
    assert_eq!(token.0.load(Ordering::Relaxed), 1);
    assert!(slots.unbind(0).is_some());
    slots.bind(0, at, token.clone());
    service(&mut slots, at, std::iter::empty(), &active, true);
    service(&mut slots, at, std::iter::empty(), &active, true);
    assert_eq!(token.0.load(Ordering::Relaxed), 2);
}
#[test]
fn armed_deadlines_coalesce_rebinds_and_idle_capacity_needs_no_owner_wake() {
    let now = Instant::now();
    let future = now + Duration::from_secs(30);
    let active = CpuSet::possible(2);
    let mut slots = preemption::Slots::new(2);
    for _ in 0..1000 {
        slots.bind(0, now, Arc::new(Interrupt::default()));
        let needed = slots.deadline(std::iter::once(active.clone()), &active, Some(future));
        assert_eq!(
            needed, None,
            "the idle eligible slot absorbs the waiter and timer"
        );
        assert!(!slots.wake_if_earlier(needed));
        assert!(slots.unbind(0).is_some());
    }
    slots.bind(0, now, Arc::new(Interrupt::default()));
    slots.bind(1, now, Arc::new(Interrupt::default()));
    slots.arm(Some(future));
    for _ in 0..1000 {
        assert!(slots.unbind(1).is_some());
        slots.bind(1, now, Arc::new(Interrupt::default()));
        let needed = slots.deadline(std::iter::empty(), &active, Some(future));
        assert_eq!(needed, Some(future));
        assert!(
            !slots.wake_if_earlier(needed),
            "unchanged future timer sends no socket wake"
        );
    }
    let quantum = slots.deadline(std::iter::once(active.clone()), &active, Some(future));
    assert!(slots.wake_if_earlier(quantum));
    assert!(
        !slots.wake_if_earlier(quantum),
        "pending owner wake covers repeated demand"
    );
    assert!(!slots.wake_if_earlier(None));
    assert!(!slots.wake_if_earlier(Some(future)));
    slots.arm(None); // Owner consumed its timer and found no demand.
    assert!(
        slots.wake_if_earlier(quantum),
        "fresh demand must wake an unarmed owner"
    );
}

#[cfg(all(
    not(feature = "guest-amd64"),
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
mod native {
    use super::*;
    use trames_jit_v2::Cpu;
    struct Output {
        until: Instant,
    }
    impl trames_linux::GuestOutput for Output {
        fn write(&mut self, _: trames_linux::OutputFd, bytes: &[u8]) -> std::io::Result<usize> {
            Ok(bytes.len())
        }
        fn source_console(&mut self) -> Arc<dyn trames_vfs::ConsoleIo> {
            Arc::new(trames_vfs::CapturedConsole::default())
        }
        fn host_interest(&mut self, wait: &mut trames_shared::HostWait) -> std::io::Result<()> {
            wait.until(self.until);
            Ok(())
        }
        fn cancellation_requested(&self) -> bool {
            Instant::now() >= self.until
        }
    }
    #[test]
    #[ignore = "requires the AArch64 Session fixtures built by session_parity.py"]
    fn session_linux_inputs() {
        assert!(trames_jit_v2::NATIVE_COMPILED);
        let dir = std::path::PathBuf::from(std::env::var_os("TRAMES_SESSION_CASES").unwrap());
        let manifest = std::fs::read_to_string(dir.join("cases.txt")).unwrap();
        assert!(!manifest.is_empty());
        let mut failures = Vec::new();
        for line in manifest.lines() {
            let (name, code) = line.split_once(' ').unwrap();
            assert!(name.bytes().all(|c| c.is_ascii_alphanumeric()));
            let bytes = std::fs::read(dir.join(name)).unwrap();
            let mut runtime =
                trames_session::Runtime::<Cpu>::load(&bytes, &[name.into()], &[]).unwrap();
            runtime.cpu_count = 4;
            let mut output = Output {
                until: Instant::now() + Duration::from_secs(30),
            };
            let actual = runtime.run(&mut output, u64::MAX).map(|exit| exit.code);
            println!("{name} expected {code}, got {actual:?}");
            if actual.as_ref().ok() != Some(&code.parse::<u8>().unwrap()) {
                failures.push(name);
            }
        }
        assert!(failures.is_empty(), "failed {failures:?}");
    }

    fn elf(words: &[u32]) -> Vec<u8> {
        let mut bytes = vec![0u8; 0x2000];
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        fn u16at(b: &mut [u8], at: usize, x: u16) {
            b[at..at + 2].copy_from_slice(&x.to_le_bytes());
        }
        fn u32at(b: &mut [u8], at: usize, x: u32) {
            b[at..at + 4].copy_from_slice(&x.to_le_bytes());
        }
        fn u64at(b: &mut [u8], at: usize, x: u64) {
            b[at..at + 8].copy_from_slice(&x.to_le_bytes());
        }
        u16at(&mut bytes, 16, 2);
        u16at(&mut bytes, 18, 183);
        u32at(&mut bytes, 20, 1);
        u64at(&mut bytes, 24, 0x10000);
        u64at(&mut bytes, 32, 64);
        u16at(&mut bytes, 52, 64);
        u16at(&mut bytes, 54, 56);
        u16at(&mut bytes, 56, 2);
        for (i, (flags, offset, address, file, memory)) in [
            (5, 0x1000, 0x10000, 0x1000, 0x1000),
            (6, 0x2000, 0x20000, 0, 0x60000),
        ]
        .into_iter()
        .enumerate()
        {
            let at = 64 + i * 56;
            u32at(&mut bytes, at, 1);
            u32at(&mut bytes, at + 4, flags);
            u64at(&mut bytes, at + 8, offset);
            u64at(&mut bytes, at + 16, address);
            u64at(&mut bytes, at + 24, address);
            u64at(&mut bytes, at + 32, file);
            u64at(&mut bytes, at + 40, memory);
            u64at(&mut bytes, at + 48, 0x1000);
        }
        for (i, word) in words.iter().enumerate() {
            u32at(&mut bytes, 0x1000 + i * 4, *word);
        }
        bytes
    }
    fn spinning_threads(count: u32) -> Vec<u32> {
        let mut words = vec![];
        let mut labels = std::collections::HashMap::new();
        let mut fixups = vec![];
        macro_rules! label {
            ($name:literal) => {
                labels.insert($name, words.len());
            };
        }
        macro_rules! branch {
            ($template:expr,$name:literal,$bits:expr) => {{
                fixups.push((words.len(), $name, $bits));
                words.push($template);
            }};
        }
        words.extend([
            0x52800013 | (count << 5),
            0x52800016 | (count << 5),
            0xd2a00054,
            0xd2a000d5,
        ]);
        label!("clone");
        words.extend([
            0xd281e000, 0xf2a00020, 0xaa1503e1, 0xaa1f03e2, 0xaa1f03e3, 0xaa1f03e4, 0xd2801b88,
            0xd4000001,
        ]);
        branch!(0xb4000000, "child", 19);
        branch!(0xb7f80000, "fail", 14);
        words.extend([0xd14012b5, 0x71000673]);
        branch!(0x54000001, "clone", 19);
        label!("started");
        words.extend([0xb9400289, 0x6b16013f]);
        branch!(0x54000001, "started", 19);
        words.extend([0x52800029, 0x9100128a, 0x889ffd49]);
        label!("finished");
        words.extend([0xb9400a89, 0x6b16013f]);
        branch!(0x54000001, "finished", 19);
        words.extend([0xd2800000, 0xd2800bc8, 0xd4000001]);
        label!("child");
        words.extend([0x885ffe89, 0x11000529, 0x880afe89]);
        branch!(0x3500000a, "child", 19);
        label!("flag");
        words.push(0xb940068b);
        branch!(0x3400000b, "flag", 19);
        words.push(0x9100228b);
        label!("done");
        words.extend([0x885ffd69, 0x11000529, 0x880afd69]);
        branch!(0x3500000a, "done", 19);
        words.extend([0xd2800000, 0xd2800ba8, 0xd4000001]);
        label!("fail");
        words.extend([0xd28009a0, 0xd2800bc8, 0xd4000001]);
        for (at, label, bits) in fixups {
            let delta = labels[label] as i64 - at as i64;
            words[at] |= ((delta as u32) & ((1 << bits) - 1)) << 5;
        }
        words
    }
    #[test]
    fn oversubscribed_spinning_threads_complete_on_one_two_and_six_slots() {
        for slots in [1, 2, 6] {
            let bytes = elf(&spinning_threads(slots + 1));
            let mut runtime =
                trames_session::Runtime::<Cpu>::load(&bytes, &["fairness".into()], &[]).unwrap();
            runtime.cpu_count = slots as usize;
            let start = Instant::now();
            let exit = runtime
                .run(
                    &mut Output {
                        until: start + Duration::from_secs(5),
                    },
                    u64::MAX,
                )
                .expect("queued lock owner must get an execution slot");
            assert_eq!(exit.code, 0);
            assert!(start.elapsed() < Duration::from_secs(5));
            assert!(
                runtime.metrics.worker_task_yields > 0,
                "pure guest spin must be physically preempted"
            );
        }
    }
    #[test]
    fn uncontended_compute_does_not_get_a_periodic_quantum_exit() {
        let bytes = elf(&[
            0xd2a00200, 0xf1000400, 0x54ffffe1, 0xd2800000, 0xd2800bc8, 0xd4000001,
        ]);
        let mut runtime =
            trames_session::Runtime::<Cpu>::load(&bytes, &["uncontended".into()], &[]).unwrap();
        runtime.cpu_count = 1;
        assert_eq!(
            runtime
                .run(
                    &mut Output {
                        until: Instant::now() + Duration::from_secs(5)
                    },
                    u64::MAX
                )
                .unwrap()
                .code,
            0
        );
        assert_eq!(
            runtime.metrics.worker_task_yields, 0,
            "no demand means no scheduler interrupt"
        );
    }
    #[test]
    fn sleeping_thread_deadline_interrupts_a_fully_busy_spin_slot() {
        // Parent spins on a flag; its child sleeps for 10 ms, sets the flag and
        // exits. Once the child parks there is no ready job: only its actual
        // nanosleep deadline can return the sole occupied execution slot.
        let bytes = elf(&[
            0xd2a00054, // MOV x20,#0x20000
            0xd281e000, 0xf2a00020, 0xd2a000c1, 0xaa1f03e2, 0xaa1f03e3, 0xaa1f03e4, 0xd2801b88,
            0xd4000001, // clone
            0xb40000c0, // CBZ x0,child
            0xb9400289, 0x34ffffe9, // parent: LDR w9,[x20]; CBZ w9,parent
            0xd2800000, 0xd2800bc8, 0xd4000001, // exit_group(0)
            0xd292d009, 0xf2a01309, 0xa901269f, // child: {0,10000000} at x20+16
            0x91004280, 0xaa1f03e1, 0xd2800ca8, 0xd4000001, // nanosleep
            0x52800029, 0xb9000289, // release parent
            0xd2800000, 0xd2800ba8, 0xd4000001, // exit(0)
        ]);
        let mut runtime =
            trames_session::Runtime::<Cpu>::load(&bytes, &["deadline".into()], &[]).unwrap();
        runtime.cpu_count = 1;
        let start = Instant::now();
        assert_eq!(
            runtime
                .run(
                    &mut Output {
                        until: start + Duration::from_secs(5)
                    },
                    u64::MAX
                )
                .unwrap()
                .code,
            0
        );
        assert!(start.elapsed() >= Duration::from_millis(10));
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(runtime.metrics.worker_task_yields > 0);
    }
}
