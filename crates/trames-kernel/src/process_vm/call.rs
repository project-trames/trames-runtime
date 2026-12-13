// SPDX-License-Identifier: GPL-3.0-or-later
//! One admitted process_vm or ptrace word operation. No CPU view, temporary
//! page or executor borrow is retained while the call is parked.
use super::{Errno, Failure, Import, Local, Remote, Target, PAGE_SIZE};
use crate::user_access::UserMemory;
use alloc::boxed::Box;
use core::ops::ControlFlow::{self, Break, Continue};

/// A deployment lends a temporary page only while servicing a local copy.
pub trait Scratch {
    fn with_page<R>(&mut self, copy: impl FnOnce(&mut [u8; PAGE_SIZE as usize]) -> R) -> R;
}
impl Scratch for [u8; PAGE_SIZE as usize] {
    fn with_page<R>(&mut self, copy: impl FnOnce(&mut Self) -> R) -> R {
        copy(self)
    }
}

type Admission<T> = Box<dyn FnOnce() -> Result<Option<T>, Errno> + Send + Sync>;
enum Stage<T: Target> {
    Import(Import, Option<Admission<T>>),
    Local(Local),
    Remote(Remote<T>),
}
enum Prepared<T: Target> {
    Done(Result<u64, Errno>),
    Page(T::Page),
    Run(Stage<T>),
}
pub struct Call<T: Target> {
    stage: Stage<T>,
    page: Option<T::Page>,
}
impl<T: Target> Call<T> {
    pub fn page(&self) -> Option<&T::Page> {
        self.page.as_ref()
    }
    pub fn request(&self) -> Option<&T::Request> {
        match &self.stage {
            Stage::Remote(copy) => copy.request(),
            _ => None,
        }
    }

    fn prepare(
        input: &mut Import,
        memory: &mut impl UserMemory<Fault = T::Page>,
        admit: &mut Option<impl FnOnce() -> Result<Option<T>, Errno>>,
    ) -> Prepared<T> {
        let transfer = match input.progress(|at, bytes| memory.load(at, bytes)) {
            Ok(Some(transfer)) => transfer,
            Ok(None) => return Prepared::Done(Ok(0)),
            Err(Failure::Error(code)) => return Prepared::Done(Err(Errno(code))),
            Err(Failure::Page(wait)) => return Prepared::Page(wait),
        };
        match admit.take().expect("one target lookup")() {
            Ok(None) => Prepared::Run(Stage::Local(Local::new(transfer))),
            Ok(Some(peer)) => Prepared::Run(Stage::Remote(Remote::new(transfer, peer))),
            Err(error) => Prepared::Done(Err(error)),
        }
    }

    /// Finish empty and local operations before allocating a wake source.
    /// A deferred lookup is boxed only when the vector import itself faults.
    pub fn start(
        number: u32,
        args: [u64; 6],
        memory: &mut impl UserMemory<Fault = T::Page>,
        scratch: &mut impl Scratch,
        admit: impl FnOnce() -> Result<Option<T>, Errno> + Send + Sync + 'static,
    ) -> ControlFlow<Result<u64, Errno>, Self> {
        let mut input = Import::new(number, args);
        let mut admit = Some(admit);
        let mut stage = match Self::prepare(&mut input, memory, &mut admit) {
            Prepared::Run(stage) => stage,
            Prepared::Done(result) => return Break(result),
            Prepared::Page(wait) => {
                return Continue(Self {
                    stage: Stage::Import(input, Some(Box::new(admit.unwrap()))),
                    page: Some(wait),
                })
            }
        };
        let page = if let Stage::Local(local) = &mut stage {
            match scratch.with_page(|page| local.progress(memory, page)) {
                Ok(result) => return Break(result),
                Err(wait) => Some(wait),
            }
        } else {
            None
        };
        Continue(Self { stage, page })
    }

    /// Resume only once the previously reported page is ready. A continuation
    /// without a page either needs its first submission or awaits a peer.
    pub fn resume(
        &mut self,
        memory: &mut impl UserMemory<Fault = T::Page>,
        scratch: &mut impl Scratch,
        signal: &T::Signal,
    ) -> ControlFlow<Result<u64, Errno>> {
        self.page = None;
        if let Stage::Import(input, admit) = &mut self.stage {
            match Self::prepare(input, memory, admit) {
                Prepared::Run(stage) => self.stage = stage,
                Prepared::Done(result) => return Break(result),
                Prepared::Page(wait) => {
                    self.page = Some(wait);
                    return Continue(());
                }
            }
        }
        match &mut self.stage {
            Stage::Local(local) => match scratch.with_page(|page| local.progress(memory, page)) {
                Ok(result) => return Break(result),
                Err(wait) => self.page = Some(wait),
            },
            Stage::Remote(remote) => match remote.progress(memory, signal) {
                Ok(Some(value)) => return Break(Ok(value)),
                Ok(None) => {}
                Err(Failure::Error(code)) => return Break(Err(Errno(code))),
                Err(Failure::Page(wait)) => self.page = Some(wait),
            },
            Stage::Import(..) => unreachable!(),
        }
        Continue(())
    }
}
