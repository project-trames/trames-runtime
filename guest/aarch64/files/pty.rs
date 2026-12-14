// SPDX-License-Identifier: GPL-3.0-or-later
//! PTYs in the single-vCPU file owner. Each independent open owns one
//! endpoint. Aliases, queued rights and blocked I/O retain its description.
use super::*;
use crate::schedule::{self, family};
use core::cell::Cell;
use trames_kernel::files::{mount::MS_NODEV, terminal::Terminal};
mod control;
mod instance;
mod io;
pub(crate) use instance::Instance;

const O_NOCTTY: u32 = 0x100;

pub(super) struct Pair {
    id: usize,
    number: u32,
    line: RefCell<Terminal>,
    locked: Cell<bool>,
    packet: Cell<bool>,
    status: Cell<u8>,
    alive: Cell<bool>,
    opened: Cell<bool>,
    slave_error: Cell<bool>,
    slaves: Cell<usize>,
    pub(super) notify: Rc<event::Notify>,
}
pub(super) struct End {
    pub(super) pair: Rc<Pair>,
    master: bool,
    path: bool,
}

impl Pair {
    fn new(id: usize, number: u32) -> Self {
        let mut line = Terminal::default();
        line.session = 0;
        line.foreground = 0;
        line.window = [0; 8];
        Self {
            id,
            number,
            line: RefCell::new(line),
            locked: Cell::new(true),
            packet: Cell::new(false),
            status: Cell::new(0),
            alive: Cell::new(true),
            opened: Cell::new(false),
            slave_error: Cell::new(false),
            slaves: Cell::new(0),
            notify: Rc::default(),
        }
    }
    fn closed(&self) -> bool {
        self.opened.get() && self.slaves.get() == 0
    }
    fn packet_status(&self, value: u8) {
        if self.packet.get() && value != 0 {
            let old = self.status.get();
            self.status
                .set((if value & 12 != 0 { old & !12 } else { old }) | value);
            let mut line = self.line.borrow_mut();
            line.output_epoch = line.output_epoch.wrapping_add(1);
        }
    }
    fn hangup(&self) {
        let (session, group) = {
            let mut line = self.line.borrow_mut();
            (
                core::mem::take(&mut line.session),
                core::mem::take(&mut line.foreground),
            )
        };
        if session != 0 {
            family::terminal_signal(session, group, 1);
            family::terminal_signal(session, group, 18);
        }
    }
}
impl End {
    pub(super) fn tty_index(&self) -> Option<u32> {
        self.master.then_some(self.pair.number)
    }
}
impl Drop for End {
    fn drop(&mut self) {
        if self.path {
            return;
        }
        let p = &self.pair;
        if self.master {
            p.alive.set(false);
            p.hangup();
            let mut line = p.line.borrow_mut();
            line.flush_input();
            line.eof = true;
        } else {
            p.slaves.set(p.slaves.get() - 1);
            if p.slaves.get() != 0 {
                return;
            }
            p.line.borrow_mut().flow_stopped = false;
        }
        p.notify.wake();
    }
}

impl Files {
    fn controller(&self, session: u32) -> Option<Rc<Pair>> {
        self.controllers
            .get(&session)?
            .upgrade()
            .filter(|p| p.alive.get() && p.line.borrow().session == session)
    }
    fn acquire(&mut self, p: &Rc<Pair>) -> Result<(), u32> {
        let (group, sid) = family::ids();
        if sid != schedule::current().tgid || sid == 1 && self.tty.is_some() {
            return Err(1);
        }
        if let Some(old) = self.controller(sid) {
            return if Rc::ptr_eq(&old, p) { Ok(()) } else { Err(1) };
        }
        let mut line = p.line.borrow_mut();
        if line.session != 0 {
            return Err(1);
        }
        line.session = sid;
        line.foreground = group;
        self.controllers.insert(sid, Rc::downgrade(p));
        Ok(())
    }
    fn slave_end(&mut self, p: Rc<Pair>, flags: u32, alias: bool) -> Result<End, u32> {
        let path = flags & O_PATH != 0;
        if !path {
            if !p.alive.get() {
                return Err(5);
            }
            // A failed open of a locked slave leaves TTY_IO_ERROR set
            // on that tty until a successful open. Locking alone does not.
            if p.locked.get() && !alias {
                p.slave_error.set(true);
                p.notify.wake();
                return Err(5);
            }
            p.slave_error.set(false);
            if flags & O_NOCTTY == 0 && !alias && flags & 3 != 1 {
                let _ = self.acquire(&p);
            }
            p.opened.set(true);
            p.slaves.set(p.slaves.get() + 1);
            p.notify.wake();
        }
        Ok(End {
            pair: p,
            master: false,
            path,
        })
    }
    pub(super) fn pty_open(&mut self, id: usize, flags: u32) -> Result<(usize, Option<End>), u32> {
        let node = self.root.node(id);
        let path = flags & O_PATH != 0;
        if !path && node.name == b"/dev/tty" {
            if let Some(p) = self.controller(family::ids().1) {
                return Ok((p.id, Some(self.slave_end(p, flags, true)?)));
            }
            if !self.terminal(id) || family::ids().1 != 1 {
                return Err(6);
            }
        }
        let id = if !path && node.name == b"/dev/ptmx" && self.root.mounted(id).is_some() {
            self.root.dev_pts(id)?
        } else {
            id
        };
        let Some(pts) = self.root.pts(id) else {
            return Ok((id, None));
        };
        if pts.is_ptmx(id) {
            if path {
                return Ok((id, None));
            }
            if self.root.mounted(id).unwrap().flags & MS_NODEV != 0 {
                return Err(13);
            }
            let pair = self.root.pts_mut(id).unwrap().allocate()?;
            Ok((
                id,
                Some(End {
                    pair,
                    master: true,
                    path: false,
                }),
            ))
        } else {
            let p = pts.slave(id)?;
            Ok((id, Some(self.slave_end(p, flags, false)?)))
        }
    }
    fn peer(&mut self, p: &Rc<Pair>, flags: u32) -> ResultCode {
        let fd = self.table.available(0, process::nofile()).ok_or(24u32)?;
        if flags
            & !(3 | O_NOCTTY | trames_kernel::files::status::O_NONBLOCK | O_CLOEXEC | O_LARGEFILE)
            != 0
        {
            return Err(22);
        }
        if self.root.mounted(p.id).unwrap().flags & MS_NODEV != 0 {
            return Err(13);
        }
        let want = match flags & 3 {
            0 => 4,
            1 => 2,
            _ => 6,
        };
        process::access(self.root.node(p.id).inode(), want)?;
        let end = self.slave_end(p.clone(), flags, false)?;
        let mut slot = self.node_slot(p.id, flags | O_LARGEFILE, Some(end));
        self.hub.open(&self.root, &mut slot);
        self.table.insert(fd, slot);
        Ok(fd.into())
    }
    pub(super) fn node_slot(&self, id: usize, flags: u32, end: Option<End>) -> Slot {
        let mut slot = Slot::new(Object::Node(id), flags & !O_NOCTTY);
        let open = Rc::get_mut(&mut slot.open).unwrap();
        open._pin = self.root.pin(id);
        open.pty = end;
        slot
    }
}

pub(crate) fn retire(pid: u32) {
    let mut owner = FILES.0.borrow_mut();
    if let Some(p) = owner
        .as_mut()
        .and_then(|f| f.controllers.remove(&pid))
        .and_then(|w| w.upgrade())
    {
        if p.line.borrow().session == pid {
            p.hangup();
        }
    }
}
