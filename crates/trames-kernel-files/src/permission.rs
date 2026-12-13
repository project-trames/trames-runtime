// SPDX-License-Identifier: GPL-3.0-or-later
//! File access on mount-visible kernel IDs. The caller provides group and
//! namespace membership. Neither group sets nor capabilities are copied.
use crate::acl;

pub const DAC_OVERRIDE: u32 = 1;
pub const DAC_READ_SEARCH: u32 = 2;
pub const FOWNER: u32 = 3;
pub const FSETID: u32 = 4;

pub trait Subject {
    fn fsuid(&self) -> u32;
    fn in_group(&self, gid: u32) -> bool;
    fn inode_cap(&self, cap: u32, uid: u32, gid: u32) -> bool;
}

#[derive(Clone, Copy)]
pub struct Inode {
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub directory: bool,
}

impl Inode {
    /// Ask for an ACL only when the owner bits cannot answer the query.
    /// Capabilities are consulted only on a permission denial, never used to
    /// convert a malformed daemon response into a successful check.
    pub fn allows<'a>(
        self,
        caller: &impl Subject,
        want: u32,
        access: impl FnOnce() -> Option<&'a [u8]>,
        visible: impl Fn(bool, u32) -> u32,
    ) -> Result<bool, acl::Error> {
        if want & 2 != 0 && (self.uid == u32::MAX || self.gid == u32::MAX) {
            return Ok(false);
        }
        let permitted = if caller.fsuid() == self.uid {
            self.mode >> 6 & want == want
        } else if let Some(bytes) = access() {
            acl::permits(bytes, self, caller, want, visible)?
        } else {
            let shift = if caller.in_group(self.gid) { 3 } else { 0 };
            self.mode >> shift & want == want
        };
        let execute = want & 1 != 0 && !self.directory;
        Ok(permitted
            || (!execute || self.mode & 0o111 != 0)
                && caller.inode_cap(DAC_OVERRIDE, self.uid, self.gid)
            || !execute && want & 2 == 0 && caller.inode_cap(DAC_READ_SEARCH, self.uid, self.gid))
    }
}

pub fn chmod(caller: &impl Subject, uid: u32, gid: u32, mode: u32) -> u32 {
    if mode & 0o2000 != 0 && !caller.in_group(gid) && !caller.inode_cap(FSETID, uid, gid) {
        mode & !0o2000
    } else {
        mode
    }
}

/// Return whether the child takes its parent's stored group. Only the
/// privilege check needs mount-visible ownership, computed lazily.
pub fn inherit_group(
    caller: &impl Subject,
    parent_mode: u32,
    directory: bool,
    mode: &mut u32,
    visible: impl FnOnce() -> (u32, u32),
) -> bool {
    if parent_mode & 0o2000 == 0 {
        return false;
    }
    if directory {
        *mode |= 0o2000;
    } else if *mode & 0o2010 == 0o2010 {
        let (uid, gid) = visible();
        *mode = chmod(caller, uid, gid, *mode);
    }
    true
}

pub fn safe_hardlink_mode(mode: u32) -> bool {
    mode & 0o170000 == 0o100000 && mode & 0o4000 == 0 && mode & 0o2010 != 0o2010
}

pub fn sticky_remove(caller: &impl Subject, directory_uid: u32, uid: u32, gid: u32) -> bool {
    caller.fsuid() == directory_uid || caller.fsuid() == uid || caller.inode_cap(FOWNER, uid, gid)
}

pub fn sticky_create(fsuid: u32, level: u32, uid: u32, dir_mode: u32, dir_uid: u32) -> bool {
    level == 0
        || uid == fsuid
        || uid == dir_uid
        || dir_mode & 0o1000 == 0
        || dir_mode & 2 == 0 && (level != 2 || dir_mode & 0o020 == 0)
}
