// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded cross-mm copies serviced by the original address-space owner.
//! Only Memory can publish a target. A read-only proc report cannot create one.
use super::*;
use alloc::sync::Arc;
#[cfg(test)]
use alloc::sync::Weak;
use trames_shared::{
    queue::{Gate, Prepared, Registration, Requests},
    Lock,
};
use trames_shared::{IoSignal, IoSubscription, Readiness};

#[derive(Clone)]
pub struct TransferTarget {
    report: MemoryReport,
}
pub const TRANSFER_WINDOW: usize = 256 * 1024;

pub struct TransferRequest {
    address: u64,
    write: bool,
    mode: TransferMode,
    slot: Gate<TransferSlot>,
    ready: Arc<Readiness>,
    completion: Option<Box<dyn Fn(Option<usize>) + Send + Sync>>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum TransferMode {
    Ordinary,
    PtraceWord,
    Forced,
}
struct TransferSlot {
    registration: Option<Registration<TransferRequest>>,
    state: TransferState,
    signal: Option<Arc<IoSignal>>,
}
enum TransferState {
    Queued(Vec<u8>, usize),
    Waiting {
        data: Vec<u8>,
        done: usize,
        report: MemoryReport,
        wait: Arc<PageWait>,
    },
    Completed(Result<Vec<u8>, TransferError>),
    Consumed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferError {
    Retired,
    Fault,
    Unavailable,
}
#[derive(Default)]
pub(super) struct Transfers {
    queued: Requests<TransferRequest>,
    // Only an actual target page wait needs a retirement subscription.
    retired: trames_shared::Published<Arc<Readiness>>,
}

struct TargetPage {
    report: MemoryReport,
    page: Arc<PageWait>,
}
impl trames_shared::ResourceWait for TargetPage {
    fn event_only(&self) -> bool {
        self.page.event_only()
    }
    fn ready(&self) -> bool {
        !self.report.alive() || self.page.ready()
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        let mut subscriptions = self.page.subscribe(signal);
        subscriptions.push(
            self.report
                .0
                .transfers
                .get()
                .unwrap()
                .retired
                .get_or_publish(Default::default)
                .subscribe(signal),
        );
        subscriptions
    }
    fn deadline(&self) -> Option<trames_shared::time::Instant> {
        self.page.deadline()
    }
}

/// Only the original caller drives a suspended cross-mm request. The target
/// owner serves runnable transfers and never scans parked requests.
pub enum TransferProgress {
    Pending,
    Page(Arc<PageWait>),
    Complete(Result<Vec<u8>, TransferError>),
}

fn prefix(mut data: Vec<u8>, done: usize, error: TransferError) -> Result<Vec<u8>, TransferError> {
    if done == 0 {
        Err(error)
    } else {
        data.truncate(done);
        Ok(data)
    }
}

impl Memory {
    pub fn transfer_target(&self) -> TransferTarget {
        TransferTarget {
            report: self.memory_report(),
        }
    }
}

impl Memory {
    /// Linux FOLL_FORCE word access through the original mm owner. Validate
    /// both fragments before effects; short word reads never escape to a tracer.
    pub fn ptrace_word(
        &mut self,
        address: u64,
        write: Option<[u8; 8]>,
    ) -> Result<[u8; 8], MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().ptrace_word(address, write);
        }
        Self::end(address, 8)?;
        let mut at = address;
        while at < address + 8 {
            self.forced_page(at, write.is_some())?;
            at = (address + 8).min((at & !(PAGE_SIZE - 1)) + PAGE_SIZE);
        }
        let mut bytes = write.unwrap_or_default();
        let n = self.forced_bytes(address, &mut bytes, write.is_some())?;
        if n != 8 {
            return Err(MemoryError::InvalidRange);
        }
        Ok(bytes)
    }
    fn forced_page(&self, address: u64, write: bool) -> Result<Translation, MemoryError> {
        Self::end(address, 1)?;
        self.owner
            .mm
            .check_userfault(address, if write { Access::Write } else { Access::Read })?;
        let entry = self
            .translation(address & !(PAGE_SIZE - 1))
            .ok_or(MemoryError::Unmapped(address))?;
        let page = self.translated_page(entry);
        page.check_backing(address)?;
        // FOLL_FORCE can COW a private mapping, but cannot grant write access
        // to a protected shared file mapping or an unwritable provider.
        if write
            && page.backing.as_ref().is_some_and(|b| {
                b.shared && !page.permissions.write || !b.shared && !b.object.private_writable()
            })
        {
            return Err(MemoryError::Permission {
                address,
                access: Access::Write,
            });
        }
        Ok(entry)
    }
    pub(super) fn forced_bytes(
        &mut self,
        address: u64,
        data: &mut [u8],
        write: bool,
    ) -> Result<usize, MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().forced_bytes(address, data, write);
        }
        let mut done = 0;
        while done < data.len() {
            let result = (|| {
                let at = address
                    .checked_add(done as u64)
                    .ok_or(MemoryError::InvalidRange)?;
                let entry = self.forced_page(at, write)?;
                let len = (data.len() - done).min((PAGE_SIZE - at % PAGE_SIZE) as usize);
                let offset = (at % PAGE_SIZE) as usize;
                if write {
                    self.prepare_kernel_write(at, len)?;
                    let entry = self
                        .translation(at & !(PAGE_SIZE - 1))
                        .expect("retained mapping");
                    let revision = self.owner.code_revision.wrapping_add(1);
                    let page = self.translated_page_mut(entry);
                    page.write_bytes(offset, &data[done..done + len])
                        .map_err(|e| e.at_access(at))?;
                    let executable = page.permissions.execute;
                    if executable {
                        page.instruction_revision = revision;
                    }
                    #[cfg(any(feature = "software-execution", test))]
                    self.note_parallel_write(entry.frame);
                    self.owner.revision = self.owner.revision.wrapping_add(1);
                    if executable {
                        self.advance_code_revision();
                    }
                } else {
                    self.translated_page(entry)
                        .read_bytes(offset, &mut data[done..done + len])
                        .map_err(|e| e.at_access(at))?;
                }
                Ok(len)
            })();
            match result {
                Ok(n) => done += n,
                Err(e) if done == 0 => return Err(e),
                Err(_) => break,
            }
        }
        Ok(done)
    }
}

impl TransferTarget {
    pub fn matches(&self, report: &MemoryReport) -> bool {
        self.report.same_resource(report)
    }
    pub fn submit(
        &self,
        address: u64,
        write: bool,
        data: Vec<u8>,
        signal: Arc<IoSignal>,
    ) -> Result<Arc<TransferRequest>, TransferError> {
        self.submit_inner(
            address,
            write,
            TransferMode::Ordinary,
            data,
            Some(signal),
            None,
        )
    }
    pub fn submit_ptrace(
        &self,
        address: u64,
        write: bool,
        data: [u8; 8],
        signal: Arc<IoSignal>,
    ) -> Result<Arc<TransferRequest>, TransferError> {
        self.submit_inner(
            address,
            write,
            TransferMode::PtraceWord,
            data.to_vec(),
            Some(signal),
            None,
        )
    }
    pub fn submit_forced_write(
        &self,
        address: u64,
        data: Vec<u8>,
        completion: Option<Box<dyn Fn(Option<usize>) + Send + Sync>>,
    ) -> Result<Arc<TransferRequest>, TransferError> {
        self.submit_inner(address, true, TransferMode::Forced, data, None, completion)
    }
    pub fn submit_forced_read(
        &self,
        address: u64,
        length: usize,
    ) -> Result<Arc<TransferRequest>, TransferError> {
        if length == 0 || length > TRANSFER_WINDOW {
            return Err(TransferError::Fault);
        }
        self.submit_inner(
            address,
            false,
            TransferMode::Forced,
            vec![0; length],
            None,
            None,
        )
    }
    fn submit_inner(
        &self,
        address: u64,
        write: bool,
        mode: TransferMode,
        data: Vec<u8>,
        signal: Option<Arc<IoSignal>>,
        completion: Option<Box<dyn Fn(Option<usize>) + Send + Sync>>,
    ) -> Result<Arc<TransferRequest>, TransferError> {
        if data.is_empty() || data.len() > TRANSFER_WINDOW {
            return Err(TransferError::Fault);
        }
        if !self.report.supports_reads() {
            return Err(TransferError::Unavailable);
        }
        let request = Arc::new(TransferRequest {
            address,
            write,
            mode,
            slot: Gate::from(TransferSlot {
                registration: None,
                state: TransferState::Queued(data, 0),
                signal,
            }),
            ready: Arc::default(),
            completion,
        });
        let queue = &self
            .report
            .0
            .transfers
            .get_or_publish(Default::default)
            .queued;
        let mut prepared = Prepared::new(&request);
        {
            // Always slot -> FIFO. A drain releases the FIFO before it
            // visits requests. Neither guard crosses a wake or a page fault.
            let mut slot = request.slot.guard();
            slot.registration = Some(
                queue
                    .submit_if(&mut prepared, || self.report.alive())
                    .ok_or(TransferError::Retired)?,
            );
        }
        self.report.wake_reads();
        Ok(request)
    }
}
impl Drop for TransferRequest {
    fn drop(&mut self) {
        let (queued, registration) = {
            let mut slot = self.slot.guard();
            (
                matches!(slot.state, TransferState::Queued(..)),
                slot.registration.take(),
            )
        };
        drop(registration);
        if let (true, Some(finish)) = (queued, &self.completion) {
            finish(None);
        }
    }
}
impl TransferRequest {
    /// Change the executor under the same lock as result publication. A
    /// waiting page must be observed even if its notification went to the
    /// old executor while the task was in transit.
    pub fn rebind(&self, signal: &Arc<IoSignal>) -> bool {
        let mut slot = self.slot.guard();
        let old = slot.signal.replace(signal.clone());
        let ready = matches!(
            slot.state,
            TransferState::Waiting { .. } | TransferState::Completed(_)
        );
        drop(slot);
        drop(old);
        ready
    }

    fn publish(&self, state: TransferState) {
        let signal = {
            let mut slot = self.slot.guard();
            slot.state = state;
            if matches!(slot.state, TransferState::Completed(_)) {
                slot.signal.take()
            } else {
                slot.signal.clone()
            }
        };
        if let Some(signal) = signal {
            signal.notify();
        }
    }

    pub fn ready(&self) -> bool {
        matches!(self.slot.guard().state, TransferState::Completed(_))
    }
    pub fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        self.ready.subscribe(signal)
    }

    pub fn take(&self) -> Option<Result<Vec<u8>, TransferError>> {
        let mut slot = self.slot.guard();
        if matches!(slot.state, TransferState::Completed(_)) {
            let TransferState::Completed(result) =
                core::mem::replace(&mut slot.state, TransferState::Consumed)
            else {
                unreachable!()
            };
            Some(result)
        } else {
            None
        }
    }
    /// A page-ready notification can race retirement of the original image.
    /// Recheck under its queue transaction before handing the suffix back.
    pub fn progress(self: &Arc<Self>) -> TransferProgress {
        let (report, wait) = {
            let mut slot = self.slot.guard();
            match &slot.state {
                TransferState::Waiting { report, wait, .. } => (report.clone(), wait.clone()),
                TransferState::Completed(_) => {
                    let TransferState::Completed(result) =
                        core::mem::replace(&mut slot.state, TransferState::Consumed)
                    else {
                        unreachable!()
                    };
                    return TransferProgress::Complete(result);
                }
                _ => return TransferProgress::Pending,
            }
        };
        // Providers can re-enter their own resource graph. Query outside locks.
        if !wait.ready() {
            return TransferProgress::Page(wait);
        }
        let queue = &report.0.transfers.get().unwrap().queued;
        let mut prepared = Prepared::new(self);
        let mut slot = self.slot.guard();
        if !matches!(&slot.state,TransferState::Waiting{wait:current,..} if Arc::ptr_eq(current,&wait))
        {
            return TransferProgress::Pending;
        }
        let TransferState::Waiting {
            data,
            done,
            report: retained,
            wait: page,
        } = core::mem::replace(&mut slot.state, TransferState::Consumed)
        else {
            unreachable!()
        };
        let Some(registration) = queue.submit_if(&mut prepared, || report.alive()) else {
            drop(slot);
            return TransferProgress::Complete(prefix(data, done, TransferError::Retired));
        };
        slot.state = TransferState::Queued(data, done);
        slot.registration = Some(registration);
        drop(slot);
        drop((retained, page));
        report.wake_reads();
        TransferProgress::Pending
    }

    fn finish(&self, report: &MemoryReport, memory: Option<&mut Memory>) {
        // A spurious caller wake can check completion while this owner's
        // guest file or memory access runs. Keep the result lock out of I/O.
        let (queued, registration) = {
            let mut slot = self.slot.guard();
            let state = core::mem::replace(&mut slot.state, TransferState::Consumed);
            (state, slot.registration.take())
        };
        drop(registration);
        let TransferState::Queued(mut data, mut done) = queued else {
            unreachable!()
        };
        let result = if let Some(memory) = memory {
            if self.mode == TransferMode::Forced {
                memory
                    .forced_bytes(self.address, &mut data, self.write)
                    .map(|n| {
                        data.truncate(n);
                        data
                    })
                    .map_err(|_| TransferError::Fault)
            } else if self.mode == TransferMode::PtraceWord {
                memory
                    .ptrace_word(
                        self.address,
                        self.write
                            .then(|| data.as_slice().try_into().expect("ptrace word")),
                    )
                    .map(|b| b.to_vec())
                    .map_err(|_| TransferError::Fault)
            } else {
                let mut failure = TransferError::Fault;
                while done < data.len() {
                    let Some(address) = self.address.checked_add(done as u64) else {
                        break;
                    };
                    let end = data
                        .len()
                        .min(done + (PAGE_SIZE - address % PAGE_SIZE) as usize);
                    let result = if self.write {
                        memory.write(address, &data[done..end])
                    } else {
                        memory.read(address, &mut data[done..end])
                    };
                    match result {
                        Ok(()) => done = end,
                        Err(MemoryError::Pending(fault)) => {
                            // Establish the retirement source before exposing the
                            // wait. The queue transaction pairs with retirement,
                            // even when the owner left while memory was accessed.
                            let transfers = report.0.transfers.get().unwrap();
                            transfers.retired.get_or_publish(Default::default);
                            let live = transfers.queued.check_live(|| report.alive());
                            if !live {
                                failure = TransferError::Retired;
                                break;
                            }
                            let wait = PageWait::resource(Arc::new(TargetPage {
                                report: report.clone(),
                                page: fault.wait,
                            }));
                            self.publish(TransferState::Waiting {
                                data,
                                done,
                                report: report.clone(),
                                wait,
                            });
                            return;
                        }
                        Err(_) => break,
                    }
                }
                prefix(data, done, failure)
            }
        } else {
            prefix(data, done, TransferError::Retired)
        };
        if let Some(finish) = &self.completion {
            finish(result.as_ref().ok().map(Vec::len));
        }
        self.publish(TransferState::Completed(result));
        self.ready.notify_locked();
    }
}
impl MemoryReport {
    pub(super) fn has_transfers(&self) -> bool {
        self.0
            .transfers
            .get()
            .is_some_and(|queue| !queue.queued.is_empty())
    }
    pub(super) fn finish_transfers(&self, mut memory: Option<&mut Memory>) {
        if let Some(queue) = self.0.transfers.get() {
            let batch = queue.queued.drain();
            if memory.is_none() {
                if let Some(retired) = queue.retired.get() {
                    retired.notify_atomic();
                }
            }
            for request in batch {
                request.finish(self, memory.as_deref_mut());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_shared::IoWake;

    struct Wake;
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    fn signal() -> Arc<IoSignal> {
        let wake: Arc<dyn IoWake> = Arc::new(Wake);
        IoSignal::new(1, Arc::downgrade(&wake))
    }

    #[test]
    fn forced_read_ignores_page_read_protection_and_keeps_exact_partial_results() {
        let mut mm = Memory::default();
        mm.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        mm.write_array(0x1ffc, *b"tail").unwrap();
        mm.protect(0x1000, PAGE_SIZE, Permissions::NONE).unwrap();
        mm.memory_report().bind_read_waker(Arc::new(|_| {}));
        let request = mm.transfer_target().submit_forced_read(0x1ffc, 8).unwrap();
        assert!(!request.ready());
        mm.activate_proc_reads();
        assert_eq!(request.take(), Some(Ok(b"tail".to_vec())));
        assert!(mm.read_array::<4>(0x1ffc).is_err());
        let request = mm.transfer_target().submit_forced_read(0x2000, 1).unwrap();
        mm.activate_proc_reads();
        assert_eq!(request.take(), Some(Err(TransferError::Fault)));
    }

    #[test]
    fn rebind_during_transfer_completion_notifies_outside_the_request_lock() {
        struct Receiver(trames_shared::Published<Weak<TransferRequest>>);
        impl IoWake for Receiver {
            fn wake_io(&self, _: &Arc<IoSignal>) {
                let request = self.0.get().unwrap().upgrade().unwrap();
                let slot = request.slot.try_lock().expect("wake outside request lock");
                assert!(matches!(slot.state, TransferState::Completed(Ok(_))));
            }
        }
        let mut mm = Memory::default();
        mm.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        mm.memory_report().bind_read_waker(Arc::new(|_| {}));
        let receiver = Arc::new(Receiver(Default::default()));
        let target: Arc<dyn IoWake> = receiver.clone();
        let next = IoSignal::new(1, Arc::downgrade(&target));
        let binding = next.clone();
        let during = receiver.clone();
        let request = mm
            .transfer_target()
            .submit_forced_write(
                0x1000,
                vec![5],
                Some(Box::new(move |n| {
                    assert_eq!(n, Some(1));
                    let request = during.0.get().unwrap().upgrade().unwrap();
                    assert!(!request.rebind(&binding));
                })),
            )
            .unwrap();
        receiver.0.set(Arc::downgrade(&request)).unwrap();
        let previous = signal();
        assert!(!request.rebind(&previous));
        mm.activate_proc_reads();
        assert!(!previous.ready());
        assert!(next.ready());
        assert_eq!(request.take(), Some(Ok(vec![5])));
        assert_eq!(request.take(), None);
    }

    #[test]
    fn forced_write_keeps_partial_progress_and_completes_offset_before_waking() {
        let mut mm = Memory::default();
        mm.map(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        mm.memory_report().bind_read_waker(Arc::new(|_| {}));
        let finished = Arc::new(core::sync::atomic::AtomicUsize::new(usize::MAX));
        let output = finished.clone();
        let request = mm
            .transfer_target()
            .submit_forced_write(
                0x1ffe,
                b"abcd".to_vec(),
                Some(Box::new(move |n| {
                    output.store(n.expect("one successful completion"), Ordering::Relaxed);
                })),
            )
            .unwrap();
        assert!(!request.ready());
        mm.activate_proc_reads();
        assert!(request.ready());
        assert_eq!(finished.load(Ordering::Relaxed), 2);
        assert_eq!(request.take(), Some(Ok(b"ab".to_vec())));
        assert_eq!(mm.read_array::<2>(0x1ffe).unwrap(), *b"ab");
        assert!(mm.write_array(0x1ffe, *b"xy").is_err());
        let cancelled = Arc::new(core::sync::atomic::AtomicUsize::new(0));
        let count = cancelled.clone();
        let request = mm
            .transfer_target()
            .submit_forced_write(
                0x1000,
                vec![9],
                Some(Box::new(move |n| {
                    assert!(n.is_none());
                    count.fetch_add(1, Ordering::Relaxed);
                })),
            )
            .unwrap();
        drop(request);
        mm.activate_proc_reads();
        assert_eq!(cancelled.load(Ordering::Relaxed), 1);
        assert_eq!(mm.read_array::<1>(0x1000).unwrap(), [0]);
    }

    #[test]
    fn ptrace_force_keeps_protection_cow_and_instruction_identity() {
        let mut mm = Memory::default();
        mm.map(0x1000, PAGE_SIZE * 2, Permissions::RW).unwrap();
        mm.write_array(0x1ffc, *b"original").unwrap();
        let child = mm.clone();
        mm.protect(
            0x1000,
            PAGE_SIZE * 2,
            Permissions {
                read: false,
                write: false,
                execute: true,
            },
        )
        .unwrap();
        let before = mm.instruction_identity();
        assert_eq!(mm.ptrace_word(0x1ffc, None).unwrap(), *b"original");
        assert_eq!(
            mm.ptrace_word(0x1ffc, Some(*b"modified")).unwrap(),
            *b"modified"
        );
        assert_ne!(mm.instruction_identity(), before);
        assert_eq!(mm.ptrace_word(0x1ffc, None).unwrap(), *b"modified");
        assert!(mm.read_array::<8>(0x1ffc).is_err());
        assert!(mm.write_array(0x1ffc, [0; 8]).is_err());
        assert_eq!(child.read_array::<8>(0x1ffc).unwrap(), *b"original");
        mm.unmap(0x2000, PAGE_SIZE).unwrap();
        assert!(mm.ptrace_word(0x1ffc, Some([0; 8])).is_err());
        assert_eq!(mm.ptrace_word(0x1ff8, None).unwrap()[4..], *b"modi");
    }

    #[test]
    fn transfer_checks_current_pages_and_preserves_fork_cow_and_partial_results() {
        let mut mm = Memory::default();
        mm.map(0x1000, PAGE_SIZE * 2, Permissions::RW).unwrap();
        mm.write(0x1ffe, b"old!").unwrap();
        let child = mm.clone();
        let target = mm.transfer_target();
        mm.memory_report().bind_read_waker(Arc::new(|_| {}));
        let done = signal();
        let request = target
            .submit(0x1ffe, true, b"new!".to_vec(), done.clone())
            .unwrap();
        assert!(request.take().is_none());
        mm.protect(0x2000, PAGE_SIZE, Permissions::R).unwrap();
        assert!(mm.activate_proc_reads());
        assert!(done.ready());
        assert_eq!(request.take(), Some(Ok(b"ne".to_vec())));
        assert_eq!(mm.read_array::<4>(0x1ffe).unwrap(), *b"ned!");
        assert_eq!(child.read_array::<4>(0x1ffe).unwrap(), *b"old!");
        let read = target.submit(0x1ffe, false, vec![0; 4], signal()).unwrap();
        mm.unmap(0x2000, PAGE_SIZE).unwrap();
        assert!(mm.activate_proc_reads());
        assert_eq!(read.take(), Some(Ok(b"ne".to_vec())));
    }

    #[test]
    fn resumed_transfer_requeues_only_once_and_never_replays_the_completed_prefix() {
        let mut mm = Memory::default();
        mm.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        mm.write_array(0x1000, [9, 0]).unwrap();
        let report = mm.memory_report();
        report.bind_read_waker(Arc::new(|_| {}));
        let request = mm
            .transfer_target()
            .submit(0x1000, true, vec![1, 2], signal())
            .unwrap();
        // Model a provider pause after byte one. The target changed that
        // byte to 9 while asleep. Only the saved suffix may be replayed.
        let old = report.0.transfers.get().unwrap().queued.drain();
        let wait = Arc::new(PageWait::default());
        {
            let mut slot = request.slot.guard();
            let registration = slot.registration.take();
            let TransferState::Queued(data, _) =
                core::mem::replace(&mut slot.state, TransferState::Consumed)
            else {
                unreachable!()
            };
            slot.state = TransferState::Waiting {
                data,
                done: 1,
                report: report.clone(),
                wait: wait.clone(),
            };
            drop(slot);
            drop(registration);
        }
        drop(old);
        assert!(matches!(request.progress(), TransferProgress::Page(_)));
        wait.finish();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| assert!(matches!(request.progress(), TransferProgress::Pending)));
            }
        });
        assert!(report.has_transfers());
        mm.activate_proc_reads();
        assert!(!report.has_transfers());
        assert_eq!(request.take(), Some(Ok(vec![1, 2])));
        assert_eq!(mm.read_array::<2>(0x1000).unwrap(), [9, 2]);
    }

    #[test]
    fn cancelled_or_retired_requests_cannot_write_into_the_next_image() {
        let mut mm = Memory::default();
        mm.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        mm.memory_report().bind_read_waker(Arc::new(|_| {}));
        let old = mm.transfer_target();
        drop(old.submit(0x1000, true, vec![9], signal()).unwrap());
        assert!(!mm.memory_report().has_transfers());
        assert!(mm.activate_proc_reads());
        assert_eq!(mm.read_array::<1>(0x1000).unwrap(), [0]);
        let done = signal();
        let pending = old.submit(0x1000, true, vec![7], done.clone()).unwrap();
        mm.retire_memory_report();
        assert!(done.ready());
        assert_eq!(pending.take(), Some(Err(TransferError::Retired)));
        mm.renew_memory_report().unwrap();
        assert!(!old.matches(&mm.memory_report()));
        assert!(matches!(
            old.submit(0x1000, true, vec![3], signal()),
            Err(TransferError::Retired)
        ));
        assert_eq!(mm.read_array::<1>(0x1000).unwrap(), [0]);
    }
}
