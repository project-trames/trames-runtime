// SPDX-License-Identifier: GPL-3.0-or-later
//! Descriptor and path forms converge before checking the issuing task.
//! Only the disk-backed branch can park. It submits a generation-tagged
//! grant and never looks up the numeric fd again at completion.
use super::*;
use core::cell::Cell;
use process::permission::Change;
use trames_kernel::files::{
    io::{sync_range, FileControl},
    permission::Inode,
    times::{Times, Update},
};

fn allow_times(inode: Inode, update: Update) -> Result<(), u32> {
    if process::permission::owner(inode) {
        return Ok(());
    }
    if update.explicit() {
        return Err(1);
    }
    process::access(inode, 2)
}

pub(super) struct Local(Cell<Inode>, Cell<Times>);
impl Default for Local {
    fn default() -> Self {
        Self(
            Cell::new(Inode {
                mode: 0o10600,
                uid: 0,
                gid: 0,
                directory: false,
            }),
            Cell::default(),
        )
    }
}
impl Local {
    pub(super) fn new(mode: u32) -> Self {
        Self(
            Cell::new(process::permission::new_inode(mode, false, None)),
            Cell::new(Times::new(file_now())),
        )
    }
    pub(super) fn inode(&self) -> Inode {
        self.0.get()
    }
    pub(super) fn fill(&self, out: &mut [u8; 128]) {
        self.1.get().fill(out);
        let i = self.0.get();
        out[16..20].copy_from_slice(&i.mode.to_le_bytes());
        out[24..28].copy_from_slice(&i.uid.to_le_bytes());
        out[28..32].copy_from_slice(&i.gid.to_le_bytes());
    }
    fn set_times(&self, update: Update) -> ResultCode {
        allow_times(self.inode(), update)?;
        let mut times = self.1.get();
        times.apply(update, file_now());
        self.1.set(times);
        Ok(0)
    }
    fn change(&self, change: Change) -> ResultCode {
        self.0.set(change.apply(self.0.get())?);
        let mut times = self.1.get();
        times.changed(file_now());
        self.1.set(times);
        Ok(0)
    }
}

impl Files {
    pub(super) fn utimens(
        &mut self,
        [dir, path, at, flags, ..]: [u64; 6],
    ) -> Result<Option<u64>, u32> {
        let raw = if at == 0 {
            None
        } else {
            let mut bytes = [0; 32];
            memory::read(at, &mut bytes)?;
            Some(Update::decode(&bytes))
        };
        // Both OMIT values short-circuit even an unreadable pathname.
        let Some(update) = Update::new(raw)? else {
            return Ok(Some(0));
        };
        let fd = dir as u32;
        let flags = flags as u32;
        if flags & !0x1100 != 0 || path == 0 && fd != CWD && flags != 0 {
            return Err(22);
        }
        let empty = empty_path(path, flags)?;
        let id = if path == 0 || empty {
            if fd == CWD {
                if !empty {
                    return Err(14);
                }
                self.cwd
            } else {
                let open = &self.slot(fd)?.open;
                if !empty && open.flags.get() & O_PATH != 0 {
                    return Err(9);
                }
                match &open.object {
                    Object::Node(id) => *id,
                    Object::Pipe(end) => {
                        return end.pipe.borrow().attributes.set_times(update).map(Some)
                    }
                    Object::Socket(s) => return s.attributes.set_times(update).map(Some),
                    Object::Stream(c) => {
                        return self.streams[*c as usize].set_times(update).map(Some)
                    }
                    _ => return Err(95),
                }
            }
        } else {
            self.lookup(fd, path, flags & 0x100 == 0, false)?
        };
        if self.root.read_only(id) || !self.root.writable(id) && !self.root.writable_dir(id) {
            return Err(30);
        }
        allow_times(self.root.node(id).inode(), update)?;
        if self.root.ram(id).is_some() {
            self.root
                .ram_mut(id)?
                .times_mut(id)
                .apply(update, file_now());
            self.hub.edit(crate::root::Edit::Times(
                self.root.entry(id),
                update.event(),
            ));
        } else if self.root.pending() {
            // Re-resolve after the current grant completes. No effects yet.
            return Ok(None);
        } else {
            self.root.set_times(id, update)?;
        }
        Ok(Some(0))
    }

    pub(super) fn metadata(&mut self, n: u32, a: [u64; 6]) -> ResultCode {
        let fd = a[0] as u32;
        let (change, flags) = match n {
            52 => (Change::Mode(a[1] as u32), 0),
            53 => (Change::Mode(a[2] as u32), 0),
            452 => (Change::Mode(a[2] as u32), a[3] as u32),
            54 => (Change::Owner(a[2] as u32, a[3] as u32), a[4] as u32),
            55 => (Change::Owner(a[1] as u32, a[2] as u32), 0),
            _ => unreachable!(),
        };
        if flags & !0x1100 != 0 {
            return Err(22);
        }
        let direct = matches!(n, 52 | 55);
        // Unlike newfstatat, the mode and ownership calls require a
        // readable pathname even when AT_EMPTY_PATH is set.
        if !direct && a[1] == 0 {
            return Err(14);
        }
        let id = if direct || empty_path(a[1], flags)? {
            if !direct && fd == CWD {
                self.cwd
            } else {
                let open = &self.slot(fd)?.open;
                if direct && open.flags.get() & O_PATH != 0 {
                    return Err(9);
                }
                match &open.object {
                    Object::Node(id) => *id,
                    Object::Pipe(end) => return end.pipe.borrow().attributes.change(change),
                    Object::Socket(s) => return s.attributes.change(change),
                    Object::Stream(c) => return self.streams[*c as usize].change(change),
                    Object::Info(_) => return Err(1),
                    Object::Pid(_)
                    | Object::Fs(_)
                    | Object::Event(_)
                    | Object::Epoll(_)
                    | Object::Ring(_)
                    | Object::Watch(_) => return Err(95),
                }
            }
        } else {
            self.lookup(fd, a[1], flags & 0x100 == 0, false)?
        };
        if self.root.pts(id).is_some() {
            if self.root.read_only(id) {
                return Err(30);
            }
            let next = change.apply(self.root.node(id).inode())?;
            self.root.pts_mut(id).unwrap().attributes(id, next);
            self.hub
                .edit(crate::root::Edit::Attributes(self.root.entry(id)));
            return Ok(0);
        }
        if !self.root.writable(id) && !self.root.writable_dir(id) {
            return Err(30);
        }
        let node = self.root.node(id);
        if node.kind() == LINK && matches!(change, Change::Mode(_)) {
            return Err(95);
        }
        let next = change.apply(node.inode())?;
        if let Some(ram) = self.root.ram(id) {
            trames_kernel::files::memfd::check_mode(ram.seals(id), node.mode, next.mode)
                .map_err(|e| e.0)?;
            self.root.ram_mut(id)?.attributes(id, next);
            self.hub
                .edit(crate::root::Edit::Attributes(self.root.entry(id)));
        } else {
            self.root
                .attributes(id, next, matches!(change, Change::Owner(..)))?;
        }
        Ok(0)
    }

    // Both submission paths retain the original description once a grant
    // has been sent. Only a syscall that has not been admitted may retry
    // its numeric descriptor after an unrelated transfer.
    pub(super) fn control_call(&mut self, fd: u32, command: FileControl) -> Outcome {
        let open = match self.slot(fd) {
            Ok(s) => s.open.clone(),
            Err(e) => {
                // The signed fallocate range takes precedence over EBADF.
                if let FileControl::Allocate { offset, length, .. } = command {
                    if let Err(range) = trames_kernel::files::memfd::allocation_end(offset, length)
                    {
                        return Outcome::Ready(Err(range.0));
                    }
                }
                return Outcome::Ready(Err(e));
            }
        };
        match self.control_step(&open, command) {
            transfer::Step::Ready(result) => Outcome::Ready(result),
            transfer::Step::Wait => Outcome::Wait,
            transfer::Step::Write => {
                self.resume = Some(Resume::Return(0));
                Outcome::Submit
            }
            _ => unreachable!(),
        }
    }

    pub(super) fn control_step(
        &mut self,
        open: &Description,
        command: FileControl,
    ) -> transfer::Step {
        use transfer::Step;
        let busy = self.root.pending();
        let id = match open.object {
            Object::Node(id) => Some(self.root.pinned_path(id, open._mount.as_ref())),
            _ => None,
        };
        let wait = match command {
            FileControl::SyncRange { flags, .. } => flags & 5 != 0,
            _ => true,
        };
        if busy
            && wait
            && id.is_some_and(|id| {
                self.root.ram(id).is_none()
                    && (self.root.writable(id) || self.root.writable_dir(id))
            })
        {
            return Step::Wait;
        }
        let result = self.apply_control(open, id, command);
        if !busy && self.root.pending() {
            debug_assert!(result.is_ok());
            Step::Write
        } else {
            Step::Ready(result)
        }
    }

    fn apply_control(
        &mut self,
        open: &Description,
        id: Option<usize>,
        command: FileControl,
    ) -> ResultCode {
        use trames_kernel::files::{memfd, status::fd_can_write};
        if open.flags.path_only() {
            return Err(9);
        }
        match command {
            FileControl::Sync { data_only } => {
                let id = id.ok_or(22u32)?;
                if matches!(self.root.node(id).kind(), NULL | FIFO | SOCK) {
                    return Err(22);
                }
                self.root.flush(id, data_only)?;
            }
            FileControl::SyncRange {
                offset,
                length,
                flags,
            } => {
                sync_range(offset, length, flags).map_err(|e| e.0)?;
                let id = id.ok_or(29u32)?;
                if !matches!(self.root.node(id).kind(), FILE | DIR | LINK) {
                    return Err(29);
                }
                // RAM mappings already share the resident data. The storage
                // provider is write-through and has no guest dirty mappings.
                // WAIT bits join an outstanding grant above. No fsync or
                // metadata write is implied by SYNC_FILE_RANGE_WRITE.
            }
            FileControl::Truncate(length) => {
                if !fd_can_write(open.flags.get()) {
                    return Err(22);
                }
                let id = id.ok_or(22u32)?;
                if self.root.node(id).kind() != FILE || length > i64::MAX as u64 {
                    return Err(22);
                }
                self.resize(id, length, false)?;
            }
            FileControl::Allocate {
                mode,
                offset,
                length,
            } => {
                let end = memfd::allocation_end(offset, length).map_err(|e| e.0)?;
                if !fd_can_write(open.flags.get()) {
                    return Err(9);
                }
                if open.pipe_end().is_some() {
                    return Err(29);
                }
                let id = id.ok_or(19u32)?;
                if self.root.node(id).kind() != FILE || !self.root.writable(id) {
                    return Err(19);
                }
                let keep = match mode {
                    0 => false,
                    1 => true,
                    _ => return Err(95),
                };
                self.allocate_extent(id, offset, end, keep)?;
            }
        }
        Ok(0)
    }
    fn allocate_extent(&mut self, id: usize, offset: u64, end: u64, keep: bool) -> Result<(), u32> {
        if self.root.read_only(id) {
            return Err(30);
        }
        let clear = process::permission::write_mask(self.root.node(id).inode());
        if self.root.ram(id).is_some() {
            let old = self.root.length(id);
            self.root.ram_mut(id)?.allocate(
                id,
                offset as usize,
                end as usize,
                keep,
                clear,
                file_now(),
            )?;
            if !keep && end as usize > old {
                memory::changed(self.root.number(id), old, end as usize, &[]);
            }
            self.hub
                .edit(crate::root::Edit::Resize(self.root.entry(id)));
        } else {
            self.root.allocate(id, offset, end, keep, clear)?;
        }
        Ok(())
    }
    pub(super) fn resize(&mut self, id: usize, len: u64, opening: bool) -> Result<(), u32> {
        let clear = process::permission::write_mask(self.root.node(id).inode());
        if self.root.ram(id).is_some() {
            let old = self.root.length(id);
            self.root.ram_mut(id)?.resize(id, len, clear, file_now())?;
            memory::changed(self.root.number(id), old, len as usize, &[]);
            // O_TRUNC emits MODIFY via the new description after OPEN.
            if !opening {
                self.hub
                    .edit(crate::root::Edit::Resize(self.root.entry(id)));
            }
            Ok(())
        } else {
            self.root.resize(id, len, clear)
        }
    }
}
