// SPDX-License-Identifier: GPL-3.0-or-later
//! A single admitted target owns all requests for this operation.
use super::{Buffer, Errno, Failure, Span, Transfer};
use crate::user_access::UserMemory;
use alloc::{vec, vec::Vec};

pub enum Payload {
    Word([u8; 8]),
    Bytes(Vec<u8>),
}

pub trait Target {
    const WINDOW: usize;
    type Request;
    type Signal;
    type Page;

    fn submit(
        &self,
        address: u64,
        write: bool,
        payload: Payload,
        signal: &Self::Signal,
    ) -> Result<Self::Request, Errno>;

    /// Pending without a page means the original request will notify its executor.
    fn progress(&self, request: &Self::Request) -> Result<Option<Vec<u8>>, Failure<Self::Page>>;
}

pub struct Remote<T: Target> {
    transfer: Transfer,
    target: T,
    stage: Stage<T::Request>,
}
enum Stage<R> {
    Ready,
    Pending(R, Span),
    Input(Buffer),
    Output(Buffer),
}

impl<T: Target> Remote<T> {
    pub fn new(transfer: Transfer, target: T) -> Self {
        assert!(T::WINDOW > 0);
        Self {
            transfer,
            target,
            stage: Stage::Ready,
        }
    }

    pub fn request(&self) -> Option<&T::Request> {
        match &self.stage {
            Stage::Pending(request, _) => Some(request),
            _ => None,
        }
    }

    /// A remote submission always yields to its provider. A pending page
    /// preserves both cursors and the exact input or output fragment.
    pub fn progress(
        &mut self,
        memory: &mut impl UserMemory<Fault = T::Page>,
        signal: &T::Signal,
    ) -> Result<Option<u64>, Failure<T::Page>> {
        match self.step(memory, signal) {
            Err(Failure::Error(code)) => self
                .transfer
                .failure(Errno(code))
                .map(Some)
                .map_err(|error| Failure::Error(error.0)),
            other => other,
        }
    }

    fn step(
        &mut self,
        memory: &mut impl UserMemory<Fault = T::Page>,
        signal: &T::Signal,
    ) -> Result<Option<u64>, Failure<T::Page>> {
        let error = |e: Errno| Failure::Error(e.0);
        let write = self.transfer.write();
        let word = self.transfer.word();
        loop {
            match &mut self.stage {
                Stage::Pending(request, part) => {
                    let bytes = match self.target.progress(request) {
                        Ok(Some(data)) => data,
                        Ok(None) => return Ok(None),
                        Err(Failure::Error(14)) if word => return Err(Failure::Error(5)),
                        Err(failure) => return Err(failure),
                    };
                    if bytes.len() > part.len || word && bytes.len() != 8 {
                        return Err(Failure::Error(5));
                    }
                    if !write {
                        self.stage = Stage::Output(Buffer::new(*part, bytes));
                        continue;
                    }
                    if let Some(result) = self.transfer.accept(*part, bytes.len()).map_err(error)? {
                        return Ok(Some(result));
                    }
                    self.stage = Stage::Ready;
                }
                Stage::Input(buffer) | Stage::Output(buffer) => {
                    let count = buffer
                        .progress(|at, bytes| {
                            if write {
                                memory.load(at, bytes)
                            } else {
                                memory.store(at, bytes)
                            }
                        })
                        .map_err(Failure::Page)?;
                    let part = buffer.part();
                    if !write {
                        if word && count != 8 {
                            return Err(Failure::Error(14));
                        }
                        if let Some(result) = self.transfer.accept(part, count).map_err(error)? {
                            return Ok(Some(result));
                        }
                        self.stage = Stage::Ready;
                        continue;
                    }
                    if count == 0 {
                        return Err(Failure::Error(14));
                    }
                    let Stage::Input(input) = core::mem::replace(&mut self.stage, Stage::Ready)
                    else {
                        unreachable!()
                    };
                    let request = self
                        .target
                        .submit(
                            part.remote,
                            true,
                            Payload::Bytes(input.into_prefix()),
                            signal,
                        )
                        .map_err(error)?;
                    self.stage = Stage::Pending(request, part);
                    return Ok(None);
                }
                Stage::Ready => {
                    let Some(part) = self.transfer.span(T::WINDOW, false).map_err(error)? else {
                        return Ok(Some(self.transfer.copied()));
                    };
                    let request = if word {
                        let data = if write {
                            part.local.to_le_bytes()
                        } else {
                            [0; 8]
                        };
                        self.target
                            .submit(part.remote, write, Payload::Word(data), signal)
                    } else if write {
                        self.stage = Stage::Input(Buffer::new(part, vec![0; part.len]));
                        continue;
                    } else {
                        self.target.submit(
                            part.remote,
                            false,
                            Payload::Bytes(vec![0; part.len]),
                            signal,
                        )
                    }
                    .map_err(error)?;
                    self.stage = Stage::Pending(request, part);
                    return Ok(None);
                }
            }
        }
    }
}
