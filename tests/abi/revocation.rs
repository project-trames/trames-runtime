// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared mapping traces for software execution, native functions and
//! real vCPUs. Keep engines alive across edits and switch away before revoking.
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Barrier,
};
use trames_engine::{Cpu, CpuFault, SliceOutcome};
use trames_execution::{ExecutionArchitecture, X86_64Abi, X86_64RegisterFile};
use trames_memory::{
    Access, AccessContext, Memory, MemoryError, Permissions, TaskAccess, PAGE_SIZE,
};
use trames_memory::{CgroupMemoryTarget, MemoryCgroup, PageBacking, SharedPage};

const CODE: u64 = 0x10000;
const DATA: u64 = 0x200000;
const SIZE: u64 = 0x4000;
const WORD: u64 = DATA + PAGE_SIZE - 8;
const NEIGHBOR: u64 = DATA + 2 * PAGE_SIZE;
const STORED: u64 = 73;

fn setup(code: &[u8], value: u64) -> Memory {
    let mut m = Memory::default();
    m.map(CODE, SIZE, Permissions::RW).unwrap();
    m.write(CODE, code).unwrap();
    m.protect(CODE, SIZE, Permissions::RX).unwrap();
    m.map(DATA, SIZE, Permissions::RW).unwrap();
    m.write_array(WORD, value.to_le_bytes()).unwrap();
    m.write_array(NEIGHBOR, 55u64.to_le_bytes()).unwrap();
    m
}

fn trace(code: &[u8], mut run: impl FnMut(&mut Memory, u64, bool) -> Result<u64, MemoryError>) {
    // Drop unrelated address spaces (and large JIT arena reservations)
    // between scenarios. Keep the same CPU engine and registry throughout.
    mapping_trace(code, &mut run);
    quota_trace(code, &mut run);
    shared_trace(code, &mut run);
    retained_writer_trace(code, run);
}

fn mapping_trace(
    code: &[u8],
    mut run: impl FnMut(&mut Memory, u64, bool) -> Result<u64, MemoryError>,
) {
    let mut parent = setup(code, 11);
    let mut peer = setup(code, 22);
    let denied = |access| {
        Err(MemoryError::Permission {
            address: WORD,
            access,
        })
    };
    for _ in 0..2 {
        assert_eq!(run(&mut parent, WORD, false), Ok(11));
        assert_eq!(run(&mut parent, NEIGHBOR, false), Ok(55));
        assert_eq!(run(&mut peer, WORD, false), Ok(22));
    }
    // Revoke just one guest page even on a host with a larger granule.
    parent.protect(DATA, PAGE_SIZE, Permissions::R).unwrap();
    assert_eq!(run(&mut parent, WORD, true), denied(Access::Write));
    assert_eq!(run(&mut parent, WORD, false), Ok(11));
    assert_eq!(run(&mut peer, WORD, false), Ok(22));
    parent.protect(DATA, PAGE_SIZE, Permissions::NONE).unwrap();
    assert_eq!(run(&mut parent, WORD, false), denied(Access::Read));
    assert_eq!(run(&mut parent, NEIGHBOR, false), Ok(55));
    parent.protect(DATA, PAGE_SIZE, Permissions::RW).unwrap();
    assert_eq!(run(&mut parent, WORD, false), Ok(11));
    let mut child = parent.try_fork().unwrap();
    assert_eq!(run(&mut parent, WORD, true), Ok(STORED));
    assert_eq!(run(&mut child, WORD, false), Ok(11));
    assert_eq!(run(&mut parent, WORD, false), Ok(STORED));
    assert_eq!(run(&mut peer, WORD, false), Ok(22));

    // Keep a writable translation hot while discarding, then replace the
    // underlying page with identical permissions without an intervening run.
    parent.discard(DATA, PAGE_SIZE).unwrap();
    assert_eq!(run(&mut parent, WORD, false), Ok(0));
    assert_eq!(run(&mut parent, WORD, true), Ok(STORED));
    parent.map_fixed(DATA, PAGE_SIZE, Permissions::RW).unwrap();
    parent.write_array(WORD, 33u64.to_le_bytes()).unwrap();
    assert_eq!(run(&mut parent, WORD, false), Ok(33));
    parent.unmap(DATA, PAGE_SIZE).unwrap();
    assert_eq!(
        run(&mut parent, WORD, false),
        Err(MemoryError::Unmapped(WORD))
    );
    assert_eq!(run(&mut child, WORD, false), Ok(11));
    assert_eq!(run(&mut parent, NEIGHBOR, false), Ok(55));
    parent.map(DATA, PAGE_SIZE, Permissions::RW).unwrap();
    assert_eq!(run(&mut parent, WORD, false), Ok(0));
    assert_eq!(run(&mut peer, WORD, false), Ok(22));
}

fn quota_trace(
    code: &[u8],
    mut run: impl FnMut(&mut Memory, u64, bool) -> Result<u64, MemoryError>,
) {
    let target = Arc::new(CgroupMemoryTarget::default());
    let _scope = target.scope();
    let mut original = setup(code, 41);
    let mut copy = original.try_fork().unwrap();
    let writer = MemoryCgroup::new(None);
    writer.set_limit(0);
    target.set(Some(writer.clone()));
    assert_eq!(run(&mut copy, WORD, false), Ok(41));
    assert_eq!(run(&mut copy, WORD, true), Err(MemoryError::Limit));
    assert_eq!(writer.current(), 0);
    assert_eq!(run(&mut copy, WORD, false), Ok(41));
    writer.set_limit(PAGE_SIZE as usize);
    for _ in 0..2 {
        assert_eq!(run(&mut copy, WORD, true), Ok(STORED));
        assert_eq!(run(&mut copy, WORD, false), Ok(STORED));
        assert_eq!(writer.current(), PAGE_SIZE as usize);
        assert_eq!(run(&mut original, WORD, false), Ok(41));
    }
    target.set(None);
}

// One resident file page. Size edits occur at joined boundaries, just as
// backing metadata is refreshed before a retained engine runs again.
struct FilePage {
    key: u64,
    writer_versions: bool,
    bytes: Arc<SharedPage>,
    length: AtomicU64,
    version: AtomicU64,
    writes: AtomicU64,
}
impl FilePage {
    fn resize(&self, len: u64) {
        self.length.store(len, Ordering::Relaxed);
        self.bytes
            .with_write(len as usize, (PAGE_SIZE - len) as usize, |tail| {
                tail.fill(0)
            });
        self.version.fetch_add(1, Ordering::Relaxed);
        trames_memory::backing_changed();
    }
}
impl PageBacking for FilePage {
    // As with a resident VFS mapping, writes to canonical storage do not
    // replace a mapping. The separate truncate fixture remains unversioned.
    fn parallel_versioned(&self) -> bool {
        self.writer_versions
    }
    fn parallel_change_domain(&self) -> Option<(u64, u64)> {
        self.writer_versions.then(|| (self.key, self.version()))
    }
    fn parallel_metadata_domain(&self) -> Option<(u64, u64)> {
        self.writer_versions
            .then(|| (self.key, self.length.load(Ordering::Relaxed)))
    }
    fn parallel_metadata_changes_since(&self, old: u64) -> Option<Vec<std::ops::Range<u64>>> {
        (self.writer_versions && old == self.length.load(Ordering::Relaxed)).then(Vec::new)
    }
    fn write_tracking(&self) -> trames_memory::WriteTracking {
        if self.writer_versions {
            trames_memory::WriteTracking::File
        } else {
            trames_memory::WriteTracking::Exact
        }
    }
    fn check(&self, address: u64) -> Result<(), MemoryError> {
        if self.length.load(Ordering::Relaxed) == 0 {
            Err(MemoryError::Bus(address))
        } else {
            Ok(())
        }
    }
    fn parallel_key(&self) -> Option<(u64, u64)> {
        Some((self.key, 0))
    }
    fn shared_page(&self) -> Option<Arc<SharedPage>> {
        Some(self.bytes.clone())
    }
    fn cpu_borrow_safe(&self) -> bool {
        true
    }
    fn native_resident(&self) -> bool {
        true
    }
    fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
        self.bytes.copy_read(offset, out);
        Ok(())
    }
    fn write(&self, offset: usize, bytes: &[u8]) -> Result<(), MemoryError> {
        self.bytes.copy_write(offset, bytes);
        self.publish_write(offset, bytes.len())
    }
    fn with_read(
        &self,
        offset: usize,
        len: usize,
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, MemoryError> {
        self.bytes.with_read(offset, len, f);
        Ok(true)
    }
    fn with_write(
        &self,
        offset: usize,
        len: usize,
        f: &mut dyn FnMut(&mut [u8]),
    ) -> Result<bool, MemoryError> {
        self.bytes.with_write(offset, len, f);
        self.publish_write(offset, len)?;
        Ok(true)
    }
    fn publish_write(&self, _: usize, _: usize) -> Result<(), MemoryError> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.version.fetch_add(1, Ordering::Relaxed);
        trames_memory::backing_changed();
        Ok(())
    }
    fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }
    fn writable(&self) -> bool {
        true
    }
    fn sync(&self) -> Result<(), MemoryError> {
        Ok(())
    }
    fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
        Err(MemoryError::InvalidRange)
    }
}

// Keep the same engine and mm for successive joins. PTE tracking can
// publish just the written page. Conservative backends can publish all
// retained writers, but never a page that has lost write permission.
fn retained_writer_trace(
    code: &[u8],
    mut run: impl FnMut(&mut Memory, u64, bool) -> Result<u64, MemoryError>,
) {
    const BASE: u64 = 0x80_0000;
    let mut memory = setup(code, 11);
    let files: Vec<_> = (0..12)
        .map(|_| {
            Arc::new(FilePage {
                key: trames_memory::new_backing_identity(),
                writer_versions: true,
                bytes: Arc::new(SharedPage::new([0; PAGE_SIZE as usize])),
                length: AtomicU64::new(PAGE_SIZE),
                version: AtomicU64::new(1),
                writes: AtomicU64::new(0),
            })
        })
        .collect();
    memory
        .map_backed(
            BASE,
            files
                .iter()
                .map(|f| f.clone() as Arc<dyn PageBacking>)
                .collect(),
            true,
            Permissions::RW,
            false,
        )
        .unwrap();
    let va = |i: usize| BASE + PAGE_SIZE * i as u64;
    for (i, file) in files.iter().enumerate() {
        assert_eq!(run(&mut memory, va(i), true), Ok(STORED));
        assert!(file.writes.load(Ordering::Relaxed) > 0);
    }
    for protected in [false, true, false] {
        let permissions = if protected {
            Permissions::R
        } else {
            Permissions::RW
        };
        memory.protect(BASE, PAGE_SIZE, permissions).unwrap();
        let first = usize::from(protected);
        for (i, file) in files.iter().enumerate().skip(first) {
            file.write(0, &0u64.to_le_bytes()).unwrap();
            file.writes.store(0, Ordering::Relaxed);
            files[0].writes.store(0, Ordering::Relaxed);
            assert_eq!(run(&mut memory, va(i), true), Ok(STORED));
            assert!(file.writes.load(Ordering::Relaxed) > 0);
            assert_eq!(run(&mut memory, va(i), false), Ok(STORED));
            if protected {
                assert_eq!(files[0].writes.load(Ordering::Relaxed), 0);
            }
        }
    }
}

fn shared_trace(
    code: &[u8],
    mut run: impl FnMut(&mut Memory, u64, bool) -> Result<u64, MemoryError>,
) {
    const ALIAS: u64 = WORD + DATA;
    let mut a = setup(code, 1);
    let mut b = setup(code, 2);
    let file = Arc::new(FilePage {
        key: trames_memory::new_backing_identity(),
        writer_versions: false,
        bytes: Arc::new(SharedPage::new([0; PAGE_SIZE as usize])),
        length: AtomicU64::new(PAGE_SIZE),
        version: AtomicU64::new(1),
        writes: AtomicU64::new(0),
    });
    a.map_backed(DATA, vec![file.clone()], true, Permissions::RW, true)
        .unwrap();
    b.map_backed(DATA * 2, vec![file.clone()], true, Permissions::R, false)
        .unwrap();
    for n in 1u64..=3 {
        if n > 1 {
            // End the previous write grant before observing clean reads.
            a.protect(DATA, PAGE_SIZE, Permissions::R).unwrap();
            assert_eq!(run(&mut a, WORD, false), Ok(STORED));
            a.protect(DATA, PAGE_SIZE, Permissions::RW).unwrap();
        }
        file.write(PAGE_SIZE as usize - 8, &n.to_le_bytes())
            .unwrap();
        file.writes.store(0, Ordering::Relaxed);
        assert_eq!(run(&mut a, WORD, false), Ok(n));
        assert_eq!(run(&mut b, ALIAS, false), Ok(n));
        assert_eq!(run(&mut a, WORD, false), Ok(n));
        assert_eq!(file.writes.load(Ordering::Relaxed), 0);
        assert_eq!(run(&mut a, WORD, true), Ok(STORED));
        assert!(file.writes.swap(0, Ordering::Relaxed) > 0);
        assert_eq!(run(&mut b, ALIAS, false), Ok(STORED));
    }
    file.resize(PAGE_SIZE - 16);
    assert_eq!(run(&mut a, WORD, false), Ok(0));
    file.resize(0);
    assert_eq!(run(&mut a, WORD, true), Err(MemoryError::Bus(WORD)));
    assert_eq!(run(&mut b, ALIAS, false), Err(MemoryError::Bus(ALIAS)));
    assert_eq!(
        run(&mut b, ALIAS, true),
        Err(MemoryError::Permission {
            address: ALIAS,
            access: Access::Write
        })
    );
    file.resize(PAGE_SIZE);
    assert_eq!(run(&mut b, ALIAS, false), Ok(0));
    assert_eq!(run(&mut a, WORD, true), Ok(STORED));
    assert_eq!(run(&mut b, ALIAS, false), Ok(STORED));
}

// All workers fault on the same child page. Use disjoint words so no
// particular ordering of real guest stores is required. Only the page lease
// is shared: one quota slot must suffice even when all four arrive together.
fn concurrent_cow<E: Default, M: TaskAccess>(
    mut registry: M::Context,
    code: &[u8],
    prepare: impl FnOnce(&mut Memory, &mut M::Context) -> M,
    store: impl Fn(&mut E, &mut M, u64) -> Result<u64, MemoryError> + Sync,
) {
    const WORKERS: usize = 4;
    let parent = setup(code, 41);
    let mut child = parent.try_fork().unwrap();
    let group = MemoryCgroup::new(None);
    group.set_limit(PAGE_SIZE as usize);
    let target = Arc::new(CgroupMemoryTarget::default());
    target.set(Some(group.clone()));
    let view = prepare(&mut child, &mut registry);
    let start = Barrier::new(WORKERS);
    let words = std::array::from_fn::<_, WORKERS, _>(|i| WORD - 8 * i as u64);
    std::thread::scope(|scope| {
        for address in words {
            let mut worker = view.clone();
            let (target, start, store) = (&target, &start, &store);
            scope.spawn(move || {
                let _scope = target.scope();
                let mut engine = E::default();
                start.wait();
                assert_eq!(store(&mut engine, &mut worker, address), Ok(STORED));
            });
        }
    });
    drop(view);
    child.publish_joined().unwrap();
    assert_eq!(group.current(), PAGE_SIZE as usize);
    for address in words {
        assert_eq!(child.read_u64(address), Ok(STORED));
        assert_eq!(
            parent.read_u64(address),
            Ok(if address == WORD { 41 } else { 0 })
        );
    }
}

// Keep each CPU on its original thread across all mapping changes. Send its
// View back only after parking the software scope. The barrier starts the
// controller and admitted accessors together, never imposing a race winner.
enum Custody<E> {
    Live,
    Joined {
        init: fn(&mut E),
        verify: fn(&E),
        verify_high: fn(&E),
    },
}

fn concurrent_revocation<E: Default, M: TaskAccess>(
    mut registry: M::Context,
    code: &[u8],
    custody: Custody<E>,
    prepare: impl Fn(&mut Memory, &mut M::Context) -> M,
    run: impl Fn(&mut E, &mut M, u64, bool) -> Result<u64, MemoryError> + Sync,
) {
    use std::{sync::mpsc, time::Duration};
    use trames_memory::AnonymousEdit::{self, Discard, Protect, Unmap};
    const WORKERS: usize = 4;
    const BASE: u64 = 0x1000_0000;
    const LEN: u64 = 2 * 1024 * 1024;
    let mut memory = setup(code, 11);
    memory.map(BASE, LEN, Permissions::RW).unwrap();
    let live = matches!(custody, Custody::Live);
    let custody = &custody;
    let issuer = prepare(&mut memory, &mut registry);
    let mut views: Vec<_> = (0..WORKERS).map(|_| Box::new(issuer.clone())).collect();
    let mut issuer = Some(issuer);
    let start = Barrier::new(WORKERS + 1);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..WORKERS)
            .map(|_| {
                let (send, commands) = mpsc::channel::<(Box<M>, u64, bool)>();
                let (reply, receive) = mpsc::channel();
                let (run, start) = (&run, &start);
                scope.spawn(move || {
                    let mut engine = E::default();
                    if let Custody::Joined { init, .. } = custody {
                        init(&mut engine);
                    }
                    while let Ok((mut view, address, store)) = commands.recv() {
                        view.refresh_mappings();
                        start.wait();
                        let result = run(&mut engine, &mut view, address, store);
                        view.park_mappings();
                        reply.send((view, result)).unwrap();
                    }
                    if let Custody::Joined { verify, .. } = custody {
                        verify(&engine);
                    }
                });
                (send, receive)
            })
            .collect();
        // Each worker touches a separate word in the same leaf. The product
        // JIT currently edits at a full join. Require its live attempt to
        // decline before effects; every other executor must accept it.
        use Access::{Read, Write};
        use Expected::*;
        use Transition::*;
        #[derive(Clone, Copy, Debug)]
        enum Expected {
            Value(u64),
            Denied,
            Missing,
        }
        impl Expected {
            fn at(self, address: u64) -> Result<u64, MemoryError> {
                match self {
                    Value(value) => Ok(value),
                    Denied => Err(MemoryError::Permission {
                        address,
                        access: Write,
                    }),
                    Missing => Err(MemoryError::Unmapped(address)),
                }
            }
        }
        #[derive(Clone, Copy, Debug)]
        enum Transition {
            Check,
            Race(AnonymousEdit, Expected),
            Remap,
        }
        let steps = [
            (Read, Value(0), Check),
            (Write, Value(STORED), Check),
            (Write, Value(STORED), Race(Protect(Permissions::R), Denied)),
            (Write, Denied, Check),
            (Read, Value(STORED), Race(Discard, Value(0))),
            (Read, Value(0), Check),
            (Write, Denied, Check),
            (Write, Denied, Race(Protect(Permissions::RW), Value(STORED))),
            (Write, Value(STORED), Check),
            (Read, Value(STORED), Race(Unmap, Missing)),
            (Read, Missing, Check),
            (Write, Missing, Check),
            // An unaffected page must stay reachable while BASE is absent.
            (Read, Value(0), Remap),
        ];
        for round in 0..4 {
            for (access, before, transition) in steps {
                let base = if matches!(transition, Remap) {
                    NEIGHBOR + PAGE_SIZE
                } else {
                    BASE
                };
                let address = |i: usize| base + 8 * i as u64;
                for (i, ((send, _), view)) in workers.iter().zip(views.drain(..)).enumerate() {
                    send.send((view, address(i), access == Write)).unwrap();
                }
                start.wait();
                if let Race(change, _) = transition {
                    let result = memory.edit_anonymous_live(BASE, LEN, change);
                    if live {
                        result
                            .unwrap_or_else(|| panic!("live mapping required {change:?}"))
                            .unwrap();
                        issuer.as_mut().unwrap().finish_mapping_edit();
                    } else {
                        assert!(result.is_none());
                    }
                }
                for (i, (_, receive)) in workers.iter().enumerate() {
                    let (view, observed) = receive.recv_timeout(Duration::from_secs(15)).unwrap();
                    views.push(view);
                    let expected = match transition {
                        Race(_, after) if live && observed != before.at(address(i)) => after,
                        _ => before,
                    };
                    assert_eq!(
                        observed,
                        expected.at(address(i)),
                        "live={live} round {round} worker {i}, {access:?} {transition:?}"
                    );
                }
                if matches!(transition, Check) {
                    continue;
                }
                if live {
                    if matches!(transition, Remap) {
                        memory.map_anonymous_live(BASE, LEN).unwrap();
                    }
                } else {
                    views.clear();
                    drop(issuer.take());
                    memory.publish_joined().unwrap();
                    match transition {
                        Race(change, _) => memory.apply_anonymous_edit(BASE, LEN, change),
                        Remap => memory.map(BASE, LEN, Permissions::RW),
                        Check => unreachable!(),
                    }
                    .unwrap();
                    let next = prepare(&mut memory, &mut registry);
                    views.extend((0..WORKERS).map(|_| Box::new(next.clone())));
                    issuer = Some(next);
                }
            }
        }
    });
    drop(views);
    drop(issuer);
    memory.publish_joined().unwrap();
    assert_eq!(memory.read_u64(BASE), Ok(0));
    assert_eq!(memory.read_u64(NEIGHBOR), Ok(55));
    if live {
        assert_eq!(registry.statistics().full_rebuilds, u64::from(M::SOFTWARE));
        assert_eq!(memory.has_software_translations(), M::SOFTWARE);
    }
}

fn scheduled<A: ExecutionArchitecture, C: Cpu<A>>(
    engine: &mut C::Engine,
    custody: Custody<C::Engine>,
    code: &[u8],
    configure: impl Fn(&mut C, u64) + Sync,
    value: impl Fn(&C) -> u64 + Sync,
) {
    let prepare = |memory: &mut Memory, registry: &mut <C::Access as TaskAccess>::Context| {
        C::initialize_mm(memory).unwrap();
        let mut access = C::Access::attach_prepared(memory, registry).unwrap();
        C::bind_access(&mut access);
        access
    };
    let mut registry = C::memory_context();
    let run = |engine: &mut C::Engine, view: &mut C::Access, address, store| {
        let pc = CODE + if store { 8 } else { 0 };
        let mut cpu = C::new(pc, 0x80000);
        configure(&mut cpu, address);
        let mut yields = 0;
        loop {
            match cpu.run_scheduled(engine, view, None, false) {
                SliceOutcome::Yield { .. } if yields < 64 => yields += 1,
                SliceOutcome::Syscall { .. } => break Ok(value(&cpu)),
                SliceOutcome::Fault(CpuFault::Memory {
                    pc: fault_pc,
                    error,
                }) => {
                    assert_eq!(fault_pc, pc);
                    break Err(error);
                }
                other => panic!("unexpected execution result {other:?}"),
            }
        }
    };
    trace(code, |memory, address, store| {
        let mut view = prepare(memory, &mut registry);
        let result = run(engine, &mut view, address, store);
        drop(view);
        memory.publish_joined().unwrap();
        result
    });
    // Both engines must resolve the same original shared page. A hardware
    // fault installs it directly. Only the software operand table demands
    // a provider slot from the original mm before it can retry.
    let len = 32_u64 << 30;
    let mut sparse_trace = |engine: &mut C::Engine, at: u64| {
        let mut sparse = setup(code, 0);

        sparse
            .map_shared_anonymous(DATA, len, Permissions::RW, true)
            .unwrap();
        let mut peer = sparse.try_fork().unwrap();
        for (mm, write) in [(&mut sparse, true), (&mut peer, false)] {
            let mut view = prepare(mm, &mut registry);
            let result = run(engine, &mut view, at, write);
            drop(view);
            mm.publish_joined().unwrap();
            if C::Access::SOFTWARE {
                let Err(MemoryError::Pending(fault)) = result else {
                    panic!("expected a software mapping demand, got {result:?}")
                };
                assert!(mm.activate_proc_reads());
                assert!(fault.wait.ready());
            } else {
                assert_eq!(
                    result,
                    Ok(STORED),
                    "a hardware fault must resolve in this mm"
                );
                assert!(!mm.has_software_translations());
            }
            let mut view = prepare(mm, &mut registry);
            assert_eq!(run(engine, &mut view, at, write), Ok(STORED));
            drop(view);
            mm.publish_joined().unwrap();
        }
        sparse
            .protect(at - (PAGE_SIZE - 8), PAGE_SIZE, Permissions::NONE)
            .unwrap();
        let mut view = prepare(&mut sparse, &mut registry);
        assert_eq!(
            run(engine, &mut view, at, false),
            Err(MemoryError::Permission {
                address: at,
                access: Access::Read
            })
        );
        drop(view);
        sparse.publish_joined().unwrap();
        drop((sparse, peer));
    };
    // Keep the original no-fallback contract inside the fastmem aperture.
    // The same mapping's last word must work even outside that aperture.
    sparse_trace(engine, DATA + (1_u64 << 30) - 8);
    if let Custody::Joined {
        init, verify_high, ..
    } = custody
    {
        let mut high = C::Engine::default();
        init(&mut high);
        sparse_trace(&mut high, DATA + len - 8);
        verify_high(&high);
    } else {
        sparse_trace(engine, DATA + len - 8);
    }
    concurrent_revocation(C::memory_context(), code, custody, prepare, run);
    concurrent_cow(
        C::memory_context(),
        code,
        prepare,
        |engine, view, address| run(engine, view, address, true),
    );
}

#[allow(dead_code)]
pub fn arm<C: trames_engine::Aarch64Cpu>(engine: &mut C::Engine) {
    arm_with_custody::<C>(engine, Custody::Live);
}
#[allow(dead_code)]
pub fn arm_joined<C: trames_engine::Aarch64Cpu>(
    engine: &mut C::Engine,
    init: fn(&mut C::Engine),
    verify: fn(&C::Engine),
    verify_high: fn(&C::Engine),
) {
    arm_with_custody::<C>(
        engine,
        Custody::Joined {
            init,
            verify,
            verify_high,
        },
    );
}
fn arm_with_custody<C: trames_engine::Aarch64Cpu>(
    engine: &mut C::Engine,
    custody: Custody<C::Engine>,
) {
    // ldr x1, [x0]; svc #0; str x1, [x0]; svc #0
    let words: [u32; 4] = [0xf9400001, 0xd4000001, 0xf9000001, 0xd4000001];
    let code = words
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>();
    scheduled::<_, C>(
        engine,
        custody,
        &code,
        |cpu, address| {
            cpu.set_x(0, address);
            cpu.set_x(1, STORED);
            cpu.set_x(8, 172);
        },
        |cpu| cpu.x(1),
    );
}

#[allow(dead_code)]
pub fn amd64<C: Cpu<X86_64Abi> + X86_64RegisterFile>(engine: &mut C::Engine) {
    // mov rbx,[rdi]; syscall; (padding); mov [rdi],rbx; syscall
    let code = [
        0x48, 0x8b, 0x1f, 0x0f, 0x05, 0x90, 0x90, 0x90, 0x48, 0x89, 0x1f, 0x0f, 0x05,
    ];
    scheduled::<_, C>(
        engine,
        Custody::Live,
        &code,
        |cpu, address| {
            let regs = cpu.general_registers_mut();
            regs.rdi = address;
            regs.rbx = STORED;
            regs.rax = 39;
        },
        |cpu| cpu.general_registers().rbx,
    );
}

#[allow(dead_code)]
pub fn native<C: trames_engine::Aarch64Cpu>() {
    use trames_memory::{NativeAccessError, NativeMemory};
    fn run(memory: &mut impl NativeMemory, address: u64, store: bool) -> Result<u64, MemoryError> {
        let result = if store {
            NativeMemory::fill_with(memory, address, 8, |buf| {
                buf.copy_from_slice(&STORED.to_le_bytes())
            })
            .map(|_| STORED)
        } else {
            memory.native_read_array(address).map(u64::from_le_bytes)
        };
        result.map_err(|e| match e {
            NativeAccessError::Memory(error) => error,
            other => panic!("unexpected native result {other:?}"),
        })
    }
    trace(&[0], run);
    let prepare = |m: &mut Memory, context: &mut <C::Access as TaskAccess>::Context| {
        C::initialize_mm(m).unwrap();
        let mut access = C::Access::attach_prepared(m, context).unwrap();
        C::bind_access(&mut access);
        access
    };
    concurrent_revocation::<(), C::Access>(
        C::memory_context(),
        &[0],
        Custody::Live,
        prepare,
        |_, view, address, store| run(view, address, store),
    );
    concurrent_cow::<(), C::Access>(C::memory_context(), &[0], prepare, |_, view, address| {
        run(view, address, true)
    });
}
