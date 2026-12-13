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
    parallel::{Registry, View},
    Access, Memory, MemoryError, Permissions, PAGE_SIZE,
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
    shared_trace(code, run);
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

fn shared_trace(
    code: &[u8],
    mut run: impl FnMut(&mut Memory, u64, bool) -> Result<u64, MemoryError>,
) {
    const ALIAS: u64 = WORD + DATA;
    let mut a = setup(code, 1);
    let mut b = setup(code, 2);
    let file = Arc::new(FilePage {
        key: trames_memory::new_backing_identity(),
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
fn concurrent_cow<E: Default>(
    code: &[u8],
    prepare: impl FnOnce(&mut Memory, &mut Registry) -> View,
    store: impl Fn(&mut E, &mut View, u64) -> Result<u64, MemoryError> + Sync,
) {
    const WORKERS: usize = 4;
    let parent = setup(code, 41);
    let mut child = parent.try_fork().unwrap();
    let group = MemoryCgroup::new(None);
    group.set_limit(PAGE_SIZE as usize);
    let target = Arc::new(CgroupMemoryTarget::default());
    target.set(Some(group.clone()));
    let mut registry = Registry::default();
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
    child.commit_parallel().unwrap();
    assert_eq!(group.current(), PAGE_SIZE as usize);
    for address in words {
        assert_eq!(child.read_u64(address), Ok(STORED));
        assert_eq!(
            parent.read_u64(address),
            Ok(if address == WORD { 41 } else { 0 })
        );
    }
}

fn scheduled<A: ExecutionArchitecture, C: Cpu<A>>(
    engine: &mut C::Engine,
    code: &[u8],
    configure: impl Fn(&mut C, u64) + Sync,
    value: impl Fn(&C) -> u64 + Sync,
) {
    let prepare = |memory: &mut Memory, registry: &mut Registry| {
        C::prepare_hardware_memory(memory, registry).unwrap();
        let mut view = memory.parallel_view(registry).unwrap();
        C::prepare_hardware_view(&mut view);
        view
    };
    let run = |engine: &mut C::Engine, view: &mut View, address, store| {
        let pc = CODE + if store { 8 } else { 0 };
        let mut cpu = C::new(pc, 0x80000);
        configure(&mut cpu, address);
        let mut yields = 0;
        loop {
            match cpu.run_scheduled(engine, view, u64::MAX, false) {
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
    let mut registry = Registry::default();
    trace(code, |memory, address, store| {
        let mut view = prepare(memory, &mut registry);
        let result = run(engine, &mut view, address, store);
        drop(view);
        memory.commit_parallel().unwrap();
        result
    });
    concurrent_cow(code, prepare, |engine, view, address| {
        run(engine, view, address, true)
    });
}

#[allow(dead_code)]
pub fn arm<C: trames_engine::Aarch64Cpu>(engine: &mut C::Engine) {
    // ldr x1, [x0]; svc #0; str x1, [x0]; svc #0
    let words: [u32; 4] = [0xf9400001, 0xd4000001, 0xf9000001, 0xd4000001];
    let code = words
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>();
    scheduled::<_, C>(
        engine,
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
pub fn native() {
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
    concurrent_cow::<()>(
        &[0],
        |m, r| m.parallel_view(r).unwrap(),
        |_, view, address| run(view, address, true),
    );
}
