// SPDX-License-Identifier: GPL-3.0-or-later
//! The task owns its credentials. Dumpability follows the address space.
//! Only the dynamic, single-CPU launch can allocate these objects.
use super::{memory, schedule, Initial, State, User};
use alloc::rc::Rc;
use core::cell::Cell;
use trames_kernel::credentials::{
    self,
    capabilities::SETGID,
    inspection::{Inspection, Mode},
    Dumpable, Executable, Identity, Namespace,
};

// Reserve at most 16 KiB per task for a supplementary list. The boot
// allocator must also be able to copy it for fork and credential changes.
pub const MAX_GROUPS: u32 = 4096;
pub fn group_count() -> usize {
    schedule::with_state(|t| t.ids.as_ref().map_or(0, |c| c.groups.len()))
}

#[derive(Default)]
pub(super) struct Dump(Option<Rc<Cell<bool>>>);
impl Dump {
    pub(super) fn child(&mut self, shared: bool) -> Self {
        if !crate::exec::enabled() {
            return Self::default();
        }
        if shared {
            Self(Some(self.flag().clone()))
        } else {
            Self(Some(Rc::new(Cell::new(self.get()))))
        }
    }
    fn flag(&mut self) -> &Rc<Cell<bool>> {
        self.0.get_or_insert_with(|| Rc::new(Cell::new(true)))
    }
    pub(super) fn get(&self) -> bool {
        self.0.as_ref().is_none_or(|d| d.get())
    }
}
struct Flag<'a>(&'a Cell<bool>);
impl Dumpable for Flag<'_> {
    fn get(&self) -> bool {
        self.0.get()
    }
    fn set(&self, value: bool) {
        self.0.set(value)
    }
}
impl credentials::UserMemory for User {
    fn read_u32(&self, at: u64) -> Result<u32, u32> {
        let mut data = [0; 4];
        memory::read(at, &mut data)?;
        Ok(u32::from_le_bytes(data))
    }
    fn write_u32(&mut self, at: u64, value: u32) -> Result<(), u32> {
        memory::store(at, &value.to_le_bytes())
    }
    fn check(&self, at: u64, len: usize, write: bool) -> Result<(), u32> {
        if write {
            memory::check_store(at, len)
        } else {
            memory::check_read(at, len)
        }
    }
}

pub fn credential(number: u32, args: [u64; 6]) -> Result<u64, u32> {
    let tid = schedule::current().tid;
    schedule::with_state(|task| {
        let ids = task.ids.get_or_insert_with(Default::default);
        if number == 159
            && (MAX_GROUPS + 1..=65536).contains(&(args[0] as u32))
            && ids.has_local_cap(SETGID)
            && ids.user_namespace.may_setgroups()
        {
            return Err(12);
        }
        let dump = task.dump.flag();
        credentials::credential_call(ids, &Flag(dump), tid, number, args, &mut User, |target| {
            // Only invoked for a nonzero, nonlocal TID. No slot alias.
            schedule::target(target, |t| {
                t.ids.get_or_insert_with(Default::default).caps.clone()
            })
        })
        .map(|result| {
            if result.sensitive {
                task.parent_signal = 0;
            }
            result.value
        })
    })
}

pub fn inspect(target: &mut State) -> Result<(), u32> {
    inspect_as(target, Mode::Real)
}

pub fn inspect_proc(target: &mut State) -> Result<(), u32> {
    inspect_as(target, Mode::Filesystem).map_err(|_| 13)
}

fn inspect_as(target: &mut State, mode: Mode) -> Result<(), u32> {
    let ids = target.ids.get_or_insert_with(Default::default);
    let access = Inspection {
        same_group: false,
        require_cap: false,
        mode,
        dumpable: target.dump.get(),
        mm_namespace: Some(&Initial),
    };
    schedule::with_state(|caller| {
        let c = caller.ids.get_or_insert_with(Default::default);
        c.may_inspect(ids, access, || true).then_some(()).ok_or(1)
    })
}

/// The private boot volume is nosuid. Compute the new auxiliary vector
/// from the same snapshot as the final commit, discard it on failure or I/O.
pub struct ExecIdentity {
    ids: Identity<Initial>,
    dumpable: bool,
}
impl ExecIdentity {
    pub fn new() -> Result<Self, u32> {
        let mut ids = schedule::with_state(|s| s.ids.get_or_insert_with(Default::default).clone());
        let exec = Executable::accept(&ids, 0, 0, 0, true, None)?;
        let result = exec.apply(&mut ids, true, false, false);
        Ok(Self {
            ids,
            dumpable: result.dumpable,
        })
    }
    pub fn ids(&self) -> [u32; 4] {
        let c = &self.ids;
        [c.uid, c.euid, c.gid, c.egid]
    }
    pub(super) fn commit(self, task: &mut State, readable: bool) {
        let identity = |c: &Identity<Initial>| [c.euid, c.egid, c.fsuid, c.fsgid];
        if task
            .ids
            .as_ref()
            .is_some_and(|old| identity(old) != identity(&self.ids))
        {
            task.parent_signal = 0;
        }
        task.ids = Some(self.ids);
        task.dump = Dump(Some(Rc::new(Cell::new(readable && self.dumpable))));
    }
}
