// SPDX-License-Identifier: GPL-3.0-or-later
//! Accepted mutations of an original mm, run by its existing checkpoint executor.
//! The queue owns weak requests: cancellation cannot retain an mm or do work later.
use crate::*;
use alloc::sync::Arc;
use trames_shared::Published;
use trames_shared::{
    queue::{Gate, Prepared, Registration, Requests},
    Lock,
};

pub enum ControlError {
    Errno(u32),
    Pending(Arc<PageWait>),
}
impl From<u32> for ControlError {
    fn from(errno: u32) -> Self {
        Self::Errno(errno)
    }
}
type Action = Box<dyn FnOnce(&mut Memory) -> Result<Vec<u8>, ControlError> + Send + Sync>;
pub(super) type Controls = Requests<MmControl>;
pub struct MmControl {
    registration: Published<Registration<Self>>,
    action: Gate<Option<Action>>,
    result: Published<Result<Vec<u8>, u32>>,
    wait: Arc<PageWait>,
    release_on_retirement: bool,
    deferred: Published<Arc<PageWait>>,
}
impl MmControl {
    pub fn result(&self) -> Option<Result<Vec<u8>, u32>> {
        self.result.get().cloned()
    }
    pub fn fault(&self, address: u64) -> MemoryError {
        self.wait.fault(address)
    }
    /// The original checkpoint released all mm borrows. The retained caller
    /// waits on this resource before submitting its next checkpoint operation.
    pub fn deferred_wait(&self) -> Option<Arc<PageWait>> {
        self.deferred.get().cloned()
    }
    pub fn subscribe(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Vec<trames_shared::IoSubscription> {
        self.wait.subscribe(signal)
    }
    fn finish(&self, memory: Option<&mut Memory>) {
        let Some(action) = self.action.guard().take() else {
            return;
        };
        let result = memory.map_or_else(
            || {
                if self.release_on_retirement {
                    Ok(Vec::new())
                } else {
                    Err(ControlError::Errno(3))
                }
            },
            action,
        );
        let result = result.map_err(|error| match error {
            ControlError::Errno(errno) => errno,
            ControlError::Pending(wait) => {
                let _ = self.deferred.set(wait);
                11
            }
        });
        assert!(self.result.set(result).is_ok());
        self.wait.finish();
    }
}
impl MemoryReport {
    pub fn submit_control(
        &self,
        action: impl FnOnce(&mut Memory) -> Result<Vec<u8>, u32> + Send + Sync + 'static,
    ) -> Result<Arc<MmControl>, u32> {
        self.queue_control(move |memory| action(memory).map_err(Into::into), false)
    }
    pub fn submit_deferred_control(
        &self,
        action: impl FnOnce(&mut Memory) -> Result<Vec<u8>, ControlError> + Send + Sync + 'static,
    ) -> Result<Arc<MmControl>, u32> {
        self.queue_control(action, false)
    }
    /// A reaper already accepted this dying mm. If exit_mmap wins before the
    /// checkpoint, its work is complete; ordinary mutations still fail ESRCH.
    pub fn submit_release_control(
        &self,
        action: impl FnOnce(&mut Memory) -> Result<Vec<u8>, u32> + Send + Sync + 'static,
    ) -> Result<Arc<MmControl>, u32> {
        self.queue_control(move |memory| action(memory).map_err(Into::into), true)
    }
    fn queue_control(
        &self,
        action: impl FnOnce(&mut Memory) -> Result<Vec<u8>, ControlError> + Send + Sync + 'static,
        release_on_retirement: bool,
    ) -> Result<Arc<MmControl>, u32> {
        if !self.supports_reads() {
            return Err(95);
        }
        let request = Arc::new(MmControl {
            registration: Published::new(),
            action: Gate::from(Some(Box::new(action) as Action)),
            result: Published::new(),
            wait: Arc::default(),
            release_on_retirement,
            deferred: Published::new(),
        });
        let queue = self.0.controls.get_or_publish(Default::default);
        let registration = queue
            .submit_if(&mut Prepared::new(&request), || self.alive())
            .ok_or(3u32)?;
        assert!(request.registration.set(registration).is_ok());
        self.wake_reads();
        Ok(request)
    }
    pub(super) fn has_controls(&self) -> bool {
        self.0.controls.get().is_some_and(|queue| !queue.is_empty())
    }
    pub(super) fn finish_controls(&self, mut memory: Option<&mut Memory>) {
        if let Some(queue) = self.0.controls.get() {
            for request in queue.drain() {
                request.finish(memory.as_deref_mut());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancelled_controls_do_not_run_and_retired_originals_do_not_mutate_new_images() {
        let mut memory = Memory::default();
        memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
        let original = memory.memory_report();
        original.bind_read_waker(Arc::new(|_| {}));
        drop(
            original
                .submit_control(|memory| {
                    memory.write(0x10000, b"x").unwrap();
                    Ok(Vec::new())
                })
                .unwrap(),
        );
        assert!(!original.has_requested_reads());
        assert!(memory.activate_proc_reads());
        assert_eq!(memory.read_array::<1>(0x10000).unwrap(), [0]);
        let request = original
            .submit_control(|_| panic!("retired control must not execute"))
            .unwrap();
        let release = original
            .submit_release_control(|_| panic!("exit already released this mm"))
            .unwrap();
        memory.retire_memory_report();
        assert_eq!(request.result(), Some(Err(3)));
        assert_eq!(release.result(), Some(Ok(Vec::new())));
        memory.renew_memory_report().unwrap();
        assert!(!original.same_resource(&memory.memory_report()));
    }
}
