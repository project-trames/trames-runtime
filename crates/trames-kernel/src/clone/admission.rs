// SPDX-License-Identifier: GPL-3.0-or-later
//! Prepare the child before reserving a task slot or allocating a PID.
use super::*;
use crate::credentials::namespace::transition::{
    CLONE_NEWCGROUP, CLONE_NEWIPC, CLONE_NEWNET, CLONE_NEWNS, CLONE_NEWPID, CLONE_NEWUSER,
    CLONE_NEWUTS, FILES, FS, SYSVSEM,
};

const CHILD_CLEARTID: u64 = 0x200000;
const UNTRACED: u64 = 0x800000;
const CHILD_SETTID: u64 = 0x1000000;
const NAMESPACES: u64 = CLONE_NEWUSER
    | CLONE_NEWPID
    | CLONE_NEWNS
    | CLONE_NEWUTS
    | CLONE_NEWIPC
    | CLONE_NEWNET
    | CLONE_NEWCGROUP;
const ALLOWED: u64 = 0xff
    | VM
    | FS
    | FILES
    | SIGHAND
    | CLONE_PIDFD
    | VFORK
    | PARENT
    | THREAD
    | SYSVSEM
    | CLONE_SETTLS
    | PARENT_SETTID
    | CHILD_CLEARTID
    | DETACHED
    | UNTRACED
    | CHILD_SETTID
    | CLEAR_SIGHAND
    | NAMESPACES;

/// No references into a parent, user buffer, or executor. Some(0) still
/// requests a copyout, particularly important for a faulting pidfd store.
#[derive(Debug)]
pub struct BirthPlan<A: CloneAbi> {
    pub start: ChildStartFor<A>,
    pub pidfd: Option<u64>,
    pub parent_tid: Option<u64>,
    pub child_tid: Option<u64>,
    pub clear_tid: u64,
    pub exit_signal: u32,
    pub threaded: bool,
    pub inherit_parent: bool,
    pub vfork: bool,
    pub trace: bool,
    pub share_vm: bool,
    pub share_fs: bool,
    pub share_files: bool,
    pub share_sighand: bool,
    pub share_sem_undo: bool,
    pub clear_sighand: bool,
    pub new_user: bool,
    pub new_pid: bool,
    pub new_uts: bool,
    pub new_mounts: bool,
    pub new_net: bool,
    pub new_ipc: bool,
    pub new_cgroup: bool,
}

impl<A: CloneAbi> CloneFor<A> {
    /// Ask only for caller state relevant to the requested operation. Ordinary
    /// fork needs neither namespace lookups nor a capability check.
    pub fn admit(
        self,
        same_pid_namespace: impl FnOnce() -> bool,
        is_init: impl FnOnce() -> bool,
        local_admin: impl FnOnce() -> bool,
    ) -> Result<BirthPlan<A>, u32> {
        self.admit_with_thread_pidfd(false, same_pid_namespace, is_init, local_admin)
    }

    /// Opt in only if the deployment publishes a distinct lifetime for
    /// each thread and can install its pidfd in the shared table.
    pub fn admit_with_thread_pidfd(
        self,
        thread_pidfd: bool,
        same_pid_namespace: impl FnOnce() -> bool,
        is_init: impl FnOnce() -> bool,
        local_admin: impl FnOnce() -> bool,
    ) -> Result<BirthPlan<A>, u32> {
        let a = self.arguments;
        let flags = a.flags;
        let has = |mask| flags & mask != 0;
        let exit_signal = (flags & 0xff) as u32;
        let threaded = has(THREAD);
        if has(!ALLOWED)
            || exit_signal > 64
            || has(CLONE_NEWUSER) && has(FS | THREAD)
            || has(CLONE_NEWPID) && has(THREAD | PARENT)
            || has(CLONE_NEWNS) && has(FS)
            || has(SIGHAND) && (!has(VM) || has(CLEAR_SIGHAND))
            || threaded
                && (!has(SIGHAND)
                    || (!thread_pidfd && has(CLONE_PIDFD))
                    || exit_signal != 0
                    || !same_pid_namespace())
            || has(PARENT) && is_init()
        {
            return Err(22);
        }
        // Linux checks namespace authority before the IPC/SEM_UNDO conflict.
        // NEWUSER establishes the authority for the other new namespaces.
        if has(NAMESPACES) && !has(CLONE_NEWUSER) && !local_admin() {
            return Err(1);
        }
        if has(CLONE_NEWIPC) && has(SYSVSEM) {
            return Err(22);
        }
        Ok(BirthPlan {
            start: self.child_start()?,
            pidfd: has(CLONE_PIDFD).then_some(self.pidfd_address),
            parent_tid: has(PARENT_SETTID).then_some(a.parent_tid),
            child_tid: has(CHILD_SETTID).then_some(a.child_tid),
            clear_tid: if has(CHILD_CLEARTID) { a.child_tid } else { 0 },
            exit_signal,
            threaded,
            inherit_parent: threaded || has(PARENT),
            vfork: has(VFORK),
            trace: !has(UNTRACED),
            share_vm: has(VM),
            share_fs: has(FS),
            share_files: has(FILES),
            share_sighand: has(SIGHAND),
            share_sem_undo: has(SYSVSEM),
            clear_sighand: has(CLEAR_SIGHAND),
            new_user: has(CLONE_NEWUSER),
            new_pid: has(CLONE_NEWPID),
            new_uts: has(CLONE_NEWUTS),
            new_mounts: has(CLONE_NEWNS),
            new_net: has(CLONE_NEWNET),
            new_ipc: has(CLONE_NEWIPC),
            new_cgroup: has(CLONE_NEWCGROUP),
        })
    }
}
