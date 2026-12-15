// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-CPU boot file owner. Descriptors may be replaced, but the file
//! description and its offset live until the final reference is dropped.
use super::{
    memory, process,
    root::{Node, Root, DIR, FIFO, FILE, LINK, NULL, SOCK},
    time::file_now,
};
use alloc::rc::Rc;
use core::cell::RefCell;
use trames_kernel::files::{
    open::{self, OpenHow, MAX_PATH, O_CLOEXEC, O_CREAT, O_DIRECTORY, O_LARGEFILE, O_TRUNC},
    status::{Status, O_APPEND, O_NOATIME, O_PATH},
    CloseOnExec, FileSlot, PositionState, Reservation, Seek, SeekError, Table,
};

pub(crate) fn bell(port: u64) {
    // SAFETY: EL1 device stores from W0. No preemption pin, queue
    // guard or user mapping is held across the external request.
    unsafe {
        core::arch::asm!("dsb ish","str w0, [x1]","dmb ish",in("w0")1u32,in("x1")port,options(nostack))
    }
}

pub use trames_kernel::files::DEFAULT_NR_OPEN;

pub(crate) fn select_bytes(count: u32) -> u64 {
    let owner = FILES.0.borrow();
    let cap = owner.as_ref().unwrap().table.select_capacity();
    u64::from(count.min(cap).div_ceil(64)) * 8
}

pub(crate) fn prepare_slot(index: usize) -> Result<(), u32> {
    let mut owner = FILES.0.borrow_mut();
    let f = owner.as_mut().unwrap();
    f.waiting.ensure(index, || None)?;
    f.table.prepare(index)?;
    f.fs.prepare(index)?;
    f.locks.prepare(index)
}

pub fn check_fork() -> Result<(), u32> {
    let mut owner = FILES.0.borrow_mut();
    let files = owner.as_mut().unwrap();
    files.root.reserve_proc()?;
    files.table.check_copy()
}
const CWD: u32 = (-100i32) as u32;
type ResultCode = Result<u64, u32>;

mod control;
mod copy;
mod descriptors;
mod fdinfo;
pub(crate) mod sysctl;
mod xattr;
pub use descriptors::{inherit, leave};
use fdinfo::Leaf;
mod event;
pub(crate) use event::Notify as MountEvents;
mod handle;
pub(crate) use handle::can_import;
mod inotify;
mod locks;
mod memfd;
mod metadata;
mod mount;
mod mount_fd;
mod namespace;
pub mod pidfd;
mod pipe;
pub(crate) use pipe::KeySink;
mod poll;
pub(crate) mod pty;
mod quota;
pub(crate) mod random;
mod stat;
mod statfs;
#[path = "../common/transfer.rs"]
mod transfer;
mod tty;
mod unix;
#[path = "../common/uring/mod.rs"]
mod uring;
pub(crate) use unix::tcp::forward::{enabled as forwarding, receive as network_event};
type FileAbi = trames_execution::Aarch64Abi;
#[path = "../common/vectors.rs"]
mod vectors;
mod wait;
mod watch;
pub use tty::{interactive, listening, receive};

enum Object {
    Info(fdinfo::Info),
    Fs(alloc::boxed::Box<RefCell<mount_fd::Context>>),
    Pid(pidfd::Handle),
    Pipe(pipe::End),
    Socket(Rc<unix::Socket>),
    Event(event::Counter),
    Watch(watch::Watch),
    Epoll(event::Epoll),
    Ring(alloc::boxed::Box<uring::Ring>),
    Stream(u32),
    Node(usize),
}
// Keep ordinary descriptions within the existing allocator size class.
// Only active device and FIFO endpoints own this extension.
enum Endpoint {
    Terminal(pty::End),
    Fifo(pipe::End),
    Random(random::Device),
}
impl Description {
    fn random(&self) -> Option<random::Device> {
        match self.endpoint.as_deref() {
            Some(Endpoint::Random(device)) => Some(*device),
            _ => None,
        }
    }
    fn pty(&self) -> Option<&pty::End> {
        match self.endpoint.as_deref() {
            Some(Endpoint::Terminal(end)) => Some(end),
            _ => None,
        }
    }
    fn fifo(&self) -> Option<&pipe::End> {
        match self.endpoint.as_deref() {
            Some(Endpoint::Fifo(end)) => Some(end),
            _ => None,
        }
    }
}
pub(crate) struct Description {
    locks: locks::Lease,
    _charge: sysctl::Charge,
    object: Object,
    flags: Status,
    pos: RefCell<PositionState>,
    lease: Option<inotify::Lease>,
    _pin: Option<Rc<()>>,
    retired: Option<Rc<crate::root::Retired>>,
    _writer: Option<Rc<()>>,
    _mount: Option<Rc<()>>,
    control: Option<alloc::boxed::Box<transfer::Control>>,
    endpoint: Option<alloc::boxed::Box<Endpoint>>,
}
impl Description {
    pub(crate) fn image_path(&self, root: &Root) -> usize {
        let Object::Node(id) = self.object else {
            unreachable!()
        };
        root.pinned_path(id, self._mount.as_ref())
    }
}
impl Drop for Description {
    fn drop(&mut self) {
        self.release_locks();
        if let (Some(retired), Object::Node(id)) = (&self.retired, &self.object) {
            retired.mark(*id);
        }
    }
}
struct Slot {
    open: Rc<Description>,
    flag: CloseOnExec,
}
impl Slot {
    fn new(object: Object, flags: u32) -> Self {
        Self {
            open: Rc::new(Description {
                locks: Default::default(),
                _charge: sysctl::Charge::new(),
                object,
                flags: Status::new(flags & !O_CLOEXEC),
                pos: RefCell::default(),
                lease: None,
                _pin: None,
                retired: None,
                _writer: None,
                _mount: None,
                control: None,
                endpoint: None,
            }),
            flag: (flags & O_CLOEXEC != 0).into(),
        }
    }
}
impl FileSlot for Slot {
    fn flag(&self) -> &CloseOnExec {
        &self.flag
    }
    fn copy_with(&self, flag: CloseOnExec) -> Self {
        Self {
            open: self.open.clone(),
            flag,
        }
    }
}

// Owned continuation. The descriptor may be closed or replaced while
// a write is outstanding. Hold the description itself, never a borrow.
enum Resume {
    Bind(unix::Binding),
    Open(usize, Reservation<1>, Slot),
    Transfer(usize),
    Buffer(usize, memory::FileFrame),
    Return(u64),
    Mount,
    Sync,
}

mod context;
pub use context::{activate, prepare_context, unshare};

struct Files {
    locks: locks::Registry,
    keys: process::keys::Registry,
    handle_generation: u32,
    hub: inotify::Hub,
    name_events: [Rc<event::Notify>; 2],
    streams: [metadata::Local; 3],
    tty: Option<tty::Device>,
    controllers: alloc::collections::BTreeMap<u32, alloc::rc::Weak<pty::Pair>>,
    // Allocate the operation slots once, off the per-vCPU kernel stack.
    waiting: crate::schedule::Slots<Option<wait::Call>, 0>,
    next_pipe: u64,
    fifos: pipe::Fifos,
    pipe_users: trames_kernel::files::pipe::quota::Users,
    ring_tasks: uring::Tasks,
    ring_work: uring::Work,
    ring_users: trames_kernel::files::uring::resources::Users,
    unix: unix::Namespace,
    fs: context::Contexts,
    resume: Option<Resume>,
    root: Root,
    cwd: usize,
    cwd_pin: Option<Rc<Description>>,
    mask: u32,
    table: descriptors::Tables,
}
struct Single(RefCell<Option<Files>>);
// SAFETY: only the single-vCPU, fixed-memory launch profile enters
// here. IRQs stay masked and no borrow crosses a scheduling point.
unsafe impl Sync for Single {}
static FILES: Single = Single(RefCell::new(None));

pub(crate) type ExecFiles = (Rc<Description>, Option<Rc<Description>>);
pub fn mount(root: Root, terminal: Option<usize>, inputs: (usize, Option<usize>)) {
    let mut table = Table::default();
    if let Some(id) = terminal {
        let slot = Slot::new(Object::Node(id), 2 | O_LARGEFILE);
        for fd in 0..3 {
            table.insert(fd, slot.copy_with(false.into()));
        }
    } else {
        for fd in 0..3 {
            table.insert(fd, Slot::new(Object::Stream(fd), u32::from(fd != 0)));
        }
    }
    let mut files = Files {
        locks: Default::default(),
        keys: Default::default(),
        handle_generation: u32::from_le_bytes(memory::entropy::sample()[..4].try_into().unwrap()),
        hub: Default::default(),
        name_events: Default::default(),
        streams: Default::default(),
        tty: terminal.map(tty::Device::new),
        controllers: Default::default(),
        waiting: {
            let mut slots = crate::schedule::Slots::new([]);
            slots.ensure(0, || None).unwrap();
            slots
        },
        next_pipe: 1,
        fifos: Default::default(),
        pipe_users: Default::default(),
        ring_tasks: Default::default(),
        ring_work: Default::default(),
        ring_users: Default::default(),
        unix: Default::default(),
        fs: context::Contexts::new(),
        resume: None,
        root,
        cwd: 0,
        cwd_pin: None,
        mask: 0o022,
        table: descriptors::Tables::new(table),
    };
    files.root.proc_birth(1, None);
    files.install_image(1, inputs);

    *FILES.0.borrow_mut() = Some(files);
}
#[cfg(ring_probe)]
pub(crate) fn ring_fixtures() {
    FILES.0.borrow_mut().as_mut().unwrap().ring_fixtures();
}
pub fn release_image(pid: u32) {
    FILES
        .0
        .borrow_mut()
        .as_mut()
        .unwrap()
        .root
        .set_image(pid, None);
}
pub fn proc_reap(pid: u32) {
    FILES.0.borrow_mut().as_mut().unwrap().root.proc_reap(pid);
}
pub fn release() {
    FILES.0.borrow_mut().take();
}

pub fn group_admit(fd: Option<u32>) -> Result<usize, u32> {
    let mut owner = FILES.0.borrow_mut();
    let files = owner.as_mut().unwrap();
    let target = if let Some(fd) = fd {
        let Object::Node(id) = files.slot(fd)?.open.object else {
            return Err(9);
        };
        if !files.root.domain(id) || files.root.node(id).kind() != DIR {
            return Err(9);
        }
        if files.root.read_only(id) {
            return Err(30);
        }
        if !process::sys_admin() {
            return Err(13);
        }
        Some(id)
    } else {
        None
    };
    files.root.group_admit(crate::schedule::slot(), target)
}
pub fn fork(task: usize, tid: u32, group: usize) {
    let mut owner = FILES.0.borrow_mut();
    let files = owner.as_mut().unwrap();
    files
        .root
        .proc_birth(tid, Some(crate::schedule::current().tgid));
    files.root.group_birth(group, task, tid, tid);
    files.table.inherit(task, false);
}

fn empty_path(at: u64, flags: u32) -> Result<bool, u32> {
    if flags & 0x1000 == 0 {
        return Ok(false);
    }
    let mut first = [0];
    if at != 0 {
        memory::read(at, &mut first)?;
    }
    Ok(first[0] == 0)
}

fn path(at: u64, out: &mut [u8]) -> Result<&[u8], u32> {
    let len = memory::read_string(at, out)?;
    if len == out.len() {
        return Err(36);
    }
    Ok(&out[..len])
}

mod launch;
pub use launch::execve;

impl Files {
    fn slot(&self, fd: u32) -> Result<&Slot, u32> {
        self.table.get(&fd).ok_or(9)
    }
    fn base(&self, fd: u32) -> Result<usize, u32> {
        if fd == CWD {
            return Ok(self.cwd);
        }
        match self.slot(fd)?.open.object {
            Object::Node(id) => Ok(self
                .root
                .pinned_path(id, self.slot(fd)?.open._mount.as_ref())),
            _ => Err(20),
        }
    }
    fn lookup(&self, fd: u32, at: u64, follow: bool, empty: bool) -> Result<usize, u32> {
        let mut bytes = [0u8; MAX_PATH];
        let name = path(at, &mut bytes)?;
        if name.is_empty() {
            return if empty { self.base(fd) } else { Err(2) };
        }
        let start = if name[0] == b'/' { 0 } else { self.base(fd)? };
        self.resolve(start, name, follow)
    }
    fn resolve(&self, start: usize, name: &[u8], follow: bool) -> Result<usize, u32> {
        self.root
            .walk(start, name, follow, process::check_execute, None, |name| {
                self.descriptor_node(name)
            })
    }
    fn access(&self, fd: u32, at: u64, mode: u32, flags: u32) -> ResultCode {
        if mode & !7 != 0 || flags & !0x1300 != 0 {
            return Err(22);
        }
        let mut bytes = [0u8; MAX_PATH];
        let name = path(at, &mut bytes)?;
        let check = |inode, want| process::access_as(inode, want, flags & 0x200 == 0);
        let id = if name.is_empty() {
            if flags & 0x1000 == 0 {
                return Err(2);
            }
            if fd != CWD {
                let local = match &self.slot(fd)?.open.object {
                    Object::Stream(c) => Some(self.streams[*c as usize].inode()),
                    Object::Pipe(end) => Some(end.pipe.borrow().attributes.inode()),
                    Object::Socket(s) => Some(s.attributes.inode()),
                    Object::Info(_) => return fdinfo::Info::access(mode),
                    Object::Pid(_) => return Ok(0),
                    Object::Fs(_)
                    | Object::Watch(_)
                    | Object::Event(_)
                    | Object::Epoll(_)
                    | Object::Ring(_) => return if mode & 1 != 0 { Err(13) } else { Ok(0) },
                    Object::Node(_) => None,
                };
                if let Some(i) = local {
                    if mode != 0 {
                        check(i, mode)?;
                    }
                    return Ok(0);
                }
            }
            self.base(fd)?
        } else {
            let start = if name[0] == b'/' { 0 } else { self.base(fd)? };
            match self.leaf(start, name, flags & 0x100 == 0, |i| check(i, 1))? {
                Leaf::Node(id) => id,
                Leaf::Info(_) => return fdinfo::Info::access(mode),
                Leaf::Missing(..) => return Err(2),
            }
        };
        let node = self.root.task_node(id, None);
        if mode & 1 != 0 && node.kind() == FILE && self.root.noexec(id) {
            return Err(13);
        }
        if mode & 2 != 0 && !matches!(node.kind(), NULL | FIFO) && self.root.read_only(id) {
            return Err(30);
        }
        if mode & 2 != 0 {
            if let Some(setting) = self.root.sysctl(id) {
                let ids = process::ids();
                setting.check_write(ids[usize::from(flags & 0x200 != 0)])?;
                return if mode & 1 != 0 { Err(13) } else { Ok(0) };
            }
        }
        if mode != 0 {
            check(node.inode(), mode)?;
        }
        if mode & 2 != 0
            && !matches!(node.kind(), NULL | LINK | FIFO)
            && !self.root.writable(id)
            && !self.root.domain(id)
            && self.root.uevent_file(id) != Some(true)
            && self.root.oom_target(id, 0).is_none()
            && !self.root.writable_dir(id)
        {
            return Err(30);
        }
        Ok(0)
    }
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
    fn open(&mut self, fd: u32, args: [u64; 6]) -> Result<pipe::Opened, u32> {
        let how = OpenHow::legacy(args[2] as u32, args[3] as u32).map_err(|_| 22u32)?;
        let flags = how.flags();
        sysctl::admit(1)?;
        let n = self.table.available(0, process::nofile()).ok_or(24u32)?;
        let mut bytes = [0; MAX_PATH];
        let name = path(args[1], &mut bytes)?;
        if name.is_empty() {
            return Err(2);
        }
        let base = if name[0] == b'/' { 0 } else { self.base(fd)? };
        let (id, created) =
            match self.leaf(base, name, how.follow_final(), process::check_execute)? {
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
                    self.table.insert(n, Slot::new(Object::Info(info), flags));
                    return Ok(pipe::Opened::Fd(n));
                }
                Leaf::Node(dir) if flags & open::TMPFILE_BIT != 0 => {
                    (self.create_tmpfile(dir, how)?, true)
                }
                Leaf::Node(id) => (id, false),
            };
        self.open_node(n, id, flags, created)
    }
    fn open_node(
        &mut self,
        n: u32,
        id: usize,
        flags: u32,
        created: bool,
    ) -> Result<pipe::Opened, u32> {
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
            // No scheduling point since available(). Reserve before
            // notifying so dup3 sees EBUSY until publication or rollback.
            let ticket = self.table.reserve::<1>(process::nofile()).unwrap();
            assert_eq!(ticket.numbers(), [n]);
            self.resume = Some(Resume::Open(crate::schedule::slot(), ticket, slot));
        } else {
            self.hub.open(&self.root, &mut slot);
            if delayed && !created {
                slot.open.modified();
            }
            self.table.insert(n, slot);
        }
        Ok(pipe::Opened::Fd(n))
    }
    // Program and interpreter have independent opens. Keep each alive
    // through fork until the last process replaces or exits the image.
    fn install_image(&mut self, pid: u32, (program, loader): (usize, Option<usize>)) {
        let open = |id| {
            let mut file = self.node_slot(id, O_LARGEFILE, None);
            self.hub.open(&self.root, &mut file);
            file.open.accessed();
            file.open
        };
        let image = (open(program), loader.map(open));
        memory::bind_image(image.clone());
        self.root.set_image(pid, Some(image));
    }
    fn change(&mut self, id: usize) -> ResultCode {
        let node = self.root.node(id);
        if node.kind() != DIR {
            return Err(20);
        }
        process::access(node.inode(), 1)?;
        self.cwd = id;
        // An unlinked cwd retains the directory without emitting an
        // OPEN or CLOSE. Fork shares this reference until a chdir or exit.
        self.cwd_pin = self.pin_cwd(id);
        Ok(0)
    }
    fn pin_cwd(&mut self, id: usize) -> Option<Rc<Description>> {
        self.root
            .pin(id)
            .or_else(|| self.root.launch_pin(id))
            .map(|_| {
                let mut path = self.node_slot(id, O_PATH, None);
                self.hub.open(&self.root, &mut path);
                path.open
            })
    }
    fn fcntl(&mut self, fd: u32, cmd: u32, arg: u32) -> ResultCode {
        let slot = self.slot(fd)?;
        match cmd {
            // F_DUPFD_QUERY compares the live open descriptions, including
            // received rights. Two opens of the same inode are distinct.
            1027 => Ok(Rc::ptr_eq(&slot.open, &self.slot(arg)?.open).into()),
            0 | 1030 if arg >= process::nofile() => Err(22),
            0 | 1030 => self
                .table
                .duplicate(fd, arg, process::nofile(), cmd == 1030)
                .map(u64::from),
            1 => Ok(slot.flag.get().into()),
            2 => {
                slot.flag.set(arg & 1 != 0);
                Ok(0)
            }
            3 => Ok(slot.open.flags.get().into()),
            4 => {
                if slot.open.flags.path_only() {
                    return Err(9);
                }
                if let Object::Node(id) = slot.open.object {
                    if arg & !slot.open.flags.get() & O_NOATIME != 0
                        && !process::permission::owner(self.root.node(id).inode())
                    {
                        return Err(1);
                    }
                }
                pipe::control(&slot.open, cmd, arg)
            }
            1031 | 1032 if slot.open.pipe_end().is_some() => pipe::control(&slot.open, cmd, arg),
            1031 | 1032 => Err(9),
            1033 | 1034 => self.seals(fd, (cmd == 1033).then_some(arg)),
            _ => Err(38),
        }
    }
    fn directory(&self, fd: u32, address: u64, count: u32) -> ResultCode {
        let ofd = &self.slot(fd)?.open;
        if ofd.flags.get() & O_PATH != 0 {
            return Err(9);
        }
        let Object::Node(dir) = ofd.object else {
            return Err(20);
        };
        if self.root.node(dir).kind() != DIR {
            return Err(20);
        }
        let mut done = 0usize;
        let mut pos = ofd.pos.borrow().value;
        self.root.directory_page(dir, pos)?;
        while let Some((ino, kind, name, next)) = self.dirent(dir, pos) {
            let len = (20 + name.len()).next_multiple_of(8);
            if len > count as usize - done {
                if done == 0 {
                    return Err(22);
                }
                break;
            }
            let mut record = [0u8; 280];
            record[..8].copy_from_slice(&ino.to_le_bytes());
            record[8..16].copy_from_slice(&next.to_le_bytes());
            record[16..18].copy_from_slice(&(len as u16).to_le_bytes());
            record[18] = kind;
            record[19..19 + name.len()].copy_from_slice(&name);
            if let Err(e) = memory::store(address.wrapping_add(done as u64), &record[..len]) {
                if done == 0 {
                    return Err(e);
                }
                break;
            }
            pos = next;
            done += len;
        }
        ofd.pos.borrow_mut().value = pos;
        ofd.accessed();
        Ok(done as u64)
    }

    fn call(&mut self, n: u32, a: [u64; 6]) -> ResultCode {
        let fd = a[0] as u32;
        match n {
            52..=55 | 452 => self.metadata(n, a),
            279 => self.memfd_create(a[0], a[1] as u32),
            179 => crate::system_info::sysinfo(&mut self.root, a[0]),
            48 | 439 => self.access(
                fd,
                a[1],
                a[2] as u32,
                if n == 439 { a[3] as u32 } else { 0 },
            ),
            17 => {
                let name = self.root.task_path(self.cwd, true)?;
                if a[1] <= name.len() as u64 {
                    return Err(34);
                }
                memory::store(a[0], &name)?;
                memory::store(a[0] + name.len() as u64, &[0])?;
                Ok(name.len() as u64 + 1)
            }
            19..=21 => self.event(n, a),
            26 | 28 | 74 | 85..=87 => self.watch(n, a),
            198 | 199 => self.socket_create(n, a),
            33..=38 | 276 => self.namespace(n, a),
            39..=41 => self.mount_call(n, a),
            428..=433 | 442 => self.mount_fd(n, a),
            23 => self
                .table
                .duplicate(fd, 0, process::nofile(), false)
                .map(u64::from),
            24 => {
                if fd == a[1] as u32 || a[2] as u32 & !O_CLOEXEC != 0 {
                    return Err(22);
                }
                if a[1] as u32 >= process::nofile() {
                    return Err(9);
                }
                if let Some(old) = self.table.duplicate_to(fd, a[1] as u32, a[2] != 0)? {
                    self.closed(old);
                }
                Ok(a[1] as u32 as u64)
            }
            25 => self.fcntl(fd, a[1] as u32, a[2] as u32),
            29 if matches!(a[1] as u32, 0x5421 | 0x5450 | 0x5451) => {
                self.slot(fd)?.status_ioctl(a[1] as u32, a[2])
            }
            29 if self.is_tty(&self.slot(fd)?.open) => {
                if self.slot(fd)?.open.flags.path_only() {
                    return Err(9);
                }
                let open = self.slot(fd)?.open.clone();
                if let Some(end) = open.pty() {
                    return end.ioctl(self, a[1] as u32, a[2]);
                }
                self.tty.as_mut().unwrap().ioctl(a[1] as u32, a[2])
            }
            29 => {
                let open = &self.slot(fd)?.open;
                let cmd = a[1] as u32;
                if open.flags.path_only() {
                    return Err(9);
                }
                if open.random().is_some() {
                    return random::ioctl(cmd, a[2]);
                }
                match &open.object {
                    Object::Watch(w) => w.ioctl(cmd, a[2]),
                    Object::Socket(s) => s.ioctl(cmd, a[2]),
                    _ => open.pipe_end().ok_or(25u32)?.ioctl(cmd, a[2]),
                }
            }
            47 => self.allocate(a),
            45 | 46 => {
                let id = if n == 45 {
                    let id = self.lookup(CWD, a[0], true, false)?;
                    if self.root.node(id).kind() == DIR {
                        return Err(21);
                    }
                    process::access(self.root.node(id).inode(), 2)?;
                    id
                } else {
                    let slot = self.slot(fd)?;
                    if slot.open.flags.get() & O_PATH != 0 {
                        return Err(9);
                    }
                    if !matches!(slot.open.flags.get() & 3, 1 | 2) {
                        return Err(22);
                    }
                    self.base(fd).map_err(|_| 22u32)?
                };
                if a[1] > i64::MAX as u64 {
                    return Err(22);
                }
                if matches!(self.root.node(id).kind(), NULL | FIFO | SOCK) {
                    return Err(22);
                }
                self.resize(id, a[1], false)?;
                Ok(0)
            }
            166 => Ok(core::mem::replace(&mut self.mask, fd & 0o777) as u64),
            81 => {
                // Linux sync(2) does not report writeback errors.
                let _ = self.root.sync_volume();
                Ok(0)
            }
            267 => {
                let slot = self.slot(fd)?;
                if slot.open.flags.get() & O_PATH != 0 {
                    return Err(9);
                }
                match slot.open.object {
                    Object::Node(id) if self.root.control(id) => Err(22),
                    Object::Node(id) if self.root.ram(id).is_some() => Ok(0),
                    Object::Node(_) => self.root.sync_volume().map(|_| 0),
                    _ => Err(22),
                }
            }
            82 | 83 => {
                if self.slot(fd)?.open.flags.get() & O_PATH != 0 {
                    return Err(9);
                }
                let id = self.base(fd).map_err(|_| 22u32)?;
                if matches!(self.root.node(id).kind(), NULL | FIFO) {
                    return Err(22);
                }
                self.root.flush(id, n == 83)?;
                Ok(0)
            }
            49 => self.change(self.lookup(CWD, a[0], true, false)?),
            50 if fd == CWD => Err(9),
            50 => self.change(self.base(fd)?),
            51 => self.chroot(a[0]),
            59 => self.pipe(a[0], a[1] as u32),
            57 => self.close(fd),
            436 => self.close_range(fd, a[1] as u32, a[2] as u32),
            61 => self.directory(fd, a[1], a[2] as u32),
            78 => self.readlink(fd, a),
            79 | 80 | 291 => self.stat_at(n, a),
            213 | 223 => {
                use trames_kernel::files::advice;
                let desc = &self.slot(fd)?.open;
                advice::access(desc.flags.get(), n == 213).map_err(|e| e.0)?;
                let kind = match &desc.object {
                    Object::Stream(_) | Object::Pipe(_) => FIFO,
                    Object::Info(info) if !info.link => FILE,
                    Object::Node(id) => self.root.node(*id).kind(),
                    _ => 0,
                };
                advice::call(n, a, kind).map_err(|e| e.0)
            }
            65 => self.readv(a),
            62..=64 | 66..=68 => {
                let ofd = &self.table.get(&fd).ok_or(9u32)?.open;
                if ofd.flags.get() & O_PATH != 0 {
                    return Err(9);
                }
                match ofd.object {
                    Object::Pipe(_) | Object::Socket(_) => Err(29),
                    // timerfd and signalfd use noop_llseek but do not
                    // advertise positional I/O.
                    Object::Info(ref info) => info.seek(ofd, a),
                    Object::Fs(_) if n == 63 => Err(61),
                    Object::Fs(_) if matches!(n, 62 | 67 | 68) => Err(29),
                    Object::Fs(_) => Err(9),
                    Object::Pid(_) if n == 62 => Err(29),
                    Object::Pid(_) => Err(22),
                    Object::Watch(_) if n == 62 => Ok(0),
                    Object::Watch(_) if matches!(n, 67 | 68) => Err(29),
                    Object::Ring(_) if matches!(n, 62 | 67 | 68) => Err(29),
                    Object::Ring(_) | Object::Epoll(_) | Object::Event(_) | Object::Watch(_) => {
                        Err(22)
                    }
                    // Stream read/write and vectors use the I/O continuation.
                    Object::Stream(_) => Err(29),
                    Object::Node(id) => {
                        let node = self.root.node(id);
                        if ofd.fifo().is_some() || self.is_tty(ofd) || self.console(ofd) {
                            return Err(29);
                        }
                        if node.kind() == NULL {
                            if n == 62 && ofd.random().is_some() && a[2] as u32 > 4 {
                                return Err(22);
                            }
                            return null_io(ofd.flags.get(), n, a);
                        }
                        if n == 62 {
                            return ofd
                                .pos
                                .borrow_mut()
                                .seek(
                                    Seek::File,
                                    self.root.length(id) as u64,
                                    a[1] as i64,
                                    a[2] as u32,
                                )
                                .map_err(|e| if e == SeekError::NoExtent { 6 } else { 22 });
                        }
                        // Mutable ordinary files use the transfer continuation.
                        if matches!(n, 64 | 66 | 68) {
                            return Err(9);
                        }
                        if ofd.flags.get() & 1 != 0 {
                            return Err(9);
                        }
                        if node.kind() != FILE {
                            return Err(21);
                        }
                        let start = if n == 67 {
                            a[3]
                        } else {
                            ofd.pos.borrow().value
                        };
                        if start > i64::MAX as u64 {
                            return Err(22);
                        }
                        let data = node.data.get(start as usize..).unwrap_or_default();
                        let len = data.len().min(a[2] as usize);
                        let mut done = 0;
                        while done < len {
                            let at = a[1].wrapping_add(done as u64);
                            let end = len.min(done + 4096 - (at as usize & 4095));
                            if let Err(e) = memory::store(at, &data[done..end]) {
                                if done == 0 {
                                    return Err(e);
                                }
                                break;
                            }
                            done = end;
                        }
                        if n == 63 {
                            ofd.pos.borrow_mut().value = start + done as u64
                        }
                        if done != 0 {
                            ofd.accessed()
                        }
                        Ok(done as u64)
                    }
                }
            }
            _ => Err(38),
        }
    }
}

// The null sink consumes lengths only, never dereferencing payload
// pointers. Vector headers still belong to the caller.
fn null_io(flags: u32, n: u32, a: [u64; 6]) -> ResultCode {
    if n == 62 {
        return Ok(0);
    }
    let read = matches!(n, 63 | 67);
    if (read && flags & 3 == 1) || (!read && flags & 3 == 0) {
        return Err(9);
    }
    if matches!(n, 67 | 68) && a[3] > i64::MAX as u64 {
        return Err(22);
    }
    if read {
        return Ok(0);
    }
    const MAX_RW: u64 = 0x7ffff000;
    if n != 66 {
        return Ok(a[2].min(MAX_RW));
    }
    if a[2] > 1024 {
        return Err(22);
    }
    let mut total = 0u64;
    for i in 0..a[2] {
        let mut bytes = [0; 16];
        memory::read(a[1].wrapping_add(16 * i), &mut bytes)?;
        let len = u64::from_le_bytes(bytes[8..].try_into().unwrap());
        if len > i64::MAX as u64 {
            return Err(22);
        }
        total = (total + len).min(MAX_RW);
    }
    Ok(total)
}

pub enum Outcome {
    Blocked,
    Restart,
    Ready(ResultCode),
    Submit,
    Wait,
    Stale,
}

impl Files {
    fn conflicts(&self, n: u32, a: [u64; 6]) -> bool {
        let fd = a[0] as u32;
        match n {
            33..=41 | 428..=433 | 442 | 45 | 46 | 51..=55 | 452 | 81..=83 | 267 | 276 => true,
            56 => a[2] as u32 & (O_CREAT | O_TRUNC) != 0,
            47 => self.table.get(&fd).is_some_and(|s|
                matches!(s.open.object,Object::Node(id) if self.root.writable(id) && self.root.ram(id).is_none())),
            64 | 66 | 68 => self
                .table
                .get(&fd)
                .is_some_and(|s| s.open.fifo().is_none() && matches!(s.open.object, Object::Node(_))),
            285 | 71 if n == 285 || self.regular_target(fd) => {
                // A tmpfs-to-tmpfs copy has no interaction with the store.
                let args = trames_kernel::files::io::CopyArgs::decode(n, a);
                [args.input, args.output].iter().any(|fd| self.table.get(fd).is_some_and(|s|
                    matches!(s.open.object, Object::Node(id) if self.root.writable(id) && self.root.ram(id).is_none())
                ))
            }
            62 | 63 | 65 | 71 => {
                let Some(Resume::Transfer(slot) | Resume::Buffer(slot, _)) = &self.resume else {
                    return false;
                };
                let input = if n == 71 { a[1] as u32 } else { fd };
                (n != 71 || a[2] == 0)
                    && self
                        .table
                        .get(&input)
                        .is_some_and(|s| match &self.waiting[*slot] {
                            Some(wait::Call::Regular(io)) => {
                                io.shared() && Rc::ptr_eq(&s.open, &io.open)
                            }
                            Some(wait::Call::RingEnter(enter))=>enter.shares(&s.open),
                            Some(wait::Call::Copy(copy)) => copy.shares(&s.open),
                            _ => false,
                        })
            }
            _ => false,
        }
    }

    fn complete(&mut self) -> Outcome {
        let mut truncated = false;
        let direction = self.root.pending_write();
        let Some(result) = self.root.complete(
            memory::changed,
            |data| {
                let Some(Resume::Transfer(task)) = &self.resume else {
                    unreachable!()
                };
                let Some(wait::Call::Filesystem(query)) = &mut self.waiting[*task] else {
                    unreachable!()
                };
                query.receive(data);
            },
            |edit| {
                if matches!(edit, crate::root::Edit::Resize(_))
                    && matches!(self.resume, Some(Resume::Open(..)))
                {
                    truncated = true;
                } else {
                    self.hub.edit(edit)
                }
            },
        ) else {
            return Outcome::Stale;
        };
        let resume = self.resume.take().unwrap();
        if let (Some(write), Ok(n), Resume::Transfer(slot) | Resume::Buffer(slot, _)) =
            (direction, result, &resume)
        {
            crate::schedule::block_io(*slot, write, n);
        }
        Outcome::Ready(match resume {
            Resume::Bind(binding) => binding.complete(self, result),
            Resume::Open(task, ticket, mut slot) => {
                let table = self.table.issuing(task);
                match result {
                    Ok(_) => {
                        self.hub.open(&self.root, &mut slot);
                        if truncated {
                            slot.open.modified()
                        }
                        Ok(table.publish(ticket, [slot])[0] as u64)
                    }
                    Err(e) => {
                        table.cancel(ticket);
                        Err(e)
                    }
                }
            }
            Resume::Transfer(slot) => return self.complete_transfer(slot, result),
            Resume::Buffer(slot, page) => {
                if result.is_ok() && page.supply(&self.root) {
                    // This is neither a completed write nor an endpoint
                    // read. The original transfer resumes at its cursor.
                    Ok(0)
                } else {
                    return self.complete_transfer(slot, Err(14));
                }
            }
            Resume::Mount => result.map(|_| {
                self.root.mount_events().wake();
                0
            }),
            Resume::Sync => Ok(0),
            Resume::Return(value) => result.map(|_| value),
        })
    }
}

pub(crate) fn name_changed(index: usize) {
    FILES.0.borrow().as_ref().unwrap().name_events[index].wake();
}

pub fn call(n: u32, args: [u64; 6]) -> Outcome {
    let mut owner = FILES.0.borrow_mut();
    let files = owner.as_mut().unwrap();
    files.dispatch(n, args)
}

impl Files {
    fn dispatch(&mut self, n: u32, args: [u64; 6]) -> Outcome {
        let busy = self.root.pending();
        let outcome = self.admit(n, args, busy);
        // Count synchronous work while another task owns storage, including
        // operations that completed on their first continuation attempt.
        if busy && matches!(outcome, Outcome::Ready(Ok(_))) {
            super::schedule::io_record(3)
        }
        outcome
    }
    fn admit(&mut self, n: u32, args: [u64; 6], busy: bool) -> Outcome {
        // Leave room for cleanup and pending completions even when many
        // tasks keep private tables. Close and shrink must stay available.
        if (matches!(
            n,
            19 | 20 | 23 | 24 | 26 | 40 | 41 | 428
                ..=433 | 442 | 56 | 59 | 74 | 85 | 198 | 199 | 202 | 242 | 265 | 279 | 437
        ) || n == 25 && matches!(args[1] as u32, 0 | 1030))
            && crate::arena::metadata_room() < 8192
        {
            return Outcome::Ready(Err(12));
        }
        if busy && self.conflicts(n, args) {
            return Outcome::Wait;
        }
        if matches!(n,5..=16|463..=466) {
            return self
                .xattr(n, args)
                .unwrap_or_else(|e| Outcome::Ready(Err(e)));
        }
        if n == 264 {
            let result = self.name_handle(args);
            if self.root.query_needed() {
                return self.query(wait::Call::Path(n, args));
            }
            return match result {
                Ok(export) => self.drive(wait::Call::Handle(export)),
                Err(e) => Outcome::Ready(Err(e)),
            };
        }
        if matches!(n, 60 | 443) {
            let result = self.quotactl(n, args);
            if self.root.query_needed() {
                return self.query(wait::Call::Path(n, args));
            }
            return Outcome::Ready(result);
        }
        if matches!(n, 43 | 44) {
            self.root.reap_ram();
            let result = statfs::Query::new(self, n, args);
            if self.root.query_needed() {
                return self.query(wait::Call::Path(n, args));
            }
            return match result {
                Ok(query) => self.drive(wait::Call::Filesystem(query)),
                Err(e) => Outcome::Ready(Err(e)),
            };
        }
        #[cfg(ring_probe)]
        if matches!(n, 425..=427) {
            return self.probe_ring(n, args);
        }
        if let Some(call) = self.begin(n, args) {
            return match call {
                Ok(call) => self.drive(call),
                Err(e) => Outcome::Ready(Err(e)),
            };
        }
        let result = if matches!(n, 56 | 265) {
            let opened = if n == 56 {
                self.open(args[0] as u32, args)
            } else {
                self.open_handle(args)
            };
            match opened {
                Ok(pipe::Opened::Fd(n)) => Ok(n.into()),
                Ok(pipe::Opened::Wait(pending)) => return self.drive(wait::Call::Fifo(pending)),
                Err(e) => Err(e),
            }
        } else if n == 88 {
            let Some(result) = self.utimens(args).transpose() else {
                return Outcome::Wait;
            };
            result
        } else if n == 200 {
            let Some(result) = self.bind(args).transpose() else {
                return Outcome::Wait;
            };
            result
        } else {
            self.call(n, args)
        };
        if self.root.query_needed() {
            return self.query(wait::Call::Path(n, args));
        }
        if !busy && self.root.pending() {
            let value = result.unwrap();
            self.resume.get_or_insert(if n == 81 {
                Resume::Sync
            } else {
                Resume::Return(value)
            });
            Outcome::Submit
        } else {
            Outcome::Ready(result)
        }
    }
}

impl Files {
    fn mapping(&self, a: [u64; 6]) -> Result<memory::Mapping, u32> {
        memory::Mapping::new(a, |shared| {
            let desc = &self.slot(a[4] as u32)?.open;
            if desc.flags.path_only() {
                return Err(9);
            }
            let access = desc.flags.get() & 3;
            if access == 1 || shared && a[2] & 2 != 0 && access != 2 {
                return Err(13);
            }
            if let Object::Ring(ring) = &desc.object {
                if a[0] != 0 {
                    return Err(22);
                }
                if a[2] & 4 != 0 {
                    return Err(1);
                }
                return ring.mapping(desc.clone(), a[5], a[1], shared);
            }
            let Object::Node(id) = desc.object else {
                return Err(19);
            };
            let node = self.root.node(id);
            if a[2] & 4 != 0 && self.root.noexec(id) {
                return Err(1);
            }
            if node.kind() != FILE
                || self.root.mounted(id).is_some_and(|m| !m.tree.launch())
                    && self.root.ram(id).is_none()
            {
                return Err(19);
            }
            if self.root.writable(id) {
                let read_only = self.root.read_only(id);
                if shared && read_only && a[2] & 2 != 0 {
                    return Err(30);
                }
                // A read-only view of a provider file can observe write
                // completions even if the descriptor also allows writes.
                // Only tmpfs can retain EL0 writes without provider flush.
                let ram = self.root.ram(id);
                let sealed = shared
                    && ram.is_some_and(|r| trames_kernel::files::memfd::denies_write(r.seals(id)));
                if sealed && a[2] & 2 != 0 {
                    return Err(1);
                }
                let shared_write = shared && access == 2 && !read_only && !sealed && ram.is_some();
                if shared && a[2] & 2 != 0 && !shared_write {
                    return Err(19);
                }
                Ok(memory::Source::Volume(
                    id,
                    desc.clone(),
                    shared_write,
                    self.root.noexec(id),
                ))
            } else {
                Ok(memory::Source::Archive(
                    node.data,
                    desc.clone(),
                    self.root.noexec(id),
                ))
            }
        })
    }
}

pub fn complete() -> Outcome {
    FILES.0.borrow_mut().as_mut().unwrap().complete()
}

pub(crate) use wait::demand;

// The ioctl third argument may be a scalar. Only prepare the bytes the
// selected endpoint actually imports or exports.
pub(crate) fn ioctl_buffer(fd: u32, cmd: u32) -> Option<(usize, bool)> {
    let owner = FILES.0.borrow();
    let files = owner.as_ref().unwrap();
    let open = &files.slot(fd).ok()?.open;
    if open.flags.path_only() {
        return None;
    }
    match cmd {
        0x5421 => return Some((4, false)),
        0x5450 | 0x5451 => return None,
        _ => {}
    }
    match &open.object {
        _ if open.random().is_some() => random::buffer(cmd),
        Object::Watch(w) => w.ioctl_buffer(cmd),
        Object::Socket(_) if matches!(cmd, 0x5411 | 0x541b) => Some((4, true)),
        _ if cmd == 0x541b && open.pipe_end().is_some() => Some((4, true)),
        _ if cmd == 0x5761 && open.pipe_end()?.notification() => Some((8, false)),
        _ if open.pty().is_some() => open.pty()?.ioctl_buffer(cmd),
        _ if files.is_tty(open) => files.tty.as_ref()?.ioctl_buffer(cmd),
        _ => None,
    }
}

pub(crate) fn regular_target(fd: u32) -> bool {
    FILES.0.borrow().as_ref().unwrap().regular_target(fd)
}

// Ordinary files still import iovecs on entry. Device continuations
// keep the open description across vector, payload and readiness waits.
pub(crate) fn prepare_vectors(fd: u32) -> bool {
    let owner = FILES.0.borrow();
    let files = owner.as_ref().unwrap();
    files.slot(fd).is_ok_and(|slot| {
        matches!(slot.open.object, Object::Node(_) | Object::Info(_))
            && slot.open.fifo().is_none()
            && !files.is_tty(&slot.open)
    })
}
pub use wait::{resume, Resumed};

// Boot streams have a stable identity across dup, fork and exec.
fn stream_stat(channel: u32) -> [u8; 128] {
    let mut b = [0; 128];
    b[..8].copy_from_slice(&3u64.to_le_bytes());
    b[8..16].copy_from_slice(&(u64::from(channel) + 1).to_le_bytes());
    b[16..20].copy_from_slice(&0o10600u32.to_le_bytes());
    b[20..24].copy_from_slice(&1u32.to_le_bytes());
    b[56..60].copy_from_slice(&4096u32.to_le_bytes());
    b
}
