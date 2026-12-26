// SPDX-License-Identifier: GPL-3.0-or-later
//! VM lookup only at worker assignment. Generated code never consults this map.
use super::{code_cache, fastmem, Stop};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock, Weak,
    },
};

pub struct Vm {
    pub(super) membase: Arc<AtomicUsize>,
    pub(super) arena: Option<Arc<fastmem::Arena>>,
    // Bounded diagnostic execution and cooperative execution have different
    // exits. Never link their blocks together, even on simultaneous workers.
    pub(super) caches: [Arc<code_cache::Cache>; 2],
    workers: Mutex<Vec<Weak<Slot>>>,
}
// The worker owns this registration across assignment returns. Neither an idle
// worker nor an interrupt retained by a previous assignment keeps the VM alive.
pub(super) struct Binding {
    pub id: u64,
    pub vm: Weak<Vm>,
    slot: Arc<Slot>,
    last: Weak<Stop>,
}
#[derive(Default)]
struct Slot {
    // Only rebinding a new assignment and invalidation touch this lock.
    stop: Mutex<Weak<Stop>>,
    active: AtomicBool,
}
pub(super) struct Execution(Arc<Slot>);

impl Binding {
    pub fn enter(&mut self, stop: &Arc<Stop>) -> Execution {
        if self.last.as_ptr() != Arc::as_ptr(stop) {
            self.last = Arc::downgrade(stop);
            *self.slot.stop.lock().unwrap() = self.last.clone();
        }
        // A reset must either see this worker or precede its cache lookups.
        // The acquire RMW reads the preceding release sequence on this slot.
        // A release store paired only with a load could miss both changes.
        self.slot.active.swap(true, Ordering::Acquire);
        Execution(self.slot.clone())
    }
}

impl Drop for Execution {
    fn drop(&mut self) {
        // Keep the reset's release sequence intact even if it raced this exit.
        self.0.active.swap(false, Ordering::Release);
    }
}

impl Vm {
    #[cfg(test)]
    pub(super) fn active_workers(&self) -> usize {
        self.workers
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|s| s.active.load(Ordering::Acquire))
            .count()
    }
    pub fn sync(&self, view: &mut trames_memory::parallel::View) {
        if let Some(arena) = &self.arena {
            arena.sync(view);
        }
    }

    pub(super) fn bind(self: &Arc<Self>, id: u64) -> Binding {
        let slot = Arc::default();
        let mut workers = self.workers.lock().unwrap();
        workers.retain(|worker| worker.strong_count() != 0);
        workers.push(Arc::downgrade(&slot));
        Binding {
            id,
            vm: Arc::downgrade(self),
            slot,
            last: Weak::new(),
        }
    }

    pub fn invalidate(&self) {
        for cache in &self.caches {
            cache.reset();
        }
        for slot in self
            .workers
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
        {
            let stop = slot.stop.lock().unwrap();
            // Publish the reset even to a worker just entering from idle. The
            // slot lock ensures the request cannot follow a token replacement.
            if slot.active.fetch_or(false, Ordering::Release) {
                if let Some(stop) = stop.upgrade() {
                    super::super::ExecutionInterrupt::request_exit(&*stop);
                }
            }
        }
    }
}
pub fn acquire(identity: u64) -> Arc<Vm> {
    static VMS: OnceLock<Mutex<HashMap<u64, Weak<Vm>>>> = OnceLock::new();
    let mut vms = VMS.get_or_init(Mutex::default).lock().unwrap();
    if let Some(vm) = vms.get(&identity).and_then(Weak::upgrade) {
        return vm;
    }
    vms.retain(|_, vm| vm.strong_count() != 0);
    let arena = fastmem::Arena::new().ok();
    let membase = arena
        .as_ref()
        .map_or_else(|| Arc::new(AtomicUsize::new(0)), |a| a.membase.clone());
    let vm = Arc::new(Vm {
        membase,
        arena: arena.map(Arc::new),
        caches: Default::default(),
        workers: Mutex::default(),
    });
    vms.insert(identity, Arc::downgrade(&vm));
    vm
}

impl trames_memory::ExecutionState for Vm {
    fn invalidate_instructions(&self) {
        self.invalidate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bound_worker_reuses_a_slot_and_replaces_only_the_assignment_token() {
        let vm = acquire(u64::MAX - 11);
        let mut binding = vm.bind(11);
        let previous: Arc<Stop> = Arc::default();
        drop(binding.enter(&previous));
        let registered = vm.workers.lock().unwrap();
        let slot = binding.slot.clone();
        let token = slot.stop.lock().unwrap();
        // Neither the registry nor the token lock is needed between syscalls.
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let binding = &mut binding;
            let previous = &previous;
            scope.spawn(move || {
                drop(binding.enter(previous));
                send.send(()).unwrap();
            });
            let done = receive.recv_timeout(std::time::Duration::from_secs(2));
            drop(token);
            drop(registered);
            done.unwrap();
        });
        vm.invalidate();
        assert_eq!(previous.flag.load(Ordering::Acquire), 0);
        let next: Arc<Stop> = Arc::default();
        let guard = binding.enter(&next);
        vm.invalidate();
        assert_eq!(previous.flag.load(Ordering::Acquire), 0);
        assert_eq!(next.flag.load(Ordering::Acquire), 1);
        drop((guard, binding, slot));
        let _replacement = vm.bind(11);
        assert_eq!(vm.workers.lock().unwrap().len(), 1);
    }
}
