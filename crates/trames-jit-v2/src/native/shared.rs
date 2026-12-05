// SPDX-License-Identifier: GPL-3.0-or-later
//! VM lookup only at worker assignment. Generated code never consults this map.
use super::{code_cache, fastmem};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock, Weak},
};

pub struct Vm {
    pub arena: Option<Arc<Mutex<fastmem::Arena>>>,
    // Bounded diagnostic execution and cooperative execution have different
    // exits. Never link their blocks together, even on simultaneous workers.
    pub caches: [Arc<code_cache::Cache>; 2],
    executing: Mutex<HashMap<usize, Weak<super::super::Stop>>>,
}
pub struct Execution(Arc<Vm>, usize);
impl Vm {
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
    let vm = Arc::new(Vm {
        arena: fastmem::Arena::new()
            .ok()
            .map(|arena| Arc::new(Mutex::new(arena))),
        caches: Default::default(),
        executing: Mutex::default(),
    });
    vms.insert(identity, Arc::downgrade(&vm));
    vm
}
