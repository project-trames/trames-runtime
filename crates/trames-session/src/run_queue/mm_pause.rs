// SPDX-License-Identifier: GPL-3.0-or-later
//! Same-worker mapping rendezvous. Only task memory access crosses this boundary;
//! the Job, CPU state, execution lease and hardware processor stay in place.
use super::*;
use trames_kernel::execution::handoff::Handoff;
#[cfg(not(target_os = "none"))]
use trames_kernel::execution::handoff::Step;

pub(crate) struct Paused<M> {
    pub pid: u32,
    pub slot: usize,
    /// Frozen for this handoff, while its real CPU cannot change options.
    pub shared_raw: bool,
    pub returned: AtomicBool,
    #[cfg(not(target_os = "none"))]
    state: Mutex<Handoff<Box<M>>>,
    #[cfg(target_os = "none")]
    state: ControlLock<Handoff<Box<M>>>,
    #[cfg(not(target_os = "none"))]
    changed: Condvar,
}
impl<M> Paused<M> {
    #[cfg(not(target_os = "none"))]
    pub fn new(pid: u32, slot: usize, shared_raw: bool, view: Box<M>) -> Arc<Self> {
        Arc::new(Self {
            pid,
            slot,
            shared_raw,
            returned: AtomicBool::new(false),
            #[cfg(not(target_os = "none"))]
            state: Mutex::new(Handoff::new(view)),
            #[cfg(target_os = "none")]
            state: ControlLock::new(Handoff::new(view)),
            #[cfg(not(target_os = "none"))]
            changed: Condvar::new(),
        })
    }
    fn state(&self) -> impl core::ops::DerefMut<Target = Handoff<Box<M>>> + '_ {
        #[cfg(not(target_os = "none"))]
        {
            self.state.lock().unwrap()
        }
        #[cfg(target_os = "none")]
        {
            self.state.lock()
        }
    }
    /// The owning CPU lost admission before publishing the record.
    #[cfg(not(target_os = "none"))]
    pub fn withdraw(&self) -> Box<M> {
        self.state().retire().expect("unpublished handoff")
    }
    /// Safe under the queue/domain locks: notification never drops a task attachment.
    pub fn abort(&self) {
        self.state().abort();
        #[cfg(not(target_os = "none"))]
        self.changed.notify_one();
    }
    pub fn aborted(&self) -> bool {
        self.state().aborted()
    }
    /// Called outside scheduler locks, just like ordinary checkpoint retirement.
    pub fn retire_access(&self) {
        let old = self.state().retire();
        drop(old);
    }
    pub fn prepare(&self, view: Box<M>) {
        self.state().prepare(view);
    }
    pub fn take_prepared(&self) -> Option<Box<M>> {
        self.state().returned()
    }
    /// Scope custody and the queue mutex have already been released.
    pub fn resume(&self) {
        let old = self.state().release();
        #[cfg(not(target_os = "none"))]
        self.changed.notify_one();
        drop(old);
    }
    #[cfg(not(target_os = "none"))]
    pub fn wait(&self) -> Option<Box<M>> {
        let mut state = self.state.lock().unwrap();
        loop {
            match state.step() {
                Step::Wait => state = self.changed.wait(state).unwrap(),
                Step::Resume(next) => return Some(next),
                Step::Return(old) => {
                    // Releasing access may notify the same scheduler.
                    drop(state);
                    drop(old);
                    return None;
                }
            }
        }
    }
}

/// No mapping handoff is needed to decide whether a timer can be renewed.
pub(crate) struct Slice<'a, C: Cpu, F> {
    pub epoch: Option<&'a Epoch<C>>,
    pub domain: Option<&'a Arc<Domain<C::Access>>>,
    pub slot: usize,
    pub continuation: F,
    pub handoff: Option<Instant>,
}
impl<C: Cpu, F: Fn() -> bool> trames_engine::SliceControl for Slice<'_, C, F> {
    fn can_extend_slice(&self) -> bool {
        let (Some(epoch), Some(domain)) = (self.epoch, self.domain) else {
            return false;
        };
        !epoch.control.stopped()
            && !epoch.has_ready_for(self.slot)
            && !domain.interrupted()
            && (self.continuation)()
    }
    fn wake_covered(&self, due: Instant) -> bool {
        self.handoff.is_some_and(|until| due <= until)
    }
    fn maintenance_deadline(&self) -> Option<Instant> {
        let epoch = self.epoch?;
        if epoch.idle_slots() != 0 {
            return None;
        }
        epoch.preemption_hint()
    }
}

#[cfg(not(target_os = "none"))]
pub(crate) struct Pause<'a, C: Cpu, F> {
    pub slice: Slice<'a, C, F>,
    pub pid: u32,
    pub shared_raw: bool,
}
#[cfg(not(target_os = "none"))]
impl<C: Cpu, F: Fn() -> bool> trames_engine::MemoryPause<C::Access> for Pause<'_, C, F> {
    fn can_extend_slice(&self) -> bool {
        trames_engine::SliceControl::can_extend_slice(&self.slice)
    }
    fn pause(&mut self, view: &mut Option<Box<C::Access>>) -> bool {
        let (Some(epoch), Some(domain)) = (self.slice.epoch, self.slice.domain) else {
            return false;
        };
        if !domain.memory_pause_requested() || epoch.control.stopped() {
            return false;
        }
        let paused = {
            let mut q = epoch.queues.lock();
            if epoch.control.stopped() {
                return false;
            }
            let Some(paused) =
                q.domains
                    .pause_memory_worker(self.pid, self.slice.slot, self.shared_raw, view)
            else {
                return false;
            };
            if q.domains.notify_ready() {
                epoch.notify(&mut q);
            }
            paused
        };
        *view = paused.wait();
        view.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{Memory, Permissions, TaskAccess, TaskMemory};

    fn memory<M: TaskAccess>() -> (Memory, M::Context, Box<M>) {
        let mut memory = Memory::default();
        memory.map(0x10000, 4096, Permissions::RW).unwrap();
        let mut registry = Default::default();
        let view = Box::new(M::acquire(&mut memory, &mut registry).unwrap().unwrap());
        (memory, registry, view)
    }

    #[test]
    fn mapping_pause_retires_old_view_before_publishing_unmap_to_original_thread() {
        mapping::<TaskMemory>();
        #[cfg(trames_interpreter_conformance)]
        mapping::<trames_memory::parallel::View>();
    }
    fn mapping<M: TaskAccess>() {
        let (mut memory, mut registry, view) = memory::<M>();
        let paused = Paused::new(1, 7, false, view);
        let peer = paused.clone();
        let worker = std::thread::spawn(move || {
            let original = std::thread::current().id();
            let view = peer.wait().expect("published task access");
            assert_eq!(std::thread::current().id(), original);
            assert!(view.read_array::<8>(0x10000).is_err());
        });
        assert!(!memory.tasks_idle());
        paused.retire_access();
        assert!(memory.tasks_idle());
        memory.unmap(0x10000, 4096).unwrap();
        memory.publish_joined().unwrap();
        paused.prepare(Box::new(
            M::acquire(&mut memory, &mut registry).unwrap().unwrap(),
        ));
        paused.resume();
        worker.join().unwrap();
        assert!(memory.tasks_idle());
    }

    #[test]
    fn cancellation_before_wait_releases_real_view_without_lost_wake() {
        cancellation::<TaskMemory>();
        #[cfg(trames_interpreter_conformance)]
        cancellation::<trames_memory::parallel::View>();
    }
    fn cancellation<M: TaskAccess>() {
        let (memory, _, view) = memory::<M>();
        let paused = Paused::new(1, 0, false, view);
        paused.abort();
        assert!(std::thread::spawn(move || paused.wait())
            .join()
            .unwrap()
            .is_none());
        assert!(memory.tasks_idle());
    }

    #[test]
    fn aborted_entry_keeps_prepared_view_for_its_cold_returned_job() {
        aborted::<TaskMemory>();
        #[cfg(trames_interpreter_conformance)]
        aborted::<trames_memory::parallel::View>();
    }
    fn aborted<M: TaskAccess>() {
        let (mut memory, mut registry, view) = memory::<M>();
        let paused = Paused::new(1, 0, false, view);
        paused.retire_access();
        memory.protect(0x10000, 4096, Permissions::R).unwrap();
        memory.publish_joined().unwrap();
        paused.prepare(Box::new(
            M::acquire(&mut memory, &mut registry).unwrap().unwrap(),
        ));
        paused.abort();
        assert!(paused.wait().is_none());
        paused.returned.store(true, Ordering::Relaxed);
        // Resume can race between the returner's published bit and its take.
        paused.resume();
        let mut resumed = paused
            .take_prepared()
            .expect("original returned job's access");
        assert!(resumed.write_array(0x10000, [1u8; 8]).is_err());
        assert_eq!(resumed.read_array::<8>(0x10000).unwrap(), [0; 8]);
        paused.resume();
        drop(resumed);
        assert!(memory.tasks_idle());
    }
}
