// SPDX-License-Identifier: GPL-3.0-or-later
//! Recording-owned immutable roots and lazy descriptor snapshots. Submission
//! visits command buffers and current sets, never a complete static resource DAG.
use super::*;
pub(super) fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("TRAMES_VULKAN_SUBMISSION_SUMMARIES")
            .map_or(true, |v| !matches!(v.as_str(), "0" | "false" | "off"))
    })
}
/// Bound buffers/images are immutable after admission. Views and framebuffers
/// have a fixed structural closure; shaders/layouts/pipelines own no guest RAM.
/// Descriptor slots and secondary recordings are handled separately below.
pub(super) fn binding_scope(object: &Object, scope: &mut coherent::Scope) {
    if let Some(binding) = object.memory_binding.get() {
        scope.binding(binding);
    }
    if matches!(
        object.kind,
        Kind::ImageView | Kind::BufferView | Kind::Framebuffer
    ) {
        for dependency in object.deps.borrow().iter() {
            binding_scope(dependency, scope);
        }
    }
}
// No extra summary ownership for native-only metadata. The command's original
// dependency graph still owns every native handle through execution completion.
pub(super) fn retained(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Buffer
            | Kind::Image
            | Kind::ImageView
            | Kind::BufferView
            | Kind::Framebuffer
            | Kind::DescriptorSet
            | Kind::CommandBuffer
    )
}
fn bindings(object: &Object, out: &mut coherent::Builder) {
    if let Some(binding) = object.memory_binding.get() {
        out.binding(binding);
    }
    if matches!(
        object.kind,
        Kind::ImageView | Kind::BufferView | Kind::Framebuffer
    ) {
        for dependency in object.deps.borrow().iter() {
            bindings(dependency, out);
        }
    }
}
pub(super) struct DescriptorSnapshot {
    pub(super) _roots: Vec<Rc<Object>>,
    pub(super) scope: coherent::Scope,
}
impl DescriptorSnapshot {
    pub(super) fn new(roots: Vec<Rc<Object>>) -> Self {
        let mut scope = coherent::Scope::default();
        for object in &roots {
            binding_scope(object, &mut scope);
        }
        Self {
            _roots: roots,
            scope,
        }
    }
}
struct Combined {
    snapshots: Vec<Weak<DescriptorSnapshot>>,
    scope: coherent::Scope,
}
pub(super) struct Recording {
    // These roots keep their immutable transitive closure alive even after a
    // timeline-complete command buffer resets before its private fence signals.
    roots: Vec<Rc<Object>>,
    pending: Vec<usize>,
    finished: bool,
    scope: coherent::Scope,
    sets: Vec<Rc<Object>>,
    children: Vec<Rc<Object>>,
    combined: RefCell<Option<Combined>>,
}
impl Default for Recording {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            pending: Vec::new(),
            finished: false,
            scope: Default::default(),
            sets: Vec::new(),
            children: Vec::new(),
            combined: RefCell::new(None),
        }
    }
}
impl Recording {
    pub(super) fn reset(&mut self) {
        self.combined.get_mut().take();
        self.roots.clear();
        self.pending.clear();
        self.finished = false;
        self.sets.clear();
        self.children.clear();
        self.scope = Default::default();
    }

    pub(super) fn retain(&mut self, object: &Rc<Object>, position: usize) {
        self.combined.get_mut().take();
        match object.kind {
            Kind::DescriptorSet => self.sets.push(object.clone()),
            Kind::CommandBuffer => self.children.push(object.clone()),
            _ => {
                self.pending.push(position);
                self.finished = false;
            }
        }
    }
    pub(super) fn finish(&mut self, deps: &[Rc<Object>]) {
        if self.finished {
            return;
        }
        // Original Dependencies admits each root once; positions are stable
        // during recording. Reset clears pending before any later dereference.
        let mut scope = coherent::Builder::default();
        for object in &self.roots {
            bindings(object, &mut scope);
        }
        for position in self.pending.drain(..) {
            let object = &deps[position];
            bindings(object, &mut scope);
            self.roots.push(object.clone());
        }
        self.scope = scope.finish();
        self.finished = true;
    }
    fn combined(&self) -> coherent::Scope {
        let mut cached = self.combined.borrow_mut();
        if let Some(old) = cached.as_ref() {
            if self
                .sets
                .iter()
                .zip(&old.snapshots)
                .all(|(set, snapshot)| set.descriptors().borrow().snapshot_matches(snapshot))
            {
                return old.scope.clone();
            }
        }
        let snapshots: Vec<_> = self
            .sets
            .iter()
            .map(|set| set.descriptors().borrow_mut().snapshot())
            .collect();
        let mut scope = self.scope.clone();
        for snapshot in &snapshots {
            scope.extend(&snapshot.scope);
        }
        let result = scope.clone();
        *cached = Some(Combined {
            snapshots: snapshots.iter().map(Rc::downgrade).collect(),
            scope,
        });
        result
    }
}
pub(super) struct Capture {
    pub(super) commands: Vec<Rc<Object>>,
    pub(super) sets: Vec<Rc<Object>>,
    pub(super) scope: coherent::Scope,
    recordings: Vec<Rc<Recording>>,
    snapshots: Vec<Rc<DescriptorSnapshot>>,
}
impl Capture {
    pub(super) fn new(mut pending: Vec<Rc<Object>>) -> Self {
        let mut commands: dependencies::Dependencies<Object> = Vec::new().into();
        let mut sets: dependencies::Dependencies<Object> = Vec::new().into();
        let mut recordings = Vec::new();

        let mut scope = coherent::Scope::default();
        while let Some(command) = pending.pop() {
            if !commands.insert(command.clone()) {
                continue;
            }
            command.finish_summary();
            if let Some(holder) = &command.record_summary {
                if let Some(recording) = holder.borrow().as_ref() {
                    pending.extend(recording.children.iter().cloned());
                    for set in &recording.sets {
                        sets.insert(set.clone());
                    }
                    let current = recording.combined();
                    scope.extend(&current);
                    recordings.push(recording.clone());
                }
            }
        }
        let sets = sets.into_vec();
        let snapshots = sets
            .iter()
            .map(|set| set.descriptors().borrow_mut().snapshot())
            .collect();
        Self {
            commands: commands.into_vec(),
            sets,
            scope,
            recordings,
            snapshots,
        }
    }
}
// Submission owns Capture: both immutable recording roots and descriptor-slot
// snapshots outlive resets/updates until the original bookkeeping fence retires.

pub(super) struct Holds {
    _recordings: Vec<Rc<Recording>>,
    _snapshots: Vec<Rc<DescriptorSnapshot>>,
}
impl Capture {
    pub(super) fn into_parts(self) -> (Vec<Rc<Object>>, Vec<Rc<Object>>, coherent::Scope, Holds) {
        (
            self.commands,
            self.sets,
            self.scope,
            Holds {
                _recordings: self.recordings,
                _snapshots: self.snapshots,
            },
        )
    }
}
