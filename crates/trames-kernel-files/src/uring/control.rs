// SPDX-License-Identifier: GPL-3.0-or-later
//! One task owns an update stream. No table borrow or memory view survives
//! a wait. The output cursor retains the original ring file until publication.
use super::{
    registered::{operation, CloneBuffers, RingFiles, Update},
    resources::{Failure, Import},
    Errno, Result,
};

pub trait Access {
    type File: Clone;
    fn read(&mut self, at: u64, bytes: &mut [u8]) -> Import<()>;
    fn write(&mut self, at: u64, bytes: &[u8]) -> Import<()>;
    fn binding(&self, fd: u32) -> Result<Self::File>;
    fn slots<R>(&self, f: impl FnOnce(&mut RingFiles<Self::File>) -> R) -> Option<R>;
    fn occupied(&self) -> bool;
    fn clone_buffers(&self, from: &Self::File, spec: &CloneBuffers) -> Result<u64>;
}

pub struct Control<F> {
    op: u32,
    address: u64,
    count: u32,
    done: u32,
    bytes: [u8; 32],
    copied: usize,
    pending: Option<(u32, F)>,
}
impl<F: Clone> Control<F> {
    pub fn new(args: [u64; 6]) -> Option<Self> {
        let op = operation(args[1]);
        matches!(op, 20 | 21 | 30).then_some(Self {
            op,
            address: args[2],
            count: args[3] as u32,
            done: 0,
            bytes: [0; 32],
            copied: 0,
            pending: None,
        })
    }
    pub fn creates_table(&self) -> bool {
        self.op == 20 && Update::count(self.count).is_ok()
    }
    pub fn failure(&self, e: Errno) -> Result<u64> {
        if self.done == 0 {
            Err(e)
        } else {
            Ok(self.done.into())
        }
    }
    pub fn progress(&mut self, access: &mut impl Access<File = F>) -> Import<u64> {
        match self.run(access) {
            Err(Failure::Error(e)) => self.failure(e).map_err(Into::into),
            result => result,
        }
    }
    fn copy(&mut self, a: &mut impl Access<File = F>, size: usize) -> Import<()> {
        let base = self
            .address
            .checked_add(16 * u64::from(self.done))
            .ok_or(Errno(14))?;
        while self.copied < size {
            let at = base.checked_add(self.copied as u64).ok_or(Errno(14))?;
            let end = size.min(self.copied + 4096 - (at as usize & 4095));
            let part = &mut self.bytes[self.copied..end];
            if self.pending.is_some() {
                a.write(at, part)?;
            } else {
                a.read(at, part)?;
            }
            self.copied = end;
        }
        self.copied = 0;
        Ok(())
    }
    fn run(&mut self, a: &mut impl Access<File = F>) -> Import<u64> {
        if self.op == 30 {
            if self.count != 1 || self.address == 0 {
                return Err(Errno(22).into());
            }
            self.copy(a, 32)?;
            let spec = CloneBuffers::decode(&self.bytes, a.occupied())?;
            let file = if spec.registered {
                a.slots(|s| s.lookup(spec.source).cloned())
                    .ok_or(Errno(22))??
            } else {
                a.binding(spec.source)?
            };
            return Ok(a.clone_buffers(&file, &spec)?);
        }
        let count = Update::count(self.count)?;
        if a.slots(|_| ()).is_none() {
            // Unregister on a task without a ring context ignores the
            // user pointer. A valid registration always creates a table.
            return if self.op == 21 {
                Ok(0)
            } else {
                Err(Errno(12).into())
            };
        }
        while self.done < count {
            if self.pending.is_none() {
                self.copy(a, 16)?;
                let update = Update::decode(self.bytes[..16].try_into().unwrap(), self.op == 21)?;
                if self.op == 21 {
                    let old = a.slots(|slots| slots.remove(update.index));
                    drop(old);
                } else {
                    let file = a.binding(update.fd)?;
                    let index = a
                        .slots(|slots| slots.vacancy(update.index))
                        .ok_or(Errno(22))??;
                    self.bytes[..4].copy_from_slice(&index.to_le_bytes());
                    self.pending = Some((index, file));
                }
            }
            if self.pending.is_some() {
                self.copy(a, 16)?;
                let (index, file) = self.pending.take().unwrap();
                a.slots(|slots| slots.install(index, file))
                    .ok_or(Errno(22))?;
            }
            self.done += 1;
        }
        Ok(self.done.into())
    }
}
