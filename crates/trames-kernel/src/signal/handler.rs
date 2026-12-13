// SPDX-License-Identifier: GPL-3.0-or-later
//! An accepted handler owns the signal, original layout and copy cursor.
//! Complete rseq (including all TLS stores) before exposing frame bytes.
use super::{aarch64, x86_64};
use crate::{
    files::Errno,
    rseq::{Resume, RseqFor},
    sync::ShortLocks,
    user_access::{Failure, UserMemory, PAGE_SIZE},
};

pub trait HandlerFrame {
    fn redirect(&mut self, pc: u64);
    fn write<M: UserMemory>(&mut self, limit: u64, memory: &mut M)
        -> Result<(), Failure<M::Fault>>;
}

impl<L> HandlerFrame for aarch64::Encoded<L> {
    fn redirect(&mut self, pc: u64) {
        self.interrupted_pc(pc);
    }
    fn write<M: UserMemory>(
        &mut self,
        limit: u64,
        memory: &mut M,
    ) -> Result<(), Failure<M::Fault>> {
        self.copy_out(limit, |at, bytes| memory.store(at, bytes))
    }
}
impl<L> HandlerFrame for x86_64::Encoded<L> {
    fn redirect(&mut self, pc: u64) {
        self.interrupted_pc(pc);
    }
    fn write<M: UserMemory>(&mut self, _: u64, memory: &mut M) -> Result<(), Failure<M::Fault>> {
        self.copy_out(|at, bytes| memory.store(at, bytes))
    }
}

pub struct HandlerEntry<T> {
    signal: u32,
    limit: u64,
    rseq: Option<Resume>,
    interrupted_pc: Option<u64>,
    prepared: Option<Result<T, Errno>>,
}
impl<T: HandlerFrame> HandlerEntry<T> {
    pub fn new(signal: u32, limit: u64, rseq: Option<Resume>, prepared: Result<T, Errno>) -> Self {
        Self {
            signal,
            limit,
            rseq,
            interrupted_pc: None,
            prepared: Some(prepared),
        }
    }
    pub fn signal(&self) -> u32 {
        self.signal
    }
    pub fn interrupted_pc(&self) -> Option<u64> {
        self.interrupted_pc
    }
    /// Only a page wait is resumable. The completed frame moves to the
    /// caller exactly once, after every fragment has been written.
    pub fn advance<M: UserMemory>(
        &mut self,
        task: &RseqFor<impl ShortLocks>,
        memory: &mut M,
    ) -> Result<T, Failure<M::Fault>> {
        let prepared = self.prepared.as_mut().expect("accepted frame");
        if let Some(rseq) = &mut self.rseq {
            let result = rseq.advance(task, memory);
            self.interrupted_pc = Some(rseq.pc());
            let pc = result?;
            if let Ok(frame) = prepared {
                frame.redirect(pc);
            }
            self.rseq = None;
        }
        // Even a rejected layout must report rseq's original abort PC.
        let frame = prepared.as_mut().map_err(|error| Failure::Error(error.0))?;
        frame.write(self.limit, memory)?;
        self.prepared
            .take()
            .unwrap()
            .map_err(|e| Failure::Error(e.0))
    }
}

// ARM64 allocates by checked subtraction from the stack top, aligning
// down. amd64 validates the full range. In both cases base + len fits.
pub(super) fn copy_out<E>(
    base: u64,
    bytes: &[u8],
    copied: &mut usize,
    mut store: impl FnMut(u64, &[u8]) -> Result<(), E>,
) -> Result<(), E> {
    while *copied < bytes.len() {
        let at = base + *copied as u64;
        let count = (bytes.len() - *copied).min((PAGE_SIZE - at % PAGE_SIZE) as usize);
        store(at, &bytes[*copied..*copied + count])?;
        *copied += count;
    }
    Ok(())
}
