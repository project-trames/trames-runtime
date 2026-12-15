// SPDX-License-Identifier: GPL-3.0-or-later
//! Continuations for ordinary files and mapped user buffers. Only drive()
//! touches the user's mappings. A completion can interrupt a different bank.
use super::{vectors::Buffers, *};
use crate::root::BLOCK_SIZE;
use trames_kernel::files::status::{fd_can_read, fd_can_write};

// Generated files snapshot at offset zero. The inode generation prevents
// an fd surviving controller removal from modifying a replacement.
pub(super) struct ProcWatch {
    pub(super) source: Rc<event::Notify>,
    pub(super) normal: u16,
    pub(super) seen: core::cell::Cell<u64>,
}
pub(super) struct Control {
    pub(super) inode: u64,
    pub(super) owner: u32,
    pub(super) maps: Option<memory::Maps>,
    pub(super) watch: Option<ProcWatch>,
    boundary: Option<crate::root::TaskRoot>,
    image: RefCell<alloc::vec::Vec<u8>>,
}
impl Control {
    pub(super) fn new(
        inode: u64,
        boundary: Option<crate::root::TaskRoot>,
        watch: Option<(Rc<event::Notify>, u16)>,
    ) -> Self {
        Self {
            inode,
            boundary,
            watch: watch.map(|(source, normal)| ProcWatch {
                seen: core::cell::Cell::new(source.epoch()),
                source,
                normal,
            }),
            owner: crate::schedule::current().tgid,
            maps: None,
            image: RefCell::default(),
        }
    }
}

pub(super) struct Transfer {
    pub open: Rc<Description>,
    id: usize,
    buffers: Buffers,
    write: bool,
    position: Option<u64>,
    done: u64,
    posted: usize,
    posted_at: u64,
    // Private to this read, including a positional read on a shared fd.
    sysctl_reply: Option<alloc::vec::Vec<u8>>,
}
pub(super) enum Step {
    Ready(ResultCode),
    Wait,
    Read(usize, usize),
    Page(memory::FileFrame),
    Write,
}
impl Transfer {
    pub fn new(open: &Rc<Description>, id: usize, n: u32, args: [u64; 6]) -> Result<Self, u32> {
        let write = matches!(n, 64 | 66 | 68);
        let flags = open.flags.get();
        if !(if write {
            fd_can_write(flags)
        } else {
            fd_can_read(flags)
        }) {
            return Err(9);
        }
        let position = matches!(n, 67 | 68).then_some(args[3]);
        if position.is_some_and(|pos| pos > i64::MAX as u64) {
            return Err(22);
        }
        Ok(Self::from_buffers(
            open,
            id,
            write,
            position,
            Buffers::import(matches!(n, 65 | 66), args[1], args[2])?,
        ))
    }
    pub fn from_buffers(
        open: &Rc<Description>,
        id: usize,
        write: bool,
        position: Option<u64>,
        buffers: Buffers,
    ) -> Self {
        Self {
            open: open.clone(),
            id,
            write,
            position,
            done: 0,
            posted: 0,
            posted_at: 0,
            sysctl_reply: None,
            buffers,
        }
    }
    pub fn writing(&self) -> bool {
        self.write
    }
    pub fn shared(&self) -> bool {
        self.position.is_none()
    }
    pub fn failure(&self, e: u32) -> ResultCode {
        if self.done == 0 {
            Err(e)
        } else {
            Ok(self.done)
        }
    }
    fn start(&self) -> u64 {
        self.position
            .unwrap_or_else(|| self.open.pos.borrow().value)
    }
    fn advance(&mut self, end: u64, count: usize) {
        if let Some(pos) = &mut self.position {
            *pos = end
        } else {
            self.open.pos.borrow_mut().value = end
        }
        self.done += count as u64;
    }
    #[inline(never)]
    fn control(
        &mut self,
        root: &mut Root,
        keys: &process::keys::Registry,
        pipes: &trames_kernel::files::pipe::quota::Limits,
        unix: &mut unix::Namespace,
    ) -> Step {
        let open = self.open.clone();
        let control = open.control.as_ref().unwrap();
        if let Err(e) = root.group_check(self.id, control.inode) {
            return Step::Ready(Err(e));
        }
        let slot = crate::schedule::slot();
        let pos = self.start();
        let setting = root.sysctl(self.id);
        let event = root.uevent_file(self.id);
        if self.write {
            let oom = root.oom_target(self.id, control.owner);
            if let Some(setting) = setting {
                if root.read_only(self.id) {
                    return Step::Ready(Err(30));
                }
                if let Err(e) = setting.check_write(process::ids()[1]) {
                    return Step::Ready(Err(e));
                }
            }
            let mut n = self.buffers.remaining;
            if oom.is_some() {
                if root.read_only(self.id) {
                    return Step::Ready(Err(30));
                }
                n = n.min(trames_kernel::files::oom::INPUT_LIMIT);
            }
            if n > 4096 {
                return Step::Ready(Err(7));
            }
            if let Some(page) = self.buffers.pending(root, n, false) {
                return Step::Page(page);
            }
            let mut buf = [0; 4096];
            if let Err(e) = self.buffers.peek(&mut buf[..n]) {
                return Step::Ready(Err(e));
            }
            if let Some(sysctl::Setting::Uts(field)) = setting {
                match field.write(pos, &buf[..n]) {
                    Err(e) => return Step::Ready(Err(e)),
                    Ok(advanced) => {
                        self.advance(if advanced { pos + n as u64 } else { pos }, n);
                        control.watch.as_ref().unwrap().source.wake();
                        return Step::Ready(Ok(n as u64));
                    }
                }
            }
            let result = if let Some(device) = event {
                if !device {
                    return Step::Ready(Err(13));
                }
                if root.read_only(self.id) {
                    return Step::Ready(Err(30));
                }
                unix.emit_cpu(&buf[..n]).map(|_| n)
            } else if let Some(setting) = setting {
                setting.write(keys, pipes, &buf[..n], pos)
            } else if let Some(pid) = oom {
                root.oom_write(pid, &buf[..n])
            } else {
                root.group_write(self.id, slot, &buf[..n]).map(|_| n)
            };
            let n = match result {
                Ok(n) => n,
                Err(e) => return Step::Ready(Err(e)),
            };
            self.advance(pos + n as u64, n);
            return Step::Ready(Ok(n as u64));
        }
        if let Some(setting) = setting {
            if pos != 0
                && !matches!(
                    setting,
                    sysctl::Setting::Uts(_) | sysctl::Setting::Identifier { .. }
                )
            {
                return Step::Ready(Ok(0));
            }
            self.sysctl_reply
                .get_or_insert_with(|| setting.read(keys, pipes));
        } else if let Some(device) = event {
            if pos == 0 || control.image.borrow().is_empty() {
                *control.image.borrow_mut() = if device {
                    alloc::vec::Vec::new()
                } else {
                    alloc::format!("{}\n", unix.sequence).into_bytes()
                };
            }
        } else if pos == 0 || control.image.borrow().is_empty() || root.oom_file(self.id) {
            let snapshot = if let Some(maps) = &control.maps {
                maps.read(root)
            } else {
                root.control_read(
                    self.id,
                    control.owner,
                    control.watch.as_ref().map(|w| &w.source),
                    control.boundary.as_ref(),
                )
            };
            match snapshot {
                Ok(data) => *control.image.borrow_mut() = data,
                Err(e) => return Step::Ready(Err(e)),
            }
        }
        let image = control.image.borrow();
        let data = self
            .sysctl_reply
            .as_deref()
            .unwrap_or(&image)
            .get(pos as usize..)
            .unwrap_or_default();
        let n = self.buffers.remaining.min(data.len());
        if let Some(page) = self.buffers.pending(root, n, true) {
            return Step::Page(page);
        }
        let before = self.buffers.remaining;
        let result = self.buffers.store(&data[..n]);
        let done = before - self.buffers.remaining;
        self.advance(pos + done as u64, done);
        Step::Ready(if done == 0 {
            result.map(|_| 0)
        } else {
            Ok(done as u64)
        })
    }
    // Character devices never advance f_pos. Consume only the prefix
    // that copied successfully and keep the iovec cursor across a page wait.
    #[inline(never)]
    fn random(&mut self, root: &Root) -> Step {
        while self.buffers.remaining > 0 {
            let (base, len) = self.buffers.spans()[0];
            let mut n = len.min(4096 - (base as usize & 4095));
            if self.write {
                n = n.min(256);
            }
            if let Some(page) = self.buffers.pending(root, n, !self.write) {
                return Step::Page(page);
            }
            let result = if self.write {
                let mut buf = [0; 256];
                self.buffers
                    .copy(true, &mut buf[..n])
                    .map(|()| memory::entropy::absorb(&buf[..n]))
            } else {
                let (count, result) = memory::entropy::take(n, |data| self.buffers.store(data));
                n = count;
                result
            };
            if let Err(e) = result {
                return Step::Ready(self.failure(e));
            }
            self.done += n as u64;
        }
        Step::Ready(Ok(self.done))
    }
    pub fn drive(
        &mut self,
        root: &mut Root,
        keys: &process::keys::Registry,
        pipes: &trames_kernel::files::pipe::quota::Limits,
        unix: &mut unix::Namespace,
    ) -> Step {
        if self.buffers.remaining == 0 {
            return Step::Ready(Ok(self.done));
        }
        if self.open.random().is_some() {
            return self.random(root);
        }
        if self.open.control.is_some() {
            return self.control(root, keys, pipes, unix);
        }
        if self.write {
            if root.pending() && root.ram(self.id).is_none() {
                return Step::Wait;
            }
            // Apply shmem page boundaries to the entire vector before
            // breaking it into transfer blocks of a different size.
            if let Some(ram) = root.ram(self.id) {
                let at = if self.open.flags.get() & O_APPEND != 0 {
                    root.length(self.id) as u64
                } else {
                    self.start()
                };
                match ram.write_len(self.id, at, self.buffers.remaining) {
                    Ok(n) => self.buffers.remaining = n,
                    Err(e) => return Step::Ready(self.failure(e)),
                }
            }
            loop {
                if let Some(page) = self.buffers.pending(root, BLOCK_SIZE, false) {
                    return Step::Page(page);
                }
                match self.post(root) {
                    Ok(None) => return Step::Write,
                    Ok(Some(n)) => {
                        if let Some(total) = self.written(n) {
                            return Step::Ready(Ok(total));
                        }
                    }
                    Err(e) => return Step::Ready(self.failure(e)),
                }
            }
        }
        // read(2) may target a writable alias of the very frame being
        // read. End the source borrow before touching the user destination.
        let mut snapshot = [0u8; 4096];
        while self.buffers.remaining != 0 {
            let pos = self.start() as usize;
            let Some(data) = root.range(self.id, pos) else {
                return Step::Read(self.id, pos);
            };
            if data.is_empty() {
                break;
            }
            let before = self.buffers.remaining;
            let count = before.min(data.len()).min(BLOCK_SIZE);
            if let Some(page) = self.buffers.pending(root, count, true) {
                return Step::Page(page);
            }
            let result = if root.ram(self.id).is_some() {
                snapshot[..count].copy_from_slice(&data[..count]);
                self.buffers.store(&snapshot[..count])
            } else {
                self.buffers.store(&data[..count])
            };
            let n = before - self.buffers.remaining;
            self.advance((pos + n) as u64, n);
            if let Err(e) = result {
                return Step::Ready(self.failure(e));
            }
        }
        Step::Ready(Ok(self.done))
    }
    #[inline(never)]
    fn post(&mut self, root: &mut Root) -> Result<Option<usize>, u32> {
        let mut payload = [0; BLOCK_SIZE];
        let before = self.buffers.remaining;
        let result = self
            .buffers
            .copy(true, &mut payload[..BLOCK_SIZE.min(before)]);
        self.posted = before - self.buffers.remaining;
        if let Err(e) = result {
            if self.posted == 0 {
                return Err(e);
            }
            self.buffers.remaining = 0;
        }
        let pos = if self.open.flags.get() & O_APPEND != 0 {
            root.length(self.id) as u64
        } else {
            self.start()
        };
        self.posted_at = pos;
        post_file(root, self.id, pos, &payload[..self.posted])
    }
    // A successful full block may leave more user bytes to snapshot on
    // dispatch. A short write stops the syscall at the committed prefix.
    pub fn written(&mut self, n: usize) -> Option<u64> {
        let end = self.posted_at + n as u64;
        self.advance(end, n);
        (self.buffers.remaining == 0 || n != self.posted).then_some(self.done)
    }
}

/// Submit one bounded snapshot. RAM commits inline, a provider grant
/// publishes its accepted prefix in Root::complete.
pub(super) fn post_file(
    root: &mut Root,
    id: usize,
    pos: u64,
    payload: &[u8],
) -> Result<Option<usize>, u32> {
    let clear = process::permission::write_mask(root.node(id).inode());
    if root.ram(id).is_some() {
        let old = root.length(id);
        let n = root
            .ram_mut(id)?
            .write(id, pos, payload, clear, file_now())?;
        memory::changed(root.number(id), old, pos as usize, &payload[..n]);
        Ok(Some(n))
    } else {
        root.write(id, pos, payload, clear)?;
        Ok(None)
    }
}
