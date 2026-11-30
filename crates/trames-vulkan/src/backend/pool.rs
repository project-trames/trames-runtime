// SPDX-License-Identifier: GPL-3.0-or-later
//! Original pool children and live recording interests. All state belongs to
//! the existing Context lease; no global graph registry, lock or worker exists.
use super::*;
use std::rc::Weak;
struct Recorder {
    command: Option<Weak<Object>>,
    active: usize,
}
#[derive(Default)]
struct Recorders {
    slots: Vec<Recorder>,
    free: Vec<usize>,
    active: Vec<usize>,
}
impl Recorders {
    fn insert(&mut self, command: Weak<Object>) -> usize {
        let index = self.free.pop().unwrap_or_else(|| {
            let index = self.slots.len();
            self.slots.push(Recorder {
                command: None,
                active: 0,
            });
            index
        });
        self.slots[index] = Recorder {
            command: Some(command),
            active: self.active.len(),
        };
        self.active.push(index);
        index
    }
    fn remove(&mut self, index: usize) {
        let position = self.slots[index].active;
        self.slots[index].command = None;
        self.active.swap_remove(position);
        if position < self.active.len() {
            self.slots[self.active[position]].active = position;
        }
        self.free.push(index);
    }
}
pub(super) struct Pool {
    pub(super) children: RefCell<Vec<u64>>,
    recorders: RefCell<Recorders>,
}
impl Pool {
    pub(super) fn for_kind(kind: Kind) -> Option<Box<Self>> {
        if !matches!(kind, Kind::CommandPool | Kind::DescriptorPool) {
            return None;
        }
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ENABLED.get_or_init(|| {
            std::env::var("TRAMES_VULKAN_POOL_INDEX")
                .map_or(true, |v| !matches!(v.as_str(), "0" | "false" | "off"))
        }) {
            return None;
        }
        Some(Box::new(Self {
            children: RefCell::new(Vec::new()),
            recorders: Default::default(),
        }))
    }
    pub(super) fn recordings(&self) -> Vec<Rc<Object>> {
        let entries = self.recorders.borrow();
        entries
            .active
            .iter()
            .filter_map(|&index| entries.slots[index].command.as_ref().unwrap().upgrade())
            .collect()
    }
}
pub(super) struct RecordingLink {
    pool: Weak<Object>,
    slot: usize,
}
impl Drop for RecordingLink {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            pool.pool
                .as_ref()
                .unwrap()
                .recorders
                .borrow_mut()
                .remove(self.slot);
        }
    }
}
pub(super) fn register(command: &Object, pool: &Rc<Object>) -> RecordingLink {
    let slot = pool
        .pool
        .as_ref()
        .unwrap()
        .recorders
        .borrow_mut()
        .insert(command.self_weak.clone());
    RecordingLink {
        pool: Rc::downgrade(pool),
        slot,
    }
}
impl Backend {
    fn unlink_pool_child(&self, object: &Object) {
        let index = object.pool_slot.replace(usize::MAX);
        if index == usize::MAX {
            return;
        }
        let deps = object.deps.borrow();
        let pool = &deps[0];
        let mut children = pool.pool.as_ref().unwrap().children.borrow_mut();
        children.swap_remove(index);
        if index < children.len() {
            self.objects[&children[index]].pool_slot.set(index);
        }
    }
    pub(super) fn pool_children(&self, pool: &Rc<Object>, kind: Kind) -> Vec<Rc<Object>> {
        if let Some(index) = pool.pool.as_ref() {
            return index
                .children
                .borrow()
                .iter()
                .map(|id| self.objects[id].clone())
                .collect();
        }
        self.objects
            .values()
            .filter(|c| {
                c.kind == kind && c.deps.borrow().first().is_some_and(|p| Rc::ptr_eq(p, pool))
            })
            .cloned()
            .collect()
    }
    pub(super) fn descriptor_recordings(&self, pool: &Rc<Object>) -> Vec<Rc<Object>> {
        if let Some(index) = pool.pool.as_ref() {
            return index.recordings();
        }
        self.objects
            .values()
            .filter(|c| {
                c.kind == Kind::CommandBuffer
                    && c.deps.borrow().iter().any(|s| {
                        s.kind == Kind::DescriptorSet && Rc::ptr_eq(&s.deps.borrow()[0], pool)
                    })
            })
            .cloned()
            .collect()
    }
    pub(super) fn remove_pool_children(&mut self, pool: &Rc<Object>, kind: Kind) {
        if let Some(index) = pool.pool.as_ref() {
            for id in index.children.borrow_mut().drain(..) {
                let child = self.objects.remove(&id).expect("original pool child");
                child.pool_slot.set(usize::MAX);
            }
        } else {
            self.objects.retain(|_, c| {
                c.kind != kind || !c.deps.borrow().first().is_some_and(|p| Rc::ptr_eq(p, pool))
            });
        }
    }
    pub(super) fn remove_child_link(&self, object: &Object) {
        self.unlink_pool_child(object);
    }
}
