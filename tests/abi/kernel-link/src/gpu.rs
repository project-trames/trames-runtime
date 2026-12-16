// SPDX-License-Identifier: GPL-3.0-or-later
//! In-memory connector. Exercise the real wire reader, routing, completion
//! and cancellation independently of native display/driver availability.
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};
use trames_memory::{Access, Memory, MemoryError, Permissions, PAGE_SIZE};
use trames_shared::{state::Slot, time::Instant, IoSignal, IoWake, Readiness};
use trames_vulkan::{
    Backend, Budget, Context, Device, Display, Graph, Invocation, Job, JobSubscription, Recording,
    RecordingAdmission, Request, Submission, SurfaceLease, TransferMetrics,
};

const CALL: u64 = 0x1000;
const OUT: u64 = 0x1100;
#[derive(Default)]
struct Ticket {
    ready: Arc<Readiness>,
    cancelled: AtomicBool,
    done: AtomicBool,
}
impl Ticket {
    fn complete(&self) {
        self.done.store(true, Ordering::Release);
        self.ready.notify_atomic();
    }
}
impl Job for Ticket {
    fn subscribe(&self, signal: &Arc<IoSignal>) -> JobSubscription {
        (self.ready.subscribe(signal), None)
    }
    fn cancel(&self) {
        assert!(!crate::PREEMPT.disabled());
        assert!(!self.cancelled.swap(true, Ordering::AcqRel));
        self.ready.notify_atomic();
    }
    fn poll(
        &self,
        memory: &mut dyn trames_vulkan::Buffers,
        metrics: &mut TransferMetrics,
    ) -> Result<Option<u64>, MemoryError> {
        assert!(!crate::PREEMPT.disabled());
        if !self.done.load(Ordering::Acquire) {
            return Ok(None);
        }
        memory.write(OUT, &33u64.to_le_bytes())?;
        metrics.download_bytes += 8;
        Ok(Some(0))
    }
    fn deadline(&self) -> Option<Instant> {
        Some(Instant::now())
    }
    fn is_compile(&self) -> bool {
        true
    }
}
#[derive(Clone, Default)]
struct Driver(Arc<Slot<Option<Arc<Ticket>>>>);
impl Device for Driver {
    fn open(&self, budget: Budget) -> Result<Arc<dyn Graph>, i32> {
        assert!(!crate::PREEMPT.disabled());
        let hold = budget.charge(128).unwrap();
        assert!(budget.charge(1).is_none());
        drop(hold);
        assert_eq!(budget.used(), 0);
        Ok(Arc::new(self.clone()))
    }
}
struct Child(Driver);
impl Graph for Driver {
    fn invoke(
        &self,
        r: &mut Request<'_>,
        memory: &mut dyn trames_vulkan::Buffers,
    ) -> Result<Submission, MemoryError> {
        assert_eq!(r.operation, 1);
        assert!(!crate::PREEMPT.disabled());
        assert_eq!(r.args[1], 0);
        memory.check(r.args[0], 8, Access::Write)?;
        let id = r.register(Arc::new(Child(self.clone()))).unwrap();
        memory.write(r.args[0], &((id << 32) | 7).to_le_bytes())?;
        r.metrics.download_bytes += 8;
        Ok(Submission::Complete(0))
    }
    fn surface(&self, id: u64) -> SurfaceLease {
        assert_eq!(id, 17);
        Some(Arc::new(id))
    }
}
impl Graph for Child {
    fn invoke(
        &self,
        r: &mut Request<'_>,
        _: &mut dyn trames_vulkan::Buffers,
    ) -> Result<Submission, MemoryError> {
        assert_eq!(r.args[0] as u32, 7);
        assert!(r.images.is_none());
        match r.operation {
            87 => {
                assert_eq!(r.surface.take().unwrap().downcast_ref::<u64>(), Some(&17));
                Ok(Submission::Complete(9))
            }
            110 => {
                assert_eq!(r.authenticated.take().unwrap().1, 19);
                Ok(Submission::Complete(0))
            }
            201 | 202 => {
                if r.operation == 202 {
                    r.retire();
                }
                let job = Arc::new(Ticket::default());
                assert!(self.0 .0.replace(Some(job.clone())).is_none());
                Ok(Submission::Pending(job))
            }
            _ => unreachable!(),
        }
    }
    fn surface(&self, _: u64) -> SurfaceLease {
        None
    }
    fn try_recording(
        &self,
        op: u64,
        args: [u64; 16],
        _: &mut dyn trames_vulkan::Buffers,
        metrics: &mut TransferMetrics,
    ) -> Result<Recording, MemoryError> {
        assert_eq!(op, 41);
        assert_eq!(args[0] as u32, 7);
        metrics.direct_bytes += 12;
        Ok(Recording::Complete(0))
    }
}
struct Task;
impl IoWake for Task {
    fn wake_io(&self, _: &Arc<IoSignal>) {
        assert!(!crate::PREEMPT.disabled());
    }
}
pub fn probe() {
    let mut m = Memory::default();
    m.map(CALL, PAGE_SIZE, Permissions::RW).unwrap();
    let driver = Arc::new(Driver::default());
    let display = Display::with_device(driver.clone());
    let absent = Context::new(Backend::with_budget(Budget::default()));
    assert_eq!(
        absent.invoke(&mut m, 1, CALL, 8, None).0.unwrap(),
        Invocation::Complete(-3i64 as u64)
    );
    let context = Context::new(
        Backend::with_budget(Budget::for_guest_memory(128)).with_display(display.clone()),
    );
    assert!(context.prepare(&m, 1, 0, 8).is_err());
    assert_eq!(
        context.invoke(&mut m, 1, 0, 129, None).0.unwrap(),
        Invocation::Complete(-13i64 as u64)
    );
    m.write_array(CALL, OUT.to_le_bytes()).unwrap();
    m.write_array(CALL + 8, 17u64.to_le_bytes()).unwrap();
    let prepared = context.prepare(&m, 1, CALL, 8).unwrap();
    m.write_array(CALL, 0u64.to_le_bytes()).unwrap();
    let mut lease = prepared.try_lock().unwrap();
    let (value, metrics) = prepared.invoke(&mut lease, &mut m, None, None);
    assert_eq!(value.unwrap(), Invocation::Complete(0));
    assert_eq!(metrics.download_bytes, 8);
    drop(lease);
    let handle = m.read_u64(OUT).unwrap();
    m.write_array(CALL, handle.to_le_bytes()).unwrap();
    let task: Arc<dyn IoWake> = Arc::new(Task);
    let signal = IoSignal::new(1, Arc::downgrade(&task));
    let recording = context.prepare(&m, 41, CALL, 8).unwrap();
    let root = context.try_lock().unwrap();
    let child = recording.try_lock().unwrap();
    assert!(matches!(
        recording.try_recording(&mut m),
        RecordingAdmission::Busy
    ));
    let wait = recording.subscribe(&signal);
    drop(child);
    assert!(signal.ready());
    drop(wait);
    signal.reset();
    let RecordingAdmission::Complete((Ok(Invocation::Complete(0)), metrics)) =
        recording.try_recording(&mut m)
    else {
        panic!()
    };
    assert_eq!(metrics.direct_bytes, 12);
    drop(root);
    assert_eq!(
        context.invoke(&mut m, 87, CALL, 16, None).0.unwrap(),
        Invocation::Complete(9)
    );
    assert_eq!(
        context
            .invoke(&mut m, 110, CALL, 16, Some((driver.clone(), 19)))
            .0
            .unwrap(),
        Invocation::Complete(0)
    );
    display.set_suspended(true);
    let wait = recording.subscribe(&signal);
    assert!(recording.try_lock().is_none());
    display.set_suspended(false);
    assert!(signal.ready());
    drop(wait);
    signal.reset();
    for action in 0..3 {
        let op = if action == 2 { 202 } else { 201 };
        let Invocation::Pending(job) = context.invoke(&mut m, op, CALL, 8, None).0.unwrap() else {
            panic!()
        };
        assert_eq!(job >> 32, handle >> 32);
        let ticket = driver.0.take().unwrap();
        let call = context.prepare_job(job);
        let mut lease = call.try_lock().unwrap();
        assert!(lease.is_compile(job) && lease.job_deadline(job).is_some());
        let sub = lease.subscribe_compile(job, &signal).unwrap();
        assert_eq!(lease.poll(&mut m, job).unwrap(), None);
        if action == 0 {
            ticket.complete();
            let (value, metrics) = lease.poll_with_transfers(&mut m, job);
            assert_eq!(value.unwrap(), Some(0));
            assert_eq!(m.read_u64(OUT).unwrap(), 33);
            assert_eq!(metrics.download_bytes, 8);
        } else {
            if action == 1 {
                context.abandon(job);
            } else {
                context.retire();
            }
            assert!(ticket.cancelled.load(Ordering::Acquire));
            assert!(signal.ready());
            ticket.complete();
            assert_eq!(lease.poll(&mut m, job).unwrap(), Some(-4i64 as u64));
        }
        assert!(signal.ready());
        drop(sub);
        drop(lease);
        signal.reset();
    }
    assert_eq!(
        context.invoke(&mut m, 1, CALL, 8, None).0.unwrap(),
        Invocation::Complete(-4i64 as u64)
    );
}
