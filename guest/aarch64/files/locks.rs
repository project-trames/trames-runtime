// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-CPU Guest advisory locking. File-table membership owns POSIX
//! ranges. The final description reference releases OFD ranges and flock.
//! No borrowed state survives a park, including a cold struct flock page.
use super::{vectors, wait::Progress, Description, Files, Object, Slot};
use crate::{memory, process, schedule};
use alloc::{
    collections::BTreeMap,
    rc::{Rc, Weak},
    sync::Arc,
};
use core::cell::{OnceCell, RefCell};
use trames_kernel::files::locks::{
    abi, Error, Flock, Ranges, RecordLock, Wait, WaitGraph, WholeFile, OFD_LOCK_OWNER,
};

fn errno(e: Error) -> u32 {
    match e {
        Error::Conflict => 11,
        Error::Invalid => 22,
        Error::Deadlock => 35,
        Error::NoLocks => 37,
        Error::Overflow => 75,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Node(u64, u64),
    Pipe(usize),
    Pid(u32),
    Anonymous(usize),
}

type Index = Rc<RefCell<BTreeMap<Key, Weak<Inode>>>>;
struct Inode {
    index: Index,
    key: Key,
    ranges: RefCell<Ranges>,
    whole: RefCell<WholeFile>,
    records: super::event::Notify,
    flocks: super::event::Notify,
}
impl Drop for Inode {
    fn drop(&mut self) {
        self.index.borrow_mut().remove(&self.key);
    }
}
impl Inode {
    fn release(&self, owner: u64) {
        if self.ranges.borrow_mut().release(owner) {
            self.records.wake();
        }
        if owner & OFD_LOCK_OWNER != 0 && self.whole.borrow_mut().release(owner) {
            self.flocks.wake();
        }
    }
}

pub(super) struct Registry {
    index: Index,
    // Index by files_struct, even after CLOSE_RANGE_UNSHARE within a TGID.
    held: alloc::vec::Vec<BTreeMap<Key, (u32, Rc<Inode>)>>,
    graph: WaitGraph<Key>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            index: Default::default(),
            held: alloc::vec![BTreeMap::new()],
            graph: Default::default(),
        }
    }
}

impl Registry {
    fn find(&self, key: Key) -> Option<Rc<Inode>> {
        self.index.borrow().get(&key).and_then(Weak::upgrade)
    }
    fn inode(&self, key: Key) -> Rc<Inode> {
        self.find(key).unwrap_or_else(|| {
            let inode = Rc::new(Inode {
                key,
                index: self.index.clone(),
                ranges: Default::default(),
                whole: Default::default(),
                records: Default::default(),
                flocks: Default::default(),
            });
            self.index.borrow_mut().insert(key, Rc::downgrade(&inode));
            inode
        })
    }
    pub(super) fn prepare(&mut self, index: usize) -> Result<(), u32> {
        if index >= self.held.len() {
            self.held
                .try_reserve(index + 1 - self.held.len())
                .map_err(|_| 12u32)?;
            self.held.resize_with(index + 1, BTreeMap::new);
        }
        Ok(())
    }
    pub(super) fn leave(&mut self, owner: u32) {
        for (_, inode) in core::mem::take(&mut self.held[owner as usize]).into_values() {
            inode.release(owner.into());
        }
    }
}

#[derive(Default)]
pub(super) struct Lease(OnceCell<Rc<Inode>>);
impl Description {
    fn lock_owner(&self) -> u64 {
        // The Rc allocation is stable until Drop, which removes all
        // associated locks before the address can be reused.
        OFD_LOCK_OWNER | self as *const Self as u64
    }
    pub(super) fn release_locks(&self) {
        if let Some(inode) = self.locks.0.get() {
            inode.release(self.lock_owner());
        }
    }
}
impl Files {
    fn lock_key(&self, open: &Description) -> Key {
        match &open.object {
            Object::Node(id) => Key::Node(
                self.device(*id),
                open.control
                    .as_ref()
                    .map_or_else(|| self.root.number(*id), |c| c.inode),
            ),
            Object::Pipe(end) => Key::Pipe(Rc::as_ptr(&end.pipe) as usize),
            Object::Pid(handle) => Key::Pid(handle.0.identity.pid),
            _ => Key::Anonymous(open as *const _ as usize),
        }
    }
    pub(super) fn closed(&mut self, slot: Slot) {
        let owner = self.table.owner_id();
        if !self.locks.held[owner as usize].is_empty() && !slot.open.flags.path_only() {
            let key = self.lock_key(&slot.open);
            if let Some((_, inode)) = self.locks.held[owner as usize].remove(&key) {
                inode.release(owner.into());
            }
        }
    }
}

enum Operation {
    Import(u64),
    Record(RecordLock),
    Whole(Flock),
}
pub(super) struct Request {
    open: Rc<Description>,
    fd: u32,
    command: u32,
    operation: Operation,
    blocked: Option<Rc<Inode>>,
    edge: Option<Arc<Wait<Key>>>,
}

impl Request {
    pub(super) fn new(files: &Files, number: u32, a: [u64; 6]) -> Result<Self, u32> {
        let fd = a[0] as u32;
        let command = a[1] as u32;
        let open = &files.slot(fd)?.open;
        if open.flags.path_only() {
            return Err(9);
        }
        let operation = if number == 32 {
            Operation::Whole(Flock::parse(command).map_err(errno)?)
        } else {
            Operation::Import(a[2])
        };
        Ok(Self {
            open: open.clone(),
            fd,
            command,
            operation,
            blocked: None,
            edge: None,
        })
    }

    fn import(&self, files: &Files, address: u64, bytes: &mut [u8; 32]) -> Result<RecordLock, u32> {
        memory::read(address, bytes)?;
        let ofd = self.command >= 36;
        let input = abi::decode(bytes, ofd).map_err(errno)?;
        let base = match input.whence {
            0 => 0,
            1 => self.open.pos.borrow().value,
            2 => match self.open.object {
                Object::Node(id) => files.root.length(id) as u64,
                _ => 0,
            },
            _ => return Err(22),
        };
        let mut request = RecordLock::normalize(
            input.kind,
            input.start,
            input.length,
            base,
            files.table.owner_id(),
        )
        .map_err(errno)?;
        if ofd {
            request.owner = self.open.lock_owner();
        }
        Ok(request)
    }

    pub(super) fn run(&mut self, files: &mut Files, waiter: usize) -> Progress {
        if let Operation::Import(at) = self.operation {
            if let Some(page) = vectors::pending_range(&files.root, at, 32, false) {
                return Progress::Page(page);
            }
            let mut bytes = [0; 32];
            let request = match self.import(files, at, &mut bytes) {
                Ok(r) => r,
                Err(e) => return Progress::Ready(Err(e)),
            };
            if matches!(self.command, 5 | 36) {
                if request.kind == 2 {
                    return Progress::Ready(Err(22));
                }
                let key = files.lock_key(&self.open);
                let conflict = files
                    .locks
                    .find(key)
                    .and_then(|node| node.ranges.borrow().conflict(request));
                abi::report(&mut bytes, conflict, |owner| {
                    files.locks.held[owner as usize][&key].0
                });
                return Progress::Ready(memory::store(at, &bytes).map(|_| 0));
            }
            if !request.permitted(self.open.flags.get()) {
                return Progress::Ready(Err(9));
            }
            self.operation = Operation::Record(request);
        }
        match self.attempt(files, waiter) {
            Ok(true) => Progress::Ready(Ok(0)),
            Ok(false) => Progress::Wait,
            Err(e) => Progress::Ready(Err(e)),
        }
    }

    fn attempt(&mut self, files: &mut Files, waiter: usize) -> Result<bool, u32> {
        let key = self
            .blocked
            .as_ref()
            .map_or_else(|| files.lock_key(&self.open), |inode| inode.key);
        let registry = &mut files.locks;
        let inode = if let Some(inode) = self.blocked.take() {
            if let Some(edge) = self.edge.take() {
                registry.graph.remove(&edge);
            }
            inode.records.remove(waiter);
            inode.flocks.remove(waiter);
            if process::interruptible() {
                return Err(4);
            }
            inode
        } else if matches!(
            self.operation,
            Operation::Record(RecordLock { kind: 2, .. }) | Operation::Whole(Flock::Unlock)
        ) {
            // Releasing a lock must not allocate a new inode under pressure.
            let Some(inode) = registry.find(key) else {
                return Ok(true);
            };
            inode
        } else {
            if crate::arena::metadata_room() < 65536 {
                return Err(37);
            }
            registry.inode(key)
        };

        match self.operation {
            Operation::Import(_) => unreachable!(),
            Operation::Whole(mode) => {
                let (result, wake) = inode.whole.borrow_mut().apply(self.open.lock_owner(), mode);
                if wake {
                    inode.flocks.wake();
                }
                match result {
                    Ok(()) => {
                        if mode != Flock::Unlock {
                            self.open.locks.0.get_or_init(|| inode);
                        }
                        return Ok(true);
                    }
                    Err(Error::Conflict) if self.command & 4 == 0 => (),
                    Err(e) => return Err(errno(e)),
                }
                if process::interruptible() {
                    return Err(4);
                }
                inode.flocks.add(waiter);
            }
            Operation::Record(lock) => {
                let posix = lock.owner & OFD_LOCK_OWNER == 0;
                // A sibling may have closed or replaced the descriptor
                // while we waited. Never install an orphaned POSIX range.
                if posix
                    && !files
                        .table
                        .get(&self.fd)
                        .is_some_and(|slot| Rc::ptr_eq(&slot.open, &self.open))
                {
                    return Err(9);
                }
                let result = inode.ranges.borrow_mut().set(lock);
                match result {
                    Ok(wake) => {
                        if posix {
                            let id = lock.owner as u32;
                            if lock.kind != 2 {
                                registry.held[id as usize]
                                    .entry(key)
                                    .or_insert_with(|| (schedule::current().tgid, inode.clone()));
                            } else if !inode
                                .ranges
                                .borrow()
                                .as_slice()
                                .iter()
                                .any(|r| r.owner == lock.owner)
                            {
                                registry.held[id as usize].remove(&key);
                            }
                        } else if lock.kind != 2 {
                            self.open.locks.0.get_or_init(|| inode.clone());
                        }
                        if wake {
                            inode.records.wake();
                        }
                        return Ok(true);
                    }
                    Err(Error::Conflict) if matches!(self.command, 7 | 38) => (),
                    Err(e) => return Err(errno(e)),
                }
                if process::interruptible() {
                    return Err(4);
                }
                if posix {
                    let edge = Arc::new(Wait::new(key, lock));
                    let index = registry.index.borrow();
                    registry
                        .graph
                        .register(&edge, |edge, out| {
                            if let Some(node) = index[&edge.resource].upgrade() {
                                edge.holders(&node.ranges.borrow(), out);
                            }
                        })
                        .map_err(errno)?;
                    self.edge = Some(edge);
                }
                inode.records.add(waiter);
            }
        }
        self.blocked = Some(inode);
        Ok(false)
    }
}
