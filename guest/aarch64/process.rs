// SPDX-License-Identifier: GPL-3.0-or-later
//! One initial user namespace. Each process owns its signal table.
//! Threads share dispositions. Task state follows the saved thread slot.
use super::{memory, schedule, smp};
use core::convert::Infallible;
mod prctl;
mod scheduling;
pub use prctl::prctl;
pub use scheduling::placement;
mod credentials;
pub(crate) mod keys;
pub use credentials::{credential, group_count, inspect, inspect_proc, ExecIdentity, MAX_GROUPS};
mod resources;
pub(crate) use resources::check_birth;
pub mod seccomp;
mod signals;
pub use resources::{limits, locked, nofile, stack_limit};
use signals::Signals;
pub use signals::{
    boundary, broken_pipe, fault, interruptible, poll_mask, restart, restore_on_return,
    resume_signal, signalfd_count, signalfd_events, signalfd_read, signalfd_wait, wait_signal,
};
use trames_execution::Aarch64Abi;
use trames_kernel::{
    credentials::{
        namespace::{self, Hierarchy, Layer},
        Identity, Namespace,
    },
    rseq::RseqFor,
    signal::{Action, ActionTable, AltStack, ControlOperation, Controls, MaskInput},
    sync::guest::{Local, Preemption, SingleCpu, SpinLock},
    task::name::{self, Name},
    user_access::{Failure, UserMemory},
};

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Initial;
impl Hierarchy for Initial {
    fn layer(&self) -> Option<&Layer<Self>> {
        None
    }
}
impl Namespace for Initial {
    fn is_initial(&self) -> bool {
        true
    }
    fn local(&self, group: bool, id: u32) -> Option<u32> {
        namespace::local(self, group, id)
    }
    fn global(&self, group: bool, id: u32) -> Option<u32> {
        namespace::global(self, group, id)
    }
    fn visible(&self, group: bool, id: u32) -> u32 {
        self.local(group, id).unwrap_or(65534)
    }
    fn may_setgroups(&self) -> bool {
        namespace::may_setgroups(self)
    }
    fn root_applies(&self, root: u32) -> bool {
        namespace::root_applies(self, root)
    }
}

struct Subject<'a>(&'a Identity<Initial>);
impl trames_kernel::files::permission::Subject for Subject<'_> {
    fn fsuid(&self) -> u32 {
        self.0.fsuid
    }
    fn in_group(&self, gid: u32) -> bool {
        self.0.in_group(gid)
    }
    fn inode_cap(&self, cap: u32, uid: u32, gid: u32) -> bool {
        self.0.inode_cap(cap, uid, gid)
    }
}

pub fn has_cap(cap: u32) -> bool {
    schedule::with_state(|task| task.ids.get_or_insert_with(Default::default).has_cap(cap))
}

pub fn sys_admin() -> bool {
    has_cap(trames_kernel::credentials::capabilities::SYS_ADMIN)
}

pub fn wake_alarm() -> bool {
    has_cap(trames_kernel::credentials::capabilities::WAKE_ALARM)
}

pub(crate) mod uts;
pub use uts::uts;

pub mod permission;

pub fn access(inode: trames_kernel::files::permission::Inode, want: u32) -> Result<(), u32> {
    access_as(inode, want, false).map(|_| ())
}
pub fn check_execute(inode: trames_kernel::files::permission::Inode) -> Result<u32, u32> {
    access_as(inode, 1, false)
}
pub fn access_as(
    inode: trames_kernel::files::permission::Inode,
    want: u32,
    real: bool,
) -> Result<u32, u32> {
    schedule::with_state(|task| {
        let ids = task.ids.get_or_insert_with(Default::default);
        let mut view;
        let caller = if real {
            view = ids.clone();
            view.use_real_ids();
            Subject(&view)
        } else {
            Subject(ids)
        };
        if inode
            .allows(&caller, want, || None, |_, id| id)
            .map_err(|_| 5u32)?
        {
            Ok(caller.0.fsuid)
        } else {
            Err(13)
        }
    })
}

#[derive(Default)]
pub struct State {
    // The boot heap is single-CPU. Static SMP profiles keep this
    // absent until a per-CPU allocator can own credential lifetimes.
    pub(crate) parent_signal: u32,
    name: Name,
    controls: prctl::Thread,
    personality: trames_kernel::task::personality::Personality,
    scheduling: trames_kernel::scheduling::Policy,
    ids: Option<Identity<Initial>>,
    keys: Option<keys::Selection>,
    dump: credentials::Dump,
    limits: Option<resources::Limits>,
    rseq: RseqFor<Local<Active>>,
    signals: Signals,
    filters: seccomp::Filters,
    mask: u64,
    alt: AltStack,
}

impl State {
    pub fn preempt(&self) {
        self.rseq.preempt()
    }
    pub fn child(&mut self, share_vm: bool, tid: u32) -> Self {
        // CLONE_VM threads inherit the mask but not the alternate stack.
        let scheduling = trames_kernel::scheduling::Policy::default();
        scheduling.inherit(&self.scheduling);
        Self {
            scheduling,
            parent_signal: 0,
            name: self.name,
            controls: self.controls,
            personality: self.personality.fork(),
            keys: self.keys.as_ref().map(|k| k.fork()),
            ids: self.ids.as_ref().map(|parent| {
                let mut child = parent.clone();
                child.caps.no_new_privs = parent.caps.no_new_privs.fork();
                child
            }),
            dump: self.dump.child(share_vm),
            limits: super::exec::enabled().then(|| self.policy().clone()),
            rseq: Default::default(),
            signals: self.signals.thread(),
            filters: self.filters.child(tid),
            mask: self.mask,
            alt: AltStack::default(),
        }
    }
}

// Static SMP boots have no heap. Only their one thread group uses this table.
static ACTIONS: SpinLock<Option<ActionTable>> = SpinLock::new(None);

pub fn fork(shared: bool, clear_sighand: bool, tid: u32) -> State {
    schedule::with_state(|task| {
        let mut child = task.child(shared, tid);
        child.limits = Some(resources::copy(task.policy()));
        if !shared {
            child.rseq.inherit(&task.rseq);
        }
        child.alt = task.alt;
        child.signals = task.signals.fork(clear_sighand);
        child
    })
}

pub fn ids() -> [u32; 4] {
    schedule::with_state(|task| {
        let ids = task.ids.get_or_insert_with(Default::default);
        [ids.uid, ids.euid, ids.gid, ids.egid]
    })
}

#[derive(Default, Clone)]
pub(crate) struct Status {
    pub name: Name,
    pub uid: [u32; 4],
    pub gid: [u32; 4],
    pub groups: alloc::vec::Vec<u32>,
    pub caps: [u64; 5],
    pub nnp: bool,
    pub seccomp: (u32, usize),
    pub dumpable: bool,
    pub mask: u64,
    pub policy: u32,
    pub nice: i32,
}
impl State {
    pub(crate) fn status(&mut self) -> Status {
        let c = self.ids.get_or_insert_with(Default::default);
        Status {
            name: self.name,
            uid: [c.uid, c.euid, c.suid, c.fsuid],
            gid: [c.gid, c.egid, c.sgid, c.fsgid],
            groups: c.groups.clone(),
            caps: [
                c.caps.inheritable,
                c.caps.permitted,
                c.caps.effective,
                c.caps.bounding,
                c.caps.ambient,
            ],
            nnp: c.caps.no_new_privs.get(),
            seccomp: self.filters.status(),
            dumpable: self.dump.get(),
            mask: self.mask,
            policy: self.scheduling.policy(),
            nice: self.scheduling.nice(),
        }
    }
}

pub fn personality(word: u64) -> Result<u64, u32> {
    schedule::with_state(|s| s.personality.call(word).map_err(|e| e.0))
}

pub fn initial_name(value: Name) {
    schedule::with_state(|task| task.name = value)
}
pub fn parent_signal(args: [u64; 6]) -> Result<u64, u32> {
    if args[0] as u32 == 1 {
        if args[1] > 64 {
            return Err(22);
        }
        schedule::with_state(|s| s.parent_signal = args[1] as u32);
    } else {
        let sig = schedule::with_state(|s| s.parent_signal);
        memory::store(args[1], &sig.to_le_bytes())?;
    }
    Ok(0)
}

pub fn task_name(args: [u64; 6]) -> Result<u64, u32> {
    if args[0] as u32 == 15 {
        let value = name::import(args[1], memory::read)?;
        schedule::with_state(|task| task.name = value);
    } else {
        let value = schedule::with_state(|task| task.name);
        memory::store(args[1], &value)?;
    }
    Ok(0)
}

pub fn exec(identity: ExecIdentity, readable: bool, path: &[u8]) {
    schedule::with_state(|task| {
        identity.commit(task, readable);
        task.name = name::executable(path);
        task.alt = AltStack::default();
        task.rseq.clear();
        task.signals.exec();
    });
}

struct Active;
impl SingleCpu for Active {
    // The task can migrate between calls. Only its current owner can
    // access its local controls, and EL1 dispatch is not preemptible.
    fn preemption() -> &'static Preemption {
        smp::pin()
    }
}
impl Controls for Active {
    type Locks = Local<Active>;
    fn action(&self, signal: usize, next: Option<Action>) -> Action {
        if super::exec::enabled() {
            return schedule::with_state(|task| task.signals.action(signal, next));
        }
        smp::lock(&ACTIONS)
            .get_or_insert_with(ActionTable::default)
            .exchange(signal, next, |_| {})
    }
    fn mask(&self, input: MaskInput) -> u64 {
        schedule::with_state(|task| {
            let old = task.mask;
            if let Some(next) = input.apply(old) {
                task.mask = next;
                task.signals.unblock(next);
            }
            old
        })
    }
    fn stack(&self, sp: u64, next: Option<AltStack>) -> Result<AltStack, u32> {
        schedule::with_state(|task| task.alt.update::<Aarch64Abi>(sp, next))
    }
    fn pending(&self) -> u64 {
        schedule::with_state(|task| task.signals.pending() & task.mask)
    }
    fn rseq(&self) -> &RseqFor<Self::Locks> {
        unreachable!("registration uses the current slot directly")
    }
}

pub(super) struct User;
impl UserMemory for User {
    type Fault = Infallible;
    fn load(&mut self, at: u64, bytes: &mut [u8]) -> Result<(), Failure<Self::Fault>> {
        memory::read(at, bytes).map_err(Failure::Error)
    }
    fn store(&mut self, at: u64, bytes: &[u8]) -> Result<(), Failure<Self::Fault>> {
        memory::store(at, bytes).map_err(Failure::Error)
    }
}

pub fn control(number: u32, args: [u64; 6], sp: u64) -> Result<u64, u32> {
    // No task borrow or action-table lock spans a user copy.
    match ControlOperation::new(number, args, sp).progress(&mut User, &Active) {
        Ok(()) => Ok(0),
        Err(Failure::Error(code)) => Err(code),
        Err(Failure::Page(never)) => match never {},
    }
}

pub fn register(args: [u64; 6]) -> Result<u64, u32> {
    schedule::with_state(|t| {
        result(trames_kernel::rseq::Call::new(args).advance(&t.rseq, &mut User))
    })
    .map(|_| 0)
}
pub fn result<T>(value: Result<T, Failure<Infallible>>) -> Result<T, u32> {
    match value {
        Ok(v) => Ok(v),
        Err(Failure::Error(code)) => Err(code),
        Err(Failure::Page(never)) => match never {},
    }
}
