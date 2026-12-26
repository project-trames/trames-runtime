// SPDX-License-Identifier: GPL-3.0-or-later
//! Link and execute a bounded kernel transaction with no libc, host runtime,
//! event driver or external allocator. The test launcher supplies the stack.
//! Only the final test verdict goes through the Linux process exit ABI.
#![recursion_limit = "1024"]
#![no_std]
#![no_main]

extern crate alloc;

mod accel;
mod arena;
mod cache;
use cache::mapped;
// This probe has no VMA advice. Region replacement still removes the
// affected interval, using the same range implementation as the mm.
mod vma_policy {
    pub type Policy = trames_shared::intervals::Ranges;
}
use epoll::operation;
use trames_kernel::files::Errno;
use trames_memory::{Access, ImageRanges, MemoryError, PAGE_SIZE};
use trames_vfs::probe_page as file_cache;
type Result<T, E = Errno> = core::result::Result<T, E>;
mod bytes;
#[path = "../../../../crates/trames-memory/src/parallel/mapping/domain.rs"]
mod domain;
mod epoll;
#[path = "../../../../crates/trames-vfs/src/fs_context/registry.rs"]
mod fs_registry;
#[path = "../../../../crates/trames-vfs/src/sysv_ipc/directory.rs"]
mod ipc_directory;
#[path = "../../../../crates/trames-vfs/src/posix_mq/messages.rs"]
mod mq_messages;
#[path = "../../../../crates/trames-vfs/src/overlay/copies.rs"]
mod overlay_copies;
use trames_kernel::files::terminal::devpts;
mod cgroup;
#[path = "../../../../crates/trames-vfs/src/cgroup/io.rs"]
mod cgroup_io;
#[path = "../../../../crates/trames-session/src/devices.rs"]
mod devices;
mod executor;
mod fuse_inode;
mod gpu;
mod identity;
mod inotify;
mod linux;
mod locals;
mod media;
mod memory;
#[path = "../../../../crates/trames-vfs/src/mounts/groups.rs"]
mod mount_groups;
#[path = "../../../../crates/trames-vfs/src/mounts/publication.rs"]
mod mount_publication;
mod network;
#[path = "../../../../crates/trames-vfs/src/storage/objects.rs"]
mod objects;
mod packet;
#[path = "../../../../crates/trames-memory/src/userfault/pending.rs"]
mod pending;
mod perf;
#[path = "../../../../crates/trames-vfs/src/file_data/position.rs"]
mod position;
#[path = "../../../../crates/trames-vfs/src/pty/registry.rs"]
mod pty_registry;
#[path = "../../../../crates/trames-memory/src/region_layout.rs"]
mod region_layout;
#[path = "../../../../crates/trames-vfs/src/resource_io.rs"]
#[expect(
    dead_code,
    reason = "only the operations in this probe use the path module"
)]
mod resource_io;
mod session;
#[path = "../../../../crates/trames-vfs/src/shared_account.rs"]
#[expect(
    dead_code,
    reason = "only the operations in this probe use the path module"
)]
mod shared_account;
mod status;
mod stream;
mod task_stack;
#[path = "../../../../crates/trames-session/src/video.rs"]
mod video;
#[path = "../../../../crates/trames-memory/src/hardware_writes/writers.rs"]
#[expect(
    dead_code,
    reason = "only the operations in this probe use the path module"
)]
mod writers;
use alloc::{sync::Arc, vec::Vec};
use core::{
    cell::RefCell,
    hint::black_box,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};
use trames_kernel::{
    files::{pipe::PipeData, terminal::Terminal, Table},
    identity::Ids,
    net::channel::Channel,
    sync::{
        guest::{Local as GuestLocks, Preemption, SingleCpu, SpinLock},
        mutex::{Mutex, Park, Wake},
        Lock,
    },
};

// Linux enters both architectures with a 16-byte aligned stack. Do not
// return to an undefined link register or assume an ordinary x86 call frame.
#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(
    ".global _start",
    "_start:",
    "bl kernel_probe",
    "mov x8, #93",
    "svc #0",
    "brk #0"
);
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".global _start",
    "_start:",
    "call kernel_probe",
    "mov edi, eax",
    "mov eax, 60",
    "syscall",
    "ud2"
);

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    // Preserve a source location for a debugger without requiring any I/O.
    let (file, line) = info.location().map_or(("", 0), |l| (l.file(), l.line()));
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!("brk #0", in("x0") file.as_ptr(), in("x1") file.len(), in("x2") line, options(noreturn, nostack))
    }
    #[cfg(target_arch = "x86_64")]
    unsafe {
        core::arch::asm!("ud2", in("rdi") file.as_ptr(), in("rsi") file.len(), in("edx") line, options(noreturn, nostack))
    }
}

// Single-threaded harness only. A conflicting borrow is a test failure.
// Never use this gate as a preemption or inter-vCPU primitive.
type Local = GuestLocks<BootCpu>;
type Gate<T> = RefCell<T>;
// This probe has one execution slot and no asynchronous interrupt handler.
struct BootCpu;
static PREEMPT: Preemption = Preemption::new();
#[unsafe(no_mangle)]
pub fn trames_guest_preemption() -> &'static Preemption {
    &PREEMPT
}
impl SingleCpu for BootCpu {
    fn preemption() -> &'static Preemption {
        &PREEMPT
    }
}
#[derive(Clone)]
struct WakeCount(Arc<AtomicUsize>);
impl Wake for WakeCount {
    fn wake(&self) {
        assert!(!PREEMPT.disabled());
        self.0.fetch_add(1, Relaxed);
    }
}
#[no_mangle]
pub extern "C" fn kernel_probe() -> u32 {
    if !trames_kernel::hash::initialize(black_box([67; 16])) {
        return 246;
    }
    task_stack::probe();
    arena::isolated(memory::regions);
    arena::isolated(memory::load);
    arena::isolated(memory::fork);
    arena::isolated(memory::alias);
    arena::isolated(memory::shared_file);
    arena::isolated(status::probe);
    arena::isolated(inotify::probe);
    arena::isolated(perf::probe);
    arena::isolated(fuse_inode::probe);
    arena::isolated(file_position);
    arena::isolated(file_bytes);
    arena::isolated(store_transactions);
    arena::isolated(mount_publication);
    arena::isolated(fs_registry);
    arena::isolated(overlay_copies);
    arena::isolated(pty_registry);
    arena::isolated(trames_vfs::check_file_cache);
    arena::isolated(cache::shmem);
    arena::isolated(epoll::admission);
    arena::isolated(identity::publication);
    arena::isolated(memory::task_copies);
    arena::isolated(memory::query_resume);
    arena::isolated(unix_registry);
    arena::isolated(listen_queue);
    arena::isolated(advisory_locks);
    arena::isolated(ipc_queues);
    arena::isolated(packet::dns);
    arena::isolated(packet::udp);
    arena::isolated(packet::tcp);
    arena::isolated(mapping_completion);
    arena::isolated(pending_faults);
    arena::isolated(page_publication);
    arena::isolated(retained_layout);
    arena::isolated(trames_vfs::check_private_store);
    arena::isolated(cgroup::check);
    arena::isolated(retry_handover);
    arena::isolated(driver_handover);
    arena::isolated(page_index);
    arena::isolated(checkpoint_requests);
    arena::isolated(structural_admission);
    arena::isolated(hardware_tlb);
    arena::isolated(bytes::probe);
    match transaction().and_then(|()| stream::probe()) {
        Ok(()) if arena::UNDER_GATE.load(Relaxed) => 181,
        Ok(()) => {
            arena::begin_network();
            network::probe();
            linux::probe();
            accel::probe();
            executor::probe();
            gpu::probe();
            media::probe();
            executor::session(&memory::executable());
            locals::probe();
            if arena::UNDER_GATE.load(Relaxed) {
                182
            } else {
                0
            }
        }
        Err(errno) => errno,
    }
}

fn hardware_tlb() {
    use trames_execution::{
        memory::tlb::{Registry, TlbInterrupt},
        run_request::Requests,
    };
    struct Cpu(Requests);
    impl TlbInterrupt for Cpu {
        type Error = core::convert::Infallible;
        fn request_tlb(&self) -> Result<bool, Self::Error> {
            Ok(self.0.request_tlb())
        }
        fn running(&self) -> bool {
            self.0.running()
        }
    }
    let mut walkers = Registry::default();
    let active = Arc::new(Cpu(Requests::default()));
    let idle = Arc::new(Cpu(Requests::default()));
    let _run = active.0.enter().unwrap();
    let (old, _) = walkers.register(usize::MAX, &active);
    let (sleeping, _) = walkers.register(4096, &idle);
    let first = walkers.snapshot(None, 1).issue().unwrap();
    assert!(!first.complete() && idle.0.enter().is_none());
    assert!(idle.0.take_tlb() && idle.0.enter().is_some());
    let (new, replaced) = walkers.register(usize::MAX, &active);
    assert!(replaced && first.complete());
    old.acknowledge(10);
    assert!(!walkers.unregister(&old));
    let second = walkers.snapshot(Some(4096), 2).issue().unwrap();
    assert!(!second.complete());
    new.acknowledge(2);
    assert!(second.complete());
    assert!(walkers.unregister(&sleeping) && walkers.unregister(&new));
}

fn structural_admission() {
    use trames_kernel::sync::Custody;

    let root = Custody::new(41_u64);
    let permit = root.try_admit().unwrap();
    let reader = root.read_owned();
    assert!(!root.available() && root.try_admit().is_none());
    assert_eq!(*reader, 41);
    drop(reader);
    let mut writer = permit.write();
    *writer += 1;
    let permit = writer.into_admission();
    assert_eq!(*root.borrow(), 42);
    let original = permit.write().into_custody();
    assert!(original.same(&root) && original.available());
}

fn page_index() {
    use trames_shared::{memory::WeakIndex, state::Slot};
    let index = WeakIndex::default();
    let values = [0, 1, 2, 3].map(Arc::new);
    for (k, value) in [0, 1, 1 << 127, u128::MAX].into_iter().zip(&values) {
        let (page, created) = index.intern(
            k,
            |_| true,
            || {
                assert!(!PREEMPT.disabled());
                value.clone()
            },
        );
        assert!(created && Arc::ptr_eq(&page, value));
    }
    assert_eq!(index.range(1..u128::MAX), values[1..3]);
    let fragments = trames_shared::memory::RetainedIndex::default();
    for (i, value) in values.iter().enumerate() {
        fragments.insert(i as u128, value.clone());
    }
    assert!(Arc::ptr_eq(&fragments.get(3).unwrap(), &values[3]));
    fragments.clear();
    let batch = index.drain();
    assert_eq!(index.slots(), 0);
    assert_eq!(batch.count(), 4);
    let slot = Slot::new(Some(values[0].clone()));
    slot.with(|_| assert!(PREEMPT.disabled()));
    assert!(Arc::ptr_eq(&slot.load().unwrap(), &values[0]));
    index.replace(0, &values[2]);
    drop(values);
    index.prune();
    assert_eq!(index.slots(), 0);
    drop(slot.replace(None));
    assert!(!PREEMPT.disabled());
}

fn checkpoint_requests() {
    use trames_shared::queue::{Prepared, Requests};
    let queue = Requests::default();
    let values = [0, 1, 2].map(Arc::new);
    let add = |i: usize| {
        queue
            .submit_if(&mut Prepared::new(&values[i]), || {
                assert!(PREEMPT.disabled());
                true
            })
            .unwrap()
    };
    let first = add(0);
    let second = add(1);
    let last = add(2);
    drop(second);
    let mut old = queue.drain();
    let next = add(1);
    drop((first, last));
    assert_eq!(*old.next().unwrap(), 0);
    assert_eq!(*old.next().unwrap(), 2);
    assert!(old.next().is_none());
    drop(next);
    assert!(queue.is_empty() && !PREEMPT.disabled());
}

fn retry_handover() {
    use trames_shared::state::{RetrySlot, Slot};
    let retry = RetrySlot::default();
    assert_eq!(retry.replace(1u64), None);
    assert_eq!(
        retry.take_ready(
            |n| *n,
            |old| {
                assert!(!PREEMPT.disabled());
                assert_eq!(retry.replace(2), Some(old));
                true
            }
        ),
        None
    );
    assert_eq!(retry.snapshot(|n| *n), Some(2));
    assert_eq!(retry.take_ready(|n| *n, |_| false), None);
    let reply = Slot::new(retry.take_ready(|n| *n, |_| !PREEMPT.disabled()));
    assert_eq!(reply.take(), Some(2));
    assert_eq!(reply.take(), None);
    assert_eq!(retry.snapshot(|n| *n), None);
}
fn driver_handover() {
    use trames_memory::{pressure::MonitorSlot, MemoryPressure};
    use trames_shared::{state::WeakTarget, DriverSlot, IoSignal, IoWake};
    struct Target;
    impl IoWake for Target {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            assert!(!PREEMPT.disabled());
        }
    }
    let first: Arc<dyn IoWake> = Arc::new(Target);
    let next: Arc<dyn IoWake> = Arc::new(Target);
    let weak = WeakTarget::default();
    assert!(weak.bind(&first));
    assert!(!weak.bind_if_expired(&next));
    assert!(Arc::ptr_eq(&weak.try_upgrade().unwrap(), &first));
    drop(first);
    assert!(weak.upgrade().is_none() && weak.bind_if_expired(&next));

    let driver = DriverSlot::default();
    let signal = IoSignal::new(1, Arc::downgrade(&next));
    let old = driver.bind(&signal);
    let current = driver.bind(&signal);
    driver.target().unwrap().notify();
    assert!(!driver.select(Some((&old, &signal)), None));
    assert!(!driver.current(&old, &signal));
    assert!(driver.current(&current, &signal));
    assert!(!driver.release(&old));
    assert!(!driver.select(None, Some(&signal)));
    assert!(signal.ready());
    assert!(driver.select(Some((&current, &signal)), None));
    assert!(!signal.ready() && driver.release(&current));
    assert!(driver.target().is_none());
    let domain = MemoryPressure::new(Arc::new(Default::default));
    let trigger = MonitorSlot::default();
    let sub = domain.subscribe(&signal);
    assert_eq!(trigger.install(&domain, b"some 0 1000000", true), Err(22));
    assert!(!domain.monitored() && trigger.get().is_none());
    trigger.install(&domain, b"some 1 2000000", false).unwrap();
    assert!(domain.monitored() && signal.ready());
    assert_eq!(trigger.install(&domain, b"full 1 2000000", false), Err(16));
    assert_eq!(trigger.get().unwrap().epoch(), [0; 2]);
    assert!(driver.select(None, Some(&signal)));
    assert!(!signal.ready());
    drop(sub);
    drop(trigger);
    assert!(!domain.monitored() && !PREEMPT.disabled());
}

fn advisory_locks() {
    use trames_kernel::files::locks::{
        Error, Flock, Ranges, RecordLock, Wait, WaitGraph, WholeFile,
    };
    use trames_shared::state::Catalog;
    let table = Catalog::<Ranges>::default();
    let request = RecordLock::normalize(1, 0, 1, 0, 7).unwrap();
    let held = RecordLock {
        owner: 5,
        ..request
    };
    assert_eq!(table.edit(|r| r.set(held)), Ok(false));
    let edge = Arc::new(Wait::new((), request));
    let graph = Catalog::<WaitGraph<()>>::default();
    graph
        .edit(|g| g.register(&edge, |w, out| table.with_snapshot(|r| w.holders(r, out))))
        .unwrap();
    let grant = || table.edit_with_commit(|r| edge.prepare(r, || true), |_, out| edge.commit(*out));
    assert_eq!(grant(), Err(Error::Conflict));
    let mut stale = true;
    let first = core::cell::Cell::new(true);
    assert!(table.edit(|r| r.release(5)));
    // Lose one speculative grant. The retry must still see the blocker.
    let outcome = table.edit_with_commit(
        |r| {
            assert!(!PREEMPT.disabled());
            let staged = edge.prepare(r, || true);
            if first.replace(false) {
                assert!(staged.is_ok());
                table.edit(|next| next.set(held)).unwrap();
            }
            staged
        },
        |_, out| {
            stale = false;
            edge.commit(*out)
        },
    );
    assert!(!stale && edge.pending() && outcome == Err(Error::Conflict));
    assert!(table.edit(|r| r.release(5)));
    assert_eq!(grant(), Ok(false));
    assert!(table.edit(|r| r.release(7)));
    assert_eq!(grant(), Ok(false));
    assert!(table.inspect(|r| r.as_slice().is_empty()));
    graph.edit(|g| g.remove(&edge));
    assert!(graph.inspect(WaitGraph::is_empty));
    let file = Catalog::<WholeFile>::default();
    for reader in [1, 2] {
        assert_eq!(
            file.edit(|f| f.apply(reader, Flock::Shared)),
            (Ok(()), false)
        );
    }
    assert_eq!(
        file.edit(|f| f.apply(1, Flock::Exclusive)),
        (Err(Error::Conflict), true)
    );
    assert_eq!(file.edit(|f| f.apply(2, Flock::Exclusive)), (Ok(()), true));
    assert!(!PREEMPT.disabled());
}

fn ipc_queues() {
    use trames_shared::state::Catalog;
    let queues = Catalog::<ipc_directory::Directory<Catalog<mq_messages::State>>>::default();
    let id = queues
        .edit(|d| d.create(71, 32000, |_| Catalog::default()))
        .unwrap();
    let owner = queues.inspect(|d| d.lookup(id, false).unwrap().clone());
    let data: Arc<[u8]> = Arc::from(&b"abc"[..]);
    for prio in [3, 7, 3] {
        owner.edit(|s| s.push(3, prio, &data)).unwrap();
    }
    assert_eq!(owner.inspect(|s| s.poll(3, 0x145)), (0x41, [1, 0]));
    assert_eq!(owner.edit(|s| s.push(3, 1, &data)), Err(Errno(11)));
    let picked = queues.edit_pair(
        &owner,
        |d, s| {
            assert!(!PREEMPT.disabled());
            assert_eq!(d.find(71, 0).unwrap().unwrap().0, id);
            assert_eq!(d.entries().count(), 1);
            assert_eq!(d.last(), u64::from(id));
            assert_eq!(s.len(), 3);
            d.units += s.bytes() as u64;
            d.remove(71, id);
            s.pop(3).unwrap()
        },
        |_| assert!(PREEMPT.disabled()),
    );
    assert_eq!(picked.0, 7);
    assert!(Arc::ptr_eq(&picked.1, &data));
    assert_eq!(owner.inspect(|s| s.poll(3, 0x145)), (0x145, [1, 1]));
    assert!(queues.inspect(|d| d.units == 9 && d.lookup(id, false).is_err()));
    assert!(!PREEMPT.disabled());
}

fn listen_queue() {
    let queue = trames_kernel::Backlog::new(1);
    let first = Arc::new(17);
    assert!(queue.connect(first.clone(), || {
        assert!(!PREEMPT.disabled() && !queue.ready());
        assert!(Arc::ptr_eq(&queue.children()[0], &first));
    }));
    let failed = queue.accept(
        |item| {
            assert!(!PREEMPT.disabled() && Arc::ptr_eq(item, &first));
            assert!(queue.push(Arc::new(23)) && !queue.room());
            assert!(!queue.connect(Arc::new(42), || unreachable!()));
            queue.resize(0);
            Err::<(), _>(14)
        },
        || assert!(!PREEMPT.disabled() && Arc::ptr_eq(&queue.front().unwrap(), &first)),
    );
    assert_eq!(failed, Some(Err(14)));
    let (item, value) = queue
        .accept(|item| Ok::<_, ()>(**item), || unreachable!())
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&item, &first) && value == 17 && !queue.room());
    assert_eq!(*queue.pop().unwrap(), 23);
    assert!(queue.room() && queue.drain().is_empty());
}

fn unix_registry() {
    use trames_kernel::{
        net::channel::{Autobind, UnixKey},
        registry::Registry,
    };
    let names = Registry::default();
    let a = Arc::new(7);
    let key = UnixKey::abstract_name(2, b"\x01\0\x0000000").unwrap();
    let binding = names.claim(key, Arc::downgrade(&a)).unwrap();
    let b = Arc::new(8);
    let auto = Autobind::default();
    let (address, second) = auto
        .claim(2, |candidate| names.claim(candidate, Arc::downgrade(&b)))
        .unwrap();
    assert_eq!(address, b"\x01\0\x0000001");
    drop(a);
    let next = names.claim(key, Arc::downgrade(&b)).unwrap();
    drop(binding);
    assert!(Arc::ptr_eq(&names.lookup(&key).unwrap(), &b));
    drop((next, second));
    assert!(names.snapshot().is_empty() && !PREEMPT.disabled());
}

fn transaction() -> Result<(), u32> {
    let mut value = trames_kernel::Published::new();
    let chosen = value.get_or_publish(|| {
        assert!(!PREEMPT.disabled());
        // Another producer publishes before this candidate returns.
        assert!(value.set(Arc::new(black_box(15u64))).is_ok());
        Arc::new(black_box(23))
    });
    assert_eq!(**chosen, 15);
    assert_eq!(*value.take().unwrap(), 15);
    assert!(value.get().is_none() && !PREEMPT.disabled());
    diagnostics()?;
    interval_index()?;
    hash_tables()?;
    syscall_policy()?;
    io_completion()?;
    let review = trames_kernel::parked::Review::sample(|| black_box(false), || Some(11u64));
    if !review.runnable(|| black_box(true)) || review.deadline() != Some(11) {
        return Err(200);
    }
    let clock = trames_kernel::clock::deadline::Deadline::new(black_box(11u64), None);
    let before = arena::remaining();
    let probe = clock.probe().ok_or(199u32)?;
    if clock.probe().is_some() {
        return Err(199);
    }
    probe.refresh(|at| Some(*at));
    if clock.next() != Some(11) || arena::remaining() != before {
        return Err(199);
    }
    let tid = Ids::default().allocate().ok_or(10u32)?;
    let mut files = Table::default();
    let reservation = files.reserve::<2>(black_box(64))?;
    let [tx, rx] = files.publish(reservation, [0usize, 1usize]);
    let mut pair = Channel::<u32, Vec<u8>>::new(1, true, 65536);
    let bytes = black_box(b"trames");
    let written = pair
        .send::<false, true>(
            files[&tx],
            bytes,
            Some(&tid),
            None,
            false,
            || unreachable!(),
            |_| unreachable!(),
        )
        .map_err(|e| e.0)?;
    if written != bytes.len() {
        return Err(11);
    }
    short_gates()?;
    local_completion()?;
    let lock = Arc::<Mutex<Local, WakeCount>>::default();
    let wakes = Arc::new(AtomicUsize::new(0));
    let wait = lock
        .enter(
            || unreachable!(),
            || {
                let w = lock
                    .enter(|| WakeCount(wakes.clone()), || unreachable!())
                    .err()
                    .unwrap();
                assert_eq!(w.commit_park(), Park::Sleep);
                w
            },
        )
        .ok()
        .unwrap();
    if PREEMPT.disabled() || wakes.load(Relaxed) != 1 {
        return Err(12);
    }
    let side = files[&rx];
    let first = wait
        .resume(|| pair.receive::<false>(side, 2, 0, true, true).0.unwrap())
        .ok()
        .unwrap()
        .map_err(|e| e.0)?;
    let last = pair
        .receive::<false>(side, 6, 0, true, true)
        .0
        .unwrap()
        .map_err(|e| e.0)?;
    if first.data != b"tr"
        || first.rights != Some(tid)
        || last.data != b"ames"
        || last.rights.is_some()
        || pair.readable_bytes(side) != 0
    {
        return Err(13);
    }
    if files.remove(&tx) != Some(0) || files.available(0, 64) != Some(tx) {
        return Err(14);
    }
    let mut pipe = PipeData::default();
    let reader = pipe.open(0, true).map_err(|e| e.0)?;
    pipe.open(1, true).map_err(|e| e.0)?;
    let mut room = pipe.reserve_write(8).map_err(|e| e.0)?;
    pipe.commit_write(&mut room, black_box(b"tty"))
        .map_err(|e| e.0)?;
    pipe.close(false, true);
    if !pipe.open_ready(reader.read, reader.waiting.unwrap())
        || room != 0
        || pipe.poll(true, false, reader.initial_write_epoch, 1) != 17
        || pipe.read(8).map_err(|e| e.0)? != b"tty"
        || !pipe.eof()
    {
        return Err(19);
    }
    pipe.close(true, false);
    process_transfer()?;
    copy_resume()?;
    place_chain()?;
    resource_review()?;
    idle_probe()?;
    futex_delivery()?;
    sleep_entry()?;
    accepted_wait()?;
    late_registration()?;
    restart_wait()?;
    perf_import()?;
    resource_wait()?;
    periodic_event()?;
    signals()?;
    signal_wait_copy()?;
    signal_controls()?;
    descriptor_status()?;
    policy_and_timer()?;
    interval_expiration()?;
    cpu_sleep_wake()?;
    process_completion()?;
    reap_batch()?;
    pidfd_wait()?;
    child_copy()?;
    group_exit()?;
    signal_frame()?;
    arm_signal_frame()?;
    let mut tty = Terminal::default();
    let (n, signals, status) = tty.master_input(black_box(b"ab\x7fc\r")).map_err(|e| e.0)?;
    if n != 5
        || !signals.is_empty()
        || status != 0
        || tty.read(8).map_err(|e| e.0)? != b"ac\n"
        || tty.master_data(16, true, false).map_err(|e| e.0)? != b"\0ab\x08 \x08c\r\n"
    {
        return Err(18);
    }
    #[cfg(target_arch = "x86_64")]
    tls()?;
    Ok(())
}

fn arm_signal_frame() -> Result<(), u32> {
    use trames_execution::{Aarch64State, Registers, SmeConfig, SmeState};
    use trames_kernel::{
        signal::{aarch64::Restore, Action, ActionTable, AltStack, Info, Sighand, SignalFrame},
        user_access::Failure,
    };
    let mut frame = SignalFrame {
        actions: Sighand::<Gate<ActionTable>>::default(),
        mask: 4,
        frames: 0,
        alt_stack: AltStack::default(),
    };
    let mut state = Aarch64State {
        sp: 0x3000,
        pc: 0x4010,
        tpidr2_el0: 31,
        ..Default::default()
    };
    state.set_x(1, 117);
    let regs = SmeState {
        svcr: 3,
        za: [0x55; 4096],
        zt: [0x77; 64],
        ..Default::default()
    };
    let mut entry = frame
        .prepare_sme_restoring(
            &state,
            10,
            Info::default(),
            Action {
                handler: 0x5010,
                ..Default::default()
            },
            Some((SmeConfig::default(), Some(black_box(&regs)), true)),
            Some(32),
        )
        .map_err(|e| e.0)?;
    let mut mem = alloc::vec![0u8;0x3000];
    let sp = entry.address() as usize;
    let mut write = |at: u64, data: &[u8]| {
        mem[at as usize..][..data.len()].copy_from_slice(data);
        Ok::<_, Failure<()>>(())
    };
    entry.copy_out(1 << 48, &mut write).map_err(|_| 34u32)?;
    if !entry.clear_sme
        || sp != 0x3000 - 7600
        || mem[0x3000 - 17] != 0x77
        || mem[0x3000 - 97] != 0x55
    {
        return Err(35);
    }
    entry.commit(&mut frame, &mut state);
    if state.pc != 0x5010 || state.tpidr2_el0 != 0 {
        return Err(36);
    }
    let mut restore = Restore::<u32>::new(sp as u64, Some(SmeConfig::default()), true, None);
    let mut published = 0;
    let first = restore.resume(
        &mut frame,
        &mut state,
        |at, data| {
            if at == sp as u64 + 328 {
                return Err(Failure::Page(7));
            }
            data.copy_from_slice(&mem[at as usize..][..data.len()]);
            Ok(())
        },
        |mask| published = mask,
    );
    if first != Err(Failure::Page(7)) || state.x(1) != 117 || published != 32 {
        return Err(37);
    }
    mem[sp + 320] = 0;
    let paused = restore.resume(
        &mut frame,
        &mut state,
        |at, data| {
            if at < sp as u64 + 328 {
                return Err(Failure::Error(14));
            }
            if at == 0x2000 {
                return Err(Failure::Page(8));
            }
            data.copy_from_slice(&mem[at as usize..][..data.len()]);
            Ok(())
        },
        |_| published = 0,
    );
    if state.pc != 0x4010 || state.sp != 0x3000 || published != 32 || state.x(1) != 117 {
        return Err(39);
    }
    if paused != Err(Failure::Page(8)) || state.tpidr2_el0 != 31 {
        return Err(40);
    }
    let partial = restore.result().flatten().ok_or(41u32)?;
    if partial.svcr != 1 || partial.za[0] != 0x55 || partial.za[96] != 0 {
        return Err(42);
    }
    mem[0x1fa0] = 0;
    let stack_at = sp as u64 + 144;
    let paused = restore.resume(
        &mut frame,
        &mut state,
        |at, data| {
            if at == stack_at {
                return Err(Failure::Page(9));
            }
            if at < 0x2000 {
                return Err(Failure::Error(14));
            }
            data.copy_from_slice(&mem[at as usize..][..data.len()]);
            Ok(())
        },
        |_| published = 0,
    );
    if paused != Err(Failure::Page(9)) || frame.frames != 1 {
        return Err(43);
    }
    restore
        .resume(
            &mut frame,
            &mut state,
            |at, data| {
                if at != stack_at || data.len() != 24 {
                    return Err(Failure::Error(14));
                }
                data.copy_from_slice(&mem[at as usize..][..data.len()]);
                Ok(())
            },
            |_| published = 0,
        )
        .map_err(|_| 92u32)?;
    if frame.frames != 0 || published != 32 || state.sp != 0x3000 {
        return Err(93);
    }
    let restored = restore.take_result().flatten().ok_or(44u32)?;
    if restored.svcr != 3 || restored.za != regs.za || restored.zt != regs.zt {
        return Err(45);
    }
    Ok(())
}

struct HandlerMemory<'a> {
    bytes: &'a mut [u8],
    blocked: u64,
}
impl trames_kernel::user_access::UserMemory for HandlerMemory<'_> {
    type Fault = u64;
    fn load(
        &mut self,
        at: u64,
        data: &mut [u8],
    ) -> Result<(), trames_kernel::user_access::Failure<u64>> {
        if at == self.blocked {
            return Err(trames_kernel::user_access::Failure::Page(at));
        }
        data.copy_from_slice(&self.bytes[at as usize..][..data.len()]);
        Ok(())
    }
    fn store(
        &mut self,
        at: u64,
        data: &[u8],
    ) -> Result<(), trames_kernel::user_access::Failure<u64>> {
        if at == self.blocked {
            return Err(trames_kernel::user_access::Failure::Page(at));
        }
        self.bytes[at as usize..][..data.len()].copy_from_slice(data);
        Ok(())
    }
}

fn signal_frame() -> Result<(), u32> {
    use trames_execution::{X86_64AvxState, X86_64UserState};
    use trames_kernel::{
        signal::{
            x86_64::{prepare, Restore},
            Action, ActionTable, AltStack, Info, Sighand, SignalFrame,
        },
        user_access::Failure,
    };
    let mut frame = SignalFrame {
        actions: Sighand::<Gate<ActionTable>>::default(),
        mask: 4,
        frames: 0,
        alt_stack: AltStack::default(),
    };
    let mut state = X86_64UserState::default();
    state.regs.rsp = black_box(0x2200);
    state.regs.rip = 0x4012;
    state.regs.rax = 77;
    state.fp.0[160] = 0x44;
    state.avx = Some(X86_64AvxState([0x77; 256]));
    let mut mem = alloc::vec![0u8;0x3000];
    let entry = prepare(
        &frame,
        &state,
        10,
        Info::default(),
        Action {
            handler: 0x5000,
            flags: 0x0400_0004,
            restorer: 0x5010,
            mask: 16,
        },
        Some(32),
    )
    .map_err(|e| e.0)?;
    let sp = entry.address() as usize;
    let fp = 0x1e00;
    let rseq = trames_kernel::rseq::RseqFor::<Local>::default();
    // The rseq descriptor straddles the first boundary. The handler's
    // FP state crosses the second one after the saved PC was patched.
    let mut memory = HandlerMemory {
        bytes: &mut mem,
        blocked: 0x1000,
    };
    trames_kernel::rseq::Call::new([0x400, 32, 0, 0x53053053, 0, 0])
        .advance(&rseq, &mut memory)
        .map_err(|_| 94u32)?;
    for (at, value) in [
        (0x408, 0xff0u64),
        (0xff8, 0x4000),
        (0x1000, 0x40),
        (0x1008, 0x1080),
    ] {
        memory.bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    memory.bytes[0x107c..0x1080].copy_from_slice(&0x53053053u32.to_le_bytes());
    let mut handler = trames_kernel::signal::HandlerEntry::new(
        10,
        1 << 47,
        rseq.begin_signal(state.regs.rip),
        Ok(entry),
    );
    if !matches!(
        handler.advance(&rseq, &mut memory),
        Err(Failure::Page(0x1000))
    ) || handler.interrupted_pc() != Some(0x4012)
        || memory.bytes[sp] != 0
    {
        return Err(95);
    }
    memory.bytes[0xff8..0x1000].fill(0xff);
    memory.blocked = 0x404;
    if !matches!(
        handler.advance(&rseq, &mut memory),
        Err(Failure::Page(0x404))
    ) || handler.interrupted_pc() != Some(0x1080)
        || memory.bytes[sp] != 0
    {
        return Err(96);
    }
    memory.bytes[0x400] = 77;
    memory.blocked = 0x2000;
    if !matches!(
        handler.advance(&rseq, &mut memory),
        Err(Failure::Page(0x2000))
    ) || frame.frames != 0
        || state.regs.rax != 77
        || memory.bytes[0x400] != 77
    {
        return Err(29);
    }
    memory.bytes[sp] = 0x99;
    memory.blocked = u64::MAX;
    let entry = handler.advance(&rseq, &mut memory).map_err(|_| 97u32)?;
    entry.commit(&mut frame, &mut state);
    if mem[sp] != 0x99
        || frame.frames != 1
        || state.regs.rsp != sp as u64
        || state.regs.rip != 0x5000
    {
        return Err(30);
    }
    state.regs.rsp += 8;
    state.fp.0[160] = 0x55;
    let mut ret = Restore::<Failure<u32>>::new(state.regs.rsp).map_err(|_| 31u32)?;
    let mut published = 0;
    let first = ret.resume(
        &mut frame,
        &mut state,
        |at, data| {
            if at as usize == fp + 576 {
                return Err(Failure::Page(2));
            }
            data.copy_from_slice(&mem[at as usize..][..data.len()]);
            Ok(())
        },
        |mask| published = mask,
    );
    if first != Err(Failure::Page(2))
        || published != 32
        || state.regs.rax != 77
        || state.fp.0[160] != 0x55
        || frame.frames != 1
    {
        return Err(32);
    }
    mem[fp + 160] = 0xaa;
    let result = ret.resume(
        &mut frame,
        &mut state,
        |at, data| {
            if at as usize != fp + 576 {
                return Err(Failure::Error(14));
            }
            data.copy_from_slice(&mem[at as usize..][..data.len()]);
            Ok(())
        },
        |_| published = 0,
    );
    if result != Ok(77)
        || published != 32
        || state.regs.rip != 0x1080
        || state.fp.0[160] != 0x44
        || state.avx != Some(X86_64AvxState([0x77; 256]))
        || frame.frames != 0
    {
        return Err(33);
    }
    Ok(())
}

fn signals() -> Result<(), u32> {
    let slot = trames_kernel::signal::FrameSlot::<Local, u64>::default();
    slot.park(alloc::boxed::Box::new(black_box(7)));
    if slot.resume(|entry| {
        assert!(!PREEMPT.disabled());
        *entry += 1;
        (*entry, true)
    }) != Some(8)
        || slot
            .resume(|_| {
                slot.discard();
                slot.park(alloc::boxed::Box::new(black_box(9)));
                ((), true)
            })
            .is_some()
        || slot.resume(|entry| (*entry, false)) != Some(9)
        || slot.pending()
    {
        return Err(91);
    }
    use core::sync::atomic::AtomicU64;
    use trames_kernel::signal::{Action, ActionTable, Info, Mailbox, PendingQueue, Sighand};
    type SignalQueue = Mailbox<u32, Gate<PendingQueue<u32>>>;
    let private = SignalQueue::default();
    let process = SignalQueue::default();
    let mask = AtomicU64::new(u64::MAX);
    let sig = black_box(34);
    process.push_quiet(
        sig,
        Info {
            sender: 77,
            ..Default::default()
        },
        Some,
    )?;
    process.changed();
    private.publish_mask(|| &process, &mask, 0);
    if process.next(!mask.load(Relaxed)) != Some(sig) {
        return Err(24);
    }
    let info = process.take_for_trace(sig).ok_or(25u32)?;
    process.resume_observed_quiet(sig, info);
    process.changed();
    if process.take_for_trace(sig).is_some()
        || process.dequeue(u64::MAX).map(|(n, d)| (n, d.sender)) != Some((sig, 77))
        || process.bits() != 0
    {
        return Err(26);
    }
    let actions = Sighand::<Gate<ActionTable>>::default();
    let once = Action {
        handler: 0x4000,
        flags: 0x8000_0000,
        mask: 4,
        restorer: 0x1000,
    };
    actions.set(10, once);
    let peer = actions.shared();
    let child = actions.clone();
    private.push_quiet(10, Info::default(), Some)?;
    if peer.claim(10, || private.take(10)).map(|v| v.0) != Some(once)
        || actions.get(10).handler != 0
        || child.get(10) != once
    {
        return Err(27);
    }
    child.set_handler(10, 1);
    if child.exec().get(10)
        != (Action {
            handler: 1,
            ..Action::default()
        })
    {
        return Err(28);
    }
    Ok(())
}

// Test-only boot input. Do not reuse bytes or fabricate a successful refill.
#[unsafe(no_mangle)]
pub fn trames_guest_entropy(bytes: &mut [u8]) -> Result<(), trames_shared::entropy::Unavailable> {
    static BOOT: &[u8; 4096] = include_bytes!(env!("TRAMES_LINK_ENTROPY"));
    static USED: AtomicUsize = AtomicUsize::new(0);
    let start = USED
        .try_update(Relaxed, Relaxed, |n| {
            n.checked_add(bytes.len()).filter(|end| *end <= BOOT.len())
        })
        .map_err(|_| trames_shared::entropy::Unavailable)?;
    bytes.copy_from_slice(&BOOT[start..start + bytes.len()]);
    Ok(())
}

// The standalone transaction has no hardware counter. Distinct samples
// check both statically linked clock routes without entering Linux.
#[unsafe(no_mangle)]
pub fn trames_guest_clock(wall: bool) -> core::time::Duration {
    core::time::Duration::from_nanos(black_box(if wall { 137 } else { 31 }))
}

fn resource_wait() -> Result<(), u32> {
    use trames_kernel::{
        io, time::Instant, IoSignal, IoSubscription, ResourcePending, ResourceWait,
    };
    struct Deadline(Instant);
    impl ResourceWait for Deadline {
        fn ready(&self) -> bool {
            Instant::now() >= self.0
        }
        fn subscribe(&self, _: &Arc<IoSignal>) -> Vec<IoSubscription> {
            Vec::new()
        }
        fn deadline(&self) -> Option<Instant> {
            Some(self.0)
        }
    }
    let raw = ResourcePending::add_progress(io::Error::from_raw_os_error(black_box(11)), 8);
    if raw.kind() != io::ErrorKind::WouldBlock || ResourcePending::detail(&raw).is_some() {
        return Err(21);
    }
    let deadline = Instant::now() + core::time::Duration::from_nanos(7);
    let wait: Arc<dyn ResourceWait> = Arc::new(Deadline(deadline));
    let pending = ResourcePending::add_progress(ResourcePending::io_error(wait.clone()), 8);
    let pending = ResourcePending::add_progress(pending, black_box(usize::MAX));
    let detail = ResourcePending::detail(&pending).ok_or(22u32)?;
    if !Arc::ptr_eq(&detail.wait, &wait)
        || detail.wait.ready()
        || detail.wait.deadline() != Some(deadline)
        || detail.progress != usize::MAX
    {
        return Err(23);
    }
    Ok(())
}

fn periodic_event() -> Result<(), u32> {
    use trames_kernel::time::{Instant, SystemTime, UNIX_EPOCH};
    let stamp = Instant::now();
    if stamp.since_boot().as_nanos() != 31
        || (stamp + Duration::from_nanos(7)) - stamp != Duration::from_nanos(7)
        || SystemTime::now().duration_since(UNIX_EPOCH).ok() != Some(Duration::from_nanos(137))
    {
        return Err(20);
    }
    use core::time::Duration;
    use trames_kernel::files::{epoll::WatchState, eventfd::Counter, timerfd::Timer};
    let mut timer = Timer::default();
    let period = Duration::from_nanos(black_box(100));
    timer.replace(period, None).map_err(|e| e.0)?;
    let mut watch = WatchState::new(0x80000001, 29, false);
    if timer.expire(Duration::ZERO) != Some(period) {
        return Err(20);
    }
    let (ready, epoch) = timer.poll(1);
    if watch.observe(ready, epoch) != Some((1, 29))
        || timer.expire(Duration::from_nanos(black_box(310))) != Some(Duration::from_nanos(90))
    {
        return Err(21);
    }
    let (ready, epoch) = timer.poll(1);
    if watch.observe(ready, epoch).is_some() || !timer.rearm() {
        return Err(22);
    }
    use trames_kernel::{IoSignal, IoWake, Readiness};
    struct Task;
    impl IoWake for Task {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            assert!(!PREEMPT.disabled());
        }
    }
    let task: Arc<dyn IoWake> = Arc::new(Task);
    let signal = IoSignal::new(1, Arc::downgrade(&task));
    let queue = Arc::new(Readiness::default());
    let peer = queue.clone();
    let listener = IoSignal::exclusive(&signal, 12, move || {
        assert!(!PREEMPT.disabled());
        let temp = IoSignal::new(9, Arc::downgrade(&task));
        let registration = peer.subscribe(&temp);
        drop(temp);
        drop(registration);
        true
    });
    let interest = queue.subscribe_mutex(&listener);
    let extra = queue.subscribe(&signal);
    queue.notify_atomic_except(&listener);
    assert!(signal.ready());
    signal.reset();
    drop(extra);
    let event = Counter::new(0, false);
    event
        .write(&timer.take_ticks().map_err(|e| e.0)?.to_le_bytes())
        .map_err(|e| e.0)?;
    queue.notify_atomic();
    if !signal.ready() {
        return Err(23);
    }
    signal.reset();
    queue.notify_mutex_unlock();
    assert!(signal.ready());
    drop(interest);
    signal.reset();
    queue.notify_locked();
    if signal.ready() || event.poll(5) != 5 || event.read() != Ok(5) || event.poll(5) != 4 {
        return Err(23);
    }
    Ok(())
}

#[cfg(target_arch = "x86_64")]
fn tls() -> Result<(), u32> {
    use trames_execution::{SyscallEntry, X86_64UserState};
    use trames_kernel::{
        user_access::{Failure, UserMemory},
        x86_64::TlsCall,
    };
    struct Output {
        pending: bool,
        value: Option<u64>,
    }
    impl UserMemory for Output {
        type Fault = ();
        fn load(&mut self, _: u64, _: &mut [u8]) -> Result<(), Failure<()>> {
            unreachable!()
        }
        fn store(&mut self, at: u64, data: &[u8]) -> Result<(), Failure<()>> {
            assert_eq!(at, 4092);
            assert_eq!(data.len(), 8);
            if core::mem::take(&mut self.pending) {
                return Err(Failure::Page(()));
            }
            assert!(self.value.is_none());
            self.value = Some(u64::from_le_bytes(data.try_into().unwrap()));
            Ok(())
        }
    }
    let mut state = X86_64UserState::default();
    let mut output = Output {
        pending: true,
        value: None,
    };
    for (cmd, arg) in [(0x1002, black_box(0x1234)), (0x1003, 4092)] {
        let mut call = TlsCall::new(SyscallEntry::new(158, [cmd, arg, 0, 0, 0, 0], 0, 2)).unwrap();
        if cmd == 0x1003 {
            if call.progress(&mut state, &mut output) != Err(Failure::Page(())) {
                return Err(17);
            }
            state.fs_base = black_box(0);
        }
        if call.progress(&mut state, &mut output) != Ok(0) {
            return Err(15);
        }
    }
    if output.value != Some(0x1234) {
        return Err(16);
    }
    Ok(())
}

impl trames_kernel::futex::queue::Platform for BootCpu {
    type Target = u32;
    type Blocked = core::convert::Infallible;
    // Deferred tickets cross an IoWake boundary, even in the single-CPU probe.
    type TicketLock<T> = trames_shared::queue::Gate<T>;
    type Mutex<T> = Gate<T>;
}

fn io_completion() -> Result<(), u32> {
    use trames_kernel::{
        files::Errno,
        usage::{IoEntry, TaskIo},
    };
    let task = TaskIo::default();
    let before = arena::remaining();
    let transfer = IoEntry::capture(black_box(285), || unreachable!()).unwrap();
    transfer.complete_return(&task, black_box((-14i64) as u64));
    task.complete(64, 0, Err(Errno(9)));
    task.complete_return(286, u64::MAX, black_box(9));
    task.complete(71, 0, Ok(4));
    let usage = task.snapshot();
    if before != arena::remaining() || usage.text() != b"rchar: 13\nwchar: 4\nsyscr: 2\nsyscw: 1\n"
    {
        return Err(198);
    }
    Ok(())
}

fn syscall_policy() -> Result<(), u32> {
    use trames_kernel::seccomp::{Filter, Instruction, Published, Version, ARCH, KILL_PROCESS};
    let op = |code, value| Instruction {
        code,
        value,
        yes: 0,
        no: 0,
    };
    let mut program = alloc::vec![op(0, 0); 256];
    program[252] = op(0x20, 4);
    program[253] = Instruction {
        yes: 1,
        ..op(0x15, black_box(ARCH))
    };
    program[254] = op(6, KILL_PROCESS);
    program[255] = op(6, 0x5000d);
    let before = arena::remaining();
    let filter = Filter::validate(program).map_err(|e| e.0)?;
    // Only the initialization mask array and its alignment can consume space.
    if before - arena::remaining() > 256 * core::mem::size_of::<Option<u16>>() + 1 {
        return Err(189);
    }
    let policy = Published::new(Version::default());
    let accepted = policy.current();
    let filter = Arc::new(filter);
    policy.install(&filter).map_err(|e| e.0)?;
    let child = Published::new(policy.current().clone());
    policy.install(&filter).map_err(|e| e.0)?;
    if !child.current().ancestor_of(policy.current()) || child.current().count() != 1 {
        return Err(191);
    }
    let before = arena::remaining();
    if !accepted.evaluate(99, 0x4004, [0; 6]).allowed() {
        return Err(192);
    }
    let verdict = policy.current().evaluate(black_box(99), 0x4004, [0; 6]);
    if verdict.completed() != Some(0u64.wrapping_sub(13)) || arena::remaining() != before {
        return Err(190);
    }
    drop(policy);
    if child.current().evaluate(99, 0x4004, [0; 6]) != verdict {
        return Err(193);
    }
    use trames_kernel::seccomp::control::{prepare, Member, Request};
    struct Task(Published, Arc<AtomicUsize>);
    impl Member for Task {
        type Task = Arc<AtomicUsize>;
        fn policy(&self) -> &Published {
            &self.0
        }
        fn live_task(&self) -> Option<Self::Task> {
            Some(self.1.clone())
        }
        fn set_no_new_privs(task: &Self::Task) {
            task.store(1, Relaxed);
        }
        fn refresh(self: &Arc<Self>, task: &Self::Task) {
            assert_eq!(task.load(Relaxed), 1);
            assert_eq!(self.0.current().count(), 2);
            task.store(2, Relaxed);
        }
    }
    let peer = Arc::new(Task(
        Published::new(child.current().clone()),
        Arc::default(),
    ));
    let owner = Arc::new(Task(child, Arc::default()));
    use trames_kernel::seccomp::entry::{Call, Dispatch, Entries};
    let call = Call {
        number: 99,
        pc: 0x4004,
        args: [0; 6],
    };
    let mut entries = Entries::new(owner.clone());
    assert!(entries.begin(call));
    let saved = entries.accept(call, || unreachable!());
    let mut members = alloc::vec![Arc::downgrade(&owner), Arc::downgrade(&peer)];
    let mut reads = 0;
    let request = prepare(
        277,
        [1, 1, 0x1000, 0, 0, 0],
        &owner.0,
        || true,
        || unreachable!(),
        |address, bytes| {
            reads += 1;
            match address {
                0x1000 => {
                    bytes[0] = 1;
                    bytes[8..].copy_from_slice(&0x2000u64.to_le_bytes());
                }
                0x2000 => {
                    bytes[0] = 6;
                    bytes[4..].copy_from_slice(&black_box(0x50007u32).to_le_bytes());
                }
                _ => unreachable!(),
            }
            Ok(())
        },
    )
    .map_err(|e| e.0)?;
    let Request::Install(change) = request else {
        return Err(194);
    };
    if change
        .commit(&owner, &mut members, |_| unreachable!())
        .map_err(|e| e.0)?
        .is_some()
        || reads != 2
        || peer.1.load(Relaxed) != 2
        || peer.0.current().evaluate(99, 0x4004, [0; 6]).data() != 7
    {
        return Err(195);
    }
    let before = arena::remaining();
    if !entries.begin(call)
        || entries.verdict(call, || unreachable!()).data() != 7
        || entries.dispatch(Call { pc: 0x4008, ..call }, Some(&saved)) != Dispatch::Evaluated
        || entries.denied().unwrap().verdict().data() != 7
        || entries.dispatch(call, Some(&saved)) != Dispatch::Restored
        || entries.verdict(call, || unreachable!()).data() != 13
        || arena::remaining() != before
    {
        return Err(196);
    }
    let trap = Filter::validate(alloc::vec![op(6, black_box(0x30042))]).map_err(|e| e.0)?;
    owner.0.install(&Arc::new(trap)).map_err(|e| e.0)?;
    let before = arena::remaining();
    if !entries.begin(call)
        || !entries
            .denied()
            .and_then(|entry| entry.trap_info())
            .is_some_and(|info| {
                (info.fault, info.status) == (Some(call.pc), call.number as i32)
                    && (info.code, info.sender, info.uid) == (1, 0x42, ARCH)
                    && !info.has_sender()
            })
        || arena::remaining() != before
    {
        return Err(197);
    }
    Ok(())
}

fn futex_delivery() -> Result<(), u32> {
    use trames_kernel::futex::queue::Table;
    let table: Arc<Table<BootCpu>> = Arc::default();
    let target = Arc::new(black_box(71));
    let key = (0, 2, 0x4000);
    // Retiring the last weak reference deallocates the old target. Both
    // that and the requeue comparison must run with preemption enabled.
    let old = Arc::new(black_box(9));
    let src = (0, 2, 0x4004);
    let first = table.wait_target(src, 0, 1, Some(Arc::downgrade(&old)), || {
        assert!(!PREEMPT.disabled());
        Ok::<_, u32>(())
    })?;
    drop(old);
    first.ticket.bind(Arc::downgrade(&target));
    let moved = table.requeue(
        src,
        key,
        0,
        1,
        || {
            assert!(!PREEMPT.disabled());
            Ok(())
        },
        |n| n,
    )?;
    if moved.moved != 1 || first.ticket.key() != key {
        return Err(182);
    }
    let mut waits = alloc::vec![first];
    for pid in 1..16 {
        waits.push(
            table.wait_target(key, pid, 1, Some(Arc::downgrade(&target)), || {
                Ok::<_, u32>(())
            })?,
        );
    }
    let selected = table.wake_regular(key, 16, 1, core::convert::identity)?;
    let before = arena::remaining();
    let mut calls = 0;
    let (effect, unbound) = selected.dispatch(
        |_, _| false,
        |dest, tickets| {
            assert!(!PREEMPT.disabled());
            if *dest == 71 && table.is_empty() && tickets.iter().map(|t| t.pid).eq(0..16) {
                calls += 1;
            }
            Vec::new()
        },
    );
    if calls != 1 || !unbound.is_empty() || effect.total() != 16 || arena::remaining() != before {
        return Err(98);
    }
    drop(waits);
    // A rejected wake must survive driver turnover and a deferred task permit.
    use trames_kernel::futex::ready::{Driver, Inbox};
    struct Route(Arc<u32>);
    impl Driver for Route {
        type Signal = u32;
        fn active(&self) -> Option<&Arc<u32>> {
            Some(&self.0)
        }
        fn owns(&self, signal: &Arc<u32>) -> bool {
            Arc::ptr_eq(&self.0, signal)
        }
    }
    let wait = table.wait_target(key, 17, 1, Some(Arc::downgrade(&target)), || {
        Ok::<_, u32>(())
    })?;
    let (_, rejected) = table
        .wake_regular(key, 1, 1, core::convert::identity)?
        .dispatch(|_, _| false, |_, _| unreachable!());
    let inbox = Inbox::default();
    inbox.bind(Route(target.clone()));
    inbox.publish(rejected);
    let mut rejected = inbox.take(Some(&target)).ok_or(183u32)?.into_tickets();
    struct Notify(core::sync::atomic::AtomicUsize);
    impl trames_shared::IoWake for Notify {
        fn wake_io(&self, _: &Arc<trames_shared::IoSignal>) {
            assert!(!PREEMPT.disabled());
            self.0.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
    }
    let notify = Arc::new(Notify(Default::default()));
    let receipt =
        inbox.prepare(Arc::downgrade(&notify) as alloc::sync::Weak<dyn trames_shared::IoWake>);
    let permit = trames_shared::IoSignal::new(black_box(17), receipt.target());
    receipt.submit(rejected.pop().ok_or(184u32)?, permit.clone(), ());
    if inbox.runnable() || !inbox.pending() {
        return Err(185);
    }
    let next = Arc::new(*target);
    inbox.bind(Route(next.clone()));
    permit.notify();
    permit.reset();
    permit.notify();
    if inbox.detach(&target).is_some()
        || inbox.take(Some(&target)).is_some()
        || notify.0.load(core::sync::atomic::Ordering::Relaxed) != 1
    {
        return Err(186);
    }
    let ready = inbox.take(Some(&next)).ok_or(187u32)?.into_tickets();
    if ready.len() != 1 || !Arc::ptr_eq(&ready[0], &wait.ticket) || inbox.pending() {
        return Err(188);
    }
    use trames_kernel::{
        futex::entry::{Access, Call, Ready},
        user_access::Failure,
    };
    struct Words;
    impl Access for Words {
        type Fault = ();
        fn read(&self, at: u64, out: &mut [u8]) -> Result<(), Failure<()>> {
            out.fill(0);
            match (at, out.len()) {
                (0x1000 | 0x1018, 24) => {
                    let word = if at == 0x1000 { 0x4000u64 } else { 0x4004 };
                    out[8..16].copy_from_slice(&word.to_le_bytes());
                    out[16] = 130;
                }
                (0x4000 | 0x4004, 4) => (),
                _ => return Err(Failure::Error(14)),
            }
            Ok(())
        }
        fn shared_key(&self, _: u64) -> Result<Option<(u64, u64, u64)>, Failure<()>> {
            Err(Failure::Error(14))
        }
    }
    let invoke = |number, args| {
        Call::<()>::new(black_box(number), args).progress(
            &table,
            &Words,
            (2, 19),
            Some(Arc::downgrade(&target)),
            |_, _| Err(22),
        )
    };
    let Ok(Ready::Wait(wait, None)) = invoke(449, [0x1000, 2, 0, 0, 0, 0]) else {
        return Err(101);
    };
    let Ok(Ready::Queue(selected)) = invoke(454, [0x4004, 1, 1, 130, 0, 0]) else {
        return Err(102);
    };
    let (effect, rejected) = selected.dispatch(|_, _| false, |_, _| Vec::new());
    if effect.total() != 1
        || wait.value() != 1
        || rejected.len() != 1
        || !Arc::ptr_eq(&rejected[0], &wait.ticket)
    {
        return Err(99);
    }
    drop(wait);
    if !table.is_empty() {
        return Err(100);
    }
    use trames_kernel::futex::entry::legacy::{Modify, Update};
    impl Modify for Words {
        fn update(&mut self, at: u64, op: Update) -> Result<u32, Failure<()>> {
            if at == 0x4004 && matches!(op, Update::Add(1)) {
                Ok(0)
            } else {
                Err(Failure::Error(14))
            }
        }
    }
    let Ok(Ready::Wait(wait, None)) = Call::<()>::new(98, [0x4000, 137, 0, 0, 0, 1]).legacy_wait(
        &table,
        &Words,
        (2, 20),
        None,
        |_| Err(22),
    ) else {
        return Err(103);
    };
    let before = arena::remaining();
    let op = Call::<()>::new(98, [0x4000, black_box(133), 0, 0, 0x4004, 0x10001000]);
    let Ok(Ready::Queue(selected)) = op.legacy_queue(&table, &mut Words, 2) else {
        return Err(104);
    };
    if !wait.woken()
        || selected.tickets.len() != 1
        || !table.is_empty()
        || arena::remaining() != before
    {
        return Err(105);
    }
    // One synthetic PI word for a contended lock and ownership transfer.
    struct Owner(u32);
    impl Modify for Owner {
        fn update(&mut self, _: u64, _: Update) -> Result<u32, Failure<()>> {
            unreachable!()
        }
    }
    impl Access for Owner {
        type Fault = ();
        fn read(&self, at: u64, bytes: &mut [u8]) -> Result<(), Failure<()>> {
            match (at, bytes.len()) {
                (0x4000, 4) => bytes.copy_from_slice(&self.0.to_le_bytes()),
                (0x5000, 16) => bytes.copy_from_slice(&5u128.to_le_bytes()),
                _ => return Err(Failure::Error(14)),
            }
            Ok(())
        }
        fn shared_key(&self, _: u64) -> Result<Option<(u64, u64, u64)>, Failure<()>> {
            Err(Failure::Error(14))
        }
    }
    impl trames_kernel::futex::queue::Words for Owner {
        type Error = Failure<()>;
        fn error(n: u32) -> Self::Error {
            Failure::Error(n)
        }
        fn read<const N: usize>(&self, _: u64) -> Result<[u8; N], Self::Error> {
            self.0
                .to_le_bytes()
                .as_slice()
                .try_into()
                .map_err(|_| Failure::Error(14))
        }
        fn compare_exchange(
            &mut self,
            _: u64,
            expected: u32,
            next: u32,
        ) -> Result<u32, Self::Error> {
            let old = self.0;
            if old == expected {
                self.0 = next;
            }
            Ok(old)
        }
        fn fence(&mut self, order: core::sync::atomic::Ordering) {
            core::sync::atomic::fence(order);
        }
        fn key(&self, _: u64, _: u64) -> Result<(u64, u64, u64), Self::Error> {
            Err(Failure::Error(14))
        }
    }
    use core::time::Duration;
    let mut bitset = Call::new(98, [0x4000, 137, 0, 0x5000, 0, 1]);
    let Ok(Ready::Wait(wait, Some(at))) = bitset.run(
        &table,
        &mut Owner(0),
        (2, 1, 1),
        || None,
        |time| {
            time.resolve(
                || Duration::from_secs(100),
                || Duration::from_secs(103),
                || Err(22),
                Duration::checked_add,
            )
        },
    ) else {
        return Err(119);
    };
    wait.cancel();
    drop(wait);
    if at != Duration::from_secs(105) || !table.is_empty() {
        return Err(120);
    }
    let mut owner = Owner(1);
    let mut pi = |tid, op| {
        Call::<()>::new(98, [0x4000, black_box(op), 0, 0, 0, 0]).run(
            &table,
            &mut owner,
            (2, tid, tid),
            || None,
            |_| Err(22),
        )
    };
    let Ok(Ready::Wait(wait, None)) = pi(2, 134) else {
        return Err(106);
    };
    let before = arena::remaining();
    let Ok(Ready::Queue(winners)) = pi(1, 135) else {
        return Err(107);
    };
    if !wait.woken()
        || winners.tickets.len() != 1
        || owner.0 != 0x8000_0002
        || !table.is_empty()
        || arena::remaining() != before
    {
        return Err(108);
    }
    Ok(())
}

fn local_completion() -> Result<(), u32> {
    use trames_kernel::completion::{CompletionFor, Local as Queue};
    let done = CompletionFor::<Queue<Local, WakeCount>, ()>::default();
    let target = WakeCount(Arc::new(AtomicUsize::new(0)));
    let sleeping = done.listen(&target).unwrap();
    let cancelled = done.listen(&target).unwrap();
    let early = done.listen(&target).unwrap();
    let before = arena::remaining();
    if sleeping.commit_park() != Park::Sleep || cancelled.commit_park() != Park::Sleep {
        return Err(208);
    }
    drop(cancelled);
    done.finish();
    done.finish();
    if target.0.load(Relaxed) != 1
        || early.commit_park() != Park::Ready
        || done.listen(&target).is_some()
        || PREEMPT.disabled()
        || arena::remaining() != before
    {
        return Err(209);
    }
    Ok(())
}

fn short_gates() -> Result<(), u32> {
    let before = arena::remaining();
    let original = SpinLock::new(black_box(10));
    let nested = SpinLock::new(black_box(2));
    let peer = Preemption::new();
    {
        let mut owner = original.try_lock(&PREEMPT, 0).unwrap();
        PREEMPT.request();
        let inner = nested.try_lock(&PREEMPT, 0).unwrap();
        *owner += *inner;
        if PREEMPT.take_request()
            || original.try_lock(&peer, black_box(16)).is_some()
            || peer.disabled()
        {
            return Err(205);
        }
        drop(inner);
        if !PREEMPT.disabled() || PREEMPT.take_request() {
            return Err(206);
        }
    }
    if PREEMPT.disabled()
        || !PREEMPT.take_request()
        || PREEMPT.take_request()
        || *original.try_lock(&peer, 0).unwrap() != 12
        || before != arena::remaining()
    {
        return Err(207);
    }
    Ok(())
}

fn idle_probe() -> Result<(), u32> {
    use trames_kernel::wake::idle::{Decision, Idle, Service};
    let before = arena::remaining();
    let mut idle = Idle::default();
    let old = idle.begin();
    idle.invalidate();
    let current = idle.begin();
    let ready = || Service::next(|op| op == black_box(Service::Futex));
    if idle.decide(black_box(old), false, || true) != Decision::Retry
        || idle.decide(black_box(current), false, || ready().is_none()) != Decision::Retry
        || idle.decide(black_box(current), true, || true) != Decision::Sleep
        || idle.decide(black_box(current), false, || true) != Decision::Deadlocked
        || before != arena::remaining()
    {
        return Err(204);
    }
    Ok(())
}

fn resource_review() -> Result<(), u32> {
    use core::cell::Cell;
    use trames_kernel::parked::{Expiry, Interest, Parked, Wait};
    struct Resource {
        clock: Cell<u64>,
        registration: Interest,
    }
    impl Wait for Resource {
        type Time = u64;
        fn deadline(&self) -> Option<u64> {
            let next = self.clock.get() + 1;
            self.clock.set(next);
            Some(next)
        }
        fn interest(&self) -> Interest {
            Interest {
                external: true,
                ..Default::default()
            }
        }
        fn registration(&mut self) -> &mut Interest {
            &mut self.registration
        }
    }
    let mut queue = Parked::default();
    let id = black_box(5);
    queue.register(id);
    queue.insert(
        id,
        Resource {
            clock: Cell::new(0),
            registration: Interest::default(),
        },
    );
    let before = arena::remaining();
    let Some(job) = queue.pop_expired(black_box(1), || black_box(2)) else {
        return Err(202);
    };
    let mut pending = Some(job);
    if !queue.is_empty()
        || queue.external()
        || black_box(Expiry::Recheck)
            .apply(&mut pending, |_| 7)
            .is_some()
        || Expiry::Complete.apply(&mut pending, |j| j.clock.get()) != Some(2)
        || pending.is_some()
        || before != arena::remaining()
    {
        return Err(203);
    }
    Ok(())
}

fn place_chain() -> Result<(), u32> {
    let before = arena::remaining();

    let jobs = (0..31)
        .map(|i| (i + 1, black_box(3u64 << i)))
        .chain([(32, 1)]);
    let chosen = trames_kernel::placement::assign_cpus(jobs, 32);
    if chosen.len() != 32
        || chosen
            .iter()
            .enumerate()
            .any(|(i, &pair)| pair != (i as u32 + 1, (i + 1) % 32))
        // The dynamic CPU allocator now owns its displacement scratch.
        || before - arena::remaining() > 8192
    {
        return Err(201);
    }
    Ok(())
}

fn copy_resume() -> Result<(), u32> {
    use core::cell::Cell;
    use trames_kernel::{
        files::Errno,
        process_vm::{Call, RemotePayload, Scratch, Target},
        user_access::{Failure, UserMemory},
    };
    struct Pages {
        loads: usize,
        stores: usize,
    }
    impl UserMemory for Pages {
        type Fault = u32;
        fn load(&mut self, at: u64, out: &mut [u8]) -> Result<(), Failure<u32>> {
            assert_eq!(at, 0x3000);
            self.loads += 1;
            out.fill(7);
            Ok(())
        }
        fn store(&mut self, at: u64, bytes: &[u8]) -> Result<(), Failure<u32>> {
            assert_eq!(at, 0x1000);
            assert_eq!(bytes, &[7; 8]);
            self.stores += 1;
            if self.stores == 1 {
                Err(Failure::Page(1))
            } else {
                Ok(())
            }
        }
    }
    struct Peer(Cell<usize>);
    impl Target for Peer {
        const WINDOW: usize = 4096;
        type Signal = Cell<usize>;
        type Request = u64;
        type Page = u32;
        fn submit(
            &self,
            at: u64,
            write: bool,
            data: RemotePayload,
            signal: &Self::Signal,
        ) -> Result<u64, Errno> {
            assert!(!write && matches!(data, RemotePayload::Word([0, 0, 0, 0, 0, 0, 0, 0])));
            signal.set(signal.get() + 1);
            Ok(at)
        }
        fn progress(&self, request: &u64) -> Result<Option<Vec<u8>>, Failure<u32>> {
            assert_eq!(*request, 0x3000);
            self.0.set(self.0.get() + 1);
            match self.0.get() {
                1 => Err(Failure::Page(2)),
                2 => Ok(Some(alloc::vec![7; 8])),
                _ => unreachable!(),
            }
        }
    }
    use core::ops::ControlFlow::{Break, Continue};
    struct NoPage;
    impl Scratch for NoPage {
        fn with_page<R>(&mut self, _: impl FnOnce(&mut [u8; 4096]) -> R) -> R {
            unreachable!("nonlocal operation requested a scratch page")
        }
    }
    let args = black_box([2, 42, 0x3000, 0x1000, 0, 0]);
    let mut memory = Pages {
        loads: 0,
        stores: 0,
    };
    let requests = Cell::new(0);
    let before = arena::remaining();
    if !matches!(
        Call::<Peer>::start(
            black_box(270),
            [2, 0, 0, 0, 0, 0],
            &mut memory,
            &mut NoPage,
            || unreachable!()
        ),
        Break(Ok(0))
    ) || arena::remaining() != before
    {
        return Err(172);
    }
    let mut scratch = alloc::vec![0u8; 4096];
    let page: &mut [u8; 4096] = scratch.as_mut_slice().try_into().unwrap();
    let Continue(mut local) =
        Call::<Peer>::start(black_box(117), args, &mut memory, page, || Ok(None))
    else {
        return Err(169);
    };
    if local.page() != Some(&1) {
        return Err(169);
    }
    page.fill(0);
    if local.resume(&mut memory, page, &requests) != Break(Ok(0)) || memory.loads != 1 {
        return Err(170);
    }
    memory.stores = 0;
    let before = arena::remaining();
    let Continue(mut remote) = Call::start(black_box(117), args, &mut memory, &mut NoPage, || {
        Ok(Some(Peer(Cell::new(0))))
    }) else {
        return Err(171);
    };
    if arena::remaining() != before
        || remote.resume(&mut memory, &mut NoPage, &requests) != Continue(())
        || remote.resume(&mut memory, &mut NoPage, &requests) != Continue(())
        || remote.page() != Some(&2)
        || remote.request() != Some(&0x3000)
        || remote.resume(&mut memory, &mut NoPage, &requests) != Continue(())
        || remote.page() != Some(&1)
        || remote.request().is_some()
        || remote.resume(&mut memory, &mut NoPage, &requests) != Break(Ok(0))
        || requests.get() != 1
        || memory.stores != 2
    {
        return Err(171);
    }
    Ok(())
}

fn process_transfer() -> Result<(), u32> {
    use trames_kernel::{files::Errno, process_vm::Transfer};
    let before = arena::remaining();
    let mut t = Transfer::import(
        black_box(117),
        [5, 2, 0x1000, u64::MAX, 0, 0],
        |_, _| unreachable!(),
    )
    .map_err(|e| e.0)?
    .ok_or(103u32)?;
    let part = t.span(4096, false).map_err(|e| e.0)?.ok_or(104u32)?;
    if !t.word()
        || !t.write()
        || part.local != u64::MAX
        || part.remote != 0x1000
        || t.accept(part, black_box(8)) != Ok(Some(0))
        || before != arena::remaining()
    {
        return Err(105);
    }
    let mut t = Transfer::import(black_box(270), [2, 0, 1, 16, 1, 0], |at, pair| {
        pair[..8].copy_from_slice(&(0x1ffcu64 + at).to_le_bytes());
        pair[8..].copy_from_slice(&16u64.to_le_bytes());
        Ok(())
    })
    .map_err(|e| e.0)?
    .ok_or(106u32)?;
    let part = t.span(4096, true).map_err(|e| e.0)?.ok_or(107u32)?;
    if part.len != 4 || t.accept(part, 4) != Ok(None) || t.failure(Errno(3)) != Ok(4) {
        return Err(108);
    }
    Ok(())
}

fn sleep_entry() -> Result<(), u32> {
    use trames_kernel::{
        clock::sleep::{Clock, Sleep},
        user_access::Failure,
    };
    let before = arena::remaining();
    let mut sleep = Sleep::new(black_box(115), [1, 1, 0x2ff8, u64::MAX, 0, 0])?;
    if !matches!(
        sleep.progress(|at, out| {
            if at == 0x3000 {
                return Err(Failure::Page(at));
            }
            out.copy_from_slice(&7u64.to_le_bytes());
            Ok(())
        }),
        Err(Failure::Page(0x3000))
    ) {
        return Err(109);
    }
    let request = sleep
        .progress::<()>(|at, out| {
            if at != 0x3000 {
                return Err(Failure::Error(14));
            }
            out.fill(0);
            Ok(())
        })
        .map_err(|_| 110u32)?;
    if request.clock != Clock::Monotonic
        || request.remaining != 0
        || request.delay(|| core::time::Duration::from_secs(6))
            != core::time::Duration::from_secs(1)
        || arena::remaining() != before
    {
        return Err(111);
    }
    let mut left = trames_kernel::clock::sleep::Remainder::new(black_box(0x1ff8), request.value)
        .ok_or(112u32)?;
    if left.progress(|at, part| {
        if at == 0x2000 {
            return Err(Failure::Page(at));
        }
        if part != 7u64.to_le_bytes() {
            return Err(Failure::Error(14));
        }
        Ok(())
    }) != Err(0x2000)
    {
        return Err(113);
    }
    if left.progress::<()>(|at, part| {
        if at != 0x2000 || part != [0; 8] {
            return Err(Failure::Error(14));
        }
        Ok(())
    }) != Ok(4)
        || arena::remaining() != before
    {
        return Err(114);
    }
    Ok(())
}

fn accepted_wait() -> Result<(), u32> {
    use trames_kernel::sync::receipt::{Receipt, Retired, Source};
    #[derive(PartialEq)]
    struct Page(u32);
    impl Source for Page {
        type Target = u32;
        type Subscription = (u32, u32);
        fn subscribe(&self, target: &u32) -> (Self::Subscription, bool) {
            ((self.0, *target), false)
        }
        fn notify(_: &u32) {
            unreachable!()
        }
    }
    let before = arena::remaining();
    type Slot = Receipt<u32, Page, u32>;
    let slot = Gate::from(Slot::new(black_box(1)));
    let source = |n: &u32| Page(*n);
    Slot::bind(&slot, 2, source);
    let parked = Slot::run(&slot, source, Some(2), |page| {
        Slot::bind(&slot, black_box(3), source);
        *page += 1;
        None::<u32>
    });
    if parked != Ok(None) || slot.guard().subscription() != Some(&(2, 3)) {
        return Err(115);
    }
    let revoked = Slot::run(&slot, source, None, |page| {
        Slot::retire(&slot);
        Some(*page)
    });
    if revoked != Err(Retired) || !slot.guard().terminal() || arena::remaining() != before {
        return Err(116);
    }
    type Handoff = Receipt<u32, Page, core::convert::Infallible>;
    let owner = Gate::from(Handoff::new(black_box(8)));
    let wait = Handoff::consume(
        &owner,
        source,
        |page| {
            let _ = Handoff::bind_pending(&owner, 7, source);
            *page += 1;
            None::<u32>
        },
        |_| unreachable!(),
    );
    if wait != Ok(None) || owner.guard().subscription() != Some(&(9, 7)) {
        return Err(124);
    }
    let done = Handoff::consume(&owner, source, |page| Some(*page + 1), |_| unreachable!());
    if done != Ok(Some((9, 10)))
        || !owner.guard().terminal()
        || Handoff::bind_pending(&owner, 8, source).is_ok()
        || arena::remaining() != before
    {
        return Err(125);
    }
    Ok(())
}

fn restart_wait() -> Result<(), u32> {
    use trames_kernel::signal::{Action, Boundary, Disposition, Interrupted};
    let before = arena::remaining();
    for pending in [true, false] {
        let state = Boundary {
            committed: Boundary::io_committed(black_box(117), || black_box(pending)),
            ..Default::default()
        };
        for disposition in [Disposition::Stop, Disposition::Handler] {
            if Boundary::should_wake(black_box(disposition), || state, || false) == pending {
                return Err(167);
            }
        }
        if !Boundary::should_wake(Disposition::Handler, || state, || black_box(true)) {
            return Err(168);
        }
    }
    for (op, number) in [(128, 98), (137, 98), (0, 449), (0, 455)] {
        for timed in [false, true] {
            for restart in [false, true] {
                let action = Action {
                    flags: if restart { 0x1000_0000 } else { 0 },
                    ..Default::default()
                };
                let args = [black_box(0x1000), op, 1, 2, 3, 4];
                for result in [Err(4), Err(110), Ok(0)] {
                    let retry = Interrupted::futex(action, black_box(timed), black_box(result))
                        .restart_args(|| (black_box(number), args));
                    if retry
                        != (result == Err(4) && restart && (number != 98 || !timed)).then_some(args)
                    {
                        return Err(117);
                    }
                }
            }
        }
    }
    if arena::remaining() != before {
        return Err(118);
    }
    Ok(())
}

fn perf_import() -> Result<(), u32> {
    use trames_kernel::{
        perf::{Input, Scope, Target},
        user_access::{Failure, UserMemory},
    };
    const START: u64 = 0x1f68;
    struct Image(bool);
    impl UserMemory for Image {
        type Fault = ();
        fn load(&mut self, at: u64, out: &mut [u8]) -> Result<(), Failure<()>> {
            if !self.0 && at >= 0x2000 {
                return Err(Failure::Page(()));
            }
            if self.0 && at < 0x2000 {
                return Err(Failure::Error(14));
            }
            out.fill(0);
            for (i, byte) in out.iter_mut().enumerate() {
                *byte = match at - START + i as u64 {
                    0 => 1,
                    5 => 16,
                    8 => 6,
                    _ => 0,
                };
            }
            Ok(())
        }
        fn store(&mut self, _: u64, _: &[u8]) -> Result<(), Failure<()>> {
            Err(Failure::Error(14))
        }
    }
    let before = arena::remaining();
    let args = black_box([START, 7, 1, u64::MAX, 4, 0]);
    let mut input = Input::new(args);
    if !matches!(input.progress(&mut Image(false)), Err(Failure::Page(()))) {
        return Err(121);
    }
    let event = input.progress(&mut Image(true)).map_err(|_| 122u32)?;
    let scope = Scope::parse(args, 2)?;
    if event.into_fields().config != 6
        || scope.target != Target::Cgroup(7)
        || arena::remaining() != before
    {
        return Err(123);
    }
    Ok(())
}

fn late_registration() -> Result<(), u32> {
    use core::cell::Cell;
    use trames_kernel::sync::binding::Binding;
    struct Watch<'a>(&'a Cell<u32>, u32);
    impl Drop for Watch<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() | self.1);
        }
    }
    let before = arena::remaining();
    let retired = Cell::new(0);
    let gate = Gate::from(Binding::default());
    let late = Binding::bind(&gate, || {
        Binding::bind(&gate, || Some(Watch(&retired, black_box(2))));
        Some(Watch(&retired, black_box(1)))
    });
    if late || retired.get() != 1 {
        return Err(126);
    }
    drop(gate);
    if retired.get() != 3 || arena::remaining() != before {
        return Err(127);
    }
    Ok(())
}

fn signal_wait_copy() -> Result<(), u32> {
    use trames_kernel::{
        signal::{Delivery, Info, WaitOperation},
        user_access::{Failure, UserMemory},
    };
    struct Image {
        ready: bool,
        bytes: usize,
    }
    impl UserMemory for Image {
        type Fault = ();
        fn load(&mut self, at: u64, bytes: &mut [u8]) -> Result<(), Failure<()>> {
            if at != 0x1000 || self.ready {
                return Err(Failure::Error(14));
            }
            bytes.copy_from_slice(&(1u64 << 9).to_le_bytes());
            Ok(())
        }
        fn store(&mut self, at: u64, bytes: &[u8]) -> Result<(), Failure<()>> {
            if at != 0x1ff0 + self.bytes as u64 {
                return Err(Failure::Error(14));
            }
            if !self.ready && at == 0x2000 {
                return Err(Failure::Page(()));
            }
            if self.bytes == 0 && bytes[..4] != 10u32.to_le_bytes() {
                return Err(Failure::Error(22));
            }
            self.bytes += bytes.len();
            Ok(())
        }
    }
    let before = arena::remaining();
    let mut image = Image {
        ready: false,
        bytes: 0,
    };
    let mut wait = WaitOperation::<u32>::new(137, black_box([0x1000, 0x1ff0, 0, 8, 0, 0]));
    let mut selected = 0;
    let mut run = |image: &mut Image| {
        wait.progress(
            image,
            |_| None,
            |_| unreachable!(),
            |mask| {
                selected += 1;
                (mask == 1 << 9).then(|| (10, Delivery::<()>::unretained(Info::default())))
            },
            |pid| pid,
            |_| false,
        )
    };
    if run(&mut image) != Err(Failure::Page(())) || image.bytes != 16 {
        return Err(128);
    }
    image.ready = true;
    if run(&mut image) != Ok(Some(10))
        || run(&mut image) != Ok(Some(10))
        || selected != 1
        || image.bytes != 128
        || before != arena::remaining()
    {
        return Err(129);
    }
    Ok(())
}

fn signal_controls() -> Result<(), u32> {
    use core::cell::Cell;
    use trames_kernel::{
        rseq::RseqFor,
        signal::{
            send::{queued, SendInput},
            Action, AltStack, ControlOperation, Controls, MaskInput,
        },
        user_access::{Failure, UserMemory},
    };
    struct Owner(Cell<u64>);
    impl Controls for Owner {
        type Locks = Local;
        fn mask(&self, change: MaskInput) -> u64 {
            self.0.replace(change.apply(self.0.get()).unwrap())
        }
        fn pending(&self) -> u64 {
            unreachable!()
        }
        fn action(&self, _: usize, _: Option<Action>) -> Action {
            unreachable!()
        }
        fn stack(&self, _: u64, _: Option<AltStack>) -> Result<AltStack, u32> {
            unreachable!()
        }
        fn rseq(&self) -> &RseqFor<Local> {
            unreachable!()
        }
    }
    struct Image(bool);
    impl UserMemory for Image {
        type Fault = ();
        fn load(&mut self, at: u64, bytes: &mut [u8]) -> Result<(), Failure<()>> {
            if self.0 {
                return Err(Failure::Error(14));
            }
            bytes.fill(0);
            match at {
                0x1000 => bytes[0] = 8,
                0x1100 => bytes[8] = 10,
                _ => return Err(Failure::Error(14)),
            }
            Ok(())
        }
        fn store(&mut self, at: u64, bytes: &[u8]) -> Result<(), Failure<()>> {
            match (at, self.0) {
                (0x1ffc, false) if bytes == 4u32.to_le_bytes() => Ok(()),
                (0x2000, false) => Err(Failure::Page(())),
                (0x2000, true) if bytes == [0; 4] => Ok(()),
                _ => Err(Failure::Error(14)),
            }
        }
    }
    let before = arena::remaining();
    let owner = Owner(Cell::new(4));
    let mut op = ControlOperation::new(135, black_box([0, 0x1000, 0x1ffc, 8, 0, 0]), 0);
    if op.progress(&mut Image(false), &owner) != Err(Failure::Page(())) || owner.0.replace(32) != 12
    {
        return Err(130);
    }
    if op.progress(&mut Image(true), &owner) != Ok(()) || owner.0.get() != 32 {
        return Err(131);
    }
    let args = black_box([7, 8, 11, 0x1100, 0, 0]);
    let Some(user) = SendInput::new(240, args)
        .progress(&mut Image(false))
        .map_err(|_| 132u32)?
    else {
        return Err(133);
    };
    if user[0] != 11
        || queued(240, args, &user, || 8) != Ok((131, args))
        || arena::remaining() != before
    {
        return Err(134);
    }
    Ok(())
}

fn descriptor_status() -> Result<(), u32> {
    use core::cell::Cell;
    use trames_kernel::files::{
        status::control::{Change, Control, Resource, Transfer},
        Errno,
    };
    struct Open(Cell<u32>);
    impl Resource for Open {
        fn owner(&self) -> Result<(u32, u32), Errno> {
            Ok((2, self.0.get()))
        }
        fn change(&self, _: Change) -> Result<(), Errno> {
            unreachable!()
        }
        fn signal(&self) -> u32 {
            unreachable!()
        }
    }
    let before = arena::remaining();
    let open = Open(Cell::new(black_box(27)));
    let mut request = Control::ioctl(0x8903, 0x1ffe, true).map_err(|e| e.0)?;
    let mut stores = 0;
    let mut run = || {
        request.progress(&open, |at, transfer| {
            let Transfer::Scalar(bytes) = transfer else {
                return Err(135u32);
            };
            if at != 0x1ffe || i32::from_le_bytes(bytes) != -27 {
                return Err(136);
            }
            stores += 1;
            if stores == 1 {
                Err(14)
            } else {
                Ok(())
            }
        })
    };
    if run() != Err(14) {
        return Err(137);
    }
    open.0.set(9);
    if run() != Ok(Ok(0)) || run() != Ok(Ok(0)) || stores != 2 || arena::remaining() != before {
        return Err(138);
    }
    Ok(())
}

fn policy_and_timer() -> Result<(), u32> {
    use trames_kernel::{
        scheduling, timers,
        user_access::{Failure, UserMemory, WriteBack},
    };
    struct Image {
        resumed: bool,
        stores: u8,
    }
    impl UserMemory for Image {
        type Fault = ();
        fn load(&mut self, at: u64, b: &mut [u8]) -> Result<(), Failure<()>> {
            b.fill(0);
            match (self.resumed, at, b.len()) {
                (false, 0x1fc0, 4 | 48) => {
                    b[..4].copy_from_slice(&96u32.to_le_bytes());
                    if b.len() == 48 {
                        b[16] = 6;
                    }
                }
                (false, 0x1ff0, 16) => {}
                (false, 0x3ff0, 16) => b[8] = 5,
                (false, 0x2000 | 0x4000, _) => return Err(Failure::Page(())),
                (true, 0x2000, 32) => {}
                (true, 0x4000, 16) => b[8] = 2,
                _ => return Err(Failure::Error(14)),
            }
            Ok(())
        }
        fn store(&mut self, at: u64, b: &[u8]) -> Result<(), Failure<()>> {
            self.stores += 1;
            match (self.stores, at, b.len()) {
                (1, 0x5ff0, 16) if b[8] == 5 => Ok(()),
                (2, 0x6000, 16) => Err(Failure::Page(())),
                (3, 0x6000, 16) if b[8] == 2 => Ok(()),
                (4, 0x6ffe, 4) if b == 48u32.to_le_bytes() => Ok(()),
                _ => Err(Failure::Error(14)),
            }
        }
    }
    let before = arena::remaining();
    let mut mem = Image {
        resumed: false,
        stores: 0,
    };
    let mut policy = scheduling::Import::default();
    let a = black_box([0, 0x1fc0, 0, 0, 0, 0]);
    let mut timer = timers::Import::default();
    let b = black_box([0, 0, 0x3ff0, 0, 0, 0]);
    if !matches!(policy.progress(274, a, &mut mem), Err(Failure::Page(())))
        || !matches!(timer.progress(110, b, &mut mem), Err(Failure::Page(())))
    {
        return Err(139);
    }
    mem.resumed = true;
    if !matches!(policy.progress(274,a,&mut mem),Ok(scheduling::Input::Attribute(attr)) if attr.nice==Some(6))
    {
        return Err(140);
    }
    let Ok(timers::Input::Posix(Some(times))) = timer.progress(110, b, &mut mem) else {
        return Err(141);
    };
    let mut out = WriteBack::<32>::default();
    out.record(0x5ff0, &times.encode(false));
    if out.progress(&mut mem) != Err(Failure::Page(()))
        || out.progress(&mut mem).is_err()
        || out.progress(&mut mem).is_err()
    {
        return Err(142);
    }
    out.scalar(0x6ffe, &scheduling::FairAttr::SIZE.to_le_bytes());
    if out.progress(&mut mem).is_err() || mem.stores != 4 || arena::remaining() != before {
        return Err(143);
    }
    Ok(())
}

fn interval_expiration() -> Result<(), u32> {
    use trames_kernel::timers::{CpuIntervals, State, Times};
    let before = arena::remaining();
    let timers = CpuIntervals::<Gate<[State; 2]>>::default();
    let us = core::time::Duration::from_micros;
    let input = Times {
        interval: us(7),
        value: us(10),
    };
    timers.update(1, || us(0), Some(black_box(input)), false)?;
    if timers.charge(|| us(9)) != [false; 2]
        || timers.charge(|| us(26)) != [true, false]
        || timers.charge(|| us(26)) != [false; 2]
    {
        return Err(144);
    }
    let prior = timers.update(1, || us(26), Some(Times::default()), true)?;
    if timers.armed()
        || prior
            != Some(Times {
                interval: us(7),
                value: us(5),
            })
        || arena::remaining() != before
    {
        return Err(145);
    }
    Ok(())
}

fn cpu_sleep_wake() -> Result<(), u32> {
    use trames_kernel::timers::CpuWait;
    let ns = core::time::Duration::from_nanos;
    let first = Arc::new(1u32);
    let last = Arc::new(2u32);
    let before = arena::remaining();
    let wait = CpuWait::<Local, u32>::new(ns(1), ns(4), false)?;
    wait.bind(&first);
    let mut calls = 0;
    wait.expire(ns(4), |_| calls += 1);
    wait.bind(&last);
    wait.expire(black_box(ns(5)), |target| {
        assert!(!PREEMPT.disabled());
        if Arc::ptr_eq(target, &last) && wait.ready() {
            calls += 1;
        }
        wait.bind(&first);
    });
    wait.expire(ns(6), |_| calls += 1);
    if !wait.ready() || calls != 1 || arena::remaining() != before {
        return Err(146);
    }
    Ok(())
}

fn process_completion() -> Result<(), u32> {
    use trames_kernel::lifecycle::family::{Entry, Graph, Job, Membership, Process};
    struct Member(u32, core::cell::Cell<bool>);
    impl Job for Member {
        type Target = u32;
        fn job_ids(&self) -> (u32, u32) {
            (1, 1)
        }
        fn stopped(&self) -> bool {
            false
        }
        fn survivor(&self) -> Option<u32> {
            Some(self.0)
        }
        fn namespace_id(&self) -> u64 {
            2
        }
    }
    impl Membership for Member {
        type Control = u32;
        fn control(&self) -> u32 {
            self.0
        }
        fn namespace_init(&self) -> u32 {
            2
        }
        fn nested(&self) -> bool {
            true
        }
        fn terminate_namespace(&self) {
            self.1.set(true);
        }
        fn contains(&self, _: &Self) -> bool {
            true
        }
        fn adopter(&self) -> Option<(u32, u32)> {
            Some((self.0, self.0))
        }
    }
    let init = Arc::new(Process::new(black_box(2), ()));
    let child = Arc::new(Process::new(7, ()));
    let mut graph = Graph::default();
    drop(graph.bind(&init, Member(2, Default::default())));
    drop(graph.bind(&child, Member(7, Default::default())));
    graph.attach_parent(7, Some(&init));
    let exit = graph
        .retire(&init, |_, _, _| unreachable!())
        .ok_or(149u32)?;
    if exit.victims.len() != 1
        || !Arc::ptr_eq(&exit.victims[0].family, &child)
        || !graph.original(&init).ok_or(150u32)?.binding.1.get()
    {
        return Err(151);
    }
    let finish = |_: &Graph<Process, Member>, entry: &Entry<Process, Member>, status: i32| {
        entry.family.publish_status(status);
    };
    graph.complete_ready(&init, black_box(17), finish);
    if init.live() || init.status().is_some() {
        return Err(147);
    }
    graph
        .retire(&child, |_, _, _| unreachable!())
        .ok_or(152u32)?;
    graph.complete_ready(&child, 0, finish);
    if child.status() != Some(0) || init.status() != Some(17) || init.publish_status(19) {
        return Err(148);
    }
    Ok(())
}

fn reap_batch() -> Result<(), u32> {
    use trames_kernel::lifecycle::wait::exit::Batch;
    let before = arena::remaining();
    let mut pending = Batch::default();
    pending.append(black_box(0u32));
    if arena::remaining() != before {
        return Err(153);
    }
    for index in 1..256 {
        pending.append(index);
    }
    let mut next = 0;
    let mut ordered = true;
    let callbacks = pending.take().ok_or(154u32)?;
    let before = arena::remaining();
    callbacks.drain(|n| {
        ordered &= n == next;
        next += 1;
    });
    if !ordered || next != 256 || pending.take().is_some() || arena::remaining() != before {
        return Err(155);
    }
    Ok(())
}

fn pidfd_wait() -> Result<(), u32> {
    use trames_kernel::{
        files::pid::descriptor::{Descriptor, WaitKey},
        lifecycle::wait::{Record, Wait},
    };
    let before = arena::remaining();
    let key = WaitKey::fresh();
    let fd = Descriptor::new(42, key, false, false);
    let request = Wait::parse(1, 95, [3, 9, 0, 4, 0, 0], |_| Ok((fd.pid, fd.key, false)))?;
    let mut child = Record {
        id: black_box(42),
        pidfd_key: Some(key),
        ..Record::default()
    };
    if !request.matches(&child, |n| n, 1) || !fd.publish(false) || fd.poll(1).0 != 1 {
        return Err(156);
    }
    child.pidfd_key = Some(WaitKey::fresh());
    if request.matches(&child, |n| n, 1)
        || !fd.publish(true)
        || fd.publish(false)
        || fd.poll(1).0 != 0x11
        || before != arena::remaining()
    {
        return Err(157);
    }
    let mut family = trames_kernel::lifecycle::members::Members::default();
    let sibling = Arc::new(41);
    let original = Arc::new(42);
    family.attach(41, &sibling);
    family.attach(42, &original);
    let before = arena::remaining();
    let mut targets = request.candidates(&family, |_| unreachable!());
    if targets.next().as_deref() != Some(&42)
        || targets.next().is_some()
        || before != arena::remaining()
    {
        return Err(158);
    }
    Ok(())
}

fn child_copy() -> Result<(), u32> {
    use trames_kernel::{
        lifecycle::wait::{call::Call, output::Output, Wait},
        user_access::Failure,
    };
    let args = [0, 0, 8, 4, 0, 0];
    let request = Wait::parse(1, 95, args, |_| unreachable!())?;
    let mut call = Call::accepted(request);
    let mut bytes = [0xff; 40];
    let mut memory = HandlerMemory {
        bytes: &mut bytes,
        blocked: black_box(24),
    };
    let before = arena::remaining();
    if call.check(|| 17u32, |_, _| None, &mut memory).is_some() || !call.interruptible() {
        return Err(159);
    }
    let result = call.check(
        || unreachable!(),
        |group, wait| {
            assert_eq!(*group, 17);
            Some(Output::empty(wait.number, wait.args, Err(10)))
        },
        &mut memory,
    );
    if result != Some(Err(Failure::Page(24))) || call.waiting().is_some() || call.interruptible() {
        return Err(160);
    }
    memory.bytes[8] = black_box(99);
    memory.blocked = 0;
    if call.interrupt(&mut memory) != Err(Failure::Error(10))
        || memory.bytes[8] != 99
        || memory.bytes[24] != 0
        || call.arguments() != args
        || arena::remaining() != before
    {
        return Err(161);
    }
    Ok(())
}

fn group_exit() -> Result<(), u32> {
    use trames_kernel::{
        lifecycle::{
            group::{Execution, Participant, TaskGroup, Termination},
            Task,
        },
        usage::IoUsage,
    };
    struct Thread(u32, Execution<(), u32>);
    impl Task for Thread {
        fn tid(&self) -> u32 {
            self.0
        }
        fn tgid(&self) -> u32 {
            3
        }
        fn live(&self) -> bool {
            true
        }
        fn kill_pending(&self) -> bool {
            false
        }
    }
    impl Participant for Thread {
        type Wait = ();
        type Interrupt = u32;
        fn execution(&self) -> &Execution<(), u32> {
            &self.1
        }
        fn cpu_time(&self) -> core::time::Duration {
            core::time::Duration::ZERO
        }
        fn io_usage(&self) -> IoUsage {
            IoUsage::default()
        }
    }
    let task = Arc::new(Thread(black_box(4), Default::default()));
    let mut group = TaskGroup::<Thread>::default();
    let termination = Termination::default();
    group.register(&task, 4);
    task.1.enter(None).map_err(|_| 162u32)?;
    task.1.bind_interrupt(23).map_err(|_| 162u32)?;
    group.register(&task, 3);
    let before = arena::remaining();
    if task.1.quiescent() || task.1.interrupt_target() != Some(23) {
        return Err(163);
    }
    let (status, targets) = group.request_exit(&termination, black_box(-1));
    if status != -1
        || termination.pending() != Some(-1)
        || group.request_exit(&termination, 9).1.is_some()
    {
        return Err(164);
    }
    let order = core::cell::Cell::new(0u32);
    targets.ok_or(165u32)?.deliver(
        |interrupt| order.set(interrupt),
        || order.set(order.get() * 10),
        |member| order.set(order.get() + member.tid()),
    );
    if order.get() != 234 || arena::remaining() != before {
        return Err(166);
    }
    Ok(())
}

fn hash_tables() -> Result<(), u32> {
    use core::{hash::BuildHasher, net::SocketAddr};
    use trames_kernel::{
        collections::{HashMap, HashSet},
        flows::{Flows, Tuple},
        hash,
    };
    if hash::initialize([13; 16]) {
        return Err(246);
    }
    let mut table = HashMap::default();
    let mut set = HashSet::default();
    table.try_reserve(2).map_err(|_| 247u32)?;
    let addr = black_box(0xff00_u64);
    if !set.insert(addr)
        || set.insert(addr)
        || table.insert(addr, 1).is_some()
        || table.entry(addr).or_insert(2) != &1
        || table.hasher().hash_one(addr) == set.hasher().hash_one(addr)
        || table.remove(&addr) != Some(1)
        || !set.remove(&addr)
    {
        return Err(247);
    }
    let tuple = Tuple {
        source: SocketAddr::from(([10, 0, 0, 2], 42)),
        destination: SocketAddr::from(([198, 51, 100, 1], 443)),
    };
    let mut live = Flows::default();
    let slot = live.insert(1, tuple, 7);
    if live.find(1, tuple) != Some(slot)
        || live.remove(slot) != 7
        || live.insert(2, tuple, 8) != slot
        || live.find(1, tuple).is_some()
        || live[slot] != 8
    {
        return Err(248);
    }
    Ok(())
}

fn mapping_completion() {
    use core::sync::atomic::AtomicU64;
    use trames_shared::{IoSignal, IoWake, ResourceWait};
    struct Task;
    impl IoWake for Task {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            assert!(!PREEMPT.disabled());
        }
    }
    let task: Arc<dyn IoWake> = Arc::new(Task);
    let signal = IoSignal::new(42, Arc::downgrade(&task));
    let gate = trames_shared::access::Gate::<false>::default();
    let read = gate.enter().unwrap();
    let nested = gate.try_read().unwrap();
    assert!(gate.write().is_none());
    drop((nested, read));
    let writer = gate.write().unwrap();
    let listener = gate.subscribe(&signal);
    assert!(!gate.ready());
    assert!(gate.enter().is_none());
    drop(writer);
    assert!(signal.ready() && gate.ready());
    drop(listener);
    signal.reset();

    let mapping = domain::Publication::default();
    let epoch = AtomicU64::new(0);
    let reader = mapping.register(&epoch);
    let idle = mapping.register(&epoch);
    assert!(!mapping.advance_unobserved(&epoch));
    mapping.park(&idle, &epoch);
    let owner = Arc::new(5u64);
    let weak = Arc::downgrade(&owner);
    let target = mapping.publish(&epoch, 4096..8192, alloc::vec![owner]);
    assert_eq!(mapping.since(0, target).unwrap()[0], 4096..8192);
    let wait = mapping.completion(target).unwrap();
    let subscription = wait.subscribe(&signal);
    mapping.reclaim();
    assert!(!wait.ready() && weak.upgrade().is_some());
    signal.reset();
    reader.acknowledge(target);
    mapping.reclaim();
    assert!(signal.ready() && wait.ready() && weak.upgrade().is_none());
    drop(subscription);
    mapping.activate(&idle, &epoch);
    assert_eq!(idle.epoch(), target);
    let next = mapping.publish(&epoch, 8192..12288, Vec::new());
    let pending = mapping.completion(next).unwrap();
    mapping.unregister(&reader);
    assert!(!pending.ready());
    mapping.unregister(&idle);
    assert!(pending.ready());
    assert!(mapping.advance_unobserved(&epoch));
    assert_eq!(epoch.load(Relaxed), next + 1);
}

fn pending_faults() {
    use pending::Pending;
    use trames_shared::state::Catalog;
    let state = Catalog::<Pending<u64>>::default();
    let first = Arc::new(10);
    let second = Arc::new(20);
    let third = Arc::new(30);
    let ticket = state.edit(|s| s.submit(1, 5, &first));
    state.edit(|s| s.submit(1, 5, &second));
    state.edit(|s| s.submit(3, 9, &third));
    assert!(state.inspect(|s| s.ready(5)));
    state.edit(|s| s.cancel(1, 5, ticket));
    assert_eq!(state.inspect(|s| s.first(1)), Some(second.clone()));
    assert_eq!(state.edit(|s| s.read(9, 1)), alloc::vec![third]);
    assert!(state.edit(|s| s.resolve(1, 2, None, false)).is_empty());
    assert!(!state.inspect(|s| s.ready(5)));
    assert!(state.edit(|s| s.resolve(1, 2, Some(9), true)).is_empty());
    let waking = state.edit(|s| s.resolve(1, 2, Some(5), true));
    assert_eq!(waking.len(), 1);
    assert_eq!(waking[0].upgrade(), Some(second));
    assert_eq!(state.edit(|s| s.resolve(0, 4, None, true)).len(), 1);
}

fn page_publication() {
    use trames_execution::memory::dirty::DirtyPages;
    use trames_shared::{memory::SparsePages, state::Catalog};
    use writers::{Clock, PageWriters, Publication, Replay};
    // A nested publisher wins the first attempt. Retrying must preserve it.
    let versions = Catalog::<u64>::default();
    versions.edit(|n| {
        if *n == 0 {
            versions.edit(|other| *other = 2);
        }
        *n += 1;
    });
    assert_eq!(versions.inspect(|n| *n), 3);
    let pages = SparsePages::new(u64::MAX);
    let page = pages.resolve(1 << 40, PageWriters::default).unwrap();
    let alias = pages.get(1 << 40).unwrap();
    let a = Arc::new(Clock::default());
    let b = Arc::new(Clock::default());
    let journal = Arc::new(DirtyPages::new(128));
    assert_eq!(a.entry.load(Relaxed), 0);
    assert!(!page.bind(&a, 65, true));
    assert!(alias.bind(&a, 7, true));
    assert!(!page.bind(&b, 18, true));
    a.sequence.fetch_add(3, Relaxed);
    b.sequence.fetch_add(2, Relaxed);
    drop(a.publication.replace(Publication {
        journal: Arc::downgrade(&journal),
        replay: Some(Arc::new(Replay {
            stamp: 7,
            schema: (8, 9),
            words: alloc::vec![(1, 2)].into_boxed_slice(),
        })),
    }));
    let batch = a.publication.with(|p| p.replay.clone()).unwrap();
    assert_eq!((batch.stamp, batch.schema), (7, (8, 9)));
    for &(word, bits) in &batch.words {
        journal.arm_word(word, bits);
    }
    assert!(!page.pending());
    assert!(alias.unbind(&a, 7, true));
    assert!(page.pending());
    assert_eq!(alias.revision(), 5);
    assert!(!alias.unbind(&a, 65, true));
    assert!(page.pending());
    drop(journal);
    assert!(!page.pending());
    a.sequence.fetch_add(10, Relaxed);
    assert!(!page.unbind(&b, 18, true));
    assert_eq!(page.revision(), 5);
    page.enqueue();
    alias.enqueue();
    assert!(page.dequeue() && page.pending());
    assert!(!alias.dequeue() && !page.pending());
}

fn retained_layout() {
    use region_layout::{Mapping, MappingFileInfo, MappingRoot, Origin, RegionLayout};
    use trames_execution::memory::Permissions;
    use trames_shared::state::SingleWriter;
    let layout = SingleWriter::new(RegionLayout::default());
    layout.edit(|mm| {
        mm.revision = 1;
        mm.replace(0x1000, 0x9000, Some(Permissions::RW));
        for (i, origin) in [
            Origin::Stack,
            Origin::Vdso,
            Origin::Vvar,
            Origin::SharedAnon(8, Some(PAGE_SIZE)),
            Origin::Other,
        ]
        .into_iter()
        .enumerate()
        {
            let base = 0x1000 + (i as u64) * 4096;
            mm.origins.insert(
                base,
                Mapping {
                    origin,
                    shared: i == 3,
                    ..Mapping::private(base + 4096)
                },
            );
        }
        mm.origins.insert(
            0x6000,
            Mapping {
                origin: Origin::File(MappingFileInfo {
                    device: 1,
                    inode: 9,
                    path: Arc::from(&b"/root/data"[..]),
                    path_mount: Some(1),
                }),
                offset: 0x1000,
                ..Mapping::private(0x9000)
            },
        );
    });
    let kept = layout.read();
    assert!(kept.image.is_none());
    assert!(matches!(
        kept.futex_backing(0x4004),
        Ok(region_layout::FutexBacking::Shmem(8, 0))
    ));
    assert_eq!(kept.vm_sizes().stack, 4096);
    assert!(kept.origins.vvar_at(0x3001));
    let rights = [(0x7000, 0x8000, Some(Permissions::R))];
    assert!(!kept.admits(7, &rights, 0, |_| {}));
    assert!(kept.admits(8, &rights, 0, |_| {}));
    let before = kept.maps(Some(0x1000));
    let root = MappingRoot {
        mount: 1,
        path: Arc::from(&b"/root"[..]),
    };
    layout.edit(|mm| {
        assert!(!PREEMPT.disabled());
        let moved = mm.origins.moved(0x7000, 4096, 0xa000, 8192);
        mm.replace(0x7000, 0x8000, None);
        mm.replace(0xa000, 0xc000, Some(Permissions::R));
        mm.origins.extend(moved);
        mm.revision += 1;
    });
    let current = layout.read();
    assert_eq!(current.revision, 2);
    assert_eq!(current.origins.spans().get(&0xa000).unwrap().offset, 0x2000);
    assert_eq!(current.origins.spans().get(&0x8000).unwrap().offset, 0x3000);
    assert_eq!(current.index.at(0x7000), None);
    let text = current.describe_maps(None, true, Some(&root), |_, _, _, _, _| {});
    let rendered = core::str::from_utf8(&text).unwrap();
    assert!(rendered.contains("/data") && !rendered.contains("/root/data"));
    assert_eq!(kept.revision, 1);
    assert_eq!(kept.maps(Some(0x1000)), before);
    assert_eq!(kept.index.at(0x7000), Some(Permissions::RW));
}

fn interval_index() -> Result<(), u32> {
    use trames_kernel::intervals::{Ranges, Regions};
    let end = black_box(1_u64 << 40);
    let mut layout = Regions::default();
    layout.replace(0, end, Some(0u8));
    let edits = [(4096, 8192, Some(3)), (8192, 12288, None)];
    if layout.projected_count(&edits) != 3 {
        return Err(159);
    }
    for (lo, hi, perm) in edits {
        layout.replace(lo, hi, perm);
    }
    let mut original = Ranges::default();
    original.insert(0, end);
    let reader = original.clone();
    original.remove(4096, 12288);
    if layout.covered(0, end) != end - 4096
        || layout.count() != 3
        || layout.at(8192).is_some()
        || !reader.contains(4096)
        || !original.contains(end - 1)
        || original.contains(4096)
        || !original.pieces(0, end).eq([(0, 4096), (12288, end)])
    {
        return Err(160);
    }
    Ok(())
}

fn diagnostics() -> Result<(), u32> {
    use trames_kernel::{
        diagnostics::JOURNAL,
        execution::budget::{Budget, UNLIMITED},
        syscall_trace::Trace,
    };
    let budget = Budget::new(Budget::after(black_box(UNLIMITED), 13_000_000));
    let chunk = budget.claim(65536).ok_or(161u32)?;
    budget.refund(chunk - 1);
    if budget.available() != UNLIMITED || budget.precise() {
        return Err(161);
    }
    let mut trace = Trace::default();
    trace.enable(true);
    trace.observe_entry();
    trace.begin(black_box(42), 63, [7; 6]);
    trace.suspend();
    trace.suspend();
    trace.begin(42, 999, [0; 6]);
    trace.record((-4i64) as u64);
    trace.replaced();
    if trace.take_return(|| false) || !trace.take_return(|| true) || trace.take_return(|| true) {
        return Err(162);
    }
    if trace.retained_number() != Some(63) {
        return Err(163);
    }
    trace.flush();
    trames_kernel::eprintln!("completed pid {}", black_box(42));
    let expected = [
        "trames pid 42 syscall 63(0x7, 0x7, 0x7, 0x7, 0x7, 0x7) = suspended/replaced\n",
        "trames pid 42 syscall 63(0x7, 0x7, 0x7, 0x7, 0x7, 0x7) = -4\n",
        "completed pid 42\n",
    ];
    let mut count = 0;
    JOURNAL.drain(|r| {
        if !r.truncated && expected.get(count) == Some(&r.text()) && r.sequence == count as u64 {
            count += 1;
        }
    });
    if count != expected.len() || JOURNAL.lost() != 0 || trace.retained_number().is_some() {
        return Err(164);
    }
    Ok(())
}

fn file_position() {
    use position::{FilePosition, Seek};
    use trames_shared::{IoSignal, IoWake};
    struct Task;
    impl IoWake for Task {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            assert!(!PREEMPT.disabled());
        }
    }
    let file = Arc::new(FilePosition::default());
    let duplicate = file.clone();
    let task: Arc<dyn IoWake> = Arc::new(Task);
    let signal = IoSignal::new(7, Arc::downgrade(&task));
    let before = arena::remaining();
    let mut guard = file.acquire().unwrap();
    assert_eq!(guard.seek(Seek::File, 32, -4, 2), Ok(28));
    assert_eq!(guard.seek(Seek::File, 32, 32, 4), Err(Errno(6)));
    assert_eq!(guard.seek(Seek::Basic, 0, -1, 0), Err(Errno(22)));
    assert_eq!(duplicate.snapshot(), 0);
    assert!(duplicate.try_acquire().is_none());
    assert!(duplicate.begin_write(Some(9)).unwrap().1.is_none());
    assert_eq!(before, arena::remaining());
    let scope = resource_io::Scope::enter();
    assert!(matches!(duplicate.acquire(), Err(Errno(11))));
    let wait = scope.finish().unwrap().wait;
    assert!(!wait.ready());
    let _sub = duplicate.subscribe_pending(&signal);
    drop(guard);
    assert!(wait.ready() && signal.ready());
    assert_eq!(file.snapshot(), 28);
    signal.reset();
    let (at, state) = file.begin_write(None).unwrap();
    let receipt = file.written(state.unwrap(), at + 3, true).unwrap();
    assert!(duplicate.busy() && !signal.ready());
    assert!(matches!(duplicate.acquire(), Err(Errno(11))));
    drop(receipt);
    assert!(signal.ready() && !file.busy());
    assert_eq!(file.snapshot(), 28);
    let state = file.acquire().unwrap();
    file.written(state, 30, true).unwrap().complete();
    assert_eq!(file.snapshot(), 30);
    let mut state = file.try_acquire().unwrap();
    assert_eq!(state.reserve(), Some(30));
    drop(state);
    duplicate.finish(Some(31));
    assert_eq!(file.snapshot(), 31);
    let mut state = file.acquire().unwrap();
    state.value = 32;
    duplicate.publish(36);
    assert_eq!(file.snapshot(), 31);
    drop(state);
    assert_eq!(file.snapshot(), 36);
    duplicate.publish(42);
    let state = file.acquire().unwrap();
    assert_eq!(state.value, 42);
    assert!(file.written(state, 43, false).is_none());
    assert_eq!(file.snapshot(), 43);
}

fn pty_registry() {
    use alloc::sync::Arc;
    use devpts::Setting::*;
    use pty_registry::{Number, Numbers, Registry};
    let registry = Arc::new(Registry::<u32>::default());
    let pair = Arc::new(13);
    registry.embed(&pair);
    let ticket = registry.reserve().unwrap();
    assert!(registry.get(ticket.id).is_none());
    ticket.publish(&pair);
    assert_eq!(registry.live().len(), 2);
    let limits = &registry.limits;
    limits.write(Max, b"3", 0).unwrap();
    let pool = Arc::new(Numbers::default());
    let first = pool.allocate(limits.acquire(true).unwrap(), 1).unwrap();
    assert_eq!(first.value, 0);
    assert!(pool.allocate(limits.acquire(true).unwrap(), 1).is_none());
    assert_eq!(limits.read(Count), 1);
    let second = Number::compatibility(limits.acquire(true).unwrap(), ticket.id);
    assert!(limits.acquire(true).is_err());
    drop((first, second, ticket));
    assert_eq!(limits.read(Count), 0);
    assert_eq!(registry.live().len(), 1);
    assert_eq!(registry.reserve().unwrap().id, 1);
}
fn overlay_copies() {
    use alloc::sync::Arc;
    let table = overlay_copies::Copies::<u32>::default();
    table.register(13);
    table.register(14);
    let winner = Arc::new(1);
    let loser = Arc::new(2);
    let accepted = table
        .acquire(13, || {
            table.acquire(13, || winner.clone()).unwrap();
            loser.clone()
        })
        .unwrap();
    assert!(Arc::ptr_eq(&accepted, &winner));
    table.finish(13, &Arc::downgrade(&loser), false);
    assert_eq!(*table.acquire(13, || panic!()).unwrap(), 1);
    table.finish(13, &Arc::downgrade(&winner), true);
    let first = table.dirty();
    assert!(!table.lower(13) && first.contains(&13));
    let pending = table.acquire(14, || loser.clone()).unwrap();
    table.finish(14, &Arc::downgrade(&pending), false);
    let retry = table.acquire(14, || winner.clone()).unwrap();
    table.finish(14, &Arc::downgrade(&retry), true);
    table.checkpoint(Some(&[13, 14].into_iter().collect()), &first);
    assert!(table.dirty().iter().copied().eq([14]));
    // A complete concurrent installation between lookup and claim must
    // not repeat any copy or provider effects.
    table.register(15);
    assert!(table
        .acquire(15, || {
            let own = table.acquire(15, || winner.clone()).unwrap();
            table.finish(15, &Arc::downgrade(&own), true);
            loser.clone()
        })
        .is_none());
}
fn fs_registry() {
    use core::cell::Cell;
    use trames_shared::state::Slot;
    type Context = fs_registry::Member<Slot<u64>, u64>;
    fn copy(value: &Slot<u64>, pending: &[&u64]) -> Slot<u64> {
        assert!(!PREEMPT.disabled());
        Slot::new(pending.iter().fold(value.get(), |v, delta| v + **delta))
    }
    let root = Context::new(Slot::new(1));
    let child = root.fork(copy);
    let observed = Cell::new(0);
    root.visit(4, |value, delta, mark| {
        if observed.get() == 0 {
            let late = child.fork(copy);
            assert_eq!(late.value.get(), 5);
            assert_eq!(late.fork(copy).value.get(), 5);
            assert_eq!(child.value.get(), 1);
        }
        value.with(|x| {
            *x += delta;
            mark.complete();
        });
        observed.set(observed.get() + 1);
        assert_eq!(root.fork(copy).value.get(), 5);
    });
    assert_eq!(observed.get(), 2);
    drop(child);
    // Finish an entire pivot between source capture and registration.
    // Registration must reject this stale candidate and retry once.
    let samples = Cell::new(0);
    let fork = root.fork(|value, pending| {
        let next = copy(value, pending);
        if samples.replace(samples.get() + 1) == 0 {
            root.visit(8, |current, delta, mark| {
                observed.set(observed.get() + 1);
                current.with(|v| {
                    *v += delta;
                    mark.complete();
                });
            });
        }
        next
    });
    assert_eq!(observed.get(), 3);
    assert_eq!(samples.get(), 2);
    assert_eq!(fork.value.get(), 13);
}

fn mount_publication() {
    let pool = mount_groups::Groups::default();
    let peer = pool.allocate().unwrap();
    let slave = peer.clone();
    let id = peer.id;
    drop(peer);
    let another = pool.allocate().unwrap();
    assert_ne!(another.id, id);
    drop(slave);
    let reused = pool.allocate().unwrap();
    assert_eq!(reused.id, id);
    assert_ne!(reused, mount_groups::Groups::default().allocate().unwrap());

    let drafts = mount_publication::Drafts::default();
    let admin = Arc::new(operation::Gate::default());
    let key = (7, Arc::as_ptr(&admin) as usize);
    let first = drafts.begin(&admin, alloc::vec![7, 8]);
    let second = drafts.begin(&admin, alloc::vec![7]);
    assert_eq!(drafts.observe(|v| v.get(&key).unwrap().1), 2);
    drop(first);
    let scans = core::cell::Cell::new(0);
    drafts.observe(|version| {
        assert!(!PREEMPT.disabled());
        assert_eq!(version.len(), 1);
        assert_eq!(version.get(&key).unwrap().1, 1);
        if scans.replace(scans.get() + 1) == 0 {
            drop(drafts.begin(&admin, alloc::vec![9]));
        }
    });
    assert_eq!(scans.get(), 2);
    drop(admin);
    assert!(drafts.observe(|v| v.get(&key).unwrap().0.upgrade().is_none()));
    drop(second);
    assert!(drafts.observe(|v| v.is_empty()));
}

fn store_transactions() {
    let checkpoint = Arc::new(objects::Checkpoint::<usize>::default());
    let before = arena::remaining();
    let mut writer = checkpoint.acquire().unwrap();
    assert_eq!(before, arena::remaining());
    *writer = Some(7);
    let scope = resource_io::Scope::enter();
    assert!(matches!(checkpoint.acquire(), Err(Errno(11))));
    let wait = scope.finish().unwrap().wait;
    let nested = checkpoint.clone();
    checkpoint.finish(move |state| {
        assert_eq!(state.take(), Some(8));
        assert!(!PREEMPT.disabled());
        *state = Some(9);
        nested.finish(|state| {
            assert_eq!(state.take(), Some(10));
            *state = Some(11);
        });
    });
    let observed = wait.clone();
    checkpoint.finish(move |state| {
        assert!(!observed.ready() && !PREEMPT.disabled());
        assert_eq!(state.take(), Some(9));
        *state = Some(10);
    });
    *writer = Some(8);
    drop(writer);
    assert!(wait.ready());
    assert_eq!(*checkpoint.acquire().unwrap(), Some(11));
    checkpoint.finish(|state| assert_eq!(state.take(), Some(11)));
    assert!(checkpoint.acquire().unwrap().is_none());

    let objects = objects::Objects::default();
    let file = Arc::new(7u8);
    objects.register(1, &file);
    let files = objects.files();
    drop(file);
    assert_eq!(*files[0], 7);
    drop(files);
    assert!(objects.files().is_empty());
    objects.retire(1);
    assert_eq!(objects.sweep(|_| Err(Errno(5))), Err(Errno(5)));
    assert!(objects.contains(1));
    objects
        .sweep(|id| {
            assert!(!PREEMPT.disabled());
            assert_eq!(id, 1);
            objects.retire(2);
            Ok(())
        })
        .unwrap();
    objects.reclaim(1, |_| panic!()).unwrap();
    assert!(objects.contains(2));
    objects.reclaim(2, |_| Ok(())).unwrap();
    assert!(!objects.pending());
}

fn file_bytes() {
    use trames_shared::{IoSignal, IoWake};
    struct Task;
    impl IoWake for Task {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            assert!(!PREEMPT.disabled());
        }
    }
    let mut data = resource_io::Data::new(Vec::new());
    data.get_mut().push(41u8);
    let task: Arc<dyn IoWake> = Arc::new(Task);
    let signal = IoSignal::new(71, Arc::downgrade(&task));
    let before = arena::remaining();
    let a = data.read().unwrap();
    let b = data.try_read().unwrap();
    assert!(data.try_write().is_none() && !PREEMPT.disabled());
    assert_eq!(arena::remaining(), before);
    let scope = resource_io::Scope::enter();
    assert!(matches!(data.write(), Err(Errno(11))));
    let pending = scope.finish().unwrap();
    assert_eq!(pending.progress, 0);
    let wait = pending.wait;
    let _watch = wait.subscribe(&signal);
    drop(a);
    assert!(!signal.ready() && !wait.ready());
    drop(b);
    assert!(signal.ready() && wait.ready());
    signal.reset();
    let mut w = data.admit_write().ok().unwrap();
    assert!(data.try_read().is_none());
    w.push(42);
    let scope = resource_io::Scope::enter();
    assert!(matches!(data.read(), Err(Errno(11))));
    let reader = scope.finish().unwrap().wait;
    assert!(!reader.ready());
    let blocked = data.admit_write().err().unwrap();
    assert!(!blocked.ready());
    drop(w);
    let _late = reader.subscribe(&signal);
    assert!(reader.ready() && signal.ready() && blocked.ready());
    assert_eq!(&*data.read().unwrap(), &[41, 42]);
}
