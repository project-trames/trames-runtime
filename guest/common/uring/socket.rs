// SPDX-License-Identifier: GPL-3.0-or-later
//! Connection-oriented SQEs retain the original endpoint across retries.
//! Address import happens before issue. Accept owns the dequeued endpoint
//! until its optional peer address and fd have both been delivered.
use super::*;
use alloc::vec::Vec;
use trames_kernel::files::{
    iovec::Input,
    uring::{resources::Import, UringSqe},
};
use transfer::Step;

pub(super) struct Control {
    cwd: crate::root::TaskRoot,
    address: Vec<u8>,
    connecting: bool,
    pub other: Option<Rc<event::Notify>>,
    pub binding: Option<unix::Binding>,
    publishing: bool,
    accepted: Option<Accepted>,
}
struct Accepted {
    endpoint: Rc<unix::Socket>,
    ticket: Option<Reservation<1>>,
    length: Input<4>,
    peer: Vec<u8>,
}

impl Control {
    pub fn new(files: &Files) -> Self {
        Self {
            cwd: files.root.pin_root(files.cwd),
            address: Vec::new(),
            connecting: false,
            other: None,
            binding: None,
            publishing: false,
            accepted: None,
        }
    }
    pub fn import(
        &mut self,
        s: &UringSqe,
        copy: impl FnMut(u64, &mut [u8]) -> Import<()>,
    ) -> Import<()> {
        if matches!(s.opcode(), 16 | 56) {
            s.import_address(&mut self.address, copy)?;
        }
        Ok(())
    }
    pub fn cancel(&mut self, files: &mut Files, task: usize) {
        if let Some(ticket) = self.accepted.take().and_then(|a| a.ticket) {
            files.table.issuing(task).cancel(ticket);
        }
    }
    pub fn issue(
        &mut self,
        files: &mut Files,
        ring: &Ring,
        open: &Description,
        s: &UringSqe,
        reply: Option<ResultCode>,
    ) -> Step {
        self.other = None;
        if let Some(Err(e)) = reply {
            self.cancel(files, crate::schedule::slot());
            return Step::Ready(Err(e));
        }
        if self.publishing {
            return Step::Ready(Ok(0));
        }
        let result = self.run(files, ring, open, s);
        if files.root.query_needed() {
            return match files.root.submit_query() {
                Ok(true) => Step::Wait,
                Ok(false) => Step::Write,
                Err(e) => Step::Ready(Err(e)),
            };
        }
        match result {
            Ok(step) => step,
            Err(e) => {
                self.cancel(files, crate::schedule::slot());
                Step::Ready(Err(e))
            }
        }
    }
    fn run(
        &mut self,
        files: &mut Files,
        ring: &Ring,
        open: &Description,
        s: &UringSqe,
    ) -> Result<Step, u32> {
        let (n, a) = s.socket_call().map_err(|e| e.0)?;
        let socket = open.socket()?;
        let cwd = files.root.root_id(&self.cwd);
        Ok(match n {
            200 => match files.bind_name(socket, &self.address, cwd)? {
                unix::Bind::Busy => Step::Wait,
                unix::Bind::Ready => Step::Ready(Ok(0)),
                unix::Bind::Store(binding) => {
                    self.binding = Some(binding);
                    self.publishing = true;
                    Step::Write
                }
            },
            203 => Step::Ready(socket.connect_ring(
                files,
                &self.address,
                cwd,
                &mut self.connecting,
                &mut self.other,
            )),
            201 | 210 => Step::Ready(socket.control(files, n, a)),
            242 => self.accept(files, ring, s, socket)?,
            _ => unreachable!(),
        })
    }
    fn accept(
        &mut self,
        files: &mut Files,
        ring: &Ring,
        s: &UringSqe,
        socket: &Rc<unix::Socket>,
    ) -> Result<Step, u32> {
        let status = unix::flags(s.op_flags())?;
        if self.accepted.is_none() {
            sysctl::admit(1)?;
            let ticket = if s.file_index() == 0 {
                Some(files.table.reserve::<1>(process::nofile())?)
            } else {
                None
            };
            let endpoint = match socket.dequeue(files) {
                Ok(endpoint) => endpoint,
                Err(e) => {
                    if let Some(ticket) = ticket {
                        files.table.cancel(ticket);
                    }
                    return Err(e);
                }
            };
            self.accepted = Some(Accepted {
                endpoint,
                ticket,
                length: Default::default(),
                peer: Vec::new(),
            });
            if s.address() != 0 {
                let accepted = self.accepted.as_mut().unwrap();
                accepted.peer = accepted.endpoint.peer_name()?;
            }
        }
        if s.address() != 0 {
            let a = self.accepted.as_mut().unwrap();
            let mut page = None;
            let length = a.length.read(s.offset(), |at, out| {
                page = vectors::pending_range(&files.root, at, out.len(), false);
                if page.is_some() {
                    return Err(trames_kernel::files::Errno(11));
                }
                memory::read(at, out).map_err(trames_kernel::files::Errno)
            });
            if let Some(page) = page {
                return Ok(Step::Page(page));
            }
            let maximum = i32::from_le_bytes(length.map_err(|e| e.0)?);
            if maximum < 0 {
                return Err(22);
            }
            let size = a.peer.len().min(maximum as usize);
            for (at, n) in [(s.address(), size), (s.offset(), 4)] {
                if n != 0 {
                    if let Some(page) = vectors::pending_range(&files.root, at, n, true) {
                        return Ok(Step::Page(page));
                    }
                }
            }
            if size != 0 {
                memory::store(s.address(), &a.peer[..size])?;
            }
            memory::store(s.offset(), &(a.peer.len() as u32).to_le_bytes())?;
        }
        let a = self.accepted.take().unwrap();
        let slot = a.endpoint.accepted(status);
        Ok(Step::Ready(if let Some(ticket) = a.ticket {
            Ok(files.table.publish(ticket, [slot])[0] as u64)
        } else {
            ring.install(s.file_index(), slot)
        }))
    }
}
