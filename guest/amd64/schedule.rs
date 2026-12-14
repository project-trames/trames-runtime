// SPDX-License-Identifier: GPL-3.0-or-later
//! One address space, one boot CPU. A scheduling decision is
//! consumed only after dispatch returns and its stack has unwound.
use super::{console, finish, futex, FpImage, Frame, PREEMPT};
use core::{
    arch::asm,
    cell::RefCell,
    mem::MaybeUninit,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};
use trames_execution::{CloneRegisters, GuestAbi, SyscallEntry, ThreadAddresses, X86_64Abi};
use trames_kernel::{
    clone::{CloneFor, CLONE_SETTLS},
    identity::Ids,
};
use trames_kernel::{identity::TaskIds, sync::guest::SpinLock};

const FS_BASE: u32 = 0xc0000100;
static CURRENT: AtomicU64 = AtomicU64::new(Key::INITIAL.bits());
static QUEUE: SpinLock<Option<Queue>> = SpinLock::new(None);

pub fn current() -> TaskIds {
    TaskIds {
        tgid: 1,
        tid: key().tid,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Action {
    Return = 0,
    Yield = 1,
    Exit = 2,
    Park = 3,
}

struct Context {
    addresses: ThreadAddresses,
    tid: u32,
    frame: Frame,
    fs: u64,
    // Hardware does not define every padding byte. Only hardware consumes it.
    fp: MaybeUninit<FpImage>,
}

pub const TASKS: usize = 16;

// The monotonic TID distinguishes successive occupants of the same slot.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub slot: usize,
    pub tid: u32,
}
impl Key {
    const INITIAL: Self = Self { slot: 0, tid: 1 };
    const fn bits(self) -> u64 {
        ((self.slot as u64) << 32) | self.tid as u64
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Empty,
    Starting,
    Active,
    Ready,
    Sleeping,
}

struct Queue {
    ids: Ids,
    active: ThreadAddresses,
    state: [(u32, State); TASKS],
    // Only runnable slots are linked. Never poll the blocked operations.
    ready: [Key; TASKS],
    results: [Option<u64>; TASKS],
    head: usize,
    count: usize,
    free: u64,
}
impl Default for Queue {
    fn default() -> Self {
        let mut state = [(0, State::Empty); TASKS];
        state[0] = (1, State::Active);
        Self {
            ids: Ids::default(),
            active: ThreadAddresses::default(),
            state,
            ready: [Key::INITIAL; TASKS],
            results: [None; TASKS],
            head: 0,
            count: 0,
            free: ((1 << TASKS) - 1) & !1,
        }
    }
}
impl Queue {
    fn reserve(&mut self) -> Option<Key> {
        if self.free == 0 {
            return None;
        }
        let slot = self.free.trailing_zeros() as usize;
        let tid = self.ids.allocate()?;
        self.free &= !(1 << slot);
        self.state[slot] = (tid, State::Starting);
        Some(Key { slot, tid })
    }

    fn enqueue(&mut self, key: Key, from: State) {
        assert!(self.state[key.slot] == (key.tid, from) && self.count < TASKS);
        self.state[key.slot].1 = State::Ready;
        self.ready[(self.head + self.count) % TASKS] = key;
        self.count += 1;
    }

    fn handoff(&mut self, old: Key, action: Action) -> Option<Key> {
        assert!(self.state[old.slot] == (old.tid, State::Active));
        match action {
            Action::Yield if self.count == 0 => return Some(old),
            Action::Yield => self.enqueue(old, State::Active),
            Action::Park => self.state[old.slot].1 = State::Sleeping,
            Action::Exit => {
                self.state[old.slot] = (0, State::Empty);
                self.free |= 1 << old.slot;
            }
            Action::Return => unreachable!(),
        }
        self.select()
    }

    fn select(&mut self) -> Option<Key> {
        if self.count == 0 {
            return None;
        }
        // The single boot CPU is eligible for every ready thread.
        let next = self.ready[self.head];
        self.head = (self.head + 1) % TASKS;
        self.count -= 1;
        assert!(self.state[next.slot] == (next.tid, State::Ready));
        self.state[next.slot].1 = State::Active;
        Some(next)
    }
}

struct Contexts(RefCell<[Option<Context>; TASKS]>);
// SAFETY: the single CPU owns the register bank. No borrow survives a
// callback, memory access through a user pointer or return to assembly.
unsafe impl Sync for Contexts {}
static SAVED: Contexts = Contexts(RefCell::new([const { None }; TASKS]));

pub fn key() -> Key {
    let bits = CURRENT.load(Relaxed);
    Key {
        slot: (bits >> 32) as usize,
        tid: bits as u32,
    }
}

// Called after the original object has selected the exact operation ticket.
// A stale owner cannot publish a recycled slot. The queue lock covers only
// the state transition and an optional scalar syscall result.
pub fn wake(key: Key, result: Option<u64>) -> bool {
    if !publish(key, result) {
        return false;
    }
    super::quantum::competing();
    true
}

// Expiration during idle has no active peer. The interrupted thread's
// frame may still be live on the kernel stack, so publish by slot only.
pub fn publish(key: Key, result: Option<u64>) -> bool {
    let mut owner = QUEUE.try_lock(&PREEMPT, 0).unwrap();
    let Some(queue) = owner.as_mut() else {
        return false;
    };
    if queue.state[key.slot] != (key.tid, State::Sleeping) {
        return false;
    }
    assert!(queue.results[key.slot].is_none());
    queue.results[key.slot] = result;
    queue.enqueue(key, State::Sleeping);
    true
}

pub fn shutdown() {
    *QUEUE.try_lock(&PREEMPT, 0).unwrap() = None;
    for slot in SAVED.0.borrow_mut().iter_mut() {
        *slot = None;
    }
}

impl CloneRegisters for Context {
    type Abi = X86_64Abi;
    fn child_return_zero(&mut self) {
        self.frame.rax = 0;
    }
    fn set_child_stack(&mut self, stack: u64) {
        self.frame.rsp = stack;
    }
    fn set_child_tls(&mut self, tls: u64) {
        self.fs = tls;
    }
}

pub fn set_tid_address(address: u64) -> u64 {
    let mut owner = QUEUE.try_lock(&PREEMPT, 0).unwrap();
    owner
        .get_or_insert_with(Queue::default)
        .active
        .set_clear_tid(address);
    u64::from(current().tid)
}

pub fn retire() {
    let clear = QUEUE
        .try_lock(&PREEMPT, 0)
        .unwrap()
        .as_ref()
        .map_or(0, |queue| queue.active.take_clear_tid());
    futex::retire(key());
    if clear != 0 {
        futex::clear_tid(clear)
    }
}

pub fn clone_thread(
    entry: SyscallEntry<X86_64Abi>,
    frame: &Frame,
    _image: *const MaybeUninit<FpImage>,
) -> Result<u64, u32> {
    let request = CloneFor::decode(entry, |_, _| Err(14)).ok_or(38u32)??;
    let args = request.arguments;
    let plan = request.admit(|| true, || current().tgid == 1, || false)?;
    // This boot profile has one shared VM, filesystem and descriptor set.
    // Only offer the forms whose side effects are implemented here.
    use trames_kernel::credentials::namespace::transition::{FILES, FS, SIGHAND, THREAD, VM};
    const SHARED_THREAD: u64 = VM | FS | FILES | SIGHAND | THREAD;
    const TID_FLAGS: u64 = 0x100000 | 0x200000 | 0x1000000;
    if !plan.threaded || args.flags & !(CLONE_SETTLS | TID_FLAGS) != SHARED_THREAD {
        return Err(38);
    }
    if args.stack >= X86_64Abi::ADDRESS_LIMIT {
        return Err(22);
    }
    let mut child = Context {
        addresses: ThreadAddresses::new(plan.clear_tid),
        tid: 0,
        frame: *frame,
        fs: read_fs(),
        fp: MaybeUninit::uninit(),
    };
    plan.start.apply(&mut child);
    // SAFETY: syscall entry owns either the live FP registers (integer
    // build) or the aligned saved user image. Never clone Rust's XMM state.
    unsafe {
        #[cfg(not(kernel_simd))]
        snapshot_fp(child.fp.as_mut_ptr());
        #[cfg(kernel_simd)]
        {
            child.fp = _image.read();
        }
    }
    let mut owner = QUEUE.try_lock(&PREEMPT, 0).unwrap();
    let queue = owner.get_or_insert_with(Queue::default);
    let task = queue.reserve().ok_or(11u32)?;
    let tid = task.tid;
    drop(owner);
    // A single CPU owns birth until dispatch returns. Keep user stores
    // outside the queue guard, and only publish the initialized context.
    if let Some(address) = plan.parent_tid {
        futex::store_tid(address, tid);
    }
    if let Some(address) = plan.child_tid {
        futex::store_tid(address, tid);
    }
    child.tid = tid;
    SAVED.0.borrow_mut()[task.slot] = Some(child);
    QUEUE
        .try_lock(&PREEMPT, 0)
        .unwrap()
        .as_mut()
        .unwrap()
        .enqueue(task, State::Starting);
    super::quantum::competing();
    Ok(u64::from(tid))
}

fn read_fs() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: CPL0, long mode. User FS is live on this vCPU.
    unsafe { asm!("rdmsr", in("ecx") FS_BASE, out("eax") low, out("edx") high, options(nostack)) }
    u64::from(low) | (u64::from(high) << 32)
}

#[cfg(not(kernel_simd))]
unsafe extern "C" {
    fn snapshot_fp(image: *mut FpImage);
    fn switch_fp(old: *mut FpImage, new: *const FpImage);
}

#[no_mangle]
extern "C" fn switch_task(action: Action, frame: &mut Frame, _image: *mut MaybeUninit<FpImage>) {
    assert!(action != Action::Return && !PREEMPT.disabled());
    let old = key();
    let action = if action == Action::Park && console::commit(old) {
        Action::Yield
    } else {
        action
    };
    let mut first = true;
    let (chosen, result, competing) = loop {
        let mut owner = QUEUE.try_lock(&PREEMPT, 0).unwrap();
        let queue = owner.get_or_insert_with(Queue::default);
        let next = if first {
            queue.handoff(old, action)
        } else {
            queue.select()
        };
        if let Some(next) = next {
            break (
                Some(next),
                queue.results[next.slot].take(),
                queue.count != 0,
            );
        }
        if queue.free == (1 << TASKS) - 1 {
            break (None, None, false);
        }
        drop(owner);
        first = false;
        if !super::quantum::idle() {
            // No future clock event and this boot has no external devices.
            finish(0xbad6);
        }
    };
    let Some(chosen) = chosen else {
        if !super::image::probe() {
            super::finish_program(frame.rdi)
        }
        assert!(console::probe_complete() && futex::idle());
        super::shutdown(0x4d340001)
    };
    super::quantum::schedule(competing);
    if chosen == old {
        // Early mutex offer or the current task's own idle timeout.
        if let Some(value) = result {
            frame.rax = value;
        }
        console::resume(old, frame);
        return;
    }
    let mut next = SAVED.0.borrow_mut()[chosen.slot].take().unwrap();
    assert!(next.tid == chosen.tid && next.tid != old.tid);
    if let Some(value) = result {
        next.frame.rax = value;
    }
    console::resume(chosen, &mut next.frame);
    assert!(next.frame.cs == 35 && next.frame.ss == 27);
    // A task may return into executable anonymous memory. IRET targets
    // CPL3 and the current page tables enforce user and execute rights.
    assert!(next.frame.rip < X86_64Abi::ADDRESS_LIMIT);
    assert!(next.frame.rsp < 1 << 47 && next.frame.flags & 0x37000 == 0);

    let mut saved = Context {
        addresses: ThreadAddresses::default(),
        tid: old.tid,
        frame: *frame,
        fs: 0,
        fp: MaybeUninit::uninit(),
    };
    // SAFETY: no other CPU or asynchronous switch. Only the trusted bootstrap
    // or a previous switch supplies FS and the aligned, private FP image.
    unsafe {
        saved.fs = read_fs();
        asm!("wrmsr", in("ecx") FS_BASE, in("eax") next.fs as u32,
             in("edx") (next.fs >> 32) as u32, options(nostack));
        #[cfg(not(kernel_simd))]
        switch_fp(saved.fp.as_mut_ptr(), next.fp.as_ptr());
        #[cfg(kernel_simd)]
        {
            // Replace the *entry* image. Live vectors here belong to Rust.
            saved.fp = _image.read();
            _image.write(next.fp);
        }
    }
    *frame = next.frame;
    {
        let mut owner = QUEUE.try_lock(&PREEMPT, 0).unwrap();
        let queue = owner.as_mut().unwrap();
        saved.addresses = core::mem::replace(&mut queue.active, next.addresses);
    }
    if action != Action::Exit {
        SAVED.0.borrow_mut()[old.slot] = Some(saved);
    }
    CURRENT.store(chosen.bits(), Relaxed);
    assert!(!PREEMPT.disabled());
}
