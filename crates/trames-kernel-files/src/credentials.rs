// SPDX-License-Identifier: GPL-3.0-or-later
//! Task identity, credential changes and executable privilege transitions.
//! No mount, original file, user pointer or host synchronization is retained.
use alloc::vec::Vec;

mod calls;
pub mod capabilities;
pub mod file_caps;
pub mod inspection;
pub mod namespace;
pub use calls::{
    credential_call, credential_entry, credential_mutation, CredentialResult, Dumpable, UserMemory,
};
pub use file_caps::FileCaps;

type Result<T> = core::result::Result<T, u32>;

/// Conversion failures must never be replaced by a display overflow ID in
/// privilege checks. Only visible() is allowed to supply that fallback.
pub trait Namespace: Clone + Eq {
    fn is_initial(&self) -> bool;
    fn local(&self, group: bool, id: u32) -> Option<u32>;
    fn global(&self, group: bool, id: u32) -> Option<u32>;
    fn visible(&self, group: bool, id: u32) -> u32;
    fn may_setgroups(&self) -> bool;
    fn root_applies(&self, root: u32) -> bool;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity<N> {
    file_secure_exec: bool,
    pub user_namespace: N,
    pub uid: u32,
    pub euid: u32,
    pub suid: u32,
    pub gid: u32,
    pub egid: u32,
    pub sgid: u32,
    pub fsuid: u32,
    pub fsgid: u32,
    pub groups: Vec<u32>,
    pub caps: capabilities::Capabilities,
}

impl<N: Namespace + Default> Default for Identity<N> {
    fn default() -> Self {
        Self::user(N::default(), 0, 0)
    }
}
impl<N: Namespace> Identity<N> {
    pub fn user(user_namespace: N, uid: u32, gid: u32) -> Self {
        let local_uid = user_namespace.local(false, uid).unwrap_or(u32::MAX);
        Self {
            file_secure_exec: false,
            user_namespace,
            uid,
            euid: uid,
            suid: uid,
            gid,
            egid: gid,
            sgid: gid,
            fsuid: uid,
            fsgid: gid,
            groups: Vec::new(),
            caps: capabilities::Capabilities::for_uid(local_uid),
        }
    }
    pub fn secure_exec(&self) -> bool {
        self.file_secure_exec || self.uid != self.euid || self.gid != self.egid
    }
    pub fn fs_identity(&self) -> [u32; 4] {
        [self.euid, self.egid, self.fsuid, self.fsgid]
    }
    pub fn has_cap(&self, cap: u32) -> bool {
        self.user_namespace.is_initial() && self.caps.has(cap)
    }
    pub fn has_local_cap(&self, cap: u32) -> bool {
        self.caps.has(cap)
    }
    // Capability rules compare mapped IDs. The configurable display value for
    // an unmapped UID can itself be zero.
    fn privilege_uid(&self, id: u32) -> u32 {
        self.user_namespace.local(false, id).unwrap_or(u32::MAX)
    }
    pub fn local_id(&self, group: bool, id: u32) -> u32 {
        self.user_namespace.visible(group, id)
    }
    pub fn mapped_id(&self, group: bool, id: u32) -> Result<u32> {
        self.user_namespace.global(group, id).ok_or(22)
    }
    pub fn enter_namespace(&mut self, namespace: N) {
        self.user_namespace = namespace;
        self.caps.reset_for_namespace();
    }

    pub fn use_real_ids(&mut self) {
        self.fsuid = self.uid;
        self.fsgid = self.gid;
        if self.caps.securebits & capabilities::NO_SETUID_FIXUP == 0 {
            self.caps.effective = if self.privilege_uid(self.uid) == 0 {
                self.caps.permitted
            } else {
                0
            };
        }
    }
    pub fn inode_cap(&self, cap: u32, uid: u32, gid: u32) -> bool {
        uid != u32::MAX
            && (cap == capabilities::FOWNER || gid != u32::MAX)
            && self.has_local_cap(cap)
            && (self.user_namespace.is_initial()
                || self.user_namespace.local(false, uid).is_some()
                    && (cap == capabilities::FOWNER
                        || self.user_namespace.local(true, gid).is_some()))
    }
    pub fn in_group(&self, gid: u32) -> bool {
        self.fsgid == gid || self.groups.contains(&gid)
    }
    pub fn set_res_ids(&mut self, group: bool, values: [u32; 3]) -> Result<()> {
        let current = if group {
            [self.gid, self.egid, self.sgid]
        } else {
            [self.uid, self.euid, self.suid]
        };
        let fs = if group { self.fsgid } else { self.fsuid };
        if values
            .iter()
            .zip(current)
            .enumerate()
            .all(|(i, (new, old))| *new == u32::MAX || *new == old && (i != 1 || *new == fs))
        {
            return Ok(());
        }
        if !self.has_local_cap(if group {
            capabilities::SETGID
        } else {
            capabilities::SETUID
        }) && values
            .iter()
            .any(|v| *v != u32::MAX && !current.contains(v))
        {
            return Err(1);
        }
        let mut next = current;
        for i in 0..3 {
            if values[i] != u32::MAX {
                next[i] = values[i];
            }
        }
        if group {
            [self.gid, self.egid, self.sgid] = next;
            self.fsgid = self.egid;
        } else {
            self.caps.uids_changed(
                current.map(|id| self.privilege_uid(id)),
                next.map(|id| self.privilege_uid(id)),
            );
            [self.uid, self.euid, self.suid] = next;
            self.fsuid = self.euid;
        }
        Ok(())
    }
    pub fn set_id(&mut self, group: bool, value: u32) -> Result<()> {
        if value == u32::MAX {
            return Err(22);
        }
        if self.has_local_cap(if group {
            capabilities::SETGID
        } else {
            capabilities::SETUID
        }) {
            self.set_res_ids(group, [value; 3])
        } else {
            let allowed = if group {
                [self.gid, self.sgid]
            } else {
                [self.uid, self.suid]
            };
            if !allowed.contains(&value) {
                return Err(1);
            }
            self.set_res_ids(group, [u32::MAX, value, u32::MAX])
        }
    }
    pub fn set_re_ids(&mut self, group: bool, real: u32, effective: u32) -> Result<()> {
        let ids = if group {
            [self.gid, self.egid, self.sgid]
        } else {
            [self.uid, self.euid, self.suid]
        };
        if !self.has_local_cap(if group {
            capabilities::SETGID
        } else {
            capabilities::SETUID
        }) && (real != u32::MAX && !ids[..2].contains(&real)
            || effective != u32::MAX && !ids.contains(&effective))
        {
            return Err(1);
        }
        let next = if effective == u32::MAX {
            ids[1]
        } else {
            effective
        };
        let saved = if real != u32::MAX || effective != u32::MAX && effective != ids[0] {
            next
        } else {
            u32::MAX
        };
        self.set_res_ids(group, [real, effective, saved])?;
        // Unlike the setres* no-op rule, setre* always resets the filesystem ID.
        if group {
            self.fsgid = self.egid;
        } else {
            self.fsuid = self.euid;
        }
        Ok(())
    }
    pub fn set_fs_id(&mut self, group: bool, value: u32) -> u32 {
        let old = if group { self.fsgid } else { self.fsuid };
        let ids = if group {
            [self.gid, self.egid, self.sgid, old]
        } else {
            [self.uid, self.euid, self.suid, old]
        };
        if value != u32::MAX
            && (ids.contains(&value)
                || self.has_local_cap(if group {
                    capabilities::SETGID
                } else {
                    capabilities::SETUID
                }))
        {
            if group {
                self.fsgid = value;
            } else {
                self.caps
                    .fsuid_changed(self.privilege_uid(old), self.privilege_uid(value));
                self.fsuid = value;
            }
        }
        old
    }
}

/// Metadata accepted while the original executable is pinned. A later
/// TSYNC or tracer change is evaluated against the original task identity.
#[derive(Clone, Copy, Debug)]
pub struct Executable {
    uid: u32,
    gid: u32,
    mode: u32,
    file_caps: Option<FileCaps>,
    nosuid: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecResult {
    pub restricted: bool,
    pub dumpable: bool,
}

impl Executable {
    pub fn accept<N: Namespace>(
        original: &Identity<N>,
        uid: u32,
        gid: u32,
        mode: u32,
        nosuid: bool,
        file_caps: Option<FileCaps>,
    ) -> Result<Self> {
        let file_caps = file_caps.filter(|caps| !nosuid && caps.applies(&original.user_namespace));
        if let Some(file) = file_caps {
            let caps = &original.caps;
            if file.effective
                && file.permitted
                    & capabilities::ALL
                    & !(caps.bounding | (caps.inheritable & file.inheritable))
                    != 0
            {
                return Err(1);
            }
        }
        Ok(Self {
            uid,
            gid,
            mode,
            nosuid,
            file_caps,
        })
    }

    /// Apply to a fresh copy of the accepted identity for each attempt.
    pub fn apply<N: Namespace>(
        &self,
        c: &mut Identity<N>,
        readable: bool,
        externally_shared_fs: bool,
        traced: bool,
    ) -> ExecResult {
        let no_new_privs = c.caps.no_new_privs.get() || traced;
        let old_permitted = c.caps.permitted;
        let can_setuid = c.has_local_cap(capabilities::SETUID);
        if !self.nosuid && !no_new_privs {
            if self.mode & 0o4000 != 0 && c.user_namespace.local(false, self.uid).is_some() {
                c.euid = self.uid;
            }
            if self.mode & 0o2010 == 0o2010 && c.user_namespace.local(true, self.gid).is_some() {
                c.egid = self.gid;
            }
        }
        c.caps.exec_with_nnp(
            c.privilege_uid(c.uid),
            c.privilege_uid(c.euid),
            c.uid != c.euid || c.gid != c.egid,
            no_new_privs || externally_shared_fs,
            self.file_caps,
        );
        // Preserve the established pre-existing effective-ID downgrade rule.
        if (no_new_privs || externally_shared_fs && !can_setuid)
            && (c.uid != c.euid || c.gid != c.egid)
        {
            c.euid = c.uid;
            c.egid = c.gid;
        }
        c.file_secure_exec = c.privilege_uid(c.euid) != 0
            && self.file_caps.is_some()
            && (self.file_caps.is_some_and(|f| f.effective)
                || c.caps.permitted & !c.caps.ambient != 0);
        let dumpable = readable
            && c.uid == c.euid
            && c.gid == c.egid
            && c.caps.permitted & !old_permitted == 0;
        c.fsuid = c.euid;
        c.fsgid = c.egid;
        c.suid = c.euid;
        c.sgid = c.egid;
        ExecResult {
            restricted: no_new_privs,
            dumpable,
        }
    }
}
