// SPDX-License-Identifier: GPL-3.0-or-later
//! One index for the dynamic Guest mount. All access is on its sole
//! vCPU, outside scheduler locks. Only weak routes lead to instances.
use super::{event::Notify, vectors::Buffers, wait::Progress, *};
use crate::root::{Edit, Entry};
use alloc::{collections::BTreeMap, rc::Weak, vec::Vec};
use trames_kernel::files::{inotify as fs, Errno};

#[derive(Default, Clone)]
pub(super) struct Hub(Rc<RefCell<Index>>);

#[derive(Default)]
struct Index {
    // A mark follows an inode. A path follows a particular directory
    // entry, including when it moves or loses its final name.
    marks: Marks,
    paths: BTreeMap<usize, Live>,
    cookie: u32,
}

pub(super) struct Instance {
    hub: Hub,
    state: RefCell<State>,
    notify: Rc<Notify>,
}
#[derive(Default)]
struct State {
    queue: fs::Queue,
    by_wd: BTreeMap<i32, u64>,
    next: i32,
}

impl Instance {
    pub(super) fn new(hub: Hub, notify: Rc<Notify>) -> Self {
        Self {
            hub,
            state: Default::default(),
            notify,
        }
    }
    pub(super) fn events(&self, mask: u16) -> (u16, [u64; 2]) {
        let state = self.state.borrow();
        (
            mask & u16::from(state.queue.available() != 0),
            [state.queue.epoch(), 0],
        )
    }
    pub(super) fn available(&self) -> u32 {
        self.state.borrow().queue.available() as u32
    }
    pub(super) fn read(&self, root: &Root, b: &mut Buffers) -> Option<Progress> {
        let mut s = self.state.borrow_mut();
        let n = match s.queue.vector_prefix(b.spans().iter().map(|s| s.1)) {
            Ok(n) => n,
            Err(Errno(11)) => return None,
            Err(e) => return Some(Progress::Ready(Err(e.0))),
        };
        if let Some(page) = b.pending(root, n, true) {
            return Some(Progress::Page(page));
        }
        let result = s.queue.drain(n, |record| b.store(record).map_err(Errno));
        Some(Progress::Ready(result.map(|_| n as u64).map_err(|e| e.0)))
    }

    fn add(self: &Rc<Self>, inode: u64, mask: u32) -> ResultCode {
        let mut index = self.hub.0.borrow_mut();
        let mut s = self.state.borrow_mut();
        if let Some(wd) = index.marks.0.get(&inode).and_then(|marks| {
            marks
                .iter()
                .find(|(p, _)| p.as_ptr() == Rc::as_ptr(self))
                .map(|m| m.1)
        }) {
            s.queue.update(wd, mask).map_err(|e| e.0)?;
            return Ok(wd as u64);
        }
        if crate::arena::metadata_room() < 8192 {
            return Err(28);
        }
        let wd = s.next.checked_add(1).ok_or(28u32)?;
        s.queue.set(wd, mask).map_err(|e| e.0)?;
        s.next = wd;
        s.by_wd.insert(wd, inode);
        index
            .marks
            .0
            .entry(inode)
            .or_default()
            .push((Rc::downgrade(self), wd));
        Ok(wd as u64)
    }
    pub(super) fn remove(&self, wd: i32) -> ResultCode {
        let mut s = self.state.borrow_mut();
        let ino = s.by_wd.remove(&wd).ok_or(22u32)?;
        self.hub.0.borrow_mut().marks.forget(ino, self);
        s.queue.remove(wd);
        drop(s);
        self.notify.wake();
        Ok(0)
    }
    fn deliver(&self, wd: i32, mask: u32, cookie: u32, name: &[u8], unlinked: bool) -> bool {
        let mut s = self.state.borrow_mut();
        let before = s.queue.epoch();
        let mut alive = true;
        if mask == fs::UNMOUNT {
            s.queue.unmount(wd);
            alive = false;
        } else if s.queue.interested(wd, mask, unlinked) {
            if crate::arena::metadata_room() < 8192 {
                // Bound growth before the reserved continuation pool.
                s.queue.overflow();
                if s.queue.mask(wd).unwrap() & fs::ONESHOT != 0 {
                    s.queue.remove(wd);
                    alive = false;
                }
            } else {
                alive = s.queue.send(wd, mask, cookie, name, unlinked);
            }
        }
        if mask == fs::DELETE_SELF && alive {
            s.queue.remove(wd);
            alive = false;
        }
        if !alive {
            s.by_wd.remove(&wd);
        }
        let changed = s.queue.epoch() != before;
        drop(s);
        if changed {
            self.notify.wake()
        }
        alive
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        let mut index = self.hub.0.borrow_mut();
        for &ino in self.state.borrow().by_wd.values() {
            index.marks.forget(ino, self)
        }
    }
}

// Retain the accepted instance across a cold component lookup. A concurrent
// dup3 replacing the numeric descriptor must not redirect the registration.
pub(super) struct Add {
    instance: Rc<Instance>,
    path: Vec<u8>,
    mask: u32,
}
impl Add {
    pub(super) fn new(files: &Files, a: [u64; 6]) -> Result<Self, u32> {
        let instance = files.inotify(a[0] as u32)?.clone();
        let mask = fs::validate(a[2] as u32).map_err(|e| e.0)?;
        let mut bytes = [0; MAX_PATH];
        Ok(Self {
            instance,
            mask,
            path: path(a[1], &mut bytes)?.to_vec(),
        })
    }
    pub(super) fn run(&self, files: &Files) -> ResultCode {
        let id = files.resolve(files.cwd, &self.path, self.mask & fs::DONT_FOLLOW == 0)?;
        let node = files.root.node(id);
        if self.mask & fs::ONLYDIR != 0 && node.kind() != DIR {
            return Err(20);
        }
        process::access(node.inode(), 4)?;
        self.instance.add(files.root.number(id), self.mask)
    }
}

#[derive(Default)]
struct Live {
    refs: usize,
    inode: u64,
    parent: u64,
    name: Vec<u8>,
    directory: bool,
    detached: bool,
    orphan: bool,
}
pub(super) struct Lease {
    hub: Hub,
    id: usize,
    close: u32,
}
impl Lease {
    fn event(&self, mask: u32) {
        if self.close == 0 {
            return;
        }
        let mut index = self.hub.0.borrow_mut();
        if !index.marks.0.is_empty() {
            index.file(self.id, mask)
        }
    }
}
impl Description {
    pub(super) fn accessed(&self) {
        if let Some(lease) = &self.lease {
            lease.event(fs::ACCESS)
        }
    }
    pub(super) fn modified(&self) {
        if let Some(lease) = &self.lease {
            lease.event(fs::MODIFY)
        }
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        let mut index = self.hub.0.borrow_mut();
        if self.close != 0 && !index.marks.0.is_empty() {
            index.file(self.id, self.close)
        }
        let link = index.paths.get_mut(&self.id).unwrap();
        link.refs -= 1;
        if link.refs == 0 {
            let link = index.paths.remove(&self.id).unwrap();
            if link.orphan {
                index.retire(link.inode)
            }
        }
    }
}

#[derive(Default)]
struct Marks(BTreeMap<u64, Vec<(Weak<Instance>, i32)>>);
impl Marks {
    fn forget(&mut self, inode: u64, instance: &Instance) {
        if let Some(list) = self.0.get_mut(&inode) {
            list.retain(|(p, _)| !core::ptr::eq(p.as_ptr(), instance));
            if list.is_empty() {
                self.0.remove(&inode);
            }
        }
    }
    fn send(&mut self, inode: u64, mask: u32, cookie: u32, name: &[u8], unlinked: bool) {
        if let Some(list) = self.0.get_mut(&inode) {
            list.retain(|(weak, wd)| {
                weak.upgrade()
                    .is_some_and(|i| i.deliver(*wd, mask, cookie, name, unlinked))
            });
            if list.is_empty() {
                self.0.remove(&inode);
            }
        }
    }
}
impl Index {
    fn direct(&mut self, inode: u64, mask: u32) {
        self.marks.send(inode, mask, 0, &[], false)
    }
    fn event(&mut self, e: Entry<'_>, mask: u32, unlinked: bool) {
        let mask = mask | if e.directory { fs::ISDIR } else { 0 };
        self.marks.send(e.parent, mask, 0, e.name, unlinked);
        self.direct(e.inode, mask)
    }
    fn file(&mut self, id: usize, mask: u32) {
        let Self { marks, paths, .. } = self;
        let link = &paths[&id];
        let mask = mask | if link.directory { fs::ISDIR } else { 0 };
        marks.send(link.parent, mask, 0, &link.name, link.detached);
        let ino = link.inode;
        self.direct(ino, mask)
    }
    fn retire(&mut self, inode: u64) {
        // The final unlink may be through a different alias from the
        // still-open description. Hand retirement to the last live alias.
        if !self.marks.0.contains_key(&inode) {
            return;
        }
        if let Some(link) = self.paths.values_mut().find(|p| p.inode == inode) {
            link.orphan = true;
        } else {
            self.direct(inode, fs::DELETE_SELF)
        }
    }
    fn detach(&mut self, e: Entry<'_>) {
        if let Some(link) = self.paths.get_mut(&e.id) {
            link.detached = true;
        }
        if !e.directory {
            self.direct(e.inode, fs::ATTRIB)
        }
    }
    fn moved(&mut self, e: Entry<'_>, parent: u64, name: &[u8]) {
        self.cookie = self.cookie.wrapping_add(1).max(1);
        let kind = if e.directory { fs::ISDIR } else { 0 };
        self.marks
            .send(e.parent, fs::MOVED_FROM | kind, self.cookie, e.name, false);
        self.marks
            .send(parent, fs::MOVED_TO | kind, self.cookie, name, false);
        if let Some(link) = self.paths.get_mut(&e.id) {
            link.parent = parent;
            link.name.clear();
            link.name.extend_from_slice(name);
        }
    }
}

impl Hub {
    pub(super) fn open(&self, root: &Root, slot: &mut Slot) {
        self.register(root, slot, true);
    }
    // The kernel-created memfd description suppresses file events.
    // Keep the inode watch alive for metadata edits and final deletion.
    // A fresh open via /proc/self/fd receives ordinary file events.
    pub(super) fn anonymous(&self, root: &Root, slot: &mut Slot) {
        self.register(root, slot, false);
    }
    fn register(&self, root: &Root, slot: &mut Slot, notify: bool) {
        let open = Rc::get_mut(&mut slot.open).unwrap();
        let Object::Node(id) = open.object else {
            unreachable!()
        };
        let e = root.entry(id);
        let id = e.id;
        let mut ix = self.0.borrow_mut();
        let label = root.ram(id).and_then(|r| r.tmp_label(id));
        let link = ix.paths.entry(id).or_insert_with(|| Live {
            inode: e.inode,
            parent: e.parent,
            name: label.unwrap_or(e.name).to_vec(),
            directory: e.directory,
            detached: label.is_some(),
            orphan: open.retired.is_some() && root.links(id) == Ok(0),
            ..Live::default()
        });
        link.refs += 1;
        let close = if !notify || open.flags.path_only() {
            0
        } else {
            if label.is_some() {
                ix.file(id, fs::OPEN);
            } else {
                ix.event(e, fs::OPEN, false);
            }
            if open.flags.get() & 3 != 0 {
                fs::CLOSE_WRITE
            } else {
                fs::CLOSE_NOWRITE
            }
        };
        open.lease = Some(Lease {
            hub: self.clone(),
            id,
            close,
        });
    }
    pub(super) fn edit(&self, edit: Edit<'_>) {
        let mut ix = self.0.borrow_mut();
        match edit {
            Edit::Unmount(inode) => ix.direct(inode, fs::UNMOUNT),
            Edit::Create(e, alias) => {
                if alias {
                    // A hard link with nlink == 1 published an anonymous
                    // inode. Original descriptions in every mount view
                    // keep their labels but no longer own watch retirement.
                    if e.last {
                        for path in ix.paths.values_mut().filter(|p| p.inode == e.inode) {
                            path.orphan = false;
                        }
                    }
                    ix.direct(e.inode, fs::ATTRIB)
                }
                ix.marks.send(
                    e.parent,
                    fs::CREATE | if e.directory { fs::ISDIR } else { 0 },
                    0,
                    e.name,
                    false,
                );
            }
            Edit::Attributes(e) | Edit::Resize(e) | Edit::Times(e, _) => {
                let mask = match edit {
                    Edit::Times(_, mask) => mask,
                    Edit::Attributes(_) => fs::ATTRIB,
                    _ => fs::MODIFY,
                };
                if e.name.is_empty() {
                    ix.file(e.id, mask)
                } else {
                    ix.event(e, mask, false)
                }
            }
            Edit::Remove(e) => {
                ix.detach(e);
                if e.last {
                    ix.retire(e.inode)
                }
                ix.marks.send(
                    e.parent,
                    fs::DELETE | if e.directory { fs::ISDIR } else { 0 },
                    0,
                    e.name,
                    false,
                );
            }
            Edit::Move {
                source,
                parent,
                name,
                target,
                exchange,
            } => {
                ix.moved(source, parent, name);
                if let Some(other) = target.filter(|_| !exchange) {
                    ix.detach(other)
                }
                ix.direct(source.inode, fs::MOVE_SELF);
                if let Some(other) = target {
                    if exchange {
                        ix.moved(other, source.parent, source.name);
                        ix.direct(other.inode, fs::MOVE_SELF)
                    } else if other.last {
                        ix.retire(other.inode)
                    }
                }
            }
        }
    }
}
