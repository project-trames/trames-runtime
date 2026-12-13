// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux setns and unshare admission. Only the deployment resolves handles,
//! waits for mount transactions and installs an accepted set of resources.
use super::{capable, caps, Hierarchy, Identity, Result};

pub const VM: u64 = 0x100;
pub const FS: u64 = 0x200;
pub const FILES: u64 = 0x400;
pub const SIGHAND: u64 = 0x800;
pub const THREAD: u64 = 0x10000;
pub const CLONE_NEWNS: u64 = 0x20000;
pub const SYSVSEM: u64 = 0x40000;
pub const CLONE_NEWCGROUP: u64 = 0x0200_0000;
pub const CLONE_NEWUTS: u64 = 0x0400_0000;
pub const CLONE_NEWIPC: u64 = 0x0800_0000;
pub const CLONE_NEWUSER: u64 = 0x1000_0000;
pub const CLONE_NEWPID: u64 = 0x2000_0000;
pub const CLONE_NEWNET: u64 = 0x4000_0000;

const TYPES: u64 = CLONE_NEWUSER
    | CLONE_NEWNS
    | CLONE_NEWUTS
    | CLONE_NEWIPC
    | CLONE_NEWPID
    | CLONE_NEWCGROUP
    | CLONE_NEWNET;
pub const UNSHARE: u64 = TYPES | FS | FILES | SYSVSEM | THREAD | VM | SIGHAND;

#[derive(Default, Clone, Copy)]
pub struct Sharing {
    pub thread_group: bool,
    pub sighand: bool,
    pub vm: bool,
}

impl Sharing {
    pub fn needs_group_check(flags: u64) -> bool {
        flags & (CLONE_NEWUSER | THREAD | SIGHAND | VM) != 0
    }

    /// VM, SIGHAND and THREAD only assert that no conflicting owner remains.
    /// They never request a new address space, table or thread group.
    pub fn unshare(self, flags: u64, admin: impl FnOnce() -> bool) -> Result<u64> {
        if flags & !UNSHARE != 0
            || Self::needs_group_check(flags) && self.thread_group
            || flags & (VM | SIGHAND) != 0 && self.sighand
            || flags & VM != 0 && self.vm
        {
            return Err(22);
        }
        if flags & TYPES != 0 && flags & CLONE_NEWUSER == 0 && !admin() {
            return Err(1);
        }
        Ok(flags & !(VM | SIGHAND | THREAD))
    }
}

/// An ordinary namespace descriptor identifies its type even when requested
/// with zero. A pidfd must select at least one namespace before task lookup.
#[derive(Clone, Copy)]
pub struct Join(u64);

/// For a user namespace the authority is the namespace itself. For all other
/// kinds it is the owning user namespace.
pub struct Target<N> {
    pub kind: u64,
    pub authority: N,
    pub pid_descendant: bool,
}

impl Join {
    pub fn descriptor(requested: u64, actual: u64) -> Result<Self> {
        if actual.count_ones() != 1 || requested != 0 && requested != actual {
            return Err(22);
        }
        Self::pidfd(actual)
    }

    pub fn pidfd(flags: u64) -> Result<Self> {
        if flags == 0 || flags & !TYPES != 0 {
            return Err(22);
        }
        Ok(Self(flags))
    }

    pub fn kinds(self) -> impl Iterator<Item = u64> {
        [
            CLONE_NEWUSER,
            CLONE_NEWNS,
            CLONE_NEWUTS,
            CLONE_NEWIPC,
            CLONE_NEWPID,
            CLONE_NEWCGROUP,
            CLONE_NEWNET,
        ]
        .into_iter()
        .filter(move |kind| self.0 & kind != 0)
    }

    /// Validate the whole transaction before a caller can wait or install.
    /// A proposed user namespace changes the scope of later checks, never
    /// the credentials used to pass them.
    pub fn authorize<N: Hierarchy>(
        self,
        caller: &Identity<N>,
        single_threaded: bool,
        shared_fs: impl Fn() -> bool,
        targets: impl IntoIterator<Item = Target<N>>,
    ) -> Result<()> {
        let mut targets = targets.into_iter();
        let mut proposed = None;
        for kind in self.kinds() {
            let target = targets.next().filter(|t| t.kind == kind).ok_or(22u32)?;
            if kind == CLONE_NEWUSER {
                if !single_threaded || caller.user_namespace == target.authority || shared_fs() {
                    return Err(22);
                }
                if !capable(&target.authority, caller, caps::SYS_ADMIN) {
                    return Err(1);
                }
                proposed = Some(target.authority);
                continue;
            }
            let user = proposed.as_ref().unwrap_or(&caller.user_namespace);
            if !capable(&target.authority, caller, caps::SYS_ADMIN)
                || !capable(user, caller, caps::SYS_ADMIN)
            {
                return Err(1);
            }
            if kind == CLONE_NEWPID && !target.pid_descendant {
                return Err(22);
            }
            if kind == CLONE_NEWNS {
                if !capable(user, caller, caps::SYS_CHROOT) {
                    return Err(1);
                }
                // A combined pidfd join prepares a private fs candidate.
                if self.0 == CLONE_NEWNS && shared_fs() {
                    return Err(22);
                }
            }
        }
        if targets.next().is_some() {
            return Err(22);
        }
        Ok(())
    }
}
