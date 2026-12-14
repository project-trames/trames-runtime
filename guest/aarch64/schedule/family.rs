// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-CPU launch. Process slots own private address spaces. Exit
//! records outlive slot reuse and are matched only by monotonic PID.
use super::*;
use crate::{files, process};
use alloc::sync::Arc;
use trames_kernel::{
    clone::CloneFor,
    lifecycle::{
        parents::Parentage,
        wait::{call::Call, output::Output, Record, Wait},
    },
    user_access::Failure,
};

struct Child {
    record: Record,
    parent: Key,
    uid: u32,
}
struct Family {
    children: [Option<Child>; TASKS],
    waiting: [Option<Call<Key>>; memory::BANKS],
}
struct Single(RefCell<Family>);
// SAFETY: used only on CPU 0 in the single-CPU dynamic profile. All
// borrows end before returning to assembly, including when parking.
unsafe impl Sync for Single {}
static FAMILY: Single = Single(RefCell::new(Family {
    children: [const { None }; TASKS],
    waiting: [const { None }; memory::BANKS],
}));

fn count(index: usize) {
    // SAFETY: single writer to the private process report.
    unsafe {
        let p = (0xaa00 as *mut u64).add(index);
        p.write_volatile(p.read_volatile() + 1);
    }
}

pub(super) fn release() {
    let mut family = FAMILY.0.borrow_mut();
    family.children.fill_with(|| None);
    family.waiting.fill_with(|| None);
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
        .find(|c| c.record.id == active().tid)
        .unwrap();
    child.parent.tid.into()
}

pub fn has_children() -> bool {
    FAMILY.0.borrow().children.iter().any(Option::is_some)
}

// Keep the shared-VM thread and private process profiles disjoint.
// Slot zero is reserved for the initial process in the latter.
pub fn isolated() -> bool {
    if has_children() {
        return true;
    }
    active() == Key::INITIAL
        && smp::lock(&QUEUE)
            .as_ref()
            .is_none_or(|run| run.queue.free == (1 << TASKS) - 2)
}

pub fn fork(
    entry: SyscallEntry<Aarch64Abi>,
    frame: &Frame,
    image: *const Vectors,
) -> Result<u64, u32> {
    let request = CloneFor::decode(entry, |_, _| Err(14)).ok_or(38u32)??;
    if request.arguments.stack != 0 {
        return Err(22);
    }
    let plan = request.admit(|| true, || true, || false)?;
    if !isolated() {
        return Err(11);
    }
    let mut family = FAMILY.0.borrow_mut();
    let child = family
        .children
        .iter_mut()
        .find(|v| v.is_none())
        .ok_or(11u32)?;
    let task = {
        let mut owner = smp::lock(&QUEUE);
        let q = &mut owner.get_or_insert_with(Run::default).queue;
        if q.free.trailing_zeros() as usize >= memory::BANKS {
            return Err(11);
        }
        q.reserve().ok_or(11u32)?
    };
    memory::fork(task.slot);
    files::fork(task.slot);
    let state = process::fork();
    {
        let mut slot = SLOTS[task.slot].0.borrow_mut();
        slot.bank = task.slot;
        slot.state = Some(state);
    }
    let mut next = *frame;
    plan.start.apply(&mut next);
    let Saved(task) = save(task, next, image);
    let parent = active();
    let owner = Arc::new(Parentage::default());
    owner.set_parent_thread(parent.tid);
    *child = Some(Child {
        parent,
        uid: 0,
        record: Record {
            id: task.tid,
            group: 1,
            owner: Some(owner),
            ..Default::default()
        },
    });
    drop(family);
    {
        let mut owner = smp::lock(&QUEUE);
        let run = owner.as_mut().unwrap();
        run.queue.enqueue(task, State::Starting);
        run.kick();
    }
    irq::competing();
    count(0);
    Ok(task.tid.into())
}

pub(super) fn exit(task: Key, status: u64, failure: bool) {
    let mut family = FAMILY.0.borrow_mut();

    for item in &mut family.children {
        let Some(child) = item else { continue };
        if child.record.id == task.tid {
            let parent = child.parent;
            child.uid = process::ids()[0];
            let (auto, wake) = SLOTS[parent.slot]
                .0
                .borrow_mut()
                .state
                .as_mut()
                .unwrap()
                .notice(task.tid, child.uid, status as u8, failure);
            child.record.finish(
                if failure {
                    status as i32
                } else {
                    ((status & 255) as i32) << 8
                },
                Some((auto, 0)),
            );
            if wake {
                wake_parent(parent)
            } else if SLOTS[parent.slot]
                .0
                .borrow()
                .state
                .as_ref()
                .unwrap()
                .ready()
            {
                wake_files(1 << parent.slot)
            }

            if child.record.reaped {
                *item = None
            }
        } else if child.parent == task {
            child.record.transfer_owner(task.tid, 1);
            child.parent = Key::INITIAL;
        }
    }
    for call in family.waiting.iter().flatten() {
        let (request, Some(parent)) = call.waiting().unwrap() else {
            unreachable!()
        };
        let mut matches = family
            .children
            .iter()
            .flatten()
            .filter(|child| child.parent == *parent && request.matches(&child.record, |id| id, 1))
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
    files::close_all();
}

fn wake_parent(parent: Key) {
    let mut owner = smp::lock(&QUEUE);
    let q = &mut owner.as_mut().unwrap().queue;
    if q.state[parent.slot] == (parent.tid, State::Sleeping) {
        q.enqueue(parent, State::Sleeping)
    }
}

fn selected(parent: &Key, request: Wait) -> Option<Output> {
    let mut family = FAMILY.0.borrow_mut();
    let mut found = false;
    for item in &mut family.children {
        let Some(child) = item else { continue };
        if child.parent != *parent || !request.matches(&child.record, |id| id, 1) {
            continue;
        }
        found = true;
        if let Some(event) = request.select(&mut child.record) {
            let output = Output::selected(
                request,
                event,
                child.record.id,
                child.uid,
                Default::default(),
            );
            if child.record.reaped {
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
    progress(match Wait::parse(active().tid, number, args, |_| Err(9)) {
        Ok(request) => Call::accepted(request),
        Err(e) => Call::rejected(number, args, e),
    })
}

pub(super) fn restore(task: Key, id: usize, next: &mut Frame) {
    if id != memory::bank() {
        files::activate(id);
        memory::activate(id);
        count(4);
    }
    if id == task.slot {
        let pending = FAMILY.0.borrow_mut().waiting[id].take();
        if let Some(call) = pending {
            // An unrelated child can exit first. Only select tasks
            // whose original wait can now complete.
            next.x[0] = progress(call)
                .unwrap()
                .unwrap_or_else(|e| 0u64.wrapping_sub(e.into()));
        }
    }
}

pub fn exec() {
    SLOTS[active().slot].0.borrow_mut().addresses = None;
    count(1);
}
