// SPDX-License-Identifier: GPL-3.0-or-later
//! One timer input, one native state change, then its retained user output.
use super::*;
use crate::user_copy::{Copies, CopyError, Output};
use trames_memory::{MemoryError, PageFault};
#[cfg(test)]
mod tests;

impl Input {
    pub(super) fn import(
        number: u32,
        args: [u64; 6],
        memory: &impl CpuMemory,
    ) -> Result<Self, Errno> {
        Self::parse(
            number,
            args,
            |p| memory.read_array(p).map_err(|_| 14u32),
            |p| memory.read_array(p).map_err(|_| 14u32),
        )
        .map_err(Errno)
    }
}
pub(super) struct Prepared {
    pub output: Output,
    pub create: Option<Create>,
    pub value: u64,
}
pub(super) struct Create {
    registry: Arc<RwLock<Registry>>,
    reserved: bool,
    pub id: i32,
    clock: u32,
    tgid: u32,
    pub signal: u32,
    pub value: u64,
    pub target: Option<TimerTarget>,
}
impl Create {
    pub(super) fn reserve(
        registry: Arc<RwLock<Registry>>,
        clock: u32,
        tgid: u32,
    ) -> Result<Self, Errno> {
        let id = registry.write().unwrap().reserve(tgid).map_err(Errno)?;
        Ok(Self {
            registry,
            reserved: true,
            id,
            clock,
            tgid,
            signal: 0,
            value: 0,
            target: None,
        })
    }
    pub(super) fn publish(mut self, caller: &IoTask, directory: &IoDirectory) -> Result<(), Errno> {
        // Linux performs the clock-specific create hook after copying the ID.
        let cpu = if self.clock >= 2 {
            Some(CpuClock::new(
                self.clock,
                self.signal != 0,
                caller,
                directory,
            )?)
        } else {
            None
        };
        let timer = Arc::new(Timer {
            clock: self.clock,
            cpu,
            signal: self.signal,
            value: self.value,
            target: self.target.take(),
            state: Default::default(),
        });
        self.registry
            .write()
            .unwrap()
            .publish(self.id, self.tgid, timer)
            .map_err(Errno)?;
        self.reserved = false;
        Ok(())
    }
}
impl Drop for Create {
    fn drop(&mut self) {
        if self.reserved {
            self.registry.write().unwrap().cancel(self.id);
        }
    }
}
struct Owner {
    timers: Arc<Timers>,
    caller: Arc<IoTask>,
    directory: Arc<IoDirectory>,
    namespace: PidNamespace,
}
pub struct Call {
    owner: Option<Owner>,
    number: u32,
    args: [u64; 6],
    started: Instant,
    input: Copies,
    prepared: Option<Prepared>,
    fault: Option<PageFault>,
    result: Option<Result<u64, Errno>>,
}
impl Call {
    pub fn new(
        timers: Arc<Timers>,
        number: u32,
        args: [u64; 6],
        started: Instant,
        caller: Arc<IoTask>,
        directory: Arc<IoDirectory>,
        namespace: PidNamespace,
    ) -> Self {
        Self {
            owner: Some(Owner {
                timers,
                caller,
                directory,
                namespace,
            }),
            number,
            args,
            started,
            input: Default::default(),
            prepared: None,
            fault: None,
            result: None,
        }
    }
    pub fn fault(&self) -> Option<PageFault> {
        self.fault.clone()
    }
    pub fn ready(&self) -> bool {
        self.fault.as_ref().is_none_or(|fault| fault.wait.ready())
    }
    pub fn cancel(&mut self) {
        let _ = self.finish(Err(Errno(4)));
    }
    fn finish(&mut self, result: Result<u64, Errno>) -> Option<Result<u64, Errno>> {
        self.prepared = None;
        self.owner = None;
        self.input = Default::default();
        self.fault = None;
        self.result = Some(result);
        Some(result)
    }
    pub fn check(&mut self, memory: &mut impl CpuMemory) -> Option<Result<u64, Errno>> {
        if let Some(result) = self.result {
            return Some(result);
        }
        self.fault = None;
        match self.progress(memory) {
            Ok(value) => self.finish(Ok(value)),
            Err(CopyError::Error(error)) => self.finish(Err(error)),
            Err(CopyError::Page(fault)) => {
                self.fault = Some(fault);
                None
            }
        }
    }
    fn progress(&mut self, memory: &mut impl CpuMemory) -> Result<u64, CopyError> {
        let owner = self.owner.as_ref().unwrap();
        if self.prepared.is_none() {
            let input = self
                .input
                .run(memory, |view| Input::import(self.number, self.args, view))?;
            self.prepared = Some(
                owner
                    .timers
                    .prepare(
                        self.number,
                        self.args,
                        input,
                        self.started,
                        &owner.caller,
                        &owner.directory,
                        &owner.namespace,
                    )
                    .map_err(CopyError::Error)?,
            );
            self.input = Default::default();
        }
        let prepared = self.prepared.as_mut().unwrap();
        prepared
            .output
            .progress(memory)
            .map_err(|error| match error {
                MemoryError::Pending(fault) => CopyError::Page(fault),
                _ => CopyError::Error(Errno(14)),
            })?;
        if let Some(create) = prepared.create.take() {
            create
                .publish(&owner.caller, &owner.directory)
                .map_err(CopyError::Error)?;
        }
        Ok(prepared.value)
    }
}
