// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-CPU launch. Process slots own private address spaces. Exit
//! records outlive slot reuse and are matched only by monotonic PID.
use super::*;
use crate::{files, process};
use alloc::{rc::Rc, sync::Arc};
mod groups;
use groups::recipient;
pub(crate) use groups::subreaper;
pub(super) use groups::{exit_status, hold, join, leave, pid, task_pid};
pub use groups::{member, terminate, visit_siblings};
pub(super) mod pidfd;
pub use pidfd::{getfd as pidfd_getfd, open as pidfd_open};
use trames_kernel::{
    clone::CloneFor,
    lifecycle::{
        parents::Parentage,
        wait::{call::Call, output::Output, Record, Wait},
    },
    user_access::Failure,
};

use crate::interval::{self, Accounts};
struct Zombie {
    status: process::Status,
    usage: Accounts,
    switches: (u64, u64),
}
struct Child {
    start: u64,
    zombie: Option<alloc::boxed::Box<Zombie>>,
    pidfd: Option<Rc<files::pidfd::Target>>,
    session: u32,
    execed: bool,
    child_tid: Option<u64>,
    borrowed: Option<(usize, Key)>,
    record: Record,
    parent: u32,
    uid: u32,
}
struct Family {
    threads: Slots<Option<Rc<files::pidfd::Target>>>,
    children: alloc::vec::Vec<Option<Child>>,
    waiting: Slots<Option<Call<Key>>>,
}
struct Single(RefCell<Family>);
// SAFETY: used only on CPU 0 in the single-CPU dynamic profile. All
// borrows end before returning to assembly, including when parking.
unsafe impl Sync for Single {}
const EMPTY: Family = Family {
    threads: Slots::new([const { None }; BOOT]),
    children: alloc::vec::Vec::new(),
    waiting: Slots::new([const { None }; BOOT]),
};
static FAMILY: Single = Single(RefCell::new(EMPTY));
pub(super) fn prepare(index: usize) -> Result<(), u32> {
    let mut family = FAMILY.0.borrow_mut();
    family.threads.ensure(index, || None)?;
    family.waiting.ensure(index, || None)
}

fn count(index: usize) {
    // SAFETY: single writer to the private process report.
    unsafe {
        let p = (0xaa00 as *mut u64).add(index);
        p.write_volatile(p.read_volatile() + 1);
    }
}

pub(super) fn release() {
    *FAMILY.0.borrow_mut() = EMPTY;
    groups::release();
}

pub(crate) struct ProcessView {
    pub parent: u32,
    pub group: u32,
    pub session: u32,
    pub space: Option<usize>,
    pub start: u64,
    pub exit: i32,
    pub threads: u32,
    pub state: u8,
    pub task: process::Status,
    pub usage: Accounts,
    pub switches: (u64, u64),
}
fn switches(slot: usize) -> (u64, u64) {
    let thread = interval::thread(slot);
    (thread.voluntary, thread.involuntary)
}
pub(crate) fn view(pid: u32) -> Result<ProcessView, u32> {
    let family = FAMILY.0.borrow();
    let (group, session) = family.ids(pid).ok_or(3u32)?;
    let child = family
        .children
        .iter()
        .flatten()
        .find(|c| c.record.id == pid);
    let parent = child.map_or(0, |c| c.parent);
    let start = child.map_or(0, |c| c.start);
    if let Some(c) = child.filter(|c| c.record.exited) {
        return Ok(ProcessView {
            parent,
            group,
            session,
            start,
            exit: c.record.event.unwrap_or(0),
            space: None,
            threads: 1,
            state: b'Z',
            task: c.zombie.as_deref().unwrap().status.clone(),
            usage: c.zombie.as_deref().unwrap().usage,
            switches: c.zombie.as_deref().unwrap().switches,
        });
    }
    let (members, stopped) = groups::inspect(pid).ok_or(3u32)?;
    // The run slot may be reused after an individual leader exit. In
    // that case query a surviving member, never the new slot occupant.
    let (slot, sleeping) = {
        let queue = smp::lock(&QUEUE);
        let mut slot = members.iter().next().unwrap();
        let mut sleeping = false;
        if let Some(run) = queue.as_ref() {
            if let Some(i) = run
                .queue
                .state
                .iter()
                .position(|&(tid, state)| tid == pid && state != State::Empty)
            {
                slot = i
            }
            sleeping = run.queue.state[slot].1 == State::Sleeping;
        }
        (slot, sleeping)
    };
    let handle = owned(slot);
    let mut source = handle.0.borrow_mut();
    let space = Some(
        child
            .and_then(|c| c.borrowed)
            .map_or(source.bank, |(owner, _)| owner),
    );
    let task = source.state.as_mut().unwrap().status();
    let state = if stopped {
        b'T'
    } else if sleeping {
        b'S'
    } else {
        b'R'
    };
    Ok(ProcessView {
        parent,
        group,
        session,
        start,
        exit: 0,
        space,
        threads: members.len(),
        usage: interval::process(source.bank),
        switches: switches(slot),
        state,
        task,
    })
}

// Access checks must follow a surviving member if the leader has
// exited. Never inspect credentials in a recycled leader slot.
pub(crate) fn inspect_proc(pid: u32) -> Result<(), u32> {
    if pid == current().tgid {
        return Ok(());
    }
    let member = recipient(pid, 0).ok_or(3u32)?;
    super::target(member.tid, process::inspect_proc)?
}

pub(crate) fn process_slot(pid: u32) -> Option<usize> {
    recipient(pid, 0).map(|key| key.slot)
}

pub fn parent() -> u64 {
    if memory::bank() == 0 {
        return 0;
    }
    let family = FAMILY.0.borrow();
    let child = family
        .children
        .iter()
        .flatten()
        .find(|c| c.record.id == current().tgid)
        .unwrap();
    child.parent.into()
}

pub fn exiting() -> bool {
    exit_status().is_some()
}

pub fn isolated() -> bool {
    groups::isolated()
}

pub fn create(
    entry: SyscallEntry<Aarch64Abi>,
    frame: &Frame,
    image: *const Vectors,
) -> Result<(u64, bool), u32> {
    let request = CloneFor::decode(entry, memory::read).ok_or(38u32)??;
    let args = request.arguments;
    use trames_kernel::credentials::namespace::transition::CLONE_NEWNS;
    let plan = request.admit_with_thread_pidfd(
        true,
        || true,
        || true,
        || args.flags & CLONE_NEWNS != 0 && process::sys_admin(),
    )?;
    process::check_birth()?;
    if plan.threaded {
        if request.cgroup.is_some() {
            return Err(95);
        }
        let plan = queue::thread_plan(args, plan)?;
        return spawn_thread(plan, frame, image).map(|tid| (tid, false));
    }
    // Only private processes and vfork share the single-CPU loader.
    let extras = CLONE_NEWNS | 0x1000 | 0x80000 | 0x100000 | 0x200000 | 0x1000000 | (1 << 32);
    if !matches!(args.flags & !extras, 17 | 0x4111) {
        return Err(38);
    }
    let birth = pidfd::Birth::prepare(plan.pidfd)?;
    let bank = groups::vacant()?;
    files::check_fork()?;
    let domain = files::group_admit(request.cgroup)?;
    let (group, session) = ids();
    // A waitable zombie retains its own record, independent of reusable
    // execution slots. Reserve its storage before issuing a PID.
    let index = {
        let mut f = FAMILY.0.borrow_mut();
        match f.children.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                f.children.try_reserve(1).map_err(|_| 12u32)?;
                f.children.push(None);
                f.children.len() - 1
            }
        }
    };
    let space = memory::reserve_space(bank, plan.share_vm)?;
    let task = reserve()?;
    let mut family = FAMILY.0.borrow_mut();
    let child = &mut family.children[index];
    // The task has not been published. Namespace copying can fail,
    // and must happen without the queue spinlock or any parent effects.
    if let Err(e) = files::prepare_context(task.slot, plan.new_mounts) {
        let mut owner = smp::lock(&QUEUE);
        let q = &mut owner.as_mut().unwrap().queue;
        q.release(task);
        return Err(e);
    }
    space.commit();
    groups::begin(bank, task);
    let borrowed = plan.vfork.then(|| (memory::owner_id(), active()));
    if !plan.share_vm {
        memory::fork(bank);
    } else {
        memory::set_stack_limit(bank, process::stack_limit());
    }
    if let Some(address) = plan.parent_tid {
        memory::store_tid(address, task.tid);
    }
    files::fork(task.slot, task.tid, domain);
    let state = process::fork(plan.share_vm, plan.clear_sighand, task.tid);
    {
        let handle = owned(task.slot);
        let mut slot = handle.0.borrow_mut();
        slot.bank = bank;
        slot.addresses = Some(ThreadAddresses::new(plan.clear_tid));
        slot.state = Some(state);
    }
    let mut next = *frame;
    plan.start.apply(&mut next);
    let Saved(task) = save(task, next, image);
    let parent = current();
    let owner = Arc::new(Parentage::default());
    owner.set_parent_thread(parent.tid);
    *child = Some(Child {
        start: crate::time::monotonic().as_millis() as u64 / 10,
        zombie: None,
        pidfd: None,
        session,
        execed: false,
        child_tid: plan.child_tid,
        borrowed,
        parent: parent.tgid,
        uid: 0,
        record: Record {
            id: task.tid,
            group,
            owner: Some(owner),
            ..Default::default()
        },
    });
    if let Some(birth) = birth {
        birth.process(child.as_mut().unwrap())
    }
    drop(family);
    {
        let mut owner = smp::lock(&QUEUE);
        let run = owner.as_mut().unwrap();
        run.queue.enqueue(task, State::Starting);
        run.kick();
    }
    irq::competing();
    count(0);
    Ok((task.tid.into(), plan.vfork))
}

impl Family {
    // Walk only when the last thread leaves children. Use the live chain
    // so toggling a subreaper also affects existing descendants.
    fn adopter(&self, mut pid: u32) -> u32 {
        while let Some(parent) = self.children.iter().flatten().find(|c| c.record.id == pid) {
            pid = parent.parent;
            if pid == 1 || groups::adopts(pid) {
                return pid;
            }
        }
        1
    }
}

fn notify(child: &Child, status: i32) -> bool {
    let parent = recipient(child.parent, 17).unwrap();
    let (value, code) = if status & 127 == 0 {
        (status >> 8, 1)
    } else {
        (status & 127, 2)
    };
    let (auto, wake) = owned(parent.slot)
        .0
        .borrow_mut()
        .state
        .as_mut()
        .unwrap()
        .notice(child.record.id, child.uid, value as u8, code);
    if wake {
        send::interrupt(parent);
    }
    auto
}

pub(super) fn exit(pid: u32, status: u64, failure: bool, usage: Accounts) {
    // PID 1 may translate a worker's fatal signal into a clean exit.
    // Record the first abnormal termination even when the bank is reused.
    if failure && matches!(status, 4 | 6 | 7 | 8 | 11) {
        // SAFETY: single-vCPU dynamic report, following the five process counters.
        unsafe {
            let report = 0xaa28 as *mut u64;
            if report.read_volatile() == 0 {
                report.write_volatile((pid as u64) << 32 | status);
            }
        }
    }
    let mut family = FAMILY.0.borrow_mut();

    // Auto-reaping may unlink the exiting process during this pass.
    let adopter = if family.children.iter().flatten().any(|c| c.parent == pid) {
        family.adopter(pid)
    } else {
        1
    };
    for item in &mut family.children {
        let Some(child) = item else { continue };
        if child.record.id == pid {
            if let Some((_, caller)) = child.borrowed.take() {
                wake_parent(caller);
            }
            child.uid = process::ids()[0];
            let code = if failure {
                status as i32
            } else {
                ((status & 255) as i32) << 8
            };
            let auto = notify(child, code);
            child.record.finish(code, Some((auto, 0)));
            child.publish();
            if child.record.reaped {
                files::proc_reap(pid);
                *item = None
            } else {
                child.zombie = Some(alloc::boxed::Box::new(Zombie {
                    status: with_state(process::State::status),
                    switches: switches(active().slot),
                    usage,
                }));
            }
        } else if child.parent == pid {
            if let Some(owner) = &child.record.owner {
                owner.set_parent_thread(recipient(adopter, 0).unwrap().tid);
            }
            child.parent = adopter;
            child.record.exit_signal = Default::default();
            if child.record.exited {
                let code = child.record.event.unwrap();
                let auto = notify(child, code);
                child.record.finish(code, Some((auto, 0)));
                if child.record.reaped {
                    child.publish();
                    files::proc_reap(child.record.id);
                    *item = None;
                }
            }
        }
    }
    family.wake_waiters();
    drop(family);
}

impl Family {
    fn wake_waiters(&self) {
        for call in self.waiting.iter().flatten() {
            let (request, Some(parent)) = call.waiting().unwrap() else {
                unreachable!()
            };
            let pid = task_pid(parent.slot);
            let group = self.ids(pid).unwrap().0;
            let mut matches = self
                .children
                .iter()
                .flatten()
                .filter(|child| {
                    child.parent == pid && request.matches(&child.record, |id| id, group)
                })
                .peekable();
            if matches.peek().is_some()
                && !matches.any(|child| request.event_code(&child.record).is_some())
            {
                continue;
            }
            // Recheck matching and copy out only once the parent's mappings
            // have been restored. Several exits may precede that selection.
            wake_parent(*parent)
        }
    }
}

fn wake_parent(parent: Key) {
    let mut owner = smp::lock(&QUEUE);
    let q = &mut owner.as_mut().unwrap().queue;
    if q.state[parent.slot] == (parent.tid, State::Sleeping) {
        q.enqueue(parent, State::Sleeping)
    }
}

// A stopped child may still run later. Only its final exit freezes
// the counters. A zombie no longer has a live scheduler or memory slot.
fn child_usage(child: &Child) -> Accounts {
    if let Some(zombie) = &child.zombie {
        return zombie.usage;
    }
    let bank = groups::bank_of(child.record.id).unwrap();
    let space = child.borrowed.map_or(bank, |(owner, _)| owner);
    let mut group = interval::process(bank);
    group.own.peak_bytes = group.own.peak_bytes.max(memory::peak(space));
    group
}

pub(crate) fn cpu_usage(pid: u32) -> Option<trames_kernel::usage::Usage> {
    if pid == 1 {
        return Some(interval::process(0).own);
    }
    FAMILY
        .0
        .borrow()
        .children
        .iter()
        .flatten()
        .find(|c| c.record.id == pid)
        .map(|child| child_usage(child).own)
}

fn selected(parent: &Key, request: Wait) -> Option<Output> {
    let mut family = FAMILY.0.borrow_mut();
    let pid = task_pid(parent.slot);
    let group = family.ids(pid).unwrap().0;
    let mut found = false;
    for item in &mut family.children {
        let Some(child) = item else { continue };
        if child.parent != pid || !request.matches(&child.record, |id| id, group) {
            continue;
        }
        found = true;
        if let Some(event) = request.select(&mut child.record) {
            let usage = child_usage(child).total();
            let output = Output::selected(request, event, child.record.id, child.uid, usage);
            if child.record.reaped {
                // Linux consumes before copyout. Neither WNOWAIT nor a
                // resumed output cursor charges a second time.
                interval::reap(usage);
                child.publish();
                files::proc_reap(child.record.id);
                *item = None;
                count(3)
            }
            return Some(output);
        }
    }
    let value = match request.unavailable(found) {
        Ok(None) => return None,
        Ok(Some(value)) => Ok(value),
        Err(e) => Err(e),
    };
    Some(Output::empty(request.number, request.args, value))
}

fn progress(mut call: Call<Key>) -> Option<Result<u64, u32>> {
    match call.check(active, selected, &mut process::User) {
        Some(Ok(value)) => Some(Ok(value)),
        Some(Err(Failure::Error(code))) => Some(Err(code)),
        Some(Err(Failure::Page(never))) => match never {},
        None => {
            assert!(FAMILY.0.borrow_mut().waiting[active().slot]
                .replace(call)
                .is_none());
            count(2);
            None
        }
    }
}

pub fn wait(number: u32, args: [u64; 6]) -> Option<Result<u64, u32>> {
    progress(
        match Wait::parse(active().tid, number, args, files::pidfd::wait) {
            Ok(request) => Call::accepted(request),
            Err(e) => Call::rejected(number, args, e),
        },
    )
}

pub(super) fn restore(task: Key, id: usize) {
    let (owner, tid_address) = if id == 0 {
        (id, None)
    } else {
        let pid = pid(id);
        let mut f = FAMILY.0.borrow_mut();
        let child = f
            .children
            .iter_mut()
            .flatten()
            .find(|c| c.record.id == pid)
            .unwrap();
        (
            child.borrowed.map_or(id, |(owner, _)| owner),
            child.child_tid.take(),
        )
    };
    files::activate(task.slot);
    if id != memory::bank() {
        memory::activate(id, owner);
        count(4);
    }
    if let Some(at) = tid_address {
        memory::store_tid(at, task.tid);
    }
}
pub(super) fn cancel_wait() {
    FAMILY.0.borrow_mut().waiting[active().slot] = None;
}
pub(super) fn resume_wait(next: &mut Frame) -> bool {
    let id = active().slot;
    let pending = FAMILY.0.borrow_mut().waiting[id].take();
    if let Some(call) = pending {
        // An interrupt can race a matching child. Prefer an available
        // event. Otherwise restart or report EINTR to the parent.
        if let Some(result) = progress(call) {
            next.x[0] = result.unwrap_or_else(|e| 0u64.wrapping_sub(e.into()));
        } else {
            if !process::interruptible() {
                return false;
            }
            let mut pending = FAMILY.0.borrow_mut().waiting[id].take().unwrap();
            if process::restart() {
                next.pc -= 4;
            } else {
                next.x[0] = match pending.interrupt(&mut process::User) {
                    Ok(value) => value,
                    Err(Failure::Error(e)) => 0u64.wrapping_sub(e.into()),
                    Err(Failure::Page(never)) => match never {},
                };
            }
        }
    }
    true
}

pub fn exec() {
    if let Some(child) = FAMILY
        .0
        .borrow_mut()
        .children
        .iter_mut()
        .flatten()
        .find(|c| c.record.id == current().tgid)
    {
        if let Some((_, caller)) = child.borrowed.take() {
            wake_parent(caller);
            irq::competing();
        }
        child.execed = true;
        child.record.exec();
    }
    owned(active().slot).0.borrow_mut().addresses = None;
    count(1);
}

// The initial process is always the leader of session and group 1.
// A zombie retains its numeric identity until the parent consumes it.
impl Family {
    fn ids(&self, pid: u32) -> Option<(u32, u32)> {
        if pid == 1 {
            return Some((1, 1));
        }
        self.children
            .iter()
            .flatten()
            .find(|c| c.record.id == pid)
            .map(|c| (c.record.group, c.session))
    }
    fn exists(&self, group: u32, session: Option<u32>) -> bool {
        group == 1 && session.is_none_or(|s| s == 1)
            || self
                .children
                .iter()
                .flatten()
                .any(|c| c.record.group == group && session.is_none_or(|s| s == c.session))
    }
}
pub(super) fn group_of(tgid: u32) -> Option<u32> {
    FAMILY.0.borrow().ids(tgid).map(|ids| ids.0)
}
pub fn ids() -> (u32, u32) {
    FAMILY.0.borrow().ids(current().tgid).unwrap()
}
pub fn background_signal(terminal: u32, foreground: u32, number: u32) -> Result<(), u32> {
    let (group, session) = ids();
    if session != terminal || group == foreground {
        return Ok(());
    }
    if with_state(|s| s.job_ignored(number)) {
        return if number == 21 { Err(5) } else { Ok(()) };
    }
    // An orphaned process group has no other group in this session
    // which can put it back in the foreground.
    let family = FAMILY.0.borrow();
    let managed = family.children.iter().flatten().any(|c| {
        !c.record.exited
            && c.record.group == group
            && family
                .ids(c.parent)
                .is_some_and(|(g, s)| g != group && s == session)
    });
    drop(family);
    if !managed {
        return Err(5);
    }
    terminal_signal(session, group, number);
    Err(4)
}
pub fn foreground(session: u32, group: u32) -> Result<(), u32> {
    if group > i32::MAX as u32 {
        return Err(22);
    }
    let f = FAMILY.0.borrow();
    if !f.exists(group, None) {
        return Err(3);
    }
    if !f.exists(group, Some(session)) {
        return Err(1);
    }
    Ok(())
}
pub fn job(number: u32, a: [u64; 6]) -> Result<u64, u32> {
    use trames_kernel::lifecycle::job::Change;
    let caller = current().tgid;
    let mut f = FAMILY.0.borrow_mut();
    let pid = a[0] as u32;
    let change = match number {
        154 => Change::set_group(caller, pid, a[1] as u32, Some)?,
        155 | 156 => {
            let (group, session) = f.ids(if pid == 0 { caller } else { pid }).ok_or(3u32)?;
            return Ok(if number == 155 { group } else { session } as u64);
        }
        157 => Change::set_session(caller),
        _ => unreachable!(),
    };
    let (_, session) = f.ids(change.target).ok_or(3u32)?;
    let (parent, execed) = f
        .children
        .iter()
        .flatten()
        .find(|c| c.record.id == change.target)
        .map_or((0, false), |c| (c.parent, c.execed));
    let membership = change.resolve(
        f.ids(caller).unwrap(),
        parent,
        session,
        execed,
        Some,
        |group, session| f.exists(group, session),
    )?;
    let child = f
        .children
        .iter_mut()
        .flatten()
        .find(|c| c.record.id == change.target)
        .unwrap();
    child.record.group = membership.group;
    child.session = membership.session;
    Ok(if membership.detach_terminal {
        membership.session as u64
    } else {
        0
    })
}

mod send;
pub(super) use send::stop;
pub(crate) use send::timer_signal;
pub use send::{pid_signal, send, shutdown_init, terminal_signal};
