// SPDX-License-Identifier: GPL-3.0-or-later
//! Voluntary and timer-driven scheduling across two vCPUs. Returns to assembly separate dispatch
//! from task transfer. No pointer into an EL1 frame survives that transfer.
use super::{finish, finish_group, irq, memory, smp, Frame};
use core::{
    arch::asm,
    cell::{Cell, RefCell},
};
use trames_execution::{Aarch64Abi, CloneRegisters, SyscallEntry, ThreadAddresses};
use trames_kernel::sync::guest::SpinLock;
use trames_kernel::{
    futex::{
        entry::legacy::wake_parameters,
        queue::{bounded::Resident, shard, Key as WordKey, SHARDS},
        resolve_key, WaitRequest,
    },
    identity::TaskIds,
};

pub mod family;
mod registration;
pub(crate) use registration::{live, visit};
pub use registration::{release_robust, robust, target};
#[path = "../common/queue.rs"]
mod queue;
mod slots;
use queue::{Departure, Key, Queue, Saved, State};
use slots::BOOT;
pub(crate) use slots::{Slots, TaskSet};

struct Active(Cell<Key>);
// SAFETY: indexed by immutable TPIDR_EL1. IRQs remain masked.
unsafe impl Sync for Active {}
static ACTIVE: [Active; 2] = [const { Active(Cell::new(Key::INITIAL)) }; 2];
fn active() -> Key {
    ACTIVE[smp::cpu()].0.get()
}

#[derive(Clone, Copy)]
struct Alarm {
    at: u64,
    cpu: usize,
    task: Key,
    bucket: Option<usize>,
}

// The external grant is single-flight. Only the TID-tagged owner can
// receive its result. Other callers may already have a transfer cursor.
struct Io {
    owner: Option<Key>,
    waiting: Slots<Option<Key>>,
}

struct Run {
    io: Io,
    file_waiters: Slots<bool>,
    alarms: Slots<Option<Alarm>>,
    queue: Queue,
    sleeping: [bool; 2],
    // If selected without competition, a CPU may run indefinitely
    // unless the first new arrival requests a local timer.
    untimed: [bool; 2],
    status: Option<u64>,
    retiring: usize,
    finished: bool,
}
impl Default for Run {
    fn default() -> Self {
        Self {
            io: Io {
                owner: None,
                waiting: Slots::new([None; BOOT]),
            },
            file_waiters: Slots::new([false; BOOT]),
            alarms: Slots::new([None; BOOT]),
            queue: Queue::default(),
            sleeping: [false; 2],
            untimed: [true, false],
            status: None,
            retiring: 0,
            finished: false,
        }
    }
}
impl Run {
    fn next_alarm(&self, cpu: usize) -> Option<Alarm> {
        self.alarms
            .iter()
            .flatten()
            .filter(|alarm| alarm.cpu == cpu)
            .min_by_key(|alarm| alarm.at)
            .copied()
    }

    // Under the same lock as sleep registration and ready publication.
    fn kick(&mut self) -> bool {
        let cpu = smp::cpu();
        let peer = 1 - cpu;
        if self.queue.count == 0 {
            return false;
        }
        self.untimed[cpu] = false;
        if core::mem::take(&mut self.sleeping[peer]) {
            return true;
        }
        irq::pair() && core::mem::take(&mut self.untimed[peer])
    }
}
static QUEUE: SpinLock<Option<Run>> = SpinLock::new(None);
type Waiters = Resident<Key, BOOT>;
// Inline storage covers all static tasks even on a single shard.
#[link_section = ".data.futex"]
static WAITERS: [SpinLock<Waiters>; SHARDS] = [const { SpinLock::new(Waiters::EMPTY) }; SHARDS];

#[repr(u32)]
#[derive(PartialEq, Eq)]
pub enum Action {
    Return = 0,
    Yield,
    Slice,
    Park,
    Exit,
    Freeze,
    Exec,
    Deliver,
    Sigreturn,
}

#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct Vectors {
    pub(super) lanes: [u64; 64],
    pub(super) fpcr: u64,
    pub(super) fpsr: u64,
}
const _: () = assert!(size_of::<Vectors>() == 528);
#[cfg(not(kernel_simd))]
unsafe extern "C" {
    fn snapshot_fp(out: *mut Vectors);
    fn resume_fp(input: *const Vectors);
}

struct Slot {
    remaining: Option<u64>,
    bank: usize,
    state: Option<super::process::State>,
    addresses: Option<ThreadAddresses>,
    saved: Option<(u32, Frame, usize)>,
    fp: Vectors,
}
struct OwnedSlot(RefCell<Slot>);
// SAFETY: reservation grants one CPU exclusive ownership. A completed
// save drops all borrows before publishing through QUEUE. Selection
// acquires that publication, including the saved FP image and TID word.
unsafe impl Sync for OwnedSlot {}
const fn blank() -> OwnedSlot {
    OwnedSlot(RefCell::new(Slot {
        remaining: None,
        bank: 0,
        state: None,
        addresses: None,
        saved: None,
        fp: Vectors {
            lanes: [0; 64],
            fpcr: 0,
            fpsr: 0,
        },
    }))
}
static SLOTS: [OwnedSlot; BOOT] = [const { blank() }; BOOT];
struct Extra(RefCell<Slots<OwnedSlot, 0>>);
// SAFETY: the extended store is accessed only by the single dynamic CPU.
// Borrowing an entry also pins the outer storage until the reference drops.
unsafe impl Sync for Extra {}
static EXTRA: Extra = Extra(RefCell::new(Slots::new([])));
enum Handle {
    Boot(&'static OwnedSlot),
    Extended(core::cell::Ref<'static, OwnedSlot>),
}
impl core::ops::Deref for Handle {
    type Target = OwnedSlot;
    fn deref(&self) -> &OwnedSlot {
        match self {
            Self::Boot(s) => s,
            Self::Extended(s) => s,
        }
    }
}
fn owned(i: usize) -> Handle {
    if i < BOOT {
        Handle::Boot(&SLOTS[i])
    } else {
        Handle::Extended(core::cell::Ref::map(EXTRA.0.borrow(), |s| &s[i - BOOT]))
    }
}

// No allocation, page fault, or dropping a heap allocation under QUEUE.
// Static SMP guests always stay in the inline columns. Only the single
// dynamic CPU, with IRQs masked, can temporarily detach the run state.
fn reserve() -> Result<Key, u32> {
    let mut owner = smp::lock(&QUEUE);
    let run = owner.get_or_insert_with(Run::default);
    let index = run.queue.candidate()?;
    if !super::exec::enabled() {
        return run.queue.claim(index);
    }
    if index >= run.queue.state.len() || index >= run.queue.ready_capacity() {
        let mut run = owner.take().unwrap();
        drop(owner);
        let result = (|| {
            run.io.waiting.ensure(index, || None)?;
            run.file_waiters.ensure(index, || false)?;
            run.alarms.ensure(index, || None)?;
            run.queue.prepare(index)
        })();
        owner = smp::lock(&QUEUE);
        *owner = Some(run);
        result?;
    }
    drop(owner);
    if index >= BOOT {
        EXTRA.0.borrow_mut().ensure(index - BOOT, blank)?;
    }
    super::interval::prepare_task(index)?;
    family::prepare(index)?;
    super::files::prepare_slot(index)?;
    smp::lock(&QUEUE).as_mut().unwrap().queue.claim(index)
}

// Dynamic profile only. No task transfer can interleave a visit. Drop the
// guard before handing a task to code which may acquire another lock.
fn task_states() -> impl Iterator<Item = (usize, (u32, State))> {
    let len = smp::lock(&QUEUE)
        .as_ref()
        .map_or(1, |r| r.queue.state.len());
    (0..len).map(|i| {
        let pair = smp::lock(&QUEUE)
            .as_ref()
            .map_or((1, State::Active), |r| r.queue.state[i]);
        (i, pair)
    })
}

fn save(task: Key, frame: Frame, _image: *const Vectors) -> Saved {
    let handle = owned(task.slot);
    let mut slot = handle.0.borrow_mut();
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
    // A clone can first run on either CPU. Count migration only for a
    // previously running task, never its initial placement.
    let source = if task == active() {
        if super::exec::enabled() {
            if let Some(state) = slot.state.as_ref() {
                state.preempt();
            }
        }
        smp::cpu()
    } else {
        usize::MAX
    };
    slot.saved = Some((task.tid, frame, source));
    Saved(task)
}

pub fn with_state<T>(f: impl FnOnce(&mut super::process::State) -> T) -> T {
    let handle = owned(active().slot);
    let mut slot = handle.0.borrow_mut();
    f(slot.state.get_or_insert_with(Default::default))
}

pub fn release_group() {
    // Only the single-CPU launch profile has heap-backed identities.
    // No slot is borrowed once the last syscall has unwound.
    if super::exec::enabled() {
        family::release();
        *EXTRA.0.borrow_mut() = Slots::new([]);
        let retired = smp::lock(&QUEUE).take();
        drop(retired);
        for bucket in &WAITERS {
            let old = core::mem::replace(&mut *smp::lock(bucket), Waiters::EMPTY);
            drop(old);
        }
        for slot in &SLOTS {
            slot.0.borrow_mut().state = None;
        }
    }
}

pub(crate) fn statistics() -> (usize, usize, u32) {
    // Only copy bounded queue state. Sampling the clock and formatting
    // proc files must not take place under the scheduler guard.
    smp::lock(&QUEUE)
        .as_ref()
        .map_or((1, 1, 1), |run| run.queue.statistics())
}
pub fn current() -> TaskIds {
    TaskIds {
        tgid: family::pid(memory::bank()),
        tid: active().tid,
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
    spawn_thread(queue::thread(entry)?, frame, image)
}

fn spawn_thread(
    plan: trames_kernel::clone::BirthPlan<Aarch64Abi>,
    frame: &Frame,
    image: *const Vectors,
) -> Result<u64, u32> {
    let birth = family::pidfd::Birth::prepare(plan.pidfd)?;
    let domain = if super::exec::enabled() {
        super::files::group_admit(None)?
    } else {
        0
    };
    let task = reserve()?;
    for address in [plan.parent_tid, plan.child_tid].into_iter().flatten() {
        memory::store_tid(address, task.tid);
    }
    if super::exec::enabled() {
        family::join(task);
        super::files::inherit(task.slot, task.tid, domain);
        if let Some(birth) = birth {
            birth.thread(task)
        }
    }
    let mut child = *frame;
    plan.start.apply(&mut child);
    {
        let handle = owned(task.slot);
        let mut slot = handle.0.borrow_mut();
        slot.bank = memory::bank();
        slot.addresses = Some(ThreadAddresses::new(plan.clear_tid));
        slot.state = Some(with_state(|parent| parent.child(true, task.tid)));
    }
    let Saved(task) = save(task, child, image);
    let kick = {
        let mut owner = smp::lock(&QUEUE);
        let run = owner.as_mut().unwrap();
        run.queue.enqueue(task, State::Starting);
        run.kick()
    };
    if kick {
        smp::notify();
    }
    irq::competing();
    record(0);
    Ok(u64::from(task.tid))
}

pub(crate) fn clear_tid() -> u64 {
    owned(active().slot)
        .0
        .borrow()
        .addresses
        .as_ref()
        .map_or(0, ThreadAddresses::clear_tid)
}

pub fn set_tid_address(address: u64) -> u64 {
    let task = active();
    owned(task.slot)
        .0
        .borrow_mut()
        .addresses
        .get_or_insert_with(ThreadAddresses::default)
        .set_clear_tid(address);
    u64::from(task.tid)
}

fn retire(task: Key, status: u64) {
    if super::exec::enabled() {
        release_robust();
        super::interval::suspend();
    }
    let mut last = false;
    if super::exec::enabled() {
        family::cancel_wait();
        family::pidfd::retire(task);
        if let Some((code, fatal)) = family::leave(task, status) {
            super::files::release_image(current().tgid);
            let usage = super::interval::release();
            if memory::bank() != 0 {
                let pid = current().tgid;
                super::files::pty::retire(pid);
                family::exit(pid, code, fatal, usage);
                last = true;
            }
        }
        super::files::leave(task.slot);
    }
    {
        let handle = owned(task.slot);
        let mut slot = handle.0.borrow_mut();
        slot.state = None;
        slot.bank = 0;
    }
    let address = owned(task.slot)
        .0
        .borrow_mut()
        .addresses
        .take()
        .map_or(0, |a| a.take_clear_tid());
    // A joiner may observe the zero directly, without entering futex.
    // Release the slot before making that zero visible. The exiting CPU
    // must not touch the slot again, even while delivering clear_tid.
    {
        let mut owner = smp::lock(&QUEUE);
        let run = owner.get_or_insert_with(Run::default);
        if task == Key::INITIAL {
            run.status = Some(status);
        }
        run.queue.handoff(Departure::Exit(task));
        run.retiring += 1;
    }
    if address != 0 && memory::store_tid(address, 0) {
        wake(key(address, false).unwrap(), 1, u32::MAX);
    }
    if last {
        memory::retire_files();
    }
    record(4);
}

fn key(address: u64, private: bool) -> Result<WordKey, u32> {
    // Anonymous mappings only. No shared file owner to substitute.
    resolve_key(
        current().tgid.into(),
        address,
        private,
        |_| Ok(None),
        || 14u32,
    )
}

pub fn futex(args: [u64; 6]) -> Result<Option<u64>, u32> {
    if args[0] & 3 != 0 {
        return Err(22);
    }
    let key = key(args[0], args[1] & 128 != 0)?;
    match args[1] {
        0 | 128 | 9 | 137 | 265 | 393 => {
            let request = WaitRequest::parse(args, |va| {
                let mut bytes = [0; 16];
                memory::read(va, &mut bytes)?;
                Ok(bytes)
            })?;
            let deadline = request.timeout.map(super::time::deadline).transpose()?;
            let bucket = &WAITERS[shard(key)];
            if super::exec::enabled() && smp::lock(bucket).needs_room() {
                // Only one CPU can enter this profile. Leave the shard
                // fully installed even when the allocation fails.
                let mut waiting = core::mem::replace(&mut *smp::lock(bucket), Waiters::EMPTY);
                let result = waiting.prepare();
                *smp::lock(bucket) = waiting;
                result?;
            }
            loop {
                // Resolve a possible zero page first. Never wait for the
                // bucket while holding the translation guard. Recheck the
                // user word with both the PTE and the bucket pinned.
                if memory::with_word(args[0], |p| {
                    let Some(mut guard) = bucket.try_lock(smp::pin(), 0) else {
                        return Ok(false);
                    };
                    guard.register(key, &request, active(), || {
                        let word;
                        // SAFETY: validated, aligned and resident until
                        // registration. No Rust alias to user storage.
                        unsafe {
                            asm!("ldr {word:w}, [{p}]", word=out(reg) word, p=in(reg) p,
                                      options(nostack,preserves_flags))
                        }
                        Ok(word)
                    })?;
                    Ok(true)
                })? {
                    break;
                }
            }
            record(2);
            if let Some(at) = deadline {
                alarm(at, Some(shard(key)));
            }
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
    let mut total = 0;
    loop {
        let n = wake_batch(key, limit - total, bits);
        total += n as u32;
        if n < BOOT || total == limit || !super::exec::enabled() {
            return total as u64;
        }
    }
}
fn wake_batch(key: WordKey, limit: u32, bits: u32) -> usize {
    let mut out = [Key::INITIAL; BOOT];
    let n = smp::lock(&WAITERS[shard(key)]).wake(key, limit, bits, &mut out);
    if n != 0 {
        let mut owner = smp::lock(&QUEUE);
        let run = owner.as_mut().unwrap();
        let queue = &mut run.queue;
        for &task in &out[..n] {
            let (tid, state) = queue.state[task.slot];
            assert!(tid == task.tid && queue.results[task.slot].is_none());
            // A canceled local timer may still fire once. Expiry
            // rechecks the current owner and deadline under QUEUE.
            run.alarms[task.slot] = None;
            match state {
                State::Sleeping => queue.enqueue(task, State::Sleeping),
                // Selected before the other CPU handed off its frame.
                // Only latch the result. The owner completes publication.
                State::Active => record(5),
                _ => unreachable!(),
            }
            queue.results[task.slot] = Some(0);
            record(3);
        }
        let kick = run.kick();
        drop(owner);
        if kick {
            smp::notify();
        }
        irq::competing();
    }
    n
}

// Only this CPU can install an alarm on its clock. IRQs remain masked
// from registration to handoff, so expiry always sees a saved frame.
pub fn alarm(at: u64, bucket: Option<usize>) {
    let cpu = smp::cpu();
    let task = active();
    let mut owner = smp::lock(&QUEUE);
    let run = owner.get_or_insert_with(Run::default);
    if run.queue.results[task.slot].is_some() {
        // The peer has already claimed the futex and latched success.
        return;
    }
    assert!(run.alarms[task.slot].is_none());
    run.alarms[task.slot] = Some(Alarm {
        at,
        cpu,
        task,
        bucket,
    });
    let due = run.next_alarm(cpu).unwrap().at;
    drop(owner);
    irq::task_deadline(due);
}

#[inline(never)]
pub fn expire() -> bool {
    let mut ready = false;
    let mut kick = false;
    let cpu = smp::cpu();
    let now = irq::ticks();
    let due = loop {
        let mut owner = smp::lock(&QUEUE);
        let run = owner.as_mut().unwrap();
        let Some(alarm) = run.next_alarm(cpu) else {
            break 0;
        };
        if alarm.at > now {
            break alarm.at;
        }
        let task = alarm.task;
        let result = if let Some(index) = alarm.bucket {
            // Never wait for the futex lock under QUEUE. Rearm the
            // overdue PPI on contention. Removing the exact waiter
            // chooses a single winner against an explicit wake.
            let Some(mut bucket) = WAITERS[index].try_lock(smp::pin(), 0) else {
                break alarm.at;
            };
            if !bucket.cancel(task) {
                // The waking CPU has removed it and will deliver success.
                run.alarms[task.slot] = None;
                continue;
            }
            record(25);
            0u64.wrapping_sub(110)
        } else {
            record(24);
            0
        };
        run.alarms[task.slot] = None;
        run.file_waiters[task.slot] = false;
        run.queue.enqueue(task, State::Sleeping);
        run.queue.results[task.slot] = Some(result);
        ready = true;
        // An idle owner returns straight to selection. A single ready
        // task does not need a second CPU to leave WFI.
        if !run.sleeping[cpu] || run.queue.count > 1 {
            kick |= run.kick();
        }
    };
    irq::task_deadline(due);
    if kick {
        smp::notify();
    }
    ready
}

// Single-CPU boot profile, IRQs masked. No queue lock crosses a
// doorbell, a cache copy, or a task handoff.
pub fn slot() -> usize {
    active().slot
}
pub fn park_files() {
    let slot = slot();
    let mut owner = smp::lock(&QUEUE);
    let run = owner.get_or_insert_with(Run::default);
    assert!(!core::mem::replace(&mut run.file_waiters[slot], true));
}

// Single CPU, no IRQ or handoff between subscribing and parking.
// A timeout and multiple endpoints may all try to wake the same slot.
pub fn wake_files(slots: impl IntoIterator<Item = usize>) {
    let mut iter = slots.into_iter().peekable();
    if iter.peek().is_none() {
        return;
    }
    let mut owner = smp::lock(&QUEUE);
    let Some(run) = owner.as_mut() else { return };
    let mut any = false;
    for slot in iter {
        if !core::mem::take(&mut run.file_waiters[slot]) {
            continue;
        }
        any = true;
        let tid = run.queue.state[slot].0;
        run.alarms[slot] = None;
        run.queue.enqueue(Key { slot, tid }, State::Sleeping);
    }
    if !any {
        return;
    }
    run.kick();
    let due = run.next_alarm(0).map_or(0, |a| a.at);
    drop(owner);
    irq::task_deadline(due);
    irq::competing();
}

pub fn park_io(wait: bool) {
    let key = active();
    let mut owner = smp::lock(&QUEUE);
    let run = owner.get_or_insert_with(Run::default);
    if wait {
        assert!(run.io.owner.is_some());
        assert!(run.io.waiting[key.slot].replace(key).is_none());
        io_record(2);
    } else {
        assert!(run.io.owner.replace(key).is_none());
        io_record(0);
    }
}

pub(crate) fn block_io(slot: usize, write: bool, n: usize) {
    let bank = owned(slot).0.borrow().bank;
    super::interval::block_io(slot, bank, write, n);
}

pub fn complete_io() -> bool {
    use super::files::Outcome;
    let value = match super::files::complete() {
        Outcome::Stale => {
            io_record(5);
            return false;
        }
        Outcome::Submit => {
            // A synchronous write now needs its flush. The original
            // owner and backpressure waiters stay parked.
            super::store_notify();
            return false;
        }
        Outcome::Ready(value) => value.unwrap_or_else(|e| 0u64.wrapping_sub(e.into())),
        Outcome::Wait | Outcome::Blocked | Outcome::Restart => unreachable!(),
    };
    let mut guard = smp::lock(&QUEUE);
    let run = guard.as_mut().unwrap();
    let key = run.io.owner.take().unwrap();
    let q = &mut run.queue;
    assert!(q.results[key.slot].replace(value).is_none());
    // Give contenders a turn before a multi-block continuation can
    // immediately resubmit. Rotate after the last owner so a pair of
    // low-numbered slots cannot starve the rest. Only the owner receives
    // a result. Each contender rechecks the grant and its own condition.
    let n = run.io.waiting.len();
    for step in 1..n {
        let slot = (key.slot + step) % n;
        if let Some(waiter) = run.io.waiting[slot].take() {
            assert!(q.results[slot].is_none());
            q.enqueue(waiter, State::Sleeping);
        }
    }
    q.enqueue(key, State::Sleeping);
    io_record(1);
    true
}

pub fn io_record(index: usize) {
    // SAFETY: distinct from all other reports, owned by boot CPU.
    unsafe {
        let p = (0xa900 as *mut u64).add(index);
        p.write_volatile(p.read_volatile() + 1);
    }
}

// Births, transfers, waits, wakes, individual exits, early wakes, migrations.
fn record(index: usize) {
    // Indices 24 and 25 count completed sleeps and futex timeouts.
    // SAFETY: each CPU owns a distinct report area.
    unsafe {
        let p = ((0xa060 + smp::cpu() * 512) as *mut u64).add(index);
        p.write_volatile(p.read_volatile() + 1);
    }
}

pub(super) fn exec_frame(frame: &mut Frame, start: super::exec::Start) {
    family::exec();
    *frame = Frame {
        x: [0; 31],
        sp: start.sp,
        pc: start.entry,
        state: frame.state & 0x3c0,
        tls: 0,
        reserved: 0,
    };
}

fn clear_vectors(_image: *mut Vectors) {
    let clean = Vectors {
        lanes: [0; 64],
        fpcr: 0,
        fpsr: 0,
    };
    clean.apply(_image);
}

#[no_mangle]
extern "C" fn switch_task(action: Action, frame: &mut Frame, _image: *mut Vectors) {
    assert!(!smp::pin().disabled());
    if action == Action::Exec {
        clear_vectors(_image);
        return;
    }
    if matches!(action, Action::Deliver | Action::Sigreturn) {
        return signals(frame, _image, action == Action::Sigreturn);
    }
    let old = active();
    if matches!(action, Action::Yield | Action::Slice) {
        let mut owner = smp::lock(&QUEUE);
        let Some(run) = owner.as_mut() else { return };
        if run.queue.count == 0 {
            if action == Action::Slice {
                run.untimed[smp::cpu()] = true;
            }
            return;
        }
    }
    if action == Action::Freeze {
        super::interval::suspend();
        // The slot stays Active. No other CPU can select its saved
        // frame, and the running thread is not counted as a transfer.
        save(old, *frame, _image);
        let handle = owned(old.slot);
        let slot = handle.0.borrow();
        let lane = core::ptr::addr_of!(slot.fp.lanes[63]) as u64;
        drop(slot);
        freeze(old.tid, lane);
    }
    irq::stop();
    let departure = match action {
        Action::Return | Action::Freeze | Action::Exec | Action::Deliver | Action::Sigreturn => {
            unreachable!()
        }
        Action::Exit => {
            retire(old, frame.x[0]);
            None
        }
        Action::Yield | Action::Slice => Some(Departure::Yield(save(old, *frame, _image))),
        Action::Park => Some(Departure::Park(save(old, *frame, _image))),
    };
    select(departure, action == Action::Exit, frame, _image);
    // A peer may have taken the last rival before handoff.
    if action == Action::Slice && active() != old {
        irq::rotation();
    }
    if super::exec::enabled() {
        signals(frame, _image, false)
    }
}

fn signals(frame: &mut Frame, image: *mut Vectors, mut restore: bool) {
    loop {
        use super::files::Resumed;
        if family::hold()
            || !family::exiting()
                && (!family::resume_wait(frame)
                    || frame.x[8] == 137 && !super::process::resume_signal(frame))
        {
            irq::stop();
            let parked = save(active(), *frame, image);
            select(Some(Departure::Park(parked)), false, frame, image);
            restore = false;
            continue;
        }
        match super::files::resume(frame) {
            Resumed::Ready => (),
            Resumed::Exec(start) => {
                exec_frame(frame, start);
                clear_vectors(image);
                return;
            }
            Resumed::Parked => {
                irq::stop();
                let parked = save(active(), *frame, image);
                select(Some(Departure::Park(parked)), false, frame, image);
                restore = false;
                continue;
            }
        }
        if let Some((code, _)) = family::exit_status() {
            irq::stop();
            retire(active(), code);
            select(None, true, frame, image);
            restore = false;
            continue;
        }
        let Err(signal) = super::process::boundary(frame, image, restore) else {
            return;
        };
        if matches!(signal, 19..=22) {
            if memory::bank() == 0 {
                return;
            }
            irq::stop();
            family::stop(signal);
            assert!(family::hold());
            let saved = save(active(), *frame, image);
            select(Some(Departure::Park(saved)), false, frame, image);
            restore = false;
            continue;
        }
        // Default fatal action or invalid user signal frame. Retire
        // just the issuing process, publishing its signal to the parent.
        if memory::bank() == 0 {
            finish_group(128 + signal as u64)
        }
        irq::stop();
        family::terminate(signal as u64, true);
        retire(active(), signal as u64);
        select(None, true, frame, image);
        restore = false;
    }
}

impl Vectors {
    pub(super) fn capture(_image: *mut Vectors) -> Self {
        // SAFETY: assembly owns the entry image or live softfloat lanes.
        unsafe {
            #[cfg(kernel_simd)]
            {
                _image.read()
            }
            #[cfg(not(kernel_simd))]
            {
                let mut out = core::mem::MaybeUninit::uninit();
                snapshot_fp(out.as_mut_ptr());
                out.assume_init()
            }
        }
    }
    pub(super) fn apply(&self, _image: *mut Vectors) {
        // SAFETY: the kernel never uses live FP registers in softfloat.
        unsafe {
            #[cfg(kernel_simd)]
            _image.write(*self);
            #[cfg(not(kernel_simd))]
            resume_fp(self);
        }
    }
}

// Freeze records are outside both kernel stacks. The host waits for
// both stores, then discards the stacks and the whole virtual machine.
fn checkpoint() -> *mut u64 {
    (0xa500 + smp::cpu() * 64) as *mut u64
}

fn freeze(tid: u32, lane: u64) -> ! {
    assert!(!smp::pin().disabled());
    let cpu = smp::cpu();
    // SAFETY: per-CPU supervisor records. The test runner uses the
    // saved Q31 address for a corruption control only.
    unsafe {
        checkpoint().cast::<[u64; 4]>().write_volatile([
            0x1840 + cpu as u64,
            tid as u64,
            irq::ticks(),
            lane,
        ]);
        asm!("dsb sy", "str w0, [x1]", "2: b 2b", in("w0") 0x1840u32 + cpu as u32,
             in("x1") crate::ENDPOINT + 0x18, options(noreturn, nostack));
    }
}

pub fn freeze_idle() -> ! {
    freeze(0, 0)
}

#[no_mangle]
extern "C" fn enter_peer(frame: *mut Frame, image: *mut Vectors, restore: usize) {
    if restore != 0 {
        // SAFETY: this CPU owns the saved header and a fresh stack.
        let (tag, tid, frozen) = unsafe {
            let p = checkpoint();
            (p.read(), p.add(1).read(), p.add(2).read())
        };
        assert!(tag == 0x1840 + smp::cpu() as u64 && irq::ticks() >= frozen);
        irq::resume_clock();
        if tid != 0 {
            let task = active();
            let mut owner = smp::lock(&QUEUE);
            let run = owner.get_or_insert_with(Run::default);
            assert!(
                tid == u64::from(task.tid)
                    && run.queue.state[task.slot] == (task.tid, State::Active)
            );
            // A competing task may have arrived while this CPU was
            // frozen. Reconstruct pending SGIs from the ready queue.
            let compete = run.queue.count != 0;
            run.untimed[smp::cpu()] = !compete;
            drop(owner);
            if compete {
                irq::competing();
            }
            return restore_task(task, None, frame, image, false, false);
        }
    }
    // Idle resumes at selection, never on the saved EL1 stack.
    select(None, false, frame, image)
}

fn select(
    mut departure: Option<Departure>,
    mut retired: bool,
    frame: *mut Frame,
    _image: *mut Vectors,
) {
    // A blocked task also switches out when the next owner is idle.
    // A yield or expired slice counts only on actual transfer.
    let mut switching = None;
    if super::exec::enabled() && departure.is_some() {
        super::interval::suspend();
    }
    let (task, result, compete) = loop {
        let mut owner = smp::lock(&QUEUE);
        let run = owner.get_or_insert_with(Run::default);
        run.sleeping[smp::cpu()] = false;
        let q = &mut run.queue;
        // A peer may be delivering the last wake without an active slot.
        if core::mem::take(&mut retired) {
            run.retiring -= 1;
        }
        if let Some(out) = departure.take() {
            let out = match out {
                Departure::Park(saved) if q.results[saved.0.slot].is_some() => {
                    Departure::Yield(saved)
                }
                other => other,
            };
            switching = Some(matches!(out, Departure::Park(_)));
            q.handoff(out);
        }
        if let Some((task, _)) = q.select() {
            let result = q.results[task.slot].take();
            let compete = q.count != 0;
            run.untimed[smp::cpu()] = !compete;
            let kick = run.kick();
            drop(owner);
            if kick {
                smp::notify();
            }
            if compete && !super::exec::enabled() {
                irq::competing();
            }
            break (task, result, compete);
        }
        if !run.finished
            && run.retiring == 0
            && run.io.owner.is_none()
            // A process can deliberately park indefinitely in a file or
            // signal wait. Stay in WFI so a later interrupt can resume it.
            && !run.file_waiters.iter().any(|v|*v)
            && !(super::exec::enabled() && super::files::listening())
            && run.alarms.iter().all(Option::is_none)
            && !(super::exec::enabled() && super::interval::real_pending())
            && !q
                .state
                .iter()
                .any(|&(_, s)| matches!(s, State::Active | State::Starting))
        {
            let ended = q.empty();
            let status = run.status.unwrap_or(0);
            run.finished = true;
            drop(owner);
            if ended {
                finish_group(status);
            }
            // No external wake source or timer in this profile.
            finish(0xbad6);
        }
        run.untimed[smp::cpu()] = false;
        run.sleeping[smp::cpu()] = true;
        if run.io.owner.is_some() {
            io_record(4)
        }
        drop(owner);
        if super::exec::enabled() {
            super::system_info::idle();
        } else {
            smp::sleep();
        }
    };
    if super::exec::enabled() {
        if let Some(voluntary) = switching {
            if voluntary || task != active() {
                super::interval::switched(voluntary);
            }
        }
    }
    restore_task(task, result, frame, _image, true, compete);
}

fn restore_task(
    task: Key,
    result: Option<u64>,
    frame: *mut Frame,
    _image: *mut Vectors,
    transfer: bool,
    compete: bool,
) {
    let handle = owned(task.slot);
    let mut slot = handle.0.borrow_mut();
    let (tid, mut next, source) = slot.saved.take().unwrap();
    assert!(task.tid == tid && next.state & 31 == 0);
    if let Some(value) = result {
        next.x[0] = value;
        // Negative image only: damage the saved high half of Q31 on
        // delivery, even when exception entry and clone were correct.
        #[cfg(lose_q31)]
        // SAFETY: immutable supervisor-only fault injection selector.
        if unsafe { (0x11f010 as *const u64).read() } == 1 {
            slot.fp.lanes[63] = 0;
        }
    }
    // SAFETY: this CPU owns the return frame. Peer entry hands us an
    // uninitialized buffer, so do not form a reference before this store.
    ACTIVE[smp::cpu()].0.set(task);
    if super::exec::enabled() {
        let bank = slot.bank;
        let remaining = slot.remaining.take();
        drop(slot);
        family::restore(task, bank);
        super::interval::resume_kernel();
        if let Some(ticks) = remaining {
            let addr = match next.x[8] as u32 {
                101 => next.x[1],
                115 if next.x[1] & 1 == 0 => next.x[3],
                _ => 0,
            };
            if addr != 0 {
                let hz = irq::hz();
                let mut bytes = [0; 16];
                bytes[..8].copy_from_slice(&(ticks / hz).to_le_bytes());
                bytes[8..].copy_from_slice(&((ticks % hz) * 1_000_000_000 / hz).to_le_bytes());
                if memory::store(addr, &bytes).is_err() {
                    next.x[0] = (-14i64) as u64;
                }
            }
        }
        slot = handle.0.borrow_mut();
        // Replacing the active user mappings can itself take longer
        // than a slice on nested KVM. Start charging the incoming task
        // only once it can actually use its address space.
        if compete {
            let ns = slot.state.as_ref().map_or(
                super::process::State::USER_SLICE_NS,
                super::process::State::slice_ns,
            );
            irq::competing_for(ns);
        }
    }
    unsafe { frame.write(next) }
    if source != usize::MAX && source != smp::cpu() {
        record(6);
    }
    if transfer {
        record(1);
    }
    // SAFETY: selected task owns a complete image. Replace only the
    // return buffer in B. In A only integer code follows resume_fp.
    slot.fp.apply(_image);
}
