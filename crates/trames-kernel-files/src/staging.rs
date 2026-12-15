// SPDX-License-Identifier: GPL-3.0-or-later
//! Import and conditional save share one unpublished file and stream position.
//! Progress, including a prefix consumed before a resource wait, belongs to
//! the accepted operation. The deployment owns the actual resource calls.
use crate::Errno;
use alloc::{boxed::Box, vec};
type Result<T> = core::result::Result<T, Errno>;

pub struct Pending<W> {
    pub wait: W,
    pub progress: usize,
}
pub type Completion<T, W> = (Result<T>, Option<Pending<W>>);

pub trait Backend<R, F, W> {
    fn ready(&self, wait: &W) -> bool;
    fn create(&self) -> Completion<F, W>;
    fn read(&self, reader: &mut R, buf: &mut [u8]) -> Completion<usize, W>;
    fn write(&self, file: &F, offset: u64, bytes: &[u8]) -> Completion<usize, W>;
    fn sync(&self, file: &F) -> Completion<(), W>;
}

struct Stage<F> {
    data: F,
    buffer: Box<[u8]>,
    used: usize,
    written: usize,
    total: u64,
    eof: bool,
    synced: bool,
}
pub struct StagedImport<R, F, W> {
    reader: R,
    data: Option<Stage<F>>,
    wait: Option<W>,
}
impl<R, F, W> StagedImport<R, F, W> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            data: None,
            wait: None,
        }
    }
    pub fn wait(&self) -> Option<&W> {
        self.wait.as_ref()
    }
    pub fn file(&self) -> &F {
        &self.data.as_ref().unwrap().data
    }
    pub fn bytes(&self) -> u64 {
        self.data.as_ref().unwrap().total
    }
    pub fn discard(&mut self) {
        self.data = None;
        self.wait = None;
    }
    pub fn run(
        &mut self,
        view: &impl Backend<R, F, W>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<bool> {
        if cancelled() {
            return Err(Errno(4));
        }
        if self.wait.as_ref().is_some_and(|wait| !view.ready(wait)) {
            return Ok(false);
        }
        let _resumed = self.wait.take();
        if self.data.is_none() {
            let (data, pending) = view.create();
            match data {
                Ok(data) => {
                    self.data = Some(Stage {
                        data,
                        buffer: vec![0; 65536].into_boxed_slice(),
                        used: 0,
                        written: 0,
                        total: 0,
                        eof: false,
                        synced: false,
                    });
                }
                Err(_) if pending.is_some() => {}
                Err(error) => return Err(error),
            }
            if let Some(pending) = pending {
                self.wait = Some(pending.wait);
                return Ok(false);
            }
        }
        let stage = self.data.as_mut().unwrap();
        while !stage.eof || stage.written < stage.used {
            if cancelled() {
                return Err(Errno(4));
            }
            if stage.written == stage.used {
                let (result, pending) = view.read(&mut self.reader, &mut stage.buffer);
                stage.used = match result {
                    Ok(count) => count,
                    Err(_) if pending.is_some() => pending.as_ref().unwrap().progress,
                    Err(error) => return Err(error),
                };
                stage.written = 0;
                if stage.used > stage.buffer.len() {
                    return Err(Errno(5));
                }
                stage
                    .total
                    .checked_add(stage.used as u64)
                    .ok_or(Errno(27))?;
                if let Some(pending) = pending {
                    self.wait = Some(pending.wait);
                    return Ok(false);
                }
                if stage.used == 0 {
                    stage.eof = true;
                    break;
                }
            }
            let (result, pending) = view.write(
                &stage.data,
                stage.total,
                &stage.buffer[stage.written..stage.used],
            );
            let written = match result {
                Ok(count) => count,
                Err(_) if pending.is_some() => pending.as_ref().unwrap().progress,
                Err(error) => return Err(error),
            };
            if written > stage.used - stage.written {
                return Err(Errno(5));
            }
            stage.written += written;
            stage.total += written as u64;
            if let Some(pending) = pending {
                self.wait = Some(pending.wait);
                return Ok(false);
            }
            if written == 0 {
                return Err(Errno(5));
            }
        }
        if !stage.synced {
            if cancelled() {
                return Err(Errno(4));
            }
            let (result, pending) = view.sync(&stage.data);
            if let Some(pending) = pending {
                self.wait = Some(pending.wait);
                return Ok(false);
            }
            result?;
            stage.synced = true;
        }
        Ok(true)
    }
}
