// SPDX-License-Identifier: GPL-3.0-or-later
//! Run the common DAC policy against the issuing task, before it parks.
use super::{schedule, Subject};
use trames_kernel::files::permission::{self as dac, ChownError, Inode, FOWNER, FSETID};

fn with<T>(f: impl FnOnce(Subject<'_>) -> T) -> T {
    schedule::with_state(|task| f(Subject(task.ids.get_or_insert_with(Default::default))))
}

pub fn new_inode(mut mode: u32, directory: bool, parent: Option<Inode>) -> Inode {
    with(|caller| {
        let mut gid = caller.0.fsgid;
        if let Some(p) = parent {
            if dac::inherit_group(&caller, p.mode, directory, &mut mode, || (p.uid, p.gid)) {
                gid = p.gid;
            }
        }
        Inode {
            mode,
            directory,
            uid: caller.0.fsuid,
            gid,
        }
    })
}

pub fn write_mask(i: Inode) -> u32 {
    with(|caller| {
        dac::write_mask(i.mode, caller.0.has_cap(FSETID), || {
            caller.0.in_group(i.gid)
        })
    })
}

pub fn remove(parent: Inode, i: Inode) -> Result<(), u32> {
    if parent.mode & 0o1000 == 0 || with(|c| dac::sticky_remove(&c, parent.uid, i.uid, i.gid)) {
        Ok(())
    } else {
        Err(1)
    }
}

pub fn owner(i: Inode) -> bool {
    with(|c| c.0.fsuid == i.uid || c.0.inode_cap(FOWNER, i.uid, i.gid))
}

pub fn link(i: Inode) -> Result<(), u32> {
    if owner(i) || dac::safe_hardlink_mode(i.mode) && super::access(i, 6).is_ok() {
        Ok(())
    } else {
        Err(1)
    }
}

#[derive(Clone, Copy)]
pub enum Change {
    Mode(u32),
    Owner(u32, u32),
}
impl Change {
    pub fn apply(self, mut i: Inode) -> Result<Inode, u32> {
        with(|caller| {
            match self {
                Self::Mode(mode) => {
                    if caller.0.fsuid != i.uid && !caller.0.inode_cap(FOWNER, i.uid, i.gid) {
                        return Err(1);
                    }
                    i.mode = (i.mode & !0o7777) | dac::chmod(&caller, i.uid, i.gid, mode & 0o7777);
                }
                Self::Owner(uid, gid) => {
                    let clear = i.chown(&caller, uid, gid, || false).map_err(|e| match e {
                        ChownError::Denied => 1u32,
                        ChownError::Overflow => 75,
                    })?;
                    i.mode &= !clear;
                    if uid != u32::MAX {
                        i.uid = uid
                    }
                    if gid != u32::MAX {
                        i.gid = gid
                    }
                }
            }
            Ok(i)
        })
    }
}
