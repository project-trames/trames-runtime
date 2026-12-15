// SPDX-License-Identifier: GPL-3.0-or-later
//! Object notifications in the single-CPU Guest. A waiter owns a slot
//! until it next runs. Subscriptions never keep an open endpoint alive.
use super::{
    pipe::Pipe,
    wait::{Io, Progress, Source},
    *,
};
use crate::schedule::TaskSet;
use crate::{irq, schedule, time};
use alloc::{collections::BTreeMap, rc::Weak, vec::Vec};
use core::{cell::Cell, time::Duration};
use trames_kernel::{
    files::{
        epoll::{self, Scan, WatchState},
        eventfd,
        status::O_NONBLOCK,
    },
    futex::Timeout,
};

#[derive(Default)]
pub(crate) struct Notify {
    waiters: core::cell::RefCell<TaskSet>,
    generation: Cell<u64>,
}
impl Notify {
    pub fn epoch(&self) -> u64 {
        self.generation.get()
    }
    pub fn wake_group(&self) {
        self.generation.set(self.epoch().wrapping_add(1));
        schedule::wake_files(
            self.waiters
                .borrow()
                .iter()
                .filter(|&id| schedule::family::member(id)),
        );
    }
    pub fn add(&self, waiter: usize) {
        self.waiters.borrow_mut().insert(waiter)
    }
    pub fn remove(&self, waiter: usize) {
        self.waiters.borrow_mut().remove(waiter)
    }
    pub fn wake(&self) {
        self.generation.set(self.epoch().wrapping_add(1));
        schedule::wake_files(self.waiters.borrow().iter());
    }
}

pub(super) fn request(mask: u16) -> u16 {
    mask | if mask & 64 != 0 { 1 } else { 0 } | if mask & 256 != 0 { 4 } else { 0 }
}
pub(super) fn normal(bits: u16, mask: u16) -> u16 {
    (bits | if bits & 1 != 0 { 64 } else { 0 } | if bits & 4 != 0 { 256 } else { 0 }) & (mask | 24)
}

pub(super) fn stat() -> [u8; 128] {
    let mut out = stream_stat(0);
    out[..8].copy_from_slice(&9u64.to_le_bytes());
    out[16..20].copy_from_slice(&0o600u32.to_le_bytes());
    out
}
pub(super) struct Counter {
    data: eventfd::Counter,
    notify: Rc<Notify>,
}
impl Counter {
    pub(super) fn completion(&self) {
        if self.data.write(&1u64.to_le_bytes()).is_ok() {
            self.notify.wake();
        }
    }
}
impl Drop for Counter {
    fn drop(&mut self) {
        self.notify.wake()
    }
}
impl Io {
    pub(super) fn counter(&mut self, root: &Root, waiter: Option<usize>) -> Progress {
        let Object::Event(c) = &self.open.object else {
            unreachable!()
        };
        if let Some(waiter) = waiter {
            c.notify.remove(waiter);
        }
        let Source::User(b) = &mut self.source else {
            return Progress::Ready(Err(22));
        };
        if b.remaining < 8 || !self.read && b.remaining != 8 {
            return Progress::Ready(Err(22));
        }
        let r = if self.read {
            if memory::has_cold() && c.data.poll(1) != 0 {
                if let Some(page) = b.pending(root, 8, true) {
                    return Progress::Page(page);
                }
            }
            c.data.read().map_err(|e| e.0).and_then(|v| {
                c.notify.wake();
                b.copy(false, &mut v.to_le_bytes()).map(|_| 8)
            })
        } else {
            // An overflowing write sleeps with its original operand, even
            // if another thread overwrites or unmaps the input meanwhile.
            if self.counter_value.is_none() {
                if let Some(page) = b.pending(root, 8, false) {
                    return Progress::Page(page);
                }
                let mut bytes = [0; 8];
                if let Err(e) = b.peek(&mut bytes) {
                    return Progress::Ready(Err(e));
                }
                self.counter_value = Some(bytes);
            }
            c.data
                .write(self.counter_value.as_ref().unwrap())
                .map_err(|e| e.0)
                .map(|_| {
                    c.notify.wake();
                    8
                })
        };
        if r == Err(11) && self.open.flags.get() & O_NONBLOCK == 0 {
            let Some(waiter) = waiter else {
                return Progress::Ready(r);
            };
            if process::interruptible() {
                return Progress::Ready(Err(4));
            }
            c.notify.add(waiter);
            return Progress::Wait;
        }
        Progress::Ready(r)
    }
}

#[derive(Default)]
pub(super) struct Sources {
    // A retained Rc keeps the address unique for the whole wait.
    signals: BTreeMap<*const Notify, Rc<Notify>>,
    pipes: BTreeMap<*const RefCell<Pipe>, Rc<RefCell<Pipe>>>,
    pub(super) exhausted: bool,
    tty: bool,
    inbox: bool,
    earliest: Option<u64>,
}
impl Description {
    pub(super) fn proc_watch(&self) -> Option<&transfer::ProcWatch> {
        self.control.as_ref()?.watch.as_ref()
    }
}

impl Sources {
    pub fn clear(&mut self, files: &Files, waiter: usize) {
        self.exhausted = false;
        self.earliest = None;
        if core::mem::take(&mut self.inbox) {
            process::signalfd_wait(false)
        }
        for signal in core::mem::take(&mut self.signals).into_values() {
            signal.remove(waiter)
        }
        for pipe in core::mem::take(&mut self.pipes).into_values() {
            pipe.borrow_mut().unsubscribe(waiter)
        }
        if core::mem::take(&mut self.tty) {
            files.tty.as_ref().unwrap().unsubscribe(waiter)
        }
    }
    pub(super) fn timer(&mut self, at: Option<u64>) {
        if let Some(at) = at {
            self.earliest = Some(self.earliest.map_or(at, |old| old.min(at)))
        }
    }
    pub(super) fn signals(&mut self) {
        self.inbox = true
    }
    pub fn subscribe(&mut self, files: &Files, waiter: usize, timeout: Option<u64>) {
        // The scheduler owns one alarm per task. A timerfd wake triggers
        // a fresh scan, never an early timeout of the enclosing wait.
        self.timer(timeout);
        if let Some(at) = self.earliest {
            schedule::alarm(at, None)
        }
        if self.inbox {
            process::signalfd_wait(true)
        }
        if self.tty {
            files.tty.as_ref().unwrap().subscribe(waiter)
        }
        for signal in self.signals.values() {
            signal.add(waiter)
        }
        for pipe in self.pipes.values() {
            pipe.borrow_mut().subscribe(waiter)
        }
    }
    pub(super) fn track(&mut self, s: &Rc<Notify>) {
        if crate::arena::metadata_room() < 8192 {
            self.exhausted = true;
            return;
        }
        self.signals
            .entry(Rc::as_ptr(s))
            .or_insert_with(|| s.clone());
    }
    pub fn events(
        &mut self,
        files: &Files,
        open: &Description,
        mask: u16,
        eof: bool,
    ) -> (u16, [u64; 2]) {
        let none = [0; 2];
        if let Some(end) = open.pipe_end() {
            self.pipes
                .entry(Rc::as_ptr(&end.pipe))
                .or_insert_with(|| end.pipe.clone());
            return (end.events(mask), end.epochs());
        }
        match &open.object {
            Object::Stream(0) if eof => (16, none),
            Object::Stream(0) => (mask & 0x41, none),
            Object::Stream(_) => (mask & 0x104, none),
            Object::Node(_) if open.random() == Some(random::Device::Random) => (mask & 0x41, none),
            Object::Node(_) if open.pty().is_some() => {
                let end = open.pty().unwrap();
                self.track(&end.pair.notify);
                end.events(mask)
            }
            Object::Node(_) if files.is_tty(open) => {
                self.tty = true;
                (files.tty.as_ref().unwrap().events(mask), none)
            }
            Object::Node(_) if open.proc_watch().is_some() => {
                use trames_kernel::files::poll_mask;
                let watch = open.proc_watch().unwrap();
                self.track(&watch.source);
                let epoch = watch.source.epoch();
                let changed = watch.seen.get() != epoch;
                (
                    poll_mask::proc_ready(mask, watch.normal, changed),
                    [epoch, 0],
                )
            }
            Object::Node(_) | Object::Info(_) => (mask & 0x145, none),
            Object::Pipe(_) => unreachable!(),
            Object::Socket(s) => {
                self.track(&s.notify);
                if let Some(peer) = s.peer_notify() {
                    self.track(&peer)
                }
                s.events(mask)
            }
            Object::Fs(_) => (0, none),
            Object::Pid(h) => {
                self.track(&h.0.notify);
                h.0.identity.poll(mask)
            }
            Object::Watch(w) => w.events(self, mask),
            Object::Ring(ring) => {
                self.track(&ring.notify);
                ring.poll(mask)
            }
            Object::Event(c) => {
                self.track(&c.notify);
                (normal(c.data.poll(request(mask)), mask), c.data.epoch())
            }
            Object::Epoll(ep) => {
                self.track(&ep.notify);
                let mut epoch = ep.notify.epoch();
                let mut bits = 0;
                for watch in ep.items.borrow_mut().iter_mut() {
                    if let Some((ready, e)) = watch.sample(files, self, eof) {
                        epoch = epoch.wrapping_add(e[0]).wrapping_add(e[1]);
                        if watch.state.scan(Scan::Peek, ready, e).is_some() {
                            bits = mask & 0x41
                        }
                    }
                }
                (bits, [epoch, 0])
            }
        }
    }
}

struct Interest {
    fd: u32,
    open: Weak<Description>,
    state: WatchState,
}
impl Interest {
    // Parent epolls only peek. A failed copy must leave a pending change
    // intact, including when the watched file was duplicated or inherited.
    fn accept(&mut self, ready: u16, epoch: [u64; 2]) {
        self.state.observe(ready, epoch);
        if ready & 8 != 0 {
            if let Some(open) = self.open.upgrade() {
                if let Some(watch) = open.proc_watch() {
                    watch.seen.set(epoch[0]);
                }
            }
        }
    }
    fn sample(&self, files: &Files, sources: &mut Sources, eof: bool) -> Option<(u16, [u64; 2])> {
        if !self.state.armed {
            return None;
        }
        let open = self.open.upgrade()?;
        Some(sources.events(files, &open, self.state.events as u16 | 24, eof))
    }
}
#[derive(Default)]
pub(super) struct Epoll {
    items: RefCell<Vec<Interest>>,
    // Keep delivery order separate from Linux's (fd, open description)
    // identity. Each address is pinned by the matching Weak in items.
    index: RefCell<BTreeMap<(u32, *const Description), usize>>,
    parents: RefCell<Vec<Weak<Description>>>,
    first: Cell<usize>,
    notify: Rc<Notify>,
}
impl Drop for Epoll {
    fn drop(&mut self) {
        self.notify.wake()
    }
}
impl Epoll {
    fn prune(&self, items: &mut Vec<Interest>) {
        let mut index = self.index.borrow_mut();
        let mut next = 0;
        let mut moved = false;
        items.retain(|it| {
            let key = (it.fd, it.open.as_ptr());
            if it.open.strong_count() == 0 {
                index.remove(&key);
                moved = true;
                return false;
            }
            if moved {
                *index.get_mut(&key).unwrap() = next;
            }
            next += 1;
            true
        });
    }
    // Check both directions: attaching a leaf below an existing chain
    // must obey the same depth bound as adding a new root above it.
    fn above(&self) -> u8 {
        self.parents
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .map(|parent| {
                let Object::Epoll(ep) = &parent.object else {
                    unreachable!()
                };
                ep.above() + 1
            })
            .max()
            .unwrap_or(0)
    }
    fn check(&self, parent: &Self, depth: u8) -> Result<(), u32> {
        if core::ptr::eq(self, parent) || depth > 4 {
            return Err(40);
        }
        for item in self.items.borrow().iter() {
            if let Some(o) = item.open.upgrade() {
                if let Object::Epoll(child) = &o.object {
                    child.check(parent, depth + 1)?
                }
            }
        }
        Ok(())
    }
    fn control(&self, files: &Files, a: [u64; 6]) -> ResultCode {
        let op = a[1] as u32;
        let fd = a[2] as u32;
        let open = &files.slot(fd)?.open;
        let mut bytes = [0; 16];
        if op != 2 {
            memory::read(a[3], &mut bytes)?
        }
        let events = u32::from_le_bytes(bytes[..4].try_into().unwrap());
        let data = u64::from_le_bytes(bytes[8..].try_into().unwrap());
        let nested = matches!(open.object, Object::Epoll(_));
        if let Object::Epoll(child) = &open.object {
            if core::ptr::eq(child, self) {
                return Err(22);
            }
            if op == 1 {
                child.check(self, self.above() + 1)?
            }
        }
        if matches!(open.object, Object::Node(_) | Object::Info(_))
            && open.fifo().is_none()
            && open.random() != Some(random::Device::Random)
            && !matches!(open.object,Object::Node(id) if !open.flags.path_only() && files.root.sysctl(id).is_some())
            && !files.is_tty(open)
            && (open.proc_watch().is_none() || open.flags.path_only())
        {
            return Err(1);
        }
        let mut items = self.items.borrow_mut();
        // Avoid rescanning every existing registration at each ADD.
        if op == 1 && (items.len() == items.capacity() || crate::arena::metadata_room() < 8192) {
            self.prune(&mut items);
        }
        let target = Rc::downgrade(open);
        let key = (fd, target.as_ptr());
        let mut positions = self.index.borrow_mut();
        let index = positions.get(&key).copied();
        epoll::validate(op, events, index.map(|i| items[i].state.events), nested)
            .map_err(|e| e.0)?;
        if op != 2 && events & epoll::EXCLUSIVE != 0 {
            return Err(95);
        }
        let state = WatchState::new(events, data, open.proc_watch().is_some());
        match (op, index) {
            (1, None) => {
                if crate::arena::metadata_room() < 8192 {
                    return Err(12);
                }
                items.try_reserve(1).map_err(|_| 12u32)?;
                if let Object::Epoll(child) = &open.object {
                    let mut parents = child.parents.borrow_mut();
                    parents.retain(|p| p.strong_count() != 0);
                    parents.try_reserve(1).map_err(|_| 12u32)?;
                    parents.push(Rc::downgrade(&files.slot(a[0] as u32)?.open))
                }
                positions.insert(key, items.len());
                items.push(Interest {
                    fd,
                    open: target,
                    state,
                });
            }
            (1, Some(_)) => return Err(17),
            (2, Some(i)) => {
                if let Object::Epoll(child) = &open.object {
                    let mut parents = child.parents.borrow_mut();
                    let parent = Rc::downgrade(&files.slot(a[0] as u32)?.open);
                    if let Some(pos) = parents.iter().position(|w| w.ptr_eq(&parent)) {
                        parents.swap_remove(pos);
                    }
                }
                positions.remove(&key);
                items.swap_remove(i);
                if let Some(moved) = items.get(i) {
                    *positions.get_mut(&(moved.fd, moved.open.as_ptr())).unwrap() = i;
                }
            }
            (3, Some(i)) => items[i].state = state,
            _ => return Err(2),
        }
        self.notify.wake();
        Ok(0)
    }
}
impl Files {
    pub(super) fn event(&mut self, n: u32, a: [u64; 6]) -> ResultCode {
        let (obj, status) = match n {
            19 => {
                let flags = a[1] as u32;
                let sem = eventfd::semaphore(flags).map_err(|e| e.0)?;
                (
                    Object::Event(Counter {
                        data: eventfd::Counter::new(a[0] as u32, sem),
                        notify: Default::default(),
                    }),
                    2 | (flags & !1),
                )
            }
            20 => {
                if a[0] as u32 & !O_CLOEXEC != 0 {
                    return Err(22);
                }
                (Object::Epoll(Default::default()), 2 | a[0] as u32)
            }
            21 => {
                let Object::Epoll(ep) = &self.slot(a[0] as u32)?.open.object else {
                    return Err(22);
                };
                return ep.control(self, a);
            }
            _ => unreachable!(),
        };
        crate::files::sysctl::admit(1)?;
        let fd = self.table.available(0, process::nofile()).ok_or(24u32)?;
        self.table.insert(fd, Slot::new(obj, status));
        Ok(fd as u64)
    }
}

pub(super) struct Wait {
    open: Rc<Description>,
    sources: Sources,
    out: u64,
    max: usize,
    deadline: Option<u64>,
    pub mask: super::poll::WaitMask,
}
impl Wait {
    pub fn new(files: &Files, n: u32, a: [u64; 6]) -> Result<Self, u32> {
        let open = files.slot(a[0] as u32)?.open.clone();
        if !matches!(open.object, Object::Epoll(_)) || !(1..=i32::MAX / 16).contains(&(a[2] as i32))
        {
            return Err(22);
        }
        let timeout = if n == 22 {
            let ms = a[3] as i32;
            (ms >= 0).then(|| Duration::from_millis(ms as u64))
        } else if a[3] != 0 {
            let mut raw = [0; 16];
            memory::read(a[3], &mut raw)?;
            Some(trames_kernel::clock::timespec_duration(raw)?)
        } else {
            None
        };
        let deadline = timeout
            .map(|d| {
                if d.is_zero() {
                    Ok(0)
                } else {
                    time::deadline(Timeout::Relative(d))
                }
            })
            .transpose()?;
        let mask = super::poll::mask(a[4], a[5])?;
        Ok(Self {
            open,
            sources: Default::default(),
            out: a[1],
            max: a[2] as u32 as usize,
            deadline,
            mask: super::poll::WaitMask::new(mask),
        })
    }
    pub fn progress(&mut self, files: &Files, waiter: usize) -> Progress {
        self.sources.clear(files, waiter);
        if let Err(e) = self.mask.begin() {
            return Progress::Ready(self.mask.finish(Err(e)));
        }
        let Object::Epoll(ep) = &self.open.object else {
            unreachable!()
        };
        self.sources.track(&ep.notify);
        let mut items = ep.items.borrow_mut();
        ep.prune(&mut items);
        let eof = memory::eof();
        let mut count = 0;
        // Keep the resident path allocation-free. Only stage observations
        // when output could fault. No positive edge or ONESHOT is consumed
        // until every actual record has backing and its copy succeeds.
        let cold = memory::has_cold()
            && memory::cold_buffer(self.out, 16 * self.max.min(items.len()), true).is_some();
        let mut staged = Vec::new();
        let mut failure = None;
        for step in 0..items.len() {
            let i = (ep.first.get() + step) % items.len();
            let item = &mut items[i];
            let Some((ready, epoch)) = item.sample(files, &mut self.sources, eof) else {
                continue;
            };
            let Some(record) = item.state.scan(Scan::Prepare, ready, epoch) else {
                continue;
            };
            if cold {
                let at = self.out.wrapping_add(staged.len() as u64 * 16);
                if let Some(page) = vectors::pending_range(&files.root, at, 16, true) {
                    return Progress::Page(page);
                }
                if staged.try_reserve(1).is_err() {
                    return Progress::Ready(self.mask.finish(Err(12)));
                }
                staged.push((i, ready, epoch, record));
                if staged.len() == self.max {
                    break;
                }
            } else {
                if let Err(e) = self.publish(count, record) {
                    failure = Some(e);
                    break;
                }
                item.accept(ready, epoch);
                count += 1;
                if count == self.max {
                    ep.first.set(i + 1);
                    break;
                }
            }
        }
        for (i, ready, epoch, record) in staged {
            if let Err(e) = self.publish(count, record) {
                failure = Some(e);
                break;
            }
            items[i].accept(ready, epoch);
            count += 1;
            if count == self.max {
                ep.first.set(i + 1);
            }
        }
        let result = if count != 0 {
            Ok(count as u64)
        } else if let Some(e) = failure {
            Err(e)
        } else if process::interruptible() {
            Err(4)
        } else if self.deadline.is_none_or(|d| irq::ticks() < d) {
            if self.sources.exhausted {
                return Progress::Ready(self.mask.finish(Err(12)));
            }
            self.sources.subscribe(files, waiter, self.deadline);
            return Progress::Wait;
        } else {
            Ok(0)
        };
        Progress::Ready(self.mask.finish(result))
    }
    fn publish(&self, count: usize, (events, data): (u32, u64)) -> Result<(), u32> {
        let mut out = [0; 16];
        out[..4].copy_from_slice(&events.to_le_bytes());
        out[8..].copy_from_slice(&data.to_le_bytes());
        memory::store(self.out.wrapping_add(count as u64 * 16), &out)
    }
}
