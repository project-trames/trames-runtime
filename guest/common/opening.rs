// SPDX-License-Identifier: GPL-3.0-or-later
//! Path resolution and open file creation precede publication into the
//! process table or a ring. Storage and FIFO waits own the unexposed slot.
use super::*;

pub(super) enum Prepared {
    Ready(Slot),
    Storage(Slot),
    Fifo(Slot, u64),
}
pub(super) struct Retry {
    base: crate::root::TaskRoot,
    name: alloc::vec::Vec<u8>,
    how: OpenHow,
}
impl Retry {
    pub(super) fn run(&self, files: &mut Files) -> Outcome {
        files
            .open_name(files.root.root_id(&self.base), &self.name, self.how)
            .unwrap_or_else(|e| Outcome::Ready(Err(e)))
    }
}

fn read_how(at: u64, size: u64) -> Result<OpenHow, u32> {
    let size = OpenHow::size(size).map_err(|e| e.0)?;
    if size == 24 {
        let mut bytes = [0; 24];
        memory::read(at, &mut bytes)?;
        return OpenHow::decode(&bytes, |f| f).map_err(|e| e.0);
    }
    let mut bytes = alloc::vec![0; size];
    memory::read(at, &mut bytes)?;
    OpenHow::decode(&bytes, |f| f).map_err(|e| e.0)
}

impl Files {
    pub(super) fn node_slot(&self, id: usize, flags: u32, end: Option<pty::End>) -> Slot {
        let mut slot = Slot::new(Object::Node(id), flags & !pty::O_NOCTTY);
        let open = Rc::get_mut(&mut slot.open).unwrap();
        open._pin = self.root.pin(id);
        open.retired = self.root.ram(id).and_then(|r| r.retirement(id)).cloned();
        if self.root.control(id) {
            let source = self.mount_source(id);
            open.control = Some(alloc::boxed::Box::new(transfer::Control::new(
                self.root.number(id),
                source.as_ref().and_then(|(_, b)| b.clone()),
                if let Some((source, _)) = source {
                    Some((source, trames_kernel::files::poll_mask::READ_NORMAL))
                } else if let Some(sysctl::Setting::Uts(field)) = self.root.sysctl(id) {
                    field
                        .mutable()
                        .map(|i| (self.name_events[i].clone(), 0x145))
                } else {
                    None
                },
            )))
        }
        let mounted_control = self.root.store_view(id)
            || self.root.uevent_file(id).is_some()
            || self.root.domain(id)
            || self.root.proc_numeric(id) && self.root.mounted(id).is_some()
            || self.root.mounted(id).is_some()
                && (self.root.sysctl(id).is_some() || self.root.oom_file(id));
        if self.root.ram(id).is_some() || mounted_control {
            open._mount = Some(self.root.mounted(id).unwrap().pin.clone());
        } else {
            open._mount = self.root.launch_pin(id);
        }
        if flags & 3 != 0
            && flags & O_PATH == 0
            && (self.root.ram(id).is_some() || mounted_control)
            && (self.root.store_view(id) || self.root.node(id).kind() == FILE)
        {
            open._writer = Some(self.root.mounted(id).unwrap().writers.clone());
        } else if flags & 3 != 0 && flags & O_PATH == 0 {
            open._writer = self.root.volume_writer(id);
        }
        open.endpoint = end.map(|p| alloc::boxed::Box::new(Endpoint::Terminal(p)));
        slot
    }
    pub(super) fn open(&mut self, extended: bool, args: [u64; 6]) -> Result<Outcome, u32> {
        let how = if extended {
            read_how(args[2], args[3])?
        } else {
            OpenHow::legacy(args[2] as u32, args[3] as u32).map_err(|_| 22u32)?
        };
        let mut bytes = [0; MAX_PATH];
        let name = path(args[1], &mut bytes)?;
        if name.is_empty() {
            return Err(2);
        }
        let base = if how.resolve().needs_base(name[0] == b'/') {
            self.base(args[0] as u32)?
        } else {
            0
        };
        self.open_name(base, name, how)
    }

    fn open_name(&mut self, base: usize, name: &[u8], how: OpenHow) -> Result<Outcome, u32> {
        let busy = self.root.pending();
        let retry = |files: &Files| {
            wait::Call::Open(alloc::boxed::Box::new(Retry {
                base: files.root.pin_root(base),
                name: name.to_vec(),
                how,
            }))
        };
        if busy && how.flags() & (O_CREAT | O_TRUNC) != 0 {
            self.park_transfer(retry(self), true);
            return Ok(Outcome::Blocked);
        }
        sysctl::admit(1)?;
        let n = self.table.available(0, process::nofile()).ok_or(24u32)?;
        let opened = self.prepare_open(base, name, how);
        if self.root.query_needed() {
            return Ok(self.query(retry(self)));
        }
        match self.finish_open(n, opened?)? {
            pipe::Opened::Wait(pending) => Ok(self.drive(wait::Call::Fifo(pending))),
            pipe::Opened::Fd(_) if !busy && self.root.pending() => Ok(Outcome::Submit),
            pipe::Opened::Fd(fd) => Ok(Outcome::Ready(Ok(fd.into()))),
        }
    }

    pub(super) fn finish_open(&mut self, n: u32, opened: Prepared) -> Result<pipe::Opened, u32> {
        match opened {
            Prepared::Ready(slot) => {
                self.table.insert(n, slot);
            }
            Prepared::Storage(slot) => {
                let ticket = self.table.reserve::<1>(process::nofile())?;
                assert_eq!(ticket.numbers(), [n]);
                self.resume = Some(Resume::Open(crate::schedule::slot(), ticket, slot));
            }
            Prepared::Fifo(slot, epoch) => {
                let ticket = self.table.reserve::<1>(process::nofile())?;
                return Ok(pipe::Opened::Wait(pipe::Opening::new(ticket, slot, epoch)));
            }
        }
        Ok(pipe::Opened::Fd(n))
    }
    pub(super) fn prepare_open(
        &mut self,
        base: usize,
        name: &[u8],
        how: OpenHow,
    ) -> Result<Prepared, u32> {
        let flags = how.flags();
        let (id, created) = match self.leaf_policy(
            base,
            name,
            how.follow_final(),
            process::check_execute,
            how.resolve(),
        )? {
            Leaf::Missing(dir, part) if flags & O_CREAT != 0 => {
                if name.ends_with(b"/") {
                    return Err(21);
                }
                (self.create_leaf(dir, &part, how.mode(), FILE)?, true)
            }
            Leaf::Missing(..) => return Err(2),
            _ if flags & O_CREAT != 0 && flags & 0x80 != 0 => return Err(17),
            Leaf::Info(_) if flags & open::TMPFILE_BIT != 0 => return Err(20),
            Leaf::Info(info) => {
                if info.link && flags & O_PATH == 0 {
                    return Err(40);
                }
                if flags & O_DIRECTORY != 0 {
                    return Err(20);
                }
                if flags & (3 | O_TRUNC) != 0 {
                    return Err(13);
                }
                let flags = if flags & O_PATH == 0 {
                    (flags | O_LARGEFILE) & !(O_CREAT | 0x80)
                } else {
                    flags
                };
                return Ok(Prepared::Ready(Slot::new(Object::Info(info), flags)));
            }
            Leaf::Node(dir) if flags & open::TMPFILE_BIT != 0 => {
                (self.create_tmpfile(dir, how)?, true)
            }
            Leaf::Node(id) => (id, false),
        };
        self.open_node(id, flags, created)
    }
    pub(super) fn open_node(
        &mut self,
        id: usize,
        flags: u32,
        created: bool,
    ) -> Result<Prepared, u32> {
        // A persistent create reserves an index. Its node is not
        // readable until the pending grant completes.
        let mut device = false;
        let mut random_device = None;
        let mut generated = false;
        let mut maps = None;
        if !created {
            let node = self.root.task_node(id, None);
            device = node.kind() == NULL;
            if flags & O_DIRECTORY != 0 && node.kind() != DIR {
                return Err(20);
            }
            if flags & O_PATH == 0 {
                random_device = random::device(&node);
                if flags & trames_kernel::files::status::O_DIRECT != 0 && random_device.is_some() {
                    return Err(22);
                }
                if node.kind() == SOCK {
                    return Err(6);
                }
                if node.kind() == LINK {
                    return Err(40);
                }
                if node.kind() == NULL
                    && self
                        .root
                        .mounted(id)
                        .is_some_and(|m| m.flags & trames_kernel::files::mount::MS_NODEV != 0)
                {
                    return Err(13);
                }
                if node.name != b"/dev/tty"
                    && self.terminal(id)
                    && crate::schedule::family::ids().1 != 1
                {
                    return Err(6);
                }
                if node.kind() == FIFO {
                    let mode = match flags & 3 {
                        0 => 4,
                        1 => 2,
                        2 => 6,
                        _ => return Err(22),
                    };
                    process::access(node.inode(), mode)?;
                    if flags & O_NOATIME != 0 && !process::permission::owner(node.inode()) {
                        return Err(1);
                    }
                    return self.open_fifo(id, (flags | O_LARGEFILE) & !(O_CREAT | 0x80 | O_TRUNC));
                }
                let setting = self.root.sysctl(id);
                let writing = flags & (3 | O_TRUNC) != 0;
                maps = self.root.open_maps(id, writing)?;
                let event = self.root.uevent_file(id);
                if writing && event == Some(false) {
                    return Err(13);
                }
                generated = self.root.domain(id)
                    || event.is_some()
                    || setting.is_some()
                    || writing && self.root.oom_target(id, 0).is_some();
                if writing {
                    if node.kind() == DIR {
                        return Err(21);
                    }
                    if node.kind() != NULL
                        && ((!self.root.writable(id) && !generated) || self.root.read_only(id))
                    {
                        return Err(30);
                    }
                }
                if writing
                    && self.root.domain(id)
                    && (!process::sys_admin() || node.mode & 0o222 == 0)
                {
                    return Err(13);
                }
                let mut want = if flags & 3 == 1 { 0 } else { 4 };
                if writing {
                    want |= 2
                }
                if let Some(setting) = setting {
                    if writing {
                        setting.check_write(process::ids()[1])?;
                    }
                } else {
                    process::access(node.inode(), want)?;
                }
                if flags & O_NOATIME != 0 && !process::permission::owner(node.inode()) {
                    return Err(1);
                }
                if node.kind() != NULL && !generated && flags & O_TRUNC != 0 {
                    self.resize(id, 0, true)?
                }
            }
        }
        let delayed = created || flags & O_TRUNC != 0 && !device && !generated;
        let flags = if flags & O_PATH == 0 {
            (flags | O_LARGEFILE) & !(O_CREAT | 0x80 | O_TRUNC)
        } else {
            flags
        };
        let (id, end) = if device {
            self.pty_open(id, flags)?
        } else {
            (id, None)
        };
        let mut slot = self.node_slot(id, flags, end);
        if let Some(maps) = maps {
            Rc::get_mut(&mut slot.open)
                .unwrap()
                .control
                .as_mut()
                .unwrap()
                .maps = Some(maps);
        }
        if let Some(random) = random_device {
            Rc::get_mut(&mut slot.open).unwrap().endpoint =
                Some(alloc::boxed::Box::new(Endpoint::Random(random)));
        }
        if delayed && self.root.ram(id).is_none() {
            return Ok(Prepared::Storage(slot));
        }
        self.hub.open(&self.root, &mut slot);
        if delayed && !created {
            slot.open.modified();
        }
        Ok(Prepared::Ready(slot))
    }
}
