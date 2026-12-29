// SPDX-License-Identifier: GPL-3.0-or-later
//! VM lookup only at worker assignment. Generated code never consults this map.
use super::{code_cache, fastmem, Stop};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock, Weak,
    },
    time::{Duration, Instant},
};

static VMS: OnceLock<Mutex<HashMap<u64, Weak<Vm>>>> = OnceLock::new();

// Above the normal cache size, keep a short burst of recent address spaces
// resident together. Do not sweep on hits or while entering generated code.
const BURST_IDLE: Duration = Duration::from_millis(32);

struct Resident {
    arena: Arc<fastmem::Arena>,
    used: Instant,
    // LRU insertion under pressure. One more lease promotes a new mm.
    probation: bool,
}

#[derive(Default)]
struct Residency {
    current: Option<Resident>,
    // Layout hints only. The mm's pages and active aliases remain the
    // sole owners of the underlying slabs.
    allocators: Vec<trames_memory::FastmemAllocator>,
}

pub struct Vm {
    resident: Mutex<Residency>,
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
    // Pin for the entire worker assignment, including sync, faults and exits.
    // A sleeping mm retains its code and canonical pages even if its aliases
    // must be retired. Generated code takes membase from each new entry.
    pub(super) fn lease(&self) -> Option<Arc<fastmem::Arena>> {
        let mut slot = self.resident.lock().unwrap();
        if let Some(resident) = slot.current.as_mut() {
            resident.used = Instant::now();
            resident.probation = false;
            return Some(resident.arena.clone());
        }
        let (mut arena, probation) = acquire_arena()?;
        if !slot.allocators.is_empty() {
            arena.swap_allocators(&mut slot.allocators);
        }
        let arena = Arc::new(arena);
        slot.current = Some(Resident {
            arena: arena.clone(),
            used: Instant::now(),
            probation,
        });
        Some(arena)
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

fn acquire_arena() -> Option<(fastmem::Arena, bool)> {
    let candidates = std::cell::OnceCell::new();
    let snapshot = || {
        candidates.get_or_init(|| {
            VMS.get_or_init(Mutex::default)
                .lock()
                .unwrap()
                .values()
                .cloned()
                .collect::<Vec<_>>()
        })
    };
    if let Some(excess) =
        trames_memory::FastmemReservation::compact_idle_surplus(fastmem::ARENA_BITS as u8)
    {
        if let Some(arena) = take_idle(snapshot(), Instant::now(), Reclaim::Cold(excess)) {
            return Some((arena, false));
        }
    }
    match fastmem::Arena::new() {
        Ok(arena) => Some((arena, false)),
        // Fragmentation can prevent mmap before the budget is reached.
        // At the hard limit even a recently run mm may yield its idle VA.
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::OutOfMemory
            ) =>
        {
            take_idle(snapshot(), Instant::now(), Reclaim::Pressure).map(|arena| (arena, true))
        }
        Err(_) => None,
    }
}

enum Reclaim {
    // Reuse one cold slot and shed up to this many additional cold slots.
    Cold(usize),
    // A new reservation was refused. Reuse exactly one idle slot.
    Pressure,
}

fn take_idle(candidates: &[Weak<Vm>], now: Instant, reclaim: Reclaim) -> Option<fastmem::Arena> {
    let idle = candidates
        .iter()
        .filter_map(Weak::upgrade)
        .filter_map(|vm| {
            let (used, probation) = {
                let slot = vm.resident.try_lock().ok()?;
                let entry = slot.current.as_ref()?;
                (Arc::strong_count(&entry.arena) == 1).then_some((entry.used, entry.probation))?
            };
            let cold = now.saturating_duration_since(used) >= BURST_IDLE;
            if !cold && matches!(reclaim, Reclaim::Cold(_)) {
                return None;
            }
            // Cold first. If every idle window is recent, stream a one-shot
            // working set through the last victim instead of evicting the next
            // mm in a round-robin scan on every assignment.
            Some(((!cold && !probation, used), vm))
        });
    let mut arena = if let Reclaim::Cold(surplus @ 1..) = reclaim {
        let mut idle: Vec<_> = idle.collect();
        idle.sort_unstable_by_key(|(key, _)| *key);
        let mut victims = idle
            .into_iter()
            .filter_map(|((_, used), vm)| detach(&vm, used));
        let arena = victims.next()?;
        // Neither the registry nor a victim's slot is locked during retirement.
        // Reuse the oldest VA and unmap only surplus, still-idle reservations.
        for extra in victims.take(surplus) {
            drop(extra);
        }
        arena
    } else {
        let ((_, used), vm) = idle.min_by_key(|(key, _)| *key)?;
        detach(&vm, used)?
    };
    arena.recycle();
    Some(arena)
}

// Only the slot can issue a new lease. Recheck the owner count under that
// same lock after selection so a worker entering meanwhile always wins.
fn detach(vm: &Vm, used: Instant) -> Option<fastmem::Arena> {
    let mut slot = vm.resident.try_lock().ok()?;
    let entry = slot.current.as_ref()?;
    if entry.used != used || Arc::strong_count(&entry.arena) != 1 {
        return None;
    }
    let entry = slot.current.take()?;
    let mut arena = match Arc::try_unwrap(entry.arena) {
        Ok(arena) => arena,
        Err(arena) => {
            slot.current = Some(Resident { arena, ..entry });
            return None;
        }
    };
    arena.swap_allocators(&mut slot.allocators);
    Some(arena)
}

pub fn acquire(identity: u64) -> Arc<Vm> {
    let mut vms = VMS.get_or_init(Mutex::default).lock().unwrap();
    if let Some(vm) = vms.get(&identity).and_then(Weak::upgrade) {
        return vm;
    }
    vms.retain(|_, vm| vm.strong_count() != 0);
    let vm = Arc::new(Vm {
        resident: Mutex::default(),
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
    fn only_idle_mms_lose_aliases_and_reentry_preserves_the_code_cache() {
        let vm = acquire(u64::MAX - 12);
        let candidates = [Arc::downgrade(&vm)];
        let first = vm.lease().unwrap();
        let previous = Arc::downgrade(&first);
        let second = vm.lease().unwrap();
        let generation = vm.caches[1].generation();
        assert!(Arc::ptr_eq(&first, &second));
        drop(first);
        assert!(take_idle(&candidates, Instant::now(), Reclaim::Pressure).is_none());
        drop(second);
        drop(take_idle(&candidates, Instant::now(), Reclaim::Pressure).unwrap());
        assert!(previous.upgrade().is_none());
        let _fresh = vm.lease().unwrap();
        assert!(Arc::ptr_eq(&generation, &vm.caches[1].generation()));
    }

    // Private slots keep the clock and eviction order independent of other tests.
    fn private_vms<const N: usize>() -> [Arc<Vm>; N] {
        std::array::from_fn(|_| {
            Arc::new(Vm {
                resident: Mutex::default(),
                caches: Default::default(),
                workers: Mutex::default(),
            })
        })
    }

    #[test]
    fn burst_reuses_oldest_cold_window_and_trims_only_idle_surplus() {
        let vms = private_vms::<5>();
        let pinned = vms[0].lease().unwrap();
        let bases = vms.each_ref().map(|vm| vm.lease().unwrap().base().unwrap());
        let candidates = [4, 2, 3, 0, 1].map(|i| Arc::downgrade(&vms[i]));
        let start = Instant::now();
        for (i, vm) in vms.iter().enumerate() {
            vm.resident.lock().unwrap().current.as_mut().unwrap().used =
                start + Duration::from_millis(i as u64);
        }
        let cutoff = start + Duration::from_millis(3);
        let now = cutoff + BURST_IDLE;
        let reused = take_idle(&candidates, now, Reclaim::Cold(1)).unwrap();
        assert_eq!(reused.base(), Some(bases[1]));
        assert_eq!(
            vms.each_ref()
                .map(|vm| vm.resident.lock().unwrap().current.is_some()),
            [true, false, false, true, true]
        );
        assert_eq!(pinned.base(), Some(bases[0]));
        // A newer lease between selection and detach must win, even if it
        // has already returned by the time the slot can be locked again.
        vms[3]
            .resident
            .lock()
            .unwrap()
            .current
            .as_mut()
            .unwrap()
            .used = start + BURST_IDLE;
        assert!(detach(&vms[3], cutoff).is_none());
        assert!(take_idle(&candidates, now, Reclaim::Cold(4)).is_none());
        drop(pinned);
        assert_eq!(
            take_idle(&candidates, now, Reclaim::Cold(0))
                .unwrap()
                .base(),
            Some(bases[0])
        );
    }

    #[test]
    fn pressure_reuses_one_shot_windows_until_their_next_hit() {
        let vms = private_vms::<3>();
        let candidates = vms.each_ref().map(Arc::downgrade);
        let bases = vms.each_ref().map(|vm| vm.lease().unwrap().base().unwrap());
        let start = Instant::now();
        for (i, vm) in vms.iter().enumerate() {
            let mut slot = vm.resident.lock().unwrap();
            let entry = slot.current.as_mut().unwrap();
            entry.used = start + Duration::from_millis(i as u64);
            entry.probation = i != 0;
        }
        // The middle owner gets a second assignment before the next miss.
        // All three are recent. Only the newest is still on probation.
        drop(vms[1].lease().unwrap());
        let now = start + Duration::from_millis(3);
        let victim = take_idle(&candidates, now, Reclaim::Pressure).unwrap();
        assert_eq!(victim.base(), Some(bases[2]));
        assert_eq!(vms[1].lease().unwrap().base(), Some(bases[1]));
        drop(victim);
        let victim = take_idle(&candidates, now + BURST_IDLE, Reclaim::Pressure).unwrap();
        assert_eq!(victim.base(), Some(bases[0]));
    }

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
