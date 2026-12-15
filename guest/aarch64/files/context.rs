// SPDX-License-Identifier: GPL-3.0-or-later
//! fs_struct membership is independent of both the memory bank and the
//! descriptor table. The active context lives inline in Files.
use super::*;
use crate::schedule;
use alloc::vec::Vec;
const NONE: usize = usize::MAX;
use trames_kernel::credentials::namespace::transition::{
    Sharing, CLONE_NEWNS, FILES as COPY_FILES, FS, SYSVSEM,
};

struct Context {
    mounts: u64,
    boundary: Option<crate::root::TaskRoot>,
    cwd: usize,
    cwd_pin: Option<Rc<Description>>,
    mask: u32,
}
pub(super) struct Contexts {
    pub(super) owner: Vec<usize>,
    active: usize,
    inactive: Vec<Option<Context>>,
}
impl Contexts {
    pub(super) fn new() -> Self {
        Self {
            owner: alloc::vec![0],
            active: 0,
            inactive: alloc::vec![None],
        }
    }
    pub(super) fn prepare(&mut self, index: usize) -> Result<(), u32> {
        if index >= self.owner.len() {
            let n = index + 1 - self.owner.len();
            self.owner.try_reserve(n).map_err(|_| 12u32)?;
            self.inactive.try_reserve(n).map_err(|_| 12u32)?;
            self.owner.resize(index + 1, NONE);
            self.inactive.resize_with(index + 1, || None);
        }
        Ok(())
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
    pub(super) fn chroot(&mut self, at: u64) -> ResultCode {
        let id = self.lookup(CWD, at, true, false)?;
        let node = self.root.node(id);
        if node.kind() != DIR {
            return Err(20);
        }
        process::access(node.inode(), 1)?;
        if !process::has_cap(trames_kernel::credentials::capabilities::SYS_CHROOT) {
            return Err(1);
        }
        self.root.switch_boundary(Some(self.root.pin_root(id)));
        Ok(0)
    }
    pub(super) fn pivot(&mut self, new: usize, put: usize) -> Result<(), u32> {
        let old = self.root.absolute_root();
        let space = self.root.pivot_root(new, put)?;
        if self.root.boundary().is_some() {
            self.root.switch_boundary(Some(self.root.pin_root(new)));
        }
        for ctx in self
            .fs
            .inactive
            .iter_mut()
            .flatten()
            .filter(|c| c.mounts == space)
        {
            if let Some(b) = &ctx.boundary {
                let next = if b.id == old {
                    new
                } else {
                    self.root.root_id(b)
                };
                if next != b.id {
                    ctx.boundary = Some(self.root.pin_root(next));
                }
            }
        }
        // Each fs_struct has its own cwd. Leave a cwd inside a moved
        // subtree in place and switch only exact references to old /.
        for i in 0..=self.fs.inactive.len() {
            let (cwd, pin) = if i == self.fs.inactive.len() {
                (self.cwd, &self.cwd_pin)
            } else if let Some(ctx) = self.fs.inactive[i]
                .as_ref()
                .filter(|ctx| ctx.mounts == space)
            {
                (ctx.cwd, &ctx.cwd_pin)
            } else {
                continue;
            };
            let next = if cwd == old {
                new
            } else {
                self.root
                    .pinned_path(cwd, pin.as_ref().and_then(|d| d._mount.as_ref()))
            };
            if next == cwd {
                continue;
            }
            let pin = self.pin_cwd(next);
            if i == self.fs.inactive.len() {
                self.cwd = next;
                self.cwd_pin = pin;
            } else {
                let ctx = self.fs.inactive[i].as_mut().unwrap();
                ctx.cwd = next;
                ctx.cwd_pin = pin;
            }
        }
        Ok(())
    }
    fn copy_context(&mut self, private: bool) -> Result<Context, u32> {
        let (mounts, cwd, root) = self.root.inherit_mounts(private, self.cwd)?;
        // Implicit launch mounts reuse archive indices across namespaces.
        // Reacquire both pins in the destination even if the numbers match.
        let (boundary, cwd_pin) = if private {
            let previous = self.root.switch_mounts(mounts);
            let boundary = root.map(|id| self.root.pin_root(id));
            let pin = self.pin_cwd(cwd);
            self.root.switch_mounts(previous);
            (boundary, pin)
        } else {
            (self.root.boundary(), self.cwd_pin.clone())
        };
        Ok(Context {
            mounts,
            boundary,
            cwd,
            cwd_pin,
            mask: self.mask,
        })
    }
    pub(super) fn leave_context(&mut self, task: usize) {
        let old = core::mem::replace(&mut self.fs.owner[task], NONE);
        if self.fs.owner.contains(&old) {
            return;
        }
        self.fs.active = NONE;
        self.cwd_pin = None;
        self.cwd = 0;
        self.root.switch_boundary(None);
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
            boundary: self.root.switch_boundary(next.boundary),
            cwd: replace(&mut self.cwd, next.cwd),
            cwd_pin: replace(&mut self.cwd_pin, next.cwd_pin),
            mask: replace(&mut self.mask, next.mask),
        };
        if self.fs.active != NONE {
            self.fs.inactive[self.fs.active] = Some(previous);
        }
        self.fs.active = id;
    }
    pub(super) fn mount_source(
        &self,
        id: usize,
    ) -> Option<(Rc<MountEvents>, Option<crate::root::TaskRoot>)> {
        let pid = self.root.mount_table_pid(id)?;
        let task = if pid == 0 {
            schedule::slot()
        } else {
            schedule::family::process_slot(pid)?
        };
        let owner = self.fs.owner[task];
        if owner == self.fs.active {
            Some((self.root.mount_events().clone(), self.root.boundary()))
        } else {
            let ctx = self.fs.inactive.get(owner)?.as_ref()?;
            Some((self.root.mount_source(ctx.mounts)?, ctx.boundary.clone()))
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
            files.root.switch_boundary(next.boundary);
            files.cwd = next.cwd;
            files.cwd_pin = next.cwd_pin;
        }
    }
    if split {
        files.table.detach(task);
    }
    Ok(0)
}
