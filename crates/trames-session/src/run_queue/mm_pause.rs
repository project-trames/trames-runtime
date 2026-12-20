// SPDX-License-Identifier: GPL-3.0-or-later
//! Same-worker mapping rendezvous. Only View custody crosses this boundary;
//! the Job, CPU state, execution lease and hardware processor stay in place.
use super::*;
use trames_kernel::execution::handoff::Handoff;
#[cfg(not(target_os = "none"))]
use trames_kernel::execution::handoff::Step;
use trames_memory::parallel::View;

pub(crate) struct Paused {
    pub pid: u32,
    pub slot: usize,
    /// Frozen for this handoff, while its real CPU cannot change options.
    pub shared_raw: bool,
    pub returned: AtomicBool,
    #[cfg(not(target_os = "none"))]
    state: Mutex<Handoff<Box<View>>>,
    #[cfg(target_os = "none")]
    state: ControlLock<Handoff<Box<View>>>,
    #[cfg(not(target_os = "none"))]
    changed: Condvar,
}
impl Paused {
    #[cfg(not(target_os = "none"))]
    pub fn new(pid: u32, slot: usize, shared_raw: bool, view: Box<View>) -> Arc<Self> {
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
    fn state(&self) -> impl core::ops::DerefMut<Target = Handoff<Box<View>>> + '_ {
        #[cfg(not(target_os = "none"))]
        {
            self.state.lock().unwrap()
        }
        #[cfg(target_os = "none")]
        {
            self.state.lock()
        }
    }
    /// Safe under the queue/domain locks: notification never drops a View.
    pub fn abort(&self) {
        self.state().abort();
        #[cfg(not(target_os = "none"))]
        self.changed.notify_one();
    }
    pub fn aborted(&self) -> bool {
        self.state().aborted()
    }
    /// Called outside scheduler locks, just like ordinary checkpoint View drop.
    pub fn retire_view(&self) {
        let old = self.state().retire();
        drop(old);
    }
    pub fn prepare(&self, view: Box<View>) {
        self.state().prepare(view);
    }
    pub fn take_prepared(&self) -> Option<Box<View>> {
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
    pub fn wait(&self) -> Option<Box<View>> {
        let mut state = self.state.lock().unwrap();
        loop {
            match state.step() {
                Step::Wait => state = self.changed.wait(state).unwrap(),
                Step::Resume(next) => return Some(next),
                Step::Return(old) => {
                    // View destruction may notify the same scheduler.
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
    pub domain: Option<&'a Arc<Domain>>,
    pub slot: usize,
    pub continuation: F,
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
    fn maintenance_deadline(&self) -> Option<Instant> {
        let epoch = self.epoch?;
        if epoch.idle_slots.load(Ordering::Acquire) != 0 {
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
impl<C: Cpu, F: Fn() -> bool> trames_engine::MemoryPause for Pause<'_, C, F> {
    fn can_extend_slice(&self) -> bool {
        trames_engine::SliceControl::can_extend_slice(&self.slice)
    }
    fn pause(&mut self, view: &mut Option<Box<View>>) -> bool {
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
    use trames_memory::{CpuMemory, Memory, Permissions};

    fn memory() -> (Memory, trames_memory::parallel::Registry, Box<View>) {
        let mut memory = Memory::default();
        memory.map(0x10000, 4096, Permissions::RW).unwrap();
        let mut registry = Default::default();
        let view = Box::new(memory.parallel_view(&mut registry).unwrap());
        (memory, registry, view)
    }

    #[test]
    fn mapping_pause_retires_old_view_before_publishing_unmap_to_original_thread() {
        let (mut memory, mut registry, view) = memory();
        let paused = Paused::new(1, 7, false, view);
        let peer = paused.clone();
        let worker = std::thread::spawn(move || {
            let original = std::thread::current().id();
            let view = peer.wait().expect("published View");
            assert_eq!(std::thread::current().id(), original);
            assert!(view.read_array::<8>(0x10000).is_err());
        });
        assert!(!memory.parallel_views_quiescent());
        paused.retire_view();
        assert!(memory.parallel_views_quiescent());
        memory.unmap(0x10000, 4096).unwrap();
        memory.commit_parallel().unwrap();
        paused.prepare(Box::new(memory.parallel_view(&mut registry).unwrap()));
        paused.resume();
        worker.join().unwrap();
        assert!(memory.parallel_views_quiescent());
    }

    #[test]
    fn cancellation_before_wait_releases_real_view_without_lost_wake() {
        let (memory, _, view) = memory();
        let paused = Paused::new(1, 0, false, view);
        paused.abort();
        assert!(std::thread::spawn(move || paused.wait())
            .join()
            .unwrap()
            .is_none());
        assert!(memory.parallel_views_quiescent());
    }

    #[test]
    fn aborted_entry_keeps_prepared_view_for_its_cold_returned_job() {
        let (mut memory, mut registry, view) = memory();
        let paused = Paused::new(1, 0, false, view);
        paused.retire_view();
        memory.protect(0x10000, 4096, Permissions::R).unwrap();
        memory.commit_parallel().unwrap();
        paused.prepare(Box::new(memory.parallel_view(&mut registry).unwrap()));
        paused.abort();
        assert!(paused.wait().is_none());
        paused.returned.store(true, Ordering::Relaxed);
        // Resume can race between the returner's published bit and its take.
        paused.resume();
        let mut resumed = paused
            .take_prepared()
            .expect("original returned Job's View");
        assert!(resumed.write_array(0x10000, [1u8; 8]).is_err());
        assert_eq!(resumed.read_array::<8>(0x10000).unwrap(), [0; 8]);
        paused.resume();
        drop(resumed);
        assert!(memory.parallel_views_quiescent());
    }
}
