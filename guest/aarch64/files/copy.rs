// SPDX-License-Identifier: GPL-3.0-or-later
//! File-to-file copy_file_range and sendfile. A storage completion can
//! interrupt a different address space. It only commits the kernel cursors.
//! Explicit offset writeback runs after reactivating the issuing task.
use super::{
    transfer::{post_file, Step},
    *,
};
use crate::root::BLOCK_SIZE;
use trames_kernel::files::io::{self, Error};

struct Endpoint {
    open: Rc<Description>,
    id: usize,
    pointer: u64,
    offset: u64,
}

impl Endpoint {
    fn new(open: &Rc<Description>, pointer: u64) -> Self {
        Self {
            open: open.clone(),
            id: 0,
            pointer,
            offset: 0,
        }
    }
    fn import(&mut self) -> Result<(), u32> {
        if self.pointer != 0 {
            let mut bytes = [0; 8];
            memory::read(self.pointer, &mut bytes)?;
            self.offset = u64::from_le_bytes(bytes);
        } else {
            self.refresh();
        }
        Ok(())
    }
    fn resolve(&mut self, root: &Root, range: bool) -> Result<(), u32> {
        let Object::Node(id) = self.open.object else {
            return Err(if !range && self.pointer != 0 { 29 } else { 22 });
        };
        match root.node(id).kind() {
            FILE => self.id = id,
            DIR if range => return Err(21),
            _ => return Err(22),
        }
        Ok(())
    }
    fn implicit(&self, open: &Rc<Description>) -> bool {
        self.pointer == 0 && Rc::ptr_eq(&self.open, open)
    }
    fn refresh(&mut self) {
        if self.pointer == 0 {
            self.offset = self.open.pos.borrow().value;
        }
    }
    fn advance(&mut self, n: u64) {
        self.offset += n;
        if self.pointer == 0 {
            self.open.pos.borrow_mut().value = self.offset;
        }
    }
    fn publish(&self) -> Result<(), u32> {
        if self.pointer != 0 {
            memory::store(self.pointer, &self.offset.to_le_bytes())?;
        }
        Ok(())
    }
}

fn errno(e: Error) -> u32 {
    match e {
        Error::BadAccess => 9,
        Error::Invalid => 22,
        Error::Overflow => 75,
        Error::FileTooLarge | Error::SizeLimit => 27,
    }
}

enum Phase {
    Import(u32),
    Data,
    Write(usize),
    Finish(ResultCode),
    Sync,
    Publish(ResultCode),
}

pub(super) struct Copy {
    input: Endpoint,
    output: Endpoint,
    range: bool,
    same: bool,
    remaining: u64,
    done: u64,
    phase: Phase,
}

impl Copy {
    pub fn new(files: &Files, n: u32, a: [u64; 6]) -> Result<Self, u32> {
        let range = n == 285;
        let args = io::CopyArgs::decode(n, a);
        let source = &files.slot(args.input)?.open;
        let target = &files.slot(args.output)?.open;
        if source.flags.path_only() || target.flags.path_only() {
            return Err(9);
        }
        Ok(Self {
            input: Endpoint::new(source, args.from),
            output: Endpoint::new(target, args.to),
            range,
            same: false,
            remaining: args.count,
            done: 0,
            phase: Phase::Import(args.flags),
        })
    }
    fn admit(&mut self, files: &Files, flags: u32) -> Result<(), u32> {
        self.input.import()?;
        self.output.import()?;
        if flags != 0 {
            return Err(22);
        }
        self.input.resolve(&files.root, self.range)?;
        self.output.resolve(&files.root, self.range)?;
        let mode = if self.range {
            io::Transfer::CopyRange
        } else {
            io::Transfer::SendfileOrSplice
        };
        mode.check(self.input.open.flags.get(), self.output.open.flags.get())
            .map_err(errno)?;
        let src = self.input.id;
        let dst = self.output.id;
        let same_device = files.device(src) == files.device(dst);
        if self.range && !same_device {
            return Err(18);
        }
        if !files.root.writable(dst) || files.root.read_only(dst) {
            return Err(30);
        }
        self.same = same_device && files.root.number(src) == files.root.number(dst);
        self.remaining = self.length(&files.root)?.min(vectors::MAX as u64);
        Ok(())
    }

    fn length(&self, root: &Root) -> Result<u64, u32> {
        let from = self.input.offset;
        let to = self.output.offset;
        let size = root.length(self.input.id) as u64;
        // The boot profile fixes RLIMIT_FSIZE at RLIM_INFINITY.
        if self.range {
            io::copy_length(from, to, self.remaining, size, u64::MAX, self.same).map_err(errno)
        } else {
            io::check_range(from, self.remaining).map_err(errno)?;
            let count = self.remaining.min(vectors::MAX as u64);
            io::check_range(to, count).map_err(errno)?;
            Ok(count.min(size.saturating_sub(from)))
        }
    }
    pub fn shares(&self, open: &Rc<Description>) -> bool {
        self.input.implicit(open) || self.output.implicit(open)
    }
    pub fn fail(&mut self, error: u32) {
        self.phase = Phase::Finish(if self.done == 0 {
            Err(error)
        } else {
            Ok(self.done)
        });
    }
    pub fn complete(&mut self, result: Result<usize, u32>) {
        match (&self.phase, result) {
            (Phase::Sync, r) => self.phase = Phase::Publish(r.map(|_| self.done)),
            (Phase::Publish(_), Err(e)) => self.phase = Phase::Publish(Err(e)),
            (_, Err(e)) => self.fail(e),
            (Phase::Data, Ok(_)) => {} // cold block loaded, no bytes accepted yet
            (Phase::Write(posted), Ok(n)) => {
                self.input.advance(n as u64);
                self.output.advance(n as u64);
                self.done += n as u64;
                self.remaining -= n as u64;
                self.phase = if n < *posted || self.remaining == 0 {
                    Phase::Finish(Ok(self.done))
                } else {
                    Phase::Data
                };
            }
            _ => unreachable!(),
        }
    }

    #[inline(never)]
    fn post(&mut self, root: &mut Root, count: usize) -> Result<Option<Step>, u32> {
        if count == 0 {
            self.phase = Phase::Finish(Ok(self.done));
            return Ok(None);
        }
        let pos = self.input.offset as usize;
        let Some(data) = root.range(self.input.id, pos) else {
            return Ok(Some(Step::Read(self.input.id, pos)));
        };
        // Never retain a cache borrow while updating a possibly aliasing
        // destination. The provider copies this snapshot before parking.
        let mut payload = [0; BLOCK_SIZE];
        let n = count.min(data.len()).min(BLOCK_SIZE);
        if n == 0 {
            self.phase = Phase::Finish(Ok(self.done));
            return Ok(None);
        }
        payload[..n].copy_from_slice(&data[..n]);
        let accepted = post_file(root, self.output.id, self.output.offset, &payload[..n])?;
        self.phase = Phase::Write(n);
        if let Some(written) = accepted {
            self.complete(Ok(written));
            Ok(None)
        } else {
            Ok(Some(Step::Write))
        }
    }

    pub fn drive(&mut self, files: &mut Files) -> Step {
        // Pin both descriptions before faulting in the offset words.
        // A sibling can close and reuse either fd during a cold read.
        if let Phase::Import(flags) = self.phase {
            for p in [self.input.pointer, self.output.pointer] {
                if p != 0 {
                    if let Some(page) = vectors::pending_range(&files.root, p, 8, false) {
                        return Step::Page(page);
                    }
                }
            }
            if let Err(e) = self.admit(files, flags) {
                return Step::Ready(Err(e));
            }
            self.phase = Phase::Data;
        }
        let root = &mut files.root;
        loop {
            match self.phase {
                Phase::Data => {
                    if self.remaining == 0 {
                        self.phase = Phase::Finish(Ok(self.done));
                        continue;
                    }
                    if root.pending() && root.ram(self.output.id).is_none() {
                        return Step::Wait;
                    }
                    // Other tasks can seek or truncate between two grants.
                    // Recheck alias overlap against the current positions.
                    self.input.refresh();
                    self.output.refresh();
                    match self.length(root).and_then(|n| self.post(root, n as usize)) {
                        Ok(Some(step)) => return step,
                        Ok(None) => {}
                        Err(e) => self.fail(e),
                    }
                }
                Phase::Finish(result) => {
                    self.phase = Phase::Publish(result);
                    if self.done != 0 {
                        self.input.open.accessed();
                        self.output.open.modified();
                        let flags = self.output.open.flags.get();
                        if flags & 0x1000 != 0 && root.ram(self.output.id).is_none() {
                            self.phase = Phase::Sync;
                        }
                    }
                }
                Phase::Sync => {
                    if root.pending() {
                        return Step::Wait;
                    }
                    let data_only = self.output.open.flags.get() & 0x100000 == 0;
                    match root.flush(self.output.id, data_only) {
                        Ok(()) => return Step::Write,
                        Err(e) => self.phase = Phase::Publish(Err(e)),
                    }
                }
                Phase::Publish(result) => {
                    if !matches!(result, Ok(n) if n != 0) {
                        return Step::Ready(result);
                    }
                    for p in [self.input.pointer, self.output.pointer] {
                        if p != 0 {
                            if let Some(page) = vectors::pending_range(root, p, 8, true) {
                                return Step::Page(page);
                            }
                        }
                    }
                    // Linux attempts both stores even when the first fails.
                    let from = self.input.publish();
                    let to = self.output.publish();
                    return Step::Ready(from.and(to).and(result));
                }
                Phase::Import(_) | Phase::Write(_) => unreachable!(),
            }
        }
    }
}
