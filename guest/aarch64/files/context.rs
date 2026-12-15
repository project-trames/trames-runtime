// SPDX-License-Identifier: GPL-3.0-or-later
//! fs_struct membership is independent of both the memory bank and the
//! descriptor table. The active context lives inline in Files.
use super::*;
use crate::schedule::{self, TASKS};
use trames_kernel::credentials::namespace::transition::{
    Sharing, CLONE_NEWNS, FILES as COPY_FILES, FS, SYSVSEM,
};

struct Context {
    mounts: u64,
    cwd: usize,
    cwd_pin: Option<Rc<Description>>,
    image: Option<[Rc<Description>; 2]>,
    mask: u32,
}
pub(super) struct Contexts {
    pub(super) owner: [usize; TASKS],
    active: usize,
    inactive: alloc::boxed::Box<[Option<Context>]>,
}
impl Contexts {
    pub(super) fn new() -> Self {
        let mut owner = [TASKS; TASKS];
        owner[0] = 0;
        Self {
            owner,
            active: 0,
            inactive: (0..TASKS).map(|_| None).collect(),
        }
    }
    fn free(&self) -> usize {
        self.inactive
            .iter()
            .enumerate()
            .position(|(id, v)| id != self.active && v.is_none())
            .unwrap()
    }
    pub(super) fn share(&mut self, task: usize) {
        self.owner[task] = self.active;
    }
}
impl Files {
    fn copy_context(&mut self, private: bool) -> Result<Context, u32> {
        let (mounts, cwd) = self.root.inherit_mounts(private, self.cwd)?;
        let cwd_pin = if cwd == self.cwd {
            self.cwd_pin.clone()
        } else {
            self.pin_cwd(cwd)
        };
        Ok(Context {
            mounts,
            cwd,
            cwd_pin,
            image: self.image.clone(),
            mask: self.mask,
        })
    }
    pub(super) fn leave_context(&mut self, task: usize) {
        let old = core::mem::replace(&mut self.fs.owner[task], TASKS);
        if self.fs.owner.contains(&old) {
            return;
        }
        self.fs.active = TASKS;
        self.cwd_pin = None;
        self.image = None;
        self.cwd = 0;
        self.root.leave_mounts();
    }
    fn select_context(&mut self, task: usize) {
        use core::mem::replace;
        let id = self.fs.owner[task];
        if id == self.fs.active {
            return;
        }
        let next = self.fs.inactive[id].take().unwrap();
        let previous = Context {
            mounts: self.root.switch_mounts(next.mounts),
            cwd: replace(&mut self.cwd, next.cwd),
            cwd_pin: replace(&mut self.cwd_pin, next.cwd_pin),
            image: replace(&mut self.image, next.image),
            mask: replace(&mut self.mask, next.mask),
        };
        if self.fs.active != TASKS {
            self.fs.inactive[self.fs.active] = Some(previous);
        }
        self.fs.active = id;
    }
    pub(super) fn mount_source(&self, id: usize) -> Option<Rc<MountEvents>> {
        let pid = self.root.mount_table_pid(id)?;
        let task = if pid == 0 {
            schedule::slot()
        } else {
            schedule::family::process_slot(pid)?
        };
        let owner = self.fs.owner[task];
        if owner == self.fs.active {
            Some(self.root.mount_events().clone())
        } else {
            self.root
                .mount_source(self.fs.inactive.get(owner)?.as_ref()?.mounts)
        }
    }
}

pub fn prepare_context(task: usize, private: bool) -> Result<(), u32> {
    let mut owner = FILES.0.borrow_mut();
    let files = owner.as_mut().unwrap();
    let id = files.fs.free();
    files.fs.inactive[id] = Some(files.copy_context(private)?);
    files.fs.owner[task] = id;
    Ok(())
}
pub fn activate(task: usize) {
    let mut owner = FILES.0.borrow_mut();
    let files = owner.as_mut().unwrap();
    files.table.select(task);
    files.select_context(task);
}
pub fn unshare(flags: u64) -> ResultCode {
    let threaded = !schedule::family::isolated();
    let sharing = Sharing {
        thread_group: threaded,
        sighand: threaded,
        vm: threaded || memory::owner_id() != memory::bank(),
    };
    let flags = sharing.unshare(flags, process::sys_admin)?;
    // No SysV SEM_UNDO records exist in this profile. Decline unsupported
    // namespace types before a combined request can split files or cwd.
    if flags & !(COPY_FILES | FS | CLONE_NEWNS | SYSVSEM) != 0 {
        return Err(95);
    }
    let mut owner = FILES.0.borrow_mut();
    let files = owner.as_mut().unwrap();
    let task = schedule::slot();
    let split = flags & COPY_FILES != 0 && files.table.shared(task);
    if split {
        files.table.check_copy()?;
    }
    let private = flags & CLONE_NEWNS != 0;
    let shared = files
        .fs
        .owner
        .iter()
        .filter(|&&id| id == files.fs.active)
        .count()
        > 1;
    if private || (flags & FS != 0 && shared) {
        let next = files.copy_context(private)?;
        if shared {
            let id = files.fs.free();
            files.fs.owner[task] = id;
            files.fs.inactive[id] = Some(next);
            files.select_context(task);
        } else {
            files.root.leave_mounts();
            files.root.switch_mounts(next.mounts);
            files.cwd = next.cwd;
            files.cwd_pin = next.cwd_pin;
        }
    }
    if split {
        files.table.detach(task);
    }
    Ok(0)
}
