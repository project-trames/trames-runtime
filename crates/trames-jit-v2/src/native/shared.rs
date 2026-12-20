// SPDX-License-Identifier: GPL-3.0-or-later
//! VM lookup only at worker assignment. Generated code never consults this map.
use super::{code_cache, fastmem};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock, Weak,
    },
};

pub struct Vm {
    pub(super) membase: Arc<AtomicUsize>,
    generation: AtomicU64,
    writes: AtomicU64,
    publication: [AtomicU64; 2],
    pub(super) arena: Option<Arc<Mutex<fastmem::Arena>>>,
    // Bounded diagnostic execution and cooperative execution have different
    // exits. Never link their blocks together, even on simultaneous workers.
    pub(super) caches: [Arc<code_cache::Cache>; 2],
    executing: Mutex<HashMap<usize, Weak<super::super::Stop>>>,
}
pub struct Execution(Arc<Vm>, usize);
impl Vm {
    fn synced(&self, generation: u64, writes: u64, publication: (u64, u64)) -> bool {
        generation != 0
            && self.generation.load(Ordering::Acquire) == generation
            && self.writes.load(Ordering::Relaxed) == writes
            && self.publication[0].load(Ordering::Relaxed) == publication.0
            && self.publication[1].load(Ordering::Relaxed) == publication.1
            && self.generation.load(Ordering::Acquire) == generation
    }
    pub fn sync(&self, view: &mut trames_memory::parallel::View) {
        let generation = view.mm().hardware_generation();
        let writes = view.fastmem_write_round();
        let publication = view.mm().hardware_publication().identity();
        if self.synced(generation, writes, publication) {
            return;
        }
        if let Some(arena) = &self.arena {
            let mut arena = arena.lock().unwrap();
            if self.synced(generation, writes, publication) {
                return;
            }
            self.generation.store(0, Ordering::Release);
            arena.sync(view);
            self.writes.store(writes, Ordering::Relaxed);
            self.publication[0].store(publication.0, Ordering::Relaxed);
            self.publication[1].store(publication.1, Ordering::Relaxed);
            self.generation.store(generation, Ordering::Release);
        }
    }

    pub fn enter(self: &Arc<Self>, stop: &Arc<super::super::Stop>) -> Execution {
        let id = Arc::as_ptr(stop) as usize;
        self.executing
            .lock()
            .unwrap()
            .insert(id, Arc::downgrade(stop));
        Execution(self.clone(), id)
    }
    pub fn invalidate(&self) {
        for cache in &self.caches {
            cache.reset();
        }
        for stop in self
            .executing
            .lock()
            .unwrap()
            .values()
            .filter_map(Weak::upgrade)
        {
            super::super::ExecutionInterrupt::request_exit(&*stop);
        }
    }
}
impl Drop for Execution {
    fn drop(&mut self) {
        self.0.executing.lock().unwrap().remove(&self.1);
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
        generation: AtomicU64::new(0),
        writes: AtomicU64::new(0),
        publication: Default::default(),
        arena: arena.map(|arena| Arc::new(Mutex::new(arena))),
        caches: Default::default(),
        executing: Mutex::default(),
    });
    vms.insert(identity, Arc::downgrade(&vm));
    vm
}

impl trames_memory::ExecutionState for Vm {
    fn invalidate_instructions(&self) {
        self.invalidate();
    }
}
