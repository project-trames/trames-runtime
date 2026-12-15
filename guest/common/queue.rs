// SPDX-License-Identifier: GPL-3.0-or-later
//! Runnable ownership and shared-VM thread admission. A slot can be reused
//! only after exit, and a runnable or parked slot always owns its saved frame.
use trames_execution::SyscallEntry;
use trames_kernel::{
    clone::{BirthPlan, CloneAbi, CloneFor, CLONE_SETTLS},
    identity::Ids,
};

#[cfg(target_arch = "x86_64")]
pub const TASKS: usize = 16;
#[cfg(target_arch = "aarch64")]
use super::slots::{Slots as Column, BOOT as TASKS};
#[cfg(target_arch = "x86_64")]
type Column<T> = [T; TASKS];
#[cfg(target_arch = "x86_64")]
pub(crate) type TaskMask = u64;
#[cfg(target_arch = "x86_64")]
pub(super) const ALL: TaskMask = TaskMask::MAX >> (TaskMask::BITS as usize - TASKS);

// The monotonic TID distinguishes successive occupants of the same slot.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub slot: usize,
    pub tid: u32,
}
impl Key {
    pub(crate) const INITIAL: Self = Self { slot: 0, tid: 1 };
}

// Installed only after claiming the task and restoring its register frame.
// Each CPU keeps its own identity, even when a task moves to another CPU.
trames_kernel::thread_local! {
    static ACTIVE: core::cell::Cell<Key> = const { core::cell::Cell::new(Key::INITIAL) };
}
pub fn active() -> Key {
    ACTIVE.get()
}
pub(super) fn activate(task: Key) {
    ACTIVE.set(task);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    Empty,
    Starting,
    #[cfg(target_arch = "x86_64")]
    Remote,
    Active,
    Ready,
    BootReady,
    Sleeping,
    #[cfg(target_arch = "x86_64")]
    RemoteSleeping,
}

pub(super) struct Queue {
    ids: Ids,
    pub(super) state: Column<(u32, State)>,
    // Only runnable slots are linked. Never poll the blocked operations.
    ready: Column<Key>,
    pub(super) results: Column<Option<u64>>,
    head: usize,
    pub(super) count: usize,
    #[cfg(target_arch = "x86_64")]
    pub(super) free: TaskMask,
    #[cfg(target_arch = "aarch64")]
    live: usize,
    #[cfg(target_arch = "aarch64")]
    hint: usize,
    #[cfg(target_arch = "x86_64")]
    pub(super) remote: Option<Key>,
}
impl Default for Queue {
    fn default() -> Self {
        let mut state = [(0, State::Empty); TASKS];
        state[0] = (1, State::Active);
        Self {
            ids: Ids::default(),
            state: state.into(),
            ready: [Key::INITIAL; TASKS].into(),
            results: [None; TASKS].into(),
            head: 0,
            count: 0,
            #[cfg(target_arch = "x86_64")]
            remote: None,
            #[cfg(target_arch = "x86_64")]
            free: ALL & !1,
            #[cfg(target_arch = "aarch64")]
            live: 1,
            #[cfg(target_arch = "aarch64")]
            hint: 1,
        }
    }
}
impl Queue {
    #[cfg(target_arch = "aarch64")]
    pub(super) fn statistics(&self) -> (usize, usize, u32) {
        let mut live = 0;
        let mut runnable = 0;
        for &(_, state) in self.state.iter() {
            if matches!(state, State::Active | State::Ready | State::BootReady) {
                runnable += 1;
                live += 1;
            } else if state == State::Sleeping {
                live += 1;
            }
        }
        (live, runnable, self.ids.created())
    }
    #[cfg(target_arch = "aarch64")]
    pub(super) fn ready_capacity(&self) -> usize {
        self.ready.len()
    }

    #[cfg(target_arch = "aarch64")]
    pub(super) fn empty(&self) -> bool {
        self.live == 0
    }

    #[cfg(target_arch = "aarch64")]
    pub(super) fn candidate(&self) -> Result<usize, u32> {
        if crate::exec::enabled() {
            if !crate::files::sysctl::task_allowed(self.live, self.ids.created()) {
                return Err(11);
            }
        } else if self.live == TASKS {
            // The static boot payload supplies exactly TASKS stacks.
            return Err(11);
        }
        Ok((self.hint..self.state.len())
            .find(|&i| self.state[i].1 == State::Empty)
            .unwrap_or(self.state.len()))
    }

    #[cfg(target_arch = "aarch64")]
    pub(super) fn prepare(&mut self, index: usize) -> Result<(), u32> {
        self.results.ensure(index, || None)?;
        self.state.ensure(index, || (0, State::Empty))?;
        let old = self.ready.len();
        self.ready.ensure(index, || Key::INITIAL)?;
        // A wrapped FIFO's low prefix stays put. Move the suffix upward
        // in reverse order so that the wrap still occurs at the new end.
        if self.ready.len() > old && self.head + self.count > old {
            let delta = self.ready.len() - old;
            for i in (self.head..old).rev() {
                self.ready[i + delta] = self.ready[i];
            }
            self.head += delta;
        }
        Ok(())
    }

    #[cfg(target_arch = "aarch64")]
    pub(super) fn claim(&mut self, slot: usize) -> Result<Key, u32> {
        assert!(self.state[slot].1 == State::Empty && self.results[slot].is_none());
        let tid = self.ids.allocate().ok_or(11u32)?;
        self.hint = slot + 1;
        self.live += 1;
        self.state[slot] = (tid, State::Starting);
        Ok(Key { slot, tid })
    }

    #[cfg(target_arch = "aarch64")]
    pub(super) fn release(&mut self, key: Key) {
        assert_eq!(self.state[key.slot].0, key.tid);
        self.state[key.slot] = (0, State::Empty);
        self.hint = self.hint.min(key.slot);
        self.live -= 1;
    }

    #[cfg(target_arch = "x86_64")]
    pub(super) fn reserve(&mut self) -> Option<Key> {
        if self.free == 0 {
            return None;
        }
        let slot = self.free.trailing_zeros() as usize;
        let tid = self.ids.allocate()?;
        self.free &= !(1 << slot);
        self.state[slot] = (tid, State::Starting);
        Some(Key { slot, tid })
    }

    pub(super) fn enqueue(&mut self, key: Key, from: State) {
        self.push(key, from, State::Ready);
    }

    pub(super) fn push(&mut self, key: Key, from: State, ready: State) {
        assert!(self.state[key.slot] == (key.tid, from) && self.count < self.ready.len());
        self.state[key.slot].1 = ready;
        let pos = (self.head + self.count) % self.ready.len();
        self.ready[pos] = key;
        self.count += 1;
    }

    pub(super) fn handoff(&mut self, departure: Departure) {
        match departure {
            Departure::Yield(Saved(old)) => self.enqueue(old, State::Active),
            Departure::Park(Saved(old)) => {
                assert!(self.state[old.slot] == (old.tid, State::Active));
                self.state[old.slot].1 = State::Sleeping;
            }
            Departure::Exit(old) => {
                assert!(self.state[old.slot] == (old.tid, State::Active));
                #[cfg(target_arch = "aarch64")]
                self.release(old);
                #[cfg(target_arch = "x86_64")]
                {
                    self.state[old.slot] = (0, State::Empty);
                    self.free |= 1 << old.slot;
                }
            }
        }
    }

    pub(super) fn select(&mut self) -> Option<(Key, bool)> {
        if self.count == 0 {
            return None;
        }
        // The single boot CPU is eligible for every ready thread.
        let next = self.ready[self.head];
        self.head = (self.head + 1) % self.ready.len();
        self.count -= 1;
        let (tid, state) = self.state[next.slot];
        assert!(tid == next.tid && matches!(state, State::Ready | State::BootReady));
        self.state[next.slot].1 = State::Active;
        Some((next, state == State::BootReady))
    }

    // A forwarded syscall, rejected fault or descriptor continuation must
    // run on the boot CPU. Remove the first transferable frame, keeping
    // every other FIFO position stable. Only the live queue is examined.
    #[cfg(target_arch = "x86_64")]
    pub(super) fn lend(&mut self) -> Option<(Key, Option<u64>)> {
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
pub(super) struct Saved(pub(super) Key);
pub(super) enum Departure {
    Yield(Saved),
    Park(Saved),
    Exit(Key),
}

// One initial thread group and one namespace in this boot profile.
pub(super) fn thread<A: CloneAbi>(entry: SyscallEntry<A>) -> Result<BirthPlan<A>, u32> {
    let request = CloneFor::decode(entry, |_, _| Err(14)).ok_or(38u32)??;
    let args = request.arguments;
    let plan = request.admit(|| true, || true, || false)?;
    thread_plan(args, plan)
}

pub(super) fn thread_plan<A: CloneAbi>(
    args: trames_kernel::clone::CloneArguments,
    plan: BirthPlan<A>,
) -> Result<BirthPlan<A>, u32> {
    // This boot profile has one shared VM, filesystem and descriptor set.
    // Only offer the forms whose side effects are implemented here.
    use trames_kernel::credentials::namespace::transition::{
        FILES, FS, SIGHAND, SYSVSEM, THREAD, VM,
    };
    const SHARED_THREAD: u64 = VM | FS | FILES | SIGHAND | THREAD;
    const TID_FLAGS: u64 = 0x100000 | 0x200000 | 0x1000000;
    // This profile has no semop and therefore no undo entries. Accept
    // both empty and shared empty undo lists via common clone admission.
    if !plan.threaded
        || args.flags & !(CLONE_SETTLS | TID_FLAGS | SYSVSEM | trames_kernel::clone::CLONE_PIDFD)
            != SHARED_THREAD
    {
        return Err(38);
    }
    if args.stack >= A::ADDRESS_LIMIT {
        return Err(22);
    }
    Ok(plan)
}
