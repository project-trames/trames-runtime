// SPDX-License-Identifier: GPL-3.0-or-later
//! One shared address space, a boot CPU and an optional secondary. A scheduling decision is
//! consumed only after dispatch returns and its stack has unwound.
use super::{console, finish, futex, smp, FpImage, Frame, PREEMPT};
use core::{arch::asm, cell::RefCell, mem::MaybeUninit};
use trames_execution::{CloneRegisters, GuestAbi, SyscallEntry, ThreadAddresses, X86_64Abi};
use trames_kernel::{
    clone::{CloneFor, CLONE_SETTLS},
    identity::Ids,
};
use trames_kernel::{identity::TaskIds, sync::guest::SpinLock};

const FS_BASE: u32 = 0xc0000100;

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
    Forward = 4,
    Fault = 5,
    Slice = 6,
}

struct Context {
    tid: u32,
    frame: Frame,
    fs: u64,
    pending_call: bool,
}

struct Slot {
    addresses: Option<ThreadAddresses>,
    registers: Option<Context>,
    alarm: Option<(u64, super::time::Kind)>,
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
    Remote,
    Active,
    Ready,
    BootReady,
    Sleeping,
    RemoteSleeping,
}

struct Queue {
    ids: Ids,
    state: [(u32, State); TASKS],
    // Only runnable slots are linked. Never poll the blocked operations.
    ready: [Key; TASKS],
    results: [Option<u64>; TASKS],
    head: usize,
    count: usize,
    free: u64,
    remote: Option<Key>,
}
impl Default for Queue {
    fn default() -> Self {
        let mut state = [(0, State::Empty); TASKS];
        state[0] = (1, State::Active);
        Self {
            ids: Ids::default(),
            state,
            ready: [Key::INITIAL; TASKS],
            results: [None; TASKS],
            head: 0,
            count: 0,
            remote: None,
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
        self.push(key, from, State::Ready);
    }

    fn push(&mut self, key: Key, from: State, ready: State) {
        assert!(self.state[key.slot] == (key.tid, from) && self.count < TASKS);
        self.state[key.slot].1 = ready;
        self.ready[(self.head + self.count) % TASKS] = key;
        self.count += 1;
    }

    fn handoff(&mut self, departure: Departure) {
        match departure {
            Departure::Yield(Saved(old)) => self.enqueue(old, State::Active),
            Departure::Park(Saved(old)) => {
                assert!(self.state[old.slot] == (old.tid, State::Active));
                self.state[old.slot].1 = State::Sleeping;
            }
            Departure::Exit(old) => {
                assert!(self.state[old.slot] == (old.tid, State::Active));
                self.state[old.slot] = (0, State::Empty);
                self.free |= 1 << old.slot;
            }
        }
    }

    fn select(&mut self) -> Option<(Key, bool)> {
        if self.count == 0 {
            return None;
        }
        // The single boot CPU is eligible for every ready thread.
        let next = self.ready[self.head];
        self.head = (self.head + 1) % TASKS;
        self.count -= 1;
        let (tid, state) = self.state[next.slot];
        assert!(tid == next.tid && matches!(state, State::Ready | State::BootReady));
        self.state[next.slot].1 = State::Active;
        Some((next, state == State::BootReady))
    }

    // A forwarded syscall, rejected fault or descriptor continuation must
    // run on the boot CPU. Remove the first transferable frame, keeping
    // every other FIFO position stable. Only the live queue is examined.
    fn lend(&mut self) -> Option<(Key, Option<u64>)> {
        let offset = (0..self.count).find(|i| {
            let key = self.ready[(self.head + i) % TASKS];
            self.state[key.slot] == (key.tid, State::Ready)
        })?;
        let next = self.ready[(self.head + offset) % TASKS];
        for i in (1..=offset).rev() {
            self.ready[(self.head + i) % TASKS] = self.ready[(self.head + i - 1) % TASKS];
        }
        self.head = (self.head + 1) % TASKS;
        self.count -= 1;
        self.state[next.slot].1 = State::Remote;
        self.remote = Some(next);
        Some((next, self.results[next.slot].take()))
    }
}

// Only a completed save can be handed to the scheduler. The slot owns
// the FP area throughout its lifetime, including during an idle interrupt.
struct Saved(Key);
enum Departure {
    Yield(Saved),
    Park(Saved),
    Exit(Key),
}

struct LocalSlot(RefCell<Slot>);
// SAFETY: the boot CPU owns each slot until publication under REQUEST.
// A Remote slot belongs exclusively to the secondary until RETURNED
// release/acquire, including during shutdown. No borrow crosses publication.
unsafe impl Sync for LocalSlot {}
static SLOTS: [LocalSlot; TASKS] = [const {
    LocalSlot(RefCell::new(Slot {
        addresses: None,
        registers: None,
        alarm: None,
        fp: MaybeUninit::uninit(),
    }))
}; TASKS];

fn save(task: Key, registers: Context, _image: *const MaybeUninit<FpImage>) -> Saved {
    let mut slot = SLOTS[task.slot].0.borrow_mut();
    assert!(slot.registers.is_none() && task.tid == registers.tid);
    // SAFETY: integer Rust never uses vectors. In the SSE2 build only the
    // entry image holds user state. Do not read live kernel FP registers.
    unsafe {
        #[cfg(not(kernel_simd))]
        snapshot_fp(slot.fp.as_mut_ptr());
        #[cfg(kernel_simd)]
        {
            slot.fp = _image.read();
        }
    }
    slot.registers = Some(registers);
    Saved(task)
}

pub fn key() -> Key {
    let bits: u64;
    // SAFETY: this CPU owns the task word following its TSS.
    unsafe { asm!("mov {}, gs:[248]", out(reg) bits, options(nostack, preserves_flags, readonly)) }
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

// A wake supplies a scalar result without touching the saved registers.
// Timer delivery may run with no active peer during idle.
fn publish(key: Key, result: Option<u64>) -> bool {
    let mut owner = QUEUE.try_lock(&PREEMPT, 0).unwrap();
    let Some(queue) = owner.as_mut() else {
        return false;
    };
    if queue.state[key.slot] != (key.tid, State::Sleeping) {
        return false;
    }
    assert!(queue.results[key.slot].is_none());
    queue.results[key.slot] = result;
    queue.push(key, State::Sleeping, State::BootReady);
    true
}

// The secondary owns this slot until the release in smp::complete.
pub fn defer_alarm(task: Key, at: u64, kind: super::time::Kind) {
    let mut slot = SLOTS[task.slot].0.borrow_mut();
    assert!(slot.alarm.is_none() && slot.registers.is_none());
    slot.alarm = Some((at, kind));
}

// Only the boot CPU publishes runnable tasks. A peer can be selected
// between registering its wait and releasing its saved frame. Leave the
// result in the queue in that case, never touch its live register slot.
pub fn complete_wait(key: Key, result: u64, notify: bool) {
    let mut owner = QUEUE.try_lock(&PREEMPT, 0).unwrap();
    let queue = owner.as_mut().unwrap();
    let (tid, state) = queue.state[key.slot];
    assert!(tid == key.tid && queue.results[key.slot].is_none());
    match state {
        State::Remote => {
            queue.results[key.slot] = Some(result);
            assert!(notify);
            futex::early();
        }
        State::RemoteSleeping if queue.remote.is_none() => {
            queue.state[key.slot].1 = State::Remote;
            queue.remote = Some(key);
            drop(owner);
            smp::launch(key, Some(result));
        }
        State::RemoteSleeping | State::Sleeping => {
            queue.results[key.slot] = Some(result);
            queue.enqueue(key, state);
            drop(owner);
            if notify {
                super::quantum::competing();
            }
        }
        _ => unreachable!(),
    }
}

fn collect() {
    let mut owner = QUEUE.try_lock(&PREEMPT, 0).unwrap();
    let Some(queue) = owner.as_mut() else { return };
    let Some(task) = queue.remote else { return };
    if !smp::returned() {
        return;
    }
    if !smp::parked() {
        assert!(queue.results[task.slot].is_none());
        queue.remote = None;
        queue.push(task, State::Remote, State::BootReady);
        return;
    }
    let result = queue.results[task.slot].take();
    if result.is_none() {
        queue.remote = None;
        queue.state[task.slot].1 = State::RemoteSleeping;
    }
    drop(owner);
    // The release/acquire loan also covers the deadline. A wake may
    // already have won before the boot CPU could insert it. Discard that
    // alarm before relaunch so it cannot target the next wait on this slot.
    let alarm = SLOTS[task.slot].0.borrow_mut().alarm.take();
    if let Some(result) = result {
        smp::launch(task, Some(result));
    } else if let Some((at, kind)) = alarm {
        super::time::insert(task, at, kind);
    }
}

pub fn remote_active() -> bool {
    QUEUE
        .try_lock(&PREEMPT, 0)
        .unwrap()
        .as_ref()
        .is_some_and(|q| q.remote.is_some())
}

pub fn shutdown() {
    *QUEUE.try_lock(&PREEMPT, 0).unwrap() = None;
    for slot in &SLOTS {
        let mut slot = slot.0.borrow_mut();
        slot.registers = None;
        slot.addresses = None;
        slot.alarm = None;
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
    let task = key();
    SLOTS[task.slot]
        .0
        .borrow_mut()
        .addresses
        .get_or_insert_with(ThreadAddresses::default)
        .set_clear_tid(address);
    u64::from(task.tid)
}

pub fn retire() {
    let task = key();
    let clear = SLOTS[task.slot]
        .0
        .borrow_mut()
        .addresses
        .take()
        .map_or(0, |addresses| addresses.take_clear_tid());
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
    use trames_kernel::credentials::namespace::transition::{
        FILES, FS, SIGHAND, SYSVSEM, THREAD, VM,
    };
    const SHARED_THREAD: u64 = VM | FS | FILES | SIGHAND | THREAD;
    const TID_FLAGS: u64 = 0x100000 | 0x200000 | 0x1000000;
    // This profile has no semop and therefore no undo entries. Accept
    // both empty and shared empty undo lists via common clone admission.
    if !plan.threaded || args.flags & !(CLONE_SETTLS | TID_FLAGS | SYSVSEM) != SHARED_THREAD {
        return Err(38);
    }
    if args.stack >= X86_64Abi::ADDRESS_LIMIT {
        return Err(22);
    }
    let mut owner = QUEUE.try_lock(&PREEMPT, 0).unwrap();
    let queue = owner.get_or_insert_with(Queue::default);
    let task = queue.reserve().ok_or(11u32)?;
    let tid = task.tid;
    drop(owner);
    // The boot CPU owns birth until publication. Keep user stores
    // outside the queue guard, and only publish the initialized context.
    if let Some(address) = plan.parent_tid {
        futex::store_tid(address, tid);
    }
    if let Some(address) = plan.child_tid {
        futex::store_tid(address, tid);
    }
    let mut child = Context {
        tid,
        frame: *frame,
        fs: read_fs(),
        pending_call: false,
    };
    plan.start.apply(&mut child);
    SLOTS[task.slot].0.borrow_mut().addresses = Some(ThreadAddresses::new(plan.clear_tid));
    let Saved(task) = save(task, child, _image);
    let mut owner = QUEUE.try_lock(&PREEMPT, 0).unwrap();
    let queue = owner.as_mut().unwrap();
    if smp::enabled() && queue.remote.is_none() {
        queue.state[task.slot] = (tid, State::Remote);
        queue.remote = Some(task);
        drop(owner);
        smp::launch(task, None);
    } else {
        queue.enqueue(task, State::Starting);
        drop(owner);
        super::quantum::competing();
    }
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
    fn resume_fp(image: *const FpImage);
}

#[no_mangle]
extern "C" fn next_remote(frame: &mut Frame, image: *mut MaybeUninit<FpImage>) {
    let (task, result) = smp::service();
    assert!(!restore(task, result, frame, image, true));
}

#[no_mangle]
extern "C" fn switch_task(
    mut action: Action,
    frame: &mut Frame,
    image: *mut MaybeUninit<FpImage>,
) -> u32 {
    if smp::secondary() {
        let task = key();
        let Saved(_) = save(
            task,
            Context {
                tid: task.tid,
                frame: *frame,
                fs: read_fs(),
                pending_call: action == Action::Forward,
            },
            image,
        );
        smp::complete(action);
        return 1;
    }
    // A migrated call has already left its original entry stack. Consume
    // it once, on the new stack with the restored FS and FP image. No
    // replay of user instructions and no recursive scheduler frames.
    while action != Action::Return && switch_local(action, frame, image) {
        action = super::dispatch(frame, image);
        if action == Action::Return {
            action = super::quantum::after_forward();
        }
    }
    0
}

fn switch_local(action: Action, frame: &mut Frame, _image: *mut MaybeUninit<FpImage>) -> bool {
    assert!(action != Action::Return && !PREEMPT.disabled());
    #[cfg(elastic)]
    super::anonymous::extent::service(false);
    let old = key();
    let slice = action == Action::Slice;
    let action = if slice || (action == Action::Park && console::commit(old)) {
        Action::Yield
    } else {
        action
    };
    // A yield with no peer keeps the live frame and vectors untouched.
    if action == Action::Yield {
        super::quantum::deferred();
        collect();
        futex::drain();
        let (ready, remote) = QUEUE
            .try_lock(&PREEMPT, 0)
            .unwrap()
            .as_ref()
            .map_or((false, false), |q| (q.count != 0, q.remote.is_some()));
        if !ready {
            super::quantum::schedule(false);
            console::resume(old, frame);
            return false;
        }
        // Only request a peer handoff under actual runnable pressure.
        // A bare IPI must not cause another IPI in reply indefinitely.
        if slice && remote && smp::sharing() {
            smp::rotate();
        }
    }
    // Keep ownership until every register is safe in the task's own slot.
    // Only the CPU retains the return buffer. No task refers to the entry stack.
    let departure = if action == Action::Exit {
        Departure::Exit(old)
    } else {
        let saved = save(
            old,
            Context {
                tid: old.tid,
                frame: *frame,
                fs: read_fs(),
                pending_call: false,
            },
            _image,
        );
        if action == Action::Park {
            Departure::Park(saved)
        } else {
            Departure::Yield(saved)
        }
    };
    QUEUE
        .try_lock(&PREEMPT, 0)
        .unwrap()
        .get_or_insert_with(Queue::default)
        .handoff(departure);
    let (chosen, result, competing) = loop {
        super::quantum::deferred();
        // A peer may already have selected the outgoing wait. Consume
        // its delivery only after saving and marking that task asleep.
        collect();
        futex::drain();
        let mut owner = QUEUE.try_lock(&PREEMPT, 0).unwrap();
        let queue = owner.as_mut().unwrap();
        let next = queue.select();
        if let Some((next, boot_only)) = next {
            // A single peer can stay local while a short forwarded call
            // (often exit or yield) runs. Reconsider on the next full
            // slice. With a deeper queue, fill the spare CPU immediately.
            let balance = queue.count > 1 || (!boot_only && (slice || action != Action::Yield));
            let loan = if balance && queue.count > 0 && queue.remote.is_none() && smp::enabled() {
                queue.lend()
            } else {
                None
            };
            let result = queue.results[next.slot].take();
            let competing = queue.count != 0;
            drop(owner);
            if let Some((task, value)) = loan {
                smp::redistribute(task, value);
            }
            break (Some(next), result, competing);
        }
        if queue.free == (1 << TASKS) - 1 {
            break (None, None, false);
        }
        let remote = queue.remote.is_some();
        drop(owner);
        if !super::quantum::idle(remote) {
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
    let pending = restore(chosen, result, frame, _image, false);
    assert!(!PREEMPT.disabled());
    pending
}

fn restore(
    chosen: Key,
    result: Option<u64>,
    frame: &mut Frame,
    _image: *mut MaybeUninit<FpImage>,
    remote: bool,
) -> bool {
    let mut next = SLOTS[chosen.slot].0.borrow_mut().registers.take().unwrap();
    assert_eq!(next.tid, chosen.tid);
    if let Some(value) = result {
        next.frame.rax = value;
    }
    if !remote && !next.pending_call {
        console::resume(chosen, &mut next.frame);
    }
    assert!(next.frame.cs == 35 && next.frame.ss == 27);
    // A task may return into executable anonymous memory. IRET targets
    // CPL3 and the current page tables enforce user and execute rights.
    assert!(next.frame.rip < X86_64Abi::ADDRESS_LIMIT);
    // Fault frames carry RF (bit 16) for the exact instruction retry.
    // Preserve it across IRET while rejecting IOPL, NT and VM as before.
    assert!(next.frame.rsp < 1 << 47 && next.frame.flags & 0x27000 == 0);

    // SAFETY: selection claimed this slot, including the FP image, before
    // dropping the queue guard. Only restore a complete trusted snapshot.
    let slot = SLOTS[chosen.slot].0.borrow();
    unsafe {
        asm!("wrmsr", in("ecx") FS_BASE, in("eax") next.fs as u32,
             in("edx") (next.fs >> 32) as u32, options(nostack));
        #[cfg(not(kernel_simd))]
        resume_fp(slot.fp.as_ptr());
        #[cfg(kernel_simd)]
        {
            // Replace the *entry* image. Live vectors here belong to Rust.
            _image.write((&raw const slot.fp).read());
        }
    }
    *frame = next.frame;
    // SAFETY: interrupts masked, the slot now belongs to this CPU.
    unsafe { asm!("mov gs:[248], {}", in(reg) chosen.bits(), options(nostack, preserves_flags)) }
    next.pending_call
}
