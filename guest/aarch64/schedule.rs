// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-vCPU cooperative scheduling. Returns to assembly separate dispatch
//! from task transfer. No pointer into an EL1 frame survives that transfer.
use super::{finish, finish_group, memory, Frame, PREEMPT};
use core::cell::{Cell, RefCell};
use trames_execution::{Aarch64Abi, CloneRegisters, SyscallEntry, ThreadAddresses};
use trames_kernel::{
    futex::{
        entry::legacy::wake_parameters,
        queue::{bounded::Bucket, shard, Key as WordKey, SHARDS},
        resolve_key, WaitRequest,
    },
    identity::TaskIds,
};

#[path = "../common/queue.rs"]
mod queue;
use queue::{Departure, Key, Queue, Saved, State, TASKS};

struct Local<T>(T);
// SAFETY: one CPU, all asynchronous exceptions masked. No reentrant
// dispatch. Local borrows are dropped before returning to assembly.
unsafe impl<T> Sync for Local<T> {}
static ACTIVE: Local<Cell<Key>> = Local(Cell::new(Key::INITIAL));
static QUEUE: Local<RefCell<Option<Queue>>> = Local(RefCell::new(None));
type Waiters = Bucket<Key, TASKS>;
static WAITERS: [Local<RefCell<Waiters>>; SHARDS] =
    [const { Local(RefCell::new(Waiters::EMPTY)) }; SHARDS];

#[repr(u32)]
#[derive(PartialEq, Eq)]
pub enum Action {
    Return = 0,
    Yield,
    Park,
    Exit,
}

#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct Vectors {
    lanes: [u64; 64],
    fpcr: u64,
    fpsr: u64,
}
const _: () = assert!(size_of::<Vectors>() == 528);
#[cfg(not(kernel_simd))]
unsafe extern "C" {
    fn snapshot_fp(out: *mut Vectors);
    fn resume_fp(input: *const Vectors);
}

struct Slot {
    addresses: Option<ThreadAddresses>,
    saved: Option<(u32, Frame)>,
    fp: Vectors,
}
static SLOTS: [Local<RefCell<Slot>>; TASKS] = [const {
    Local(RefCell::new(Slot {
        addresses: None,
        saved: None,
        fp: Vectors {
            lanes: [0; 64],
            fpcr: 0,
            fpsr: 0,
        },
    }))
}; TASKS];

fn save(task: Key, frame: Frame, _image: *const Vectors) -> Saved {
    let mut slot = SLOTS[task.slot].0.borrow_mut();
    assert!(slot.saved.is_none());
    // SAFETY: B passes the fully initialized entry image. In A the
    // softfloat kernel leaves the live user lanes untouched.
    unsafe {
        #[cfg(kernel_simd)]
        {
            slot.fp = _image.read();
        }
        #[cfg(not(kernel_simd))]
        snapshot_fp(&mut slot.fp);
    }
    slot.saved = Some((task.tid, frame));
    Saved(task)
}

pub fn current() -> TaskIds {
    TaskIds {
        tgid: 1,
        tid: ACTIVE.0.get().tid,
    }
}

impl CloneRegisters for Frame {
    type Abi = Aarch64Abi;
    fn child_return_zero(&mut self) {
        self.x[0] = 0;
    }
    fn set_child_stack(&mut self, stack: u64) {
        self.sp = stack;
    }
    fn set_child_tls(&mut self, tls: u64) {
        self.tls = tls;
    }
}

pub fn clone_thread(
    entry: SyscallEntry<Aarch64Abi>,
    frame: &Frame,
    image: *const Vectors,
) -> Result<u64, u32> {
    let plan = queue::thread(entry)?;
    let task = QUEUE
        .0
        .borrow_mut()
        .get_or_insert_with(Queue::default)
        .reserve()
        .ok_or(11u32)?;
    for address in [plan.parent_tid, plan.child_tid].into_iter().flatten() {
        memory::store_tid(address, task.tid);
    }
    let mut child = *frame;
    plan.start.apply(&mut child);
    SLOTS[task.slot].0.borrow_mut().addresses = Some(ThreadAddresses::new(plan.clear_tid));
    let Saved(task) = save(task, child, image);
    QUEUE
        .0
        .borrow_mut()
        .as_mut()
        .unwrap()
        .enqueue(task, State::Starting);
    record(0);
    Ok(u64::from(task.tid))
}

pub fn set_tid_address(address: u64) -> u64 {
    let task = ACTIVE.0.get();
    SLOTS[task.slot]
        .0
        .borrow_mut()
        .addresses
        .get_or_insert_with(ThreadAddresses::default)
        .set_clear_tid(address);
    u64::from(task.tid)
}

pub fn retire() {
    let address = SLOTS[ACTIVE.0.get().slot]
        .0
        .borrow_mut()
        .addresses
        .take()
        .map_or(0, |a| a.take_clear_tid());
    if address != 0 && memory::store_tid(address, 0) {
        wake(key(address, false).unwrap(), 1, u32::MAX);
    }
    record(4);
}

fn key(address: u64, private: bool) -> Result<WordKey, u32> {
    // Anonymous mappings only. No shared file owner to substitute.
    resolve_key(1, address, private, |_| Ok(None), || 14u32)
}

pub fn futex(args: [u64; 6]) -> Result<Option<u64>, u32> {
    if args[0] & 3 != 0 {
        return Err(22);
    }
    let key = key(args[0], args[1] & 128 != 0)?;
    match args[1] {
        0 | 128 | 9 | 137 | 265 | 393 => {
            let word = memory::load_word(args[0])?;
            let request = WaitRequest::parse(args, |_| Err(38))?;
            // No competing user writer can run between this read and
            // parking the task. Registration holds only scalar keys.
            WAITERS[shard(key)]
                .0
                .borrow_mut()
                .register(key, &request, ACTIVE.0.get(), || Ok(word))?;
            record(2);
            Ok(None)
        }
        1 | 129 | 10 | 138 => {
            let (limit, bits) = wake_parameters(args)?;
            Ok(Some(wake(key, limit, bits)))
        }
        _ => Err(38),
    }
}

fn wake(key: WordKey, limit: u32, bits: u32) -> u64 {
    let mut out = [Key::INITIAL; TASKS];
    let n = WAITERS[shard(key)]
        .0
        .borrow_mut()
        .wake(key, limit, bits, &mut out);
    if n != 0 {
        let mut owner = QUEUE.0.borrow_mut();
        let queue = owner.as_mut().unwrap();
        for &task in &out[..n] {
            queue.enqueue(task, State::Sleeping);
            queue.results[task.slot] = Some(0);
            record(3);
        }
    }
    n as u64
}

// Births, transfers, waits, wakes, individual exits.
fn record(index: usize) {
    // SAFETY: pinned supervisor report with one writer.
    unsafe {
        let p = (0xa060 as *mut u64).add(index);
        p.write_volatile(p.read_volatile() + 1);
    }
}

#[no_mangle]
extern "C" fn switch_task(action: Action, frame: &mut Frame, _image: *mut Vectors) {
    assert!(!PREEMPT.disabled());
    let old = ACTIVE.0.get();
    if action == Action::Yield && QUEUE.0.borrow().as_ref().is_none_or(|q| q.count == 0) {
        return;
    }
    let departure = match action {
        Action::Return => unreachable!(),
        Action::Exit => Departure::Exit(old),
        Action::Yield => Departure::Yield(save(old, *frame, _image)),
        Action::Park => Departure::Park(save(old, *frame, _image)),
    };
    let (task, result) = {
        let mut owner = QUEUE.0.borrow_mut();
        let queue = owner.get_or_insert_with(Queue::default);
        queue.handoff(departure);
        let Some((task, _)) = queue.select() else {
            if queue.free == (1 << TASKS) - 1 {
                finish_group(frame.x[0]);
            }
            // No timers or external wake sources in this boot profile.
            finish(0xbad6);
        };
        (task, queue.results[task.slot].take())
    };
    let mut slot = SLOTS[task.slot].0.borrow_mut();
    let (tid, mut next) = slot.saved.take().unwrap();
    assert!(task.tid == tid && next.state & 31 == 0);
    if let Some(value) = result {
        next.x[0] = value;
        // Negative image only: damage the saved high half of Q31 on
        // delivery, even when exception entry and clone were correct.
        #[cfg(lose_q31)]
        {
            slot.fp.lanes[63] = 0;
        }
    }
    *frame = next;
    ACTIVE.0.set(task);
    record(1);
    // SAFETY: selected task owns a complete image. Replace only the
    // return buffer in B. In A only integer code follows resume_fp.
    unsafe {
        #[cfg(kernel_simd)]
        _image.write(slot.fp);
        #[cfg(not(kernel_simd))]
        resume_fp(&slot.fp);
    }
}
