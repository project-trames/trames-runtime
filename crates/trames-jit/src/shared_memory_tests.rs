// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_engine::Cpu as _;
use trames_execution::Registers as _;
use trames_memory::{Access, InstructionEpochs, Memory, MemoryError, Permissions};

fn memory(words: &[u32]) -> Memory {
    let mut m = Memory::default();
    m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    for (i, word) in words.iter().enumerate() {
        m.write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
            .unwrap();
    }
    m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    m.map(0x40000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
    m.write(0x40000, &vec![0x5a; 2 * PAGE_SIZE as usize])
        .unwrap();
    m
}
struct Revoked {
    view: trames_memory::parallel::View,
    alias: Cell<usize>,
    held: Cell<usize>,
    held_second: Cell<usize>,
    restored: Cell<bool>,
    fail: bool,
    batch: bool,
}
impl Revoked {
    fn restore(&self) -> bool {
        let alias = self.alias.replace(0);
        if alias == 0 {
            return false;
        }
        // A native fault must drop its region before reentering the provider.
        assert_eq!(
            unsafe { &*(self.held.get() as *const std::sync::atomic::AtomicU64) }
                .load(Ordering::Relaxed),
            0
        );
        if self.held_second.get() != 0 {
            assert_eq!(
                unsafe { &*(self.held_second.get() as *const std::sync::atomic::AtomicU64) }
                    .load(Ordering::Relaxed),
                0
            );
        }
        assert_eq!(
            unsafe {
                libc::mprotect(
                    alias as *mut _,
                    PAGE_SIZE as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                )
            },
            0
        );
        self.restored.set(true);
        true
    }
}
impl Drop for Revoked {
    fn drop(&mut self) {
        self.restore();
    }
}
impl CpuMemory for Revoked {
    fn cpu_native_shared_available(&self) -> bool {
        true
    }
    fn cpu_native_stable(&self) -> bool {
        true
    }
    fn cpu_hardware_ordering(&self) -> bool {
        true
    }
    fn mapped_at_or_after(&self, a: u64) -> bool {
        self.view.mapped_at_or_after(a)
    }
    fn read(&self, a: u64, b: &mut [u8]) -> Result<(), MemoryError> {
        if self.restore() && self.fail {
            return Err(MemoryError::Unmapped(a));
        }
        self.view.read(a, b)
    }
    fn write(&mut self, a: u64, b: &[u8]) -> Result<(), MemoryError> {
        self.restore();
        self.view.write(a, b)
    }
    fn check(&self, a: u64, n: usize, k: Access) -> Result<(), MemoryError> {
        self.view.check(a, n, k)
    }
    fn check_translation(&self, a: u64) -> Result<(), MemoryError> {
        self.view.check_translation(a)
    }
    fn fetch_u32(&self, a: u64) -> Result<u32, MemoryError> {
        self.view.fetch_u32(a)
    }
    fn instruction_identity(&self) -> Identity {
        self.view.instruction_identity()
    }
    fn instruction_page_identity(&self, a: u64) -> Result<Identity, MemoryError> {
        self.view.instruction_page_identity(a)
    }
    fn instruction_epochs(&self) -> Option<InstructionEpochs<'_>> {
        self.view.instruction_epochs()
    }
    fn atomic_update<T>(
        &mut self,
        a: u64,
        n: usize,
        f: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<T, MemoryError> {
        self.restore();
        self.view.atomic_update(a, n, f)
    }
    fn exclusive_read(&mut self, a: u64, b: &mut [u8]) -> Result<u128, MemoryError> {
        self.restore();
        self.view.exclusive_read(a, b)
    }
    fn exclusive_write(&mut self, a: u64, b: &[u8], t: Option<u128>) -> Result<bool, MemoryError> {
        self.restore();
        self.view.exclusive_write(a, b, t)
    }
    unsafe fn cpu_native_shared_page(
        &mut self,
        a: u64,
        write: bool,
    ) -> Option<trames_memory::SharedNativePage> {
        let export = unsafe { self.view.cpu_native_shared_page(a, write) }?;
        if !self.batch && !self.restored.get() && self.alias.get() == 0 {
            assert_eq!(export.read % PAGE_SIZE as usize, 0);
            self.alias.set(export.read);
            self.held.set(export.held as usize);
            assert_eq!(
                unsafe {
                    libc::mprotect(export.read as *mut _, PAGE_SIZE as usize, libc::PROT_NONE)
                },
                0
            );
        }
        Some(export)
    }
    unsafe fn cpu_native_shared_batch<T>(
        &mut self,
        ranges: &[trames_memory::NativeBatchRange],
        action: impl FnOnce(&[usize]) -> T,
    ) -> Option<T> {
        if !self.batch {
            return None;
        }
        let next = unsafe { self.view.cpu_native_shared_page(0x41000, false) }?;
        let previous = unsafe { self.view.cpu_native_shared_page(0x40000, false) }?;
        self.held.set(next.held as usize);
        self.held_second.set(previous.held as usize);
        let alias = &self.alias;
        let restored = &self.restored;
        unsafe {
            self.view.cpu_native_shared_batch(ranges, |pointers| {
                if !restored.get() {
                    assert_eq!(next.read % PAGE_SIZE as usize, 0);
                    alias.set(next.read);
                    assert_eq!(
                        libc::mprotect(next.read as *mut _, PAGE_SIZE as usize, libc::PROT_NONE),
                        0
                    );
                }
                action(pointers)
            })
        }
    }
}

#[test]
fn shared_native_fault_releases_the_owned_bit_before_retry_or_guest_fault() {
    if crate::features::profile().allowed.hwcap & (1 << 8) == 0 {
        return;
    }
    for fail in [false, true] {
        let mut m = memory(&[0xf9400020, 0xf9400022, 0xd4000001]);
        let view = m.parallel_view(&mut Default::default()).unwrap();
        let mut m = Revoked {
            view,
            alias: Cell::new(0),
            held: Cell::new(0),
            held_second: Cell::new(0),
            restored: Cell::new(false),
            fail,
            batch: false,
        };
        let mut c = crate::Cpu::new(0x1000, 0);
        c.set_x(1, 0x40000);
        c.set_x(2, 0x1122);
        let mut e = crate::Engine::default();
        let out = c.run_slice(&mut e, &mut m, 64);
        assert!(m.restored.get());
        assert_eq!(c.x(0), 0x5a5a5a5a5a5a5a5a);
        if fail {
            assert!(
                matches!(out, trames_engine::SliceOutcome::Fault(_)),
                "{out:?}"
            );
            assert_eq!(c.pc(), 0x1004);
            assert_eq!(c.x(2), 0x1122);
        } else {
            assert!(
                matches!(out, trames_engine::SliceOutcome::Syscall { .. }),
                "{out:?}"
            );
            assert_eq!(c.x(2), c.x(0));
        }
        assert_eq!(e.stats.fallback_instructions, 0);
    }
}

#[test]
fn batch_fault_releases_all_pages_and_never_replays_completed_stores() {
    for fail in [false, true] {
        let mut root = memory(&[
            0xf9400020, 0x91000400, 0xf8008420, 0xf1000442, 0x54ffff81, 0xd4000001,
        ]);
        let view = root.parallel_view(&mut Default::default()).unwrap();
        let mut m = Revoked {
            view,
            alias: Cell::new(0),
            held: Cell::new(0),
            held_second: Cell::new(0),
            restored: Cell::new(false),
            fail,
            batch: true,
        };
        let mut c = crate::Cpu::new(0x1000, 0);
        c.set_x(1, 0x40ff0);
        c.set_x(2, 4);
        let code = affine_loop::Loop::compile(&m, 0x1000, 64, 24)
            .unwrap()
            .unwrap();
        // Page windows return at their real boundary before this fixture's
        // next-page fault. Aggregate the same exact completed-prefix contract
        // across both windows, without relaxing the fault/byte assertions.
        let mut retired = 0;
        let mut blocks = 0;
        let result = loop {
            let result = code.execute(&mut c.inner, &mut m, 64 - retired, true);
            if m.restored.get() {
                break result
                    .map(|run| {
                        run.map(|mut run| {
                            run.instructions += retired;
                            run.iterations += blocks;
                            run
                        })
                    })
                    .map_err(|(r, b, f)| (r + retired, b + blocks, f));
            }
            let run = result.unwrap().expect("a real first-page window");
            assert!(run.instructions > 0 && run.instructions < 64 - retired);
            retired += run.instructions;
            blocks += run.iterations;
        };
        assert!(m.restored.get());
        if fail {
            assert!(matches!(result, Err((10, 2, _))), "{result:?}");
            assert_eq!(c.pc(), 0x1000);
            assert_eq!((c.x(1), c.x(2)), (0x41000, 2));
        } else {
            assert!(
                matches!(result, Ok(Some(ref run)) if run.instructions == 11),
                "{result:?}"
            );
            assert_eq!(c.pc(), 0x1004);
            let out = c.run_slice(&mut crate::Engine::default(), &mut m, 64);
            assert!(
                matches!(out, trames_engine::SliceOutcome::Syscall { .. }),
                "{out:?}"
            );
            assert_eq!((c.x(1), c.x(2)), (0x41010, 0));
        }
        for i in 0..4 {
            let value = u64::from_le_bytes(m.view.read_array(0x40ff0 + i * 8).unwrap());
            assert_eq!(value, 0x5a5a5a5a5a5a5a5a + u64::from(i < 2 || !fail));
        }
    }
}

#[test]
fn shared_page_switches_leave_private_workers_without_shared_storage() {
    for enabled in [false, true] {
        let mut root = memory(&[
            0xf9400020, 0x91000400, 0xf9000020, 0xf1000442, 0x54ffff81, 0xd4000001,
        ]);
        let mut view = root.parallel_view(&mut Default::default()).unwrap();
        let mut cpu = crate::Cpu::new(0x1000, 0);
        cpu.set_x(1, 0x40000);
        cpu.set_x(2, 300);
        cpu.set_execution_options(trames_engine::ExecutionOptions {
            statistics: true,
            shared_memory: enabled,
            shared_batches: enabled,
            ..Default::default()
        });
        let mut engine = crate::Engine::default();
        assert!(matches!(
            cpu.run_slice(&mut engine, &mut view, 4096),
            trames_engine::SliceOutcome::Syscall { instructions: 1501 }
        ));
        assert_eq!(
            u64::from_le_bytes(view.read_array(0x40000).unwrap()),
            0x5a5a5a5a5a5a5a5a + 300
        );
        assert_eq!(engine.stats.fallback_instructions, 0);
        assert_eq!(
            engine.native.cold.session.shared_pages(false).is_null(),
            !enabled
        );
    }
}

#[test]
fn native_scalars_use_the_admitted_stripe_and_release_it_for_software_atomics() {
    if crate::features::profile().allowed.hwcap & (1 << 8) == 0 {
        return;
    }
    for region in 0..8 {
        let mut root = memory(&[
            0xf9400020, 0x91000400, 0xf9000020, 0xf1000442, 0x54ffff81, 0xd4000001,
        ]);
        let mut a = root.parallel_view(&mut Default::default()).unwrap();
        let address = 0x40000 + region * 64;
        a.read_array::<8>(address).unwrap();
        let mut b = a.clone();
        // SAFETY: complete idle set; source and other byte actors stay idle.
        assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut a, &mut b]) });
        let mut cpu = crate::Cpu::new(0x1000, 0);
        cpu.set_x(1, address);
        cpu.set_x(2, 300);
        cpu.set_execution_options(trames_engine::ExecutionOptions {
            statistics: true,
            shared_memory: true,
            shared_batches: false,
            ..Default::default()
        });
        let mut engine = crate::Engine::default();
        assert!(matches!(
            cpu.run_slice(&mut engine, &mut a, 4096),
            trames_engine::SliceOutcome::Syscall { instructions: 1501 }
        ));
        assert_eq!(engine.stats.fallback_instructions, 0);
        assert_eq!(
            u64::from_le_bytes(b.read_array(address).unwrap()),
            0x5a5a5a5a5a5a5a5a + 300
        );
        b.atomic_update(address, 8, |bytes| {
            bytes.fill(73);
            ((), true)
        })
        .unwrap();
        assert_eq!(a.read_array::<8>(address), Ok([73; 8]));
    }
}

#[test]
fn native_striped_loads_cannot_observe_an_atomic_callbacks_intermediate_bytes() {
    if crate::features::profile().allowed.hwcap & (1 << 8) == 0 {
        return;
    }
    for region in 0..8 {
        let mut root = memory(&[
            0xf9400020, // LDR x0,[x1]
            0xeb03001f, // CMP x0,x3
            0x54000080, // B.EQ decrement
            0xeb04001f, // CMP x0,x4
            0x54000040, // B.EQ decrement
            0x910004a5, // ADD x5,x5,#1: intermediate-value count
            0xf1000442, // SUBS x2,x2,#1
            0x54ffff21, // B.NE load
            0xd4000001,
        ]);
        let address = 0x40000 + region * 64;
        root.write_array(address, [0x55; 8]).unwrap();
        let mut writer = root.parallel_view(&mut Default::default()).unwrap();
        writer.read_array::<8>(address).unwrap();
        let mut reader = writer.clone();
        // SAFETY: entire idle VM execution set; source stays idle until join.
        assert!(unsafe {
            trames_memory::parallel::View::try_private_epoch(&mut [&mut writer, &mut reader])
        });
        let gate = std::sync::Arc::new(std::sync::Barrier::new(2));
        let go = gate.clone();
        let thread = std::thread::spawn(move || {
            let mut engine = crate::Engine::default();
            let mut run = |count| {
                let mut cpu = crate::Cpu::new(0x1000, 0);
                cpu.set_x(1, address);
                cpu.set_x(2, count);
                cpu.set_x(3, 0x5555555555555555);
                cpu.set_x(4, 0xaaaaaaaaaaaaaaaa);
                cpu.set_execution_options(trames_engine::ExecutionOptions {
                    shared_memory: true,
                    shared_batches: false,
                    ..Default::default()
                });
                loop {
                    match cpu.run_slice(&mut engine, &mut reader, 65536) {
                        trames_engine::SliceOutcome::Syscall { .. } => break,
                        trames_engine::SliceOutcome::Yield { .. } => {}
                        other => panic!("unexpected native load stress outcome: {other:?}"),
                    }
                }
                assert_eq!(
                    cpu.x(5),
                    0,
                    "native load entered an atomic callback's byte transaction"
                );
            };
            run(32); // compile before simultaneous start, not in the timed race
            go.wait();
            run(50000);
        });
        gate.wait();
        for i in 0..4096 {
            writer
                .atomic_update(address, 8, |bytes| {
                    let value = if i & 1 == 0 { 0xaa } else { 0x55 };
                    bytes[..4].fill(value);
                    std::thread::yield_now();
                    bytes[4..].fill(value);
                    ((), true)
                })
                .unwrap();
        }
        thread.join().unwrap();
    }
}

#[test]
fn shared_primary_is_keyed_separately_from_a_later_private_epoch() {
    let mut root = memory(&[0xf9400020, 0x91000400, 0xf9000020, 0xd4000001]);
    let mut view = root.parallel_view(&mut Default::default()).unwrap();
    let identity = view.instruction_identity();
    let mut cpu = crate::Cpu::new(0x1000, 0);
    cpu.set_x(1, 0x40000);
    let mut e = crate::Engine::default();
    assert!(matches!(
        cpu.run_slice(&mut e, &mut view, 64),
        trames_engine::SliceOutcome::Syscall { .. }
    ));
    let old = e.native.hot.unwrap();
    assert_ne!(e.native.node(old).unwrap().key.2 & SHARED_PRIMARY, 0);
    if crate::features::profile().allowed.hwcap & (1 << 8) != 0 {
        let words = e
            .native
            .node(old)
            .unwrap()
            .block
            .as_ref()
            .unwrap()
            .code
            .published_words();
        assert!(
            words.contains(&0xf8b133d0),
            "primary retains the original region atomic"
        );
        let primary = words.iter().position(|&word| word == 0xf8b133d0).unwrap();
        assert!(
            !words[..primary].contains(&0xa9407a31),
            "primary must reach its shared ownership before a private probe"
        );
    }
    // SAFETY: same sole idle actor and controlled idle root, with no retained byte loan.
    assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
    assert_eq!(
        view.instruction_identity(),
        identity,
        "change byte admission, not guest code identity"
    );
    cpu.set_pc(0x1000);
    assert!(matches!(
        cpu.run_slice(&mut e, &mut view, 64),
        trames_engine::SliceOutcome::Syscall { .. }
    ));
    let new = e.native.hot.unwrap();
    assert_ne!(new.slot, old.slot);
    assert_eq!(e.native.node(new).unwrap().key.2 & SHARED_PRIMARY, 0);
    assert!(e
        .native
        .node(new)
        .unwrap()
        .block
        .as_ref()
        .unwrap()
        .code
        .published_words()
        .contains(&0xa9407a31));
    assert_eq!(
        u64::from_le_bytes(view.read_array::<8>(0x40000).unwrap()),
        0x5a5a5a5a5a5a5a5a + 2
    );
}

#[test]
fn shared_primary_decline_can_hit_a_valid_direct_private_fallback() {
    // The public page-cache availability and direct export capabilities differ.
    // This provider offers direct pages while shared admission always declines.
    struct DirectOnly(Memory);
    impl CpuMemory for DirectOnly {
        fn read(&self, a: u64, out: &mut [u8]) -> Result<(), MemoryError> {
            self.0.read(a, out)
        }
        fn write(&mut self, a: u64, bytes: &[u8]) -> Result<(), MemoryError> {
            self.0.write(a, bytes)
        }
        fn check(&self, a: u64, n: usize, k: Access) -> Result<(), MemoryError> {
            self.0.check(a, n, k)
        }
        fn check_translation(&self, a: u64) -> Result<(), MemoryError> {
            self.0.check_translation(a)
        }
        fn fetch_u32(&self, a: u64) -> Result<u32, MemoryError> {
            self.0.fetch_u32(a)
        }
        fn instruction_identity(&self) -> Identity {
            self.0.instruction_identity()
        }
        fn instruction_page_identity(&self, a: u64) -> Result<Identity, MemoryError> {
            self.0.instruction_page_identity(a)
        }
        fn instruction_epochs(&self) -> Option<InstructionEpochs<'_>> {
            self.0.instruction_epochs()
        }
        fn atomic_update<T>(
            &mut self,
            a: u64,
            n: usize,
            f: impl FnOnce(&mut [u8]) -> (T, bool),
        ) -> Result<T, MemoryError> {
            self.0.atomic_update(a, n, f)
        }
        fn exclusive_read(&mut self, a: u64, out: &mut [u8]) -> Result<u128, MemoryError> {
            self.0.exclusive_read(a, out)
        }
        fn exclusive_write(
            &mut self,
            a: u64,
            b: &[u8],
            token: Option<u128>,
        ) -> Result<bool, MemoryError> {
            self.0.exclusive_write(a, b, token)
        }
        fn mapped_at_or_after(&self, a: u64) -> bool {
            self.0.mapped_at_or_after(a)
        }
        fn cpu_native_shared_available(&self) -> bool {
            true
        }
        unsafe fn cpu_direct_page(&mut self, a: u64, w: bool) -> Option<trames_memory::DirectPage> {
            unsafe { self.0.cpu_direct_page(a, w) }
        }
    }
    let mut m = DirectOnly(memory(&[
        0xf9400020, 0xf9400022, 0x91000400, 0xf9000020, 0xf9400023, 0xd4000001,
    ]));
    let mut cpu = crate::Cpu::new(0x1000, 0);
    cpu.set_x(1, 0x40000);
    let mut e = crate::Engine::default();
    assert!(matches!(
        cpu.run_slice(&mut e, &mut m, 64),
        trames_engine::SliceOutcome::Syscall { instructions: 6 }
    ));
    assert_eq!(cpu.x(0), 0x5a5a5a5a5a5a5a5a + 1);
    assert_eq!(cpu.x(2), 0x5a5a5a5a5a5a5a5a);
    assert_eq!(cpu.x(3), cpu.x(0));
    assert_eq!(
        u64::from_le_bytes(m.0.read_array::<8>(0x40000).unwrap()),
        cpu.x(0)
    );
    assert_eq!(
        e.memory_stats().hardware,
        2,
        "fresh read/write admissions, two later private hits"
    );
}

#[test]
fn raw_shared_semaphore_cleanup_preserves_exclusive_progress() {
    // Original musl cleanup coordinates; production cgroup context also
    // exercises providers that decline private native aliases.
    for controlled in [false, true] {
        let target = std::sync::Arc::new(trames_memory::CgroupMemoryTarget::default());
        let _scope = target.scope();
        if controlled {
            target.set(Some(trames_memory::MemoryCgroup::new(None)));
        }
        for statistics in [false, true] {
            for precise in [true, false] {
                let start = 0x700000065730;
                let address = 0x1130dac4;
                let mut root = Memory::default();
                root.map(start & !(PAGE_SIZE - 1), PAGE_SIZE, Permissions::RW)
                    .unwrap();
                for (i, word) in [
                    0x885ffc01u32,
                    0x51000421,
                    0x8802fc01,
                    0x35ffffa2,
                    0xd4000001,
                ]
                .into_iter()
                .enumerate()
                {
                    root.write_array(start + i as u64 * 4, word.to_le_bytes())
                        .unwrap();
                }
                root.protect(start & !(PAGE_SIZE - 1), PAGE_SIZE, Permissions::RX)
                    .unwrap();
                root.map(address & !(PAGE_SIZE - 1), PAGE_SIZE, Permissions::RW)
                    .unwrap();
                root.write_array(address, 1u32.to_le_bytes()).unwrap();
                let mut a = root.parallel_view(&mut Default::default()).unwrap();
                let mut b = a.clone();
                // SAFETY: this test owns the complete idle cohort and source root.
                assert!(unsafe {
                    trames_memory::parallel::View::try_shared_raw_epoch(&mut [&mut a, &mut b])
                });
                assert!(a.raw_concurrent(address));
                let mut cpu = crate::Cpu::new(start, 0);
                cpu.set_x(0, address);
                cpu.set_x(2, 1);
                let mut engine = crate::Engine::default();
                engine.set_statistics(statistics);
                let result = cpu.run_scheduled(&mut engine, &mut a, 4096, precise);
                assert!(
                    matches!(result, trames_engine::SliceOutcome::Syscall { .. }),
                    "{result:?}, precise={precise}, controlled={controlled}"
                );
                assert_eq!(cpu.x(2), 0);
                assert_eq!(b.read_array::<4>(address).unwrap(), 0u32.to_le_bytes());
            }
        }
    }
}

#[test]
fn raw_shared_scalars_use_direct_rows_and_interoperate_with_typed_atomics() {
    let mut root = memory(&[
        0xf9400020, 0x91000400, 0xf9000020, 0xf1000442, 0x54ffff81, 0xd4000001,
    ]);
    let mut a = root.parallel_view(&mut Default::default()).unwrap();
    let mut b = a.clone();
    // SAFETY: all roots and the complete idle cohort remain under this test;
    // native CPU/typed atomics create no opaque atomic byte callbacks.
    assert!(unsafe { trames_memory::parallel::View::try_shared_raw_epoch(&mut [&mut a, &mut b]) });
    assert!(a.raw_concurrent(0x40000));
    let mut cpu = crate::Cpu::new(0x1000, 0);
    cpu.set_x(1, 0x40000);
    cpu.set_x(2, 10000);
    cpu.set_execution_options(trames_engine::ExecutionOptions {
        statistics: true,
        shared_batches: false,
        index_spans: false,
        ..Default::default()
    });
    let mut engine = crate::Engine::default();
    assert!(matches!(
        cpu.run_slice(&mut engine, &mut a, 60000),
        trames_engine::SliceOutcome::Syscall {
            instructions: 50001
        }
    ));
    assert_eq!(engine.stats.fallback_instructions, 0);
    assert_eq!(
        u64::from_le_bytes(b.read_array(0x40000).unwrap()),
        0x5a5a5a5a5a5a5a5a + 10000
    );
    b.atomic_op(0x40000, 8, trames_memory::AtomicOp::Swap(73))
        .unwrap();
    assert_eq!(a.read_array::<8>(0x40000).unwrap(), 73u64.to_le_bytes());
}
