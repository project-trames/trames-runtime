// SPDX-License-Identifier: GPL-3.0-or-later
//! Anonymous descriptors driven by the current task's inbox or the Guest
//! clock. No callback or borrowed task state has to survive a handoff.
use super::{
    event::{Notify, Sources},
    wait::{Io, Progress, Source},
    *,
};
use crate::{schedule, time};
use core::{cell::Cell, time::Duration};
use trames_kernel::{
    files::{
        status::O_NONBLOCK,
        timerfd::{self, Timer, TimerFdInput},
    },
    signal::UNBLOCKABLE,
};

struct Clock {
    id: u32,
    timer: Timer,
    next: Option<Duration>,
}

impl Clock {
    // Accrue every elapsed period in one step. An unread periodic
    // expiration is level-ready, but must not issue repeated ET wakes.
    fn sample(&mut self) -> (Duration, u64) {
        let (now, ticks) = time::sample(self.id);
        if let Some(at) = self.next.filter(|&at| at <= now) {
            self.next = self.timer.expire(now - at).map(|left| now + left);
        }
        (now, ticks)
    }
    fn deadline(&self, now: Duration, ticks: u64) -> Option<u64> {
        if self.timer.deferred() {
            return None;
        }
        self.next
            .map(|at| time::after(ticks, at.saturating_sub(now)))
    }
    fn update(&mut self, input: Option<TimerFdInput>, notify: &Notify) -> Result<[u8; 32], u32> {
        let (now, _) = self.sample();
        let remaining = self
            .next
            .map_or(Duration::ZERO, |at| at.saturating_sub(now));
        let previous = timerfd::encode(self.timer.interval(), remaining);
        if let Some(TimerFdInput {
            value,
            interval,
            flags,
        }) = input
        {
            self.next =
                (!value.is_zero()).then(|| if flags & 1 != 0 { value } else { now + value });
            let cancel = matches!(self.id, 0 | 8) && flags & 3 == 3;
            let result = self.timer.replace(interval, cancel.then_some(value));
            notify.wake();
            result.map_err(|e| e.0)?;
        } else if self.timer.rearm() {
            notify.wake();
        }
        Ok(previous)
    }
}

enum Kind {
    Inotify(Rc<inotify::Instance>),
    Timer(RefCell<Clock>),
    Signal(Cell<u64>),
}

pub(super) struct Watch {
    kind: Kind,
    notify: Rc<Notify>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.notify.wake()
    }
}

impl Watch {
    pub(super) fn signal_mask(&self) -> Option<u64> {
        match &self.kind {
            Kind::Signal(mask) => Some(mask.get()),
            _ => None,
        }
    }
    pub(super) fn events(&self, sources: &mut Sources, mask: u16) -> (u16, [u64; 2]) {
        sources.track(&self.notify);
        match &self.kind {
            Kind::Inotify(i) => i.events(mask),
            Kind::Timer(clock) => {
                let mut clock = clock.borrow_mut();
                let (now, ticks) = clock.sample();
                if mask & 1 != 0 {
                    sources.timer(clock.deadline(now, ticks))
                }
                clock.timer.poll(mask)
            }
            Kind::Signal(set) => {
                let set = set.get();
                if mask & 1 != 0 {
                    sources.signals()
                }
                let (pending, epoch) = process::signalfd_events(set);
                (
                    mask & u16::from(pending),
                    [epoch.wrapping_add(self.notify.epoch()), 0],
                )
            }
        }
    }

    pub(super) fn ioctl_buffer(&self, cmd: u32) -> Option<(usize, bool)> {
        match (&self.kind, cmd) {
            (Kind::Timer(_), 0x40085400) => Some((8, false)),
            (Kind::Inotify(_), 0x541b) => Some((4, true)),
            _ => None,
        }
    }
    pub(super) fn ioctl(&self, cmd: u32, arg: u64) -> ResultCode {
        if let (Kind::Inotify(i), 0x541b) = (&self.kind, cmd) {
            memory::store(arg, &i.available().to_le_bytes())?;
            return Ok(0);
        }
        // _IOW('T', 0, __u64)
        let (Kind::Timer(clock), 0x40085400) = (&self.kind, cmd) else {
            return Err(25);
        };
        let mut bytes = [0; 8];
        memory::read(arg, &mut bytes)?;
        let mut clock = clock.borrow_mut();
        clock.sample();
        clock
            .timer
            .set_ticks(u64::from_le_bytes(bytes))
            .map_err(|e| e.0)?;
        self.notify.wake();
        Ok(0)
    }
}

impl Files {
    pub(super) fn inotify(&self, fd: u32) -> Result<&Rc<inotify::Instance>, u32> {
        match &self.slot(fd)?.open.object {
            Object::Watch(Watch {
                kind: Kind::Inotify(i),
                ..
            }) => Ok(i),
            _ => Err(22),
        }
    }
    pub(super) fn watch(&mut self, n: u32, a: [u64; 6]) -> ResultCode {
        let fd = a[0] as u32;
        let (kind, flags) = match n {
            26 => {
                if fd & !(O_CLOEXEC | O_NONBLOCK) != 0 {
                    return Err(22);
                }
                crate::files::sysctl::admit(1)?;
                let number = self.table.available(0, process::nofile()).ok_or(24u32)?;
                let notify = Rc::new(Notify::default());
                let instance = inotify::Instance::new(self.hub.clone(), notify.clone());
                let watch = Watch {
                    kind: Kind::Inotify(Rc::new(instance)),
                    notify,
                };
                self.table
                    .insert(number, Slot::new(Object::Watch(watch), fd));
                return Ok(number.into());
            }
            28 => return self.inotify(fd)?.remove(a[1] as i32),
            74 => {
                let flags = a[3] as u32;
                if a[2] != 8 || flags & !(O_CLOEXEC | O_NONBLOCK) != 0 {
                    return Err(22);
                }
                let mut bytes = [0; 8];
                memory::read(a[1], &mut bytes)?;
                let mask = u64::from_le_bytes(bytes) & !UNBLOCKABLE;
                if fd != u32::MAX {
                    let Object::Watch(Watch {
                        kind: Kind::Signal(set),
                        notify,
                    }) = &self.slot(fd)?.open.object
                    else {
                        return Err(22);
                    };
                    set.set(mask);
                    // The shared description may also be visible after fork.
                    // Wake only subscribers in the updating thread group.
                    notify.wake_group();
                    return Ok(fd.into());
                }
                (Kind::Signal(Cell::new(mask)), flags)
            }
            85 => {
                let flags = a[1] as u32;
                timerfd::validate(fd, flags).map_err(|e| e.0)?;
                if matches!(fd, 8 | 9) {
                    timerfd::check_alarm(fd, process::wake_alarm()).map_err(|e| e.0)?;
                }
                (
                    Kind::Timer(RefCell::new(Clock {
                        id: fd,
                        timer: Timer::default(),
                        next: None,
                    })),
                    flags,
                )
            }
            86 | 87 => {
                let input = if n == 86 {
                    let mut bytes = [0; 32];
                    memory::read(a[2], &mut bytes)?;
                    Some(TimerFdInput::decode(a[1] as u32, &bytes).map_err(|e| e.0)?)
                } else {
                    None
                };
                let Object::Watch(Watch {
                    kind: Kind::Timer(clock),
                    notify,
                }) = &self.slot(fd)?.open.object
                else {
                    return Err(22);
                };
                let previous = clock.borrow_mut().update(input, notify)?;
                if n == 87 || a[3] != 0 {
                    memory::store(if n == 87 { a[1] } else { a[3] }, &previous)?;
                }
                return Ok(0);
            }
            _ => unreachable!(),
        };
        crate::files::sysctl::admit(1)?;
        let fd = self.table.available(0, process::nofile()).ok_or(24u32)?;
        let watch = Watch {
            kind,
            notify: Default::default(),
        };
        self.table
            .insert(fd, Slot::new(Object::Watch(watch), 2 | flags));
        Ok(fd.into())
    }
}

impl Io {
    pub(super) fn watch(&mut self, root: &Root, waiter: Option<usize>) -> Progress {
        let Object::Watch(w) = &self.open.object else {
            unreachable!()
        };
        if let Some(waiter) = waiter {
            w.notify.remove(waiter);
        }
        let Source::User(b) = &mut self.source else {
            return Progress::Ready(Err(22));
        };
        if !self.read {
            return Progress::Ready(Err(22));
        }
        let mut deadline = None;
        match &w.kind {
            Kind::Inotify(i) => {
                if let Some(result) = i.read(root, b) {
                    return result;
                }
            }
            Kind::Timer(clock) => {
                if b.remaining < 8 {
                    return Progress::Ready(Err(22));
                }
                let mut c = clock.borrow_mut();
                let (now, ticks) = c.sample();
                if c.timer.has_ticks() {
                    if let Some(page) = b.pending(root, 8, true) {
                        return Progress::Page(page);
                    }
                }
                match c.timer.take_ticks() {
                    Ok(count) => {
                        if c.timer.rearm() {
                            w.notify.wake()
                        }
                        return Progress::Ready(b.copy(false, &mut count.to_le_bytes()).map(|_| 8));
                    }
                    Err(e) if e.0 == 11 => deadline = c.deadline(now, ticks),
                    Err(e) => return Progress::Ready(Err(e.0)),
                }
            }
            Kind::Signal(set) => {
                process::signalfd_wait(false);
                if b.remaining < 128 {
                    return Progress::Ready(Err(22));
                }
                let interest = set.get();
                // A read only emits whole records. Resolve all matching
                // records before removing even the first one from the inbox.
                if memory::has_cold() {
                    let count = process::signalfd_count(interest).min(b.remaining / 128);
                    if let Some(page) = b.pending(root, count * 128, true) {
                        return Progress::Page(page);
                    }
                }
                let mut done = 0;
                while b.remaining >= 128 {
                    let Some(mut record) = process::signalfd_read(interest) else {
                        break;
                    };
                    if let Err(e) = b.copy(false, &mut record) {
                        return Progress::Ready(if done == 0 { Err(e) } else { Ok(done) });
                    }
                    done += 128;
                }
                if done != 0 {
                    return Progress::Ready(Ok(done));
                }
            }
        }
        let Some(waiter) = waiter else {
            return Progress::Ready(Err(11));
        };
        if self.open.flags.get() & O_NONBLOCK != 0 {
            return Progress::Ready(Err(11));
        }
        if process::interruptible() {
            return Progress::Ready(Err(4));
        }
        if matches!(w.kind, Kind::Signal(_)) {
            process::signalfd_wait(true)
        }
        w.notify.add(waiter);
        if let Some(at) = deadline {
            schedule::alarm(at, None)
        }
        Progress::Wait
    }
}
