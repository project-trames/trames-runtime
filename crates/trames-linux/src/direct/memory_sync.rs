// SPDX-License-Identifier: GPL-3.0-or-later
//! Original writeback admissions chain through existing layout/disk resources.
use super::*;
use trames_memory::SyncResource;
#[cfg(test)]
#[path = "memory_sync_tests.rs"]
mod tests;

struct SyncTask {
    remaining: alloc::vec::IntoIter<Arc<dyn SyncResource>>,
    layouts: Weak<crate::FileLayouts>,
    result: Option<Arc<FileResult>>,
    close_value: Option<u64>,
    notify: Option<Box<dyn FnOnce() + Send>>,
}
fn finish(result: &FileResult, value: u64) {
    result.complete(trames_vfs::FileOutcome::Complete(trames_vfs::FileReply {
        resources: Default::default(),
        result: Ok(trames_vfs::FileValue::Count(value)),
        file_size_signal: false,
        scratch: None,
    }));
}
impl Drop for SyncTask {
    fn drop(&mut self) {
        // A closed native pool or callback unwind completes the accepted wait.
        // No guest pointer/FD is replayed and remaining backings are released.
        if let Some(result) = self.result.take() {
            for resource in self.remaining.by_ref() {
                resource.failed(trames_memory::MemoryError::BackingIo(5));
            }
            if let Some(value) = self.close_value {
                finish(&result, value);
            } else {
                result.fail(5);
            }
        }
        if let Some(notify) = self.notify.take() {
            notify();
        }
    }
}
// Use the common executor for both msync and VMA close. It retains the same
// writeback plan across Pending, parks outside layout admission and retries
// only after its PageWait fires. This chain only sees terminal results.
impl trames_memory::SyncCompletion for SyncTask {
    fn complete(mut self: Box<Self>, value: Result<(), trames_memory::MemoryError>) {
        // Release this actual backing before requesting the next. A later
        // alias must not wait on a ticket retained by its own completed job.
        let result = self.result.take().expect("accepted sync result");
        match value {
            Err(_) if self.close_value.is_some() => self.advance(result),
            Err(error) => result.fail(Linux::memory_errno(error).0),
            Ok(()) => self.advance(result),
        }
    }
}
impl SyncTask {
    fn advance(mut self: Box<Self>, result: Arc<FileResult>) {
        if let Some(next) = self.remaining.next() {
            self.result = Some(result);
            if let Some(layouts) = self.layouts.upgrade() {
                layouts.sync_executor().submit(next, self);
            } else {
                next.failed(trames_memory::MemoryError::BackingIo(5));
            }
        } else {
            finish(&result, self.close_value.unwrap_or(0));
        }
    }
}
impl crate::FileLayouts {
    /// VMA close has no error return. The inode records writeback failures;
    /// the structural syscall keeps its already-completed original result.
    pub fn close_mappings(
        self: &Arc<Self>,
        resources: Vec<Arc<dyn SyncResource>>,
        value: u64,
    ) -> Arc<FileResult> {
        self.close_mappings_notify(resources, value, None)
    }
    pub fn close_mappings_notify(
        self: &Arc<Self>,
        resources: Vec<Arc<dyn SyncResource>>,
        value: u64,
        notify: Option<Box<dyn FnOnce() + Send>>,
    ) -> Arc<FileResult> {
        let result = Arc::new(FileResult::default());
        let mut remaining = resources.into_iter();
        if let Some(current) = remaining.next() {
            self.sync_executor().submit(
                current,
                Box::new(SyncTask {
                    remaining,
                    layouts: Arc::downgrade(self),
                    result: Some(result.clone()),
                    close_value: Some(value),
                    notify,
                }),
            );
        } else {
            finish(&result, value);
            if let Some(notify) = notify {
                notify();
            }
        }
        result
    }
}

// A single committed operation can both detach a file and retire old
// CPU translations. The task owns one result even if they finish in either
// order. SyncTask keeps its own resource pins on cancellation.
struct MappingClose {
    file: Arc<FileResult>,
    withdrawal: trames_memory::MappingCompletion,
}
impl trames_shared::ResourceWait for MappingClose {
    fn event_only(&self) -> bool {
        self.withdrawal
            .as_ref()
            .is_none_or(|wait| wait.event_only())
    }
    fn ready(&self) -> bool {
        self.file.ready() && self.withdrawal.as_ref().is_none_or(|w| w.ready())
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<trames_shared::IoSubscription> {
        let mut subscriptions = self
            .withdrawal
            .as_ref()
            .map_or_else(Vec::new, |w| w.subscribe_changes(signal));
        subscriptions.push(self.file.subscribe(signal));
        subscriptions
    }
    fn deadline(&self) -> Option<trames_shared::time::Instant> {
        self.withdrawal.as_ref().and_then(|w| w.deadline())
    }
}

impl DirectSyscalls {
    pub fn finish_mapping_close(
        &self,
        closed: Vec<Arc<dyn SyncResource>>,
        withdrawal: trames_memory::MappingCompletion,
    ) -> trames_memory::MappingCompletion {
        if closed.is_empty() {
            return withdrawal;
        }
        let file = self
            .file_layouts
            .as_ref()
            .expect("original file layout executor")
            .close_mappings(closed, 0);
        if file.ready() {
            return withdrawal;
        }
        Some(trames_memory::PageWait::resource(Arc::new(MappingClose {
            file,
            withdrawal,
        })))
    }
    pub(super) fn start_memory_sync(
        &self,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> Option<IoAttempt> {
        let work = match crate::memory_sync::prepare(memory, args)? {
            Ok(work) => work,
            Err(error) => return Some(self.complete(227, args, Err(error))),
        };
        if work.is_empty() {
            return Some(self.complete(227, args, Ok(0)));
        }
        let layouts = self.file_layouts.as_ref()?;
        let result = Arc::new(FileResult::default());
        let signal = IoSignal::new(pid, target.clone());
        let subscriptions = vec![result.subscribe(&signal)];
        let mut remaining = work.into_resources().into_iter();
        let current = remaining.next().expect("nonempty sync");
        layouts.sync_executor().submit(
            current,
            Box::new(SyncTask {
                remaining,
                layouts: Arc::downgrade(layouts),
                result: Some(result.clone()),
                close_value: None,
                notify: None,
            }),
        );
        Some(self.resume_file(
            FilePending::new(result, FileOutput::None, None),
            227,
            args,
            signal,
            subscriptions,
            memory,
            target,
        ))
    }
    /// Called after one completed structural mutation, before re-entering
    /// guest execution. The pending object owns no old mapping addresses.
    #[allow(clippy::too_many_arguments)]
    pub fn start_mapping_close(
        &self,
        resources: Vec<Arc<dyn SyncResource>>,
        value: u64,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        let result = self
            .file_layouts
            .as_ref()
            .expect("original file layout executor")
            .close_mappings(resources, value);
        let signal = IoSignal::new(pid, target.clone());
        let subscriptions = vec![result.subscribe(&signal)];
        self.resume_file(
            FilePending::new(result, FileOutput::None, None),
            number,
            args,
            signal,
            subscriptions,
            memory,
            target,
        )
    }
}
