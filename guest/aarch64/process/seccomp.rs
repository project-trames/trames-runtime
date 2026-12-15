// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-vCPU EL1 entry. Only an actual SVC consults the live filter
//! chain. File continuations, task wakeups and internal calls never do.
use super::*;
use crate::{schedule::Action, Frame};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use trames_kernel::{
    files::Errno,
    seccomp::{
        control::{self, Member, Request},
        entry::{Call, Entries},
        Published, Version,
    },
};

pub use control::local_entry;

struct Policy {
    tid: u32,
    published: Published,
}

impl Member for Policy {
    type Task = u32;
    fn policy(&self) -> &Published {
        &self.published
    }
    fn live_task(&self) -> Option<u32> {
        // Only live members of the current thread group are supplied.
        Some(self.tid)
    }
    fn set_no_new_privs(tid: &u32) {
        schedule::target(*tid, |s| {
            s.ids
                .get_or_insert_with(Default::default)
                .caps
                .no_new_privs
                .set();
        })
        .unwrap();
    }
    fn refresh(self: &Arc<Self>, _: &u32) {
        // /proc and fork read the published version, not the last entry.
    }
}

#[derive(Default)]
pub(super) struct Filters(Option<Box<Entries<Policy>>>);
impl Filters {
    fn bind(tid: u32, version: Version) -> Box<Entries<Policy>> {
        Box::new(Entries::new(Arc::new(Policy {
            tid,
            published: Published::new(version),
        })))
    }
    fn owner(&mut self, tid: u32) -> &Arc<Policy> {
        self.0
            .get_or_insert_with(|| Self::bind(tid, Version::default()))
            .owner()
    }
    fn current(&self) -> Option<&Version> {
        self.0.as_ref().map(|e| e.owner().policy().current())
    }
    pub(super) fn status(&self) -> (u32, usize) {
        self.current().map_or((0, 0), |v| (v.mode(), v.count()))
    }
    pub(super) fn child(&self, tid: u32) -> Self {
        Self(
            self.current()
                .filter(|v| v.mode() != 0)
                .map(|v| Self::bind(tid, v.clone())),
        )
    }
}

pub fn enter(frame: &mut Frame, number: u32, args: [u64; 6]) -> Option<Action> {
    let denied = schedule::with_state(|task| {
        let entries = task.filters.0.as_mut()?;
        entries.begin(Call {
            number,
            pc: frame.pc,
            args,
        });
        entries.denied()
    })?;
    let verdict = denied.verdict();
    if let Some(value) = verdict.completed() {
        frame.x[0] = value;
        return Some(Action::Return);
    }
    if let Some(info) = denied.trap_info() {
        // AArch64 rollback preserves x0 and x8, with PC after the SVC.
        signals::synchronous(31, info);
        return Some(Action::Deliver);
    }
    let signal = verdict.fatal_signal() as u64;
    let group = verdict.thread_exit_signal().is_none() || schedule::family::isolated();
    // The initial process can leave directly. Release the sealed entry's
    // reference first, before the boot allocator checks for live objects.
    drop(denied);
    if group {
        if memory::bank() == 0 {
            crate::finish_group(128 + signal);
        }
        schedule::family::terminate(signal, true);
    }
    frame.x[0] = signal;
    Some(Action::Exit)
}

#[inline(never)]
pub fn control(number: u32, args: [u64; 6]) -> Result<Option<u64>, u32> {
    if crate::arena::metadata_room() < 32768
        && (number == 277 && args[0] == 1 || number == 167 && args[0] == 22 && args[1] == 2)
    {
        return Err(12);
    }
    let tid = schedule::current().tid;
    let (owner, nnp) = schedule::with_state(|s| {
        let nnp = s
            .ids
            .get_or_insert_with(Default::default)
            .caps
            .no_new_privs
            .get();
        (s.filters.owner(tid).clone(), nnp)
    });
    // Authorize before faulting in any file-backed input. On a miss unwind
    // the import before parking, including all temporary storage and owners.
    let mut parked = false;
    let request = control::prepare(
        number,
        args,
        owner.policy(),
        || nnp,
        super::sys_admin,
        |at, bytes| {
            parked = memory::prepare_input(args[0], at, bytes.len()).map_err(Errno)?;
            if parked {
                return Err(Errno(14));
            }
            memory::read(at, bytes).map_err(Errno)
        },
    );
    if parked {
        return Ok(None);
    }
    let change = match request.map_err(|e| e.0)? {
        Request::Complete(value) => return Ok(Some(value)),
        Request::Install(change) => change,
    };
    // After import no task switch can intervene between membership
    // snapshot, ancestry validation and publication. Drop all slot borrows
    // before committing, including the owner and any parked siblings.
    let mut peers = Vec::new();
    if change.synchronizes() {
        schedule::family::visit_siblings(|tid, s| {
            peers.push(Arc::downgrade(s.filters.owner(tid)));
        });
    }
    change
        .commit(&owner, &mut peers, |p| p.tid)
        .map(|conflict| Some(u64::from(conflict.unwrap_or(0))))
        .map_err(|e| e.0)
}
