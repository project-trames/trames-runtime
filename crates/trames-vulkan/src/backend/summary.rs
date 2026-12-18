// SPDX-License-Identifier: GPL-3.0-or-later
//! Recording-owned immutable roots and lazy descriptor snapshots. Submission
//! visits command buffers and current sets, never a complete static resource DAG.
use super::*;
pub(super) fn enabled() -> bool {
    crate::acceleration::enabled()
}
/// True if Vulkan permits the GPU to write to this resource given its creation
/// usage flags. Pure read-only usages (TRANSFER_SRC, VERTEX, INDEX, UNIFORM,
/// INDIRECT, SAMPLED, INPUT_ATTACHMENT) cannot produce GPU->CPU readbacks.
pub(super) fn object_gpu_writable(object: &Object) -> bool {
    match object.kind {
        Kind::Buffer => {
            const READ_ONLY: u32 = vk::BufferUsageFlags::TRANSFER_SRC.as_raw()
                | vk::BufferUsageFlags::UNIFORM_TEXEL_BUFFER.as_raw()
                | vk::BufferUsageFlags::UNIFORM_BUFFER.as_raw()
                | vk::BufferUsageFlags::INDEX_BUFFER.as_raw()
                | vk::BufferUsageFlags::VERTEX_BUFFER.as_raw()
                | vk::BufferUsageFlags::INDIRECT_BUFFER.as_raw();
            object.flags & !READ_ONLY != 0
        }
        Kind::Image => {
            const READ_ONLY: u32 = vk::ImageUsageFlags::TRANSFER_SRC.as_raw()
                | vk::ImageUsageFlags::SAMPLED.as_raw()
                | vk::ImageUsageFlags::INPUT_ATTACHMENT.as_raw();
            object.flags & !READ_ONLY != 0
        }
        _ => true,
    }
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
pub(super) fn write_binding_scope(object: &Object, scope: &mut coherent::Scope) {
    if let Some(binding) = object.memory_binding.get() {
        if object_gpu_writable(object) {
            scope.binding(binding);
        }
    }
    if matches!(
        object.kind,
        Kind::ImageView | Kind::BufferView | Kind::Framebuffer
    ) {
        for dependency in object.deps.borrow().iter() {
            write_binding_scope(dependency, scope);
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
fn write_bindings(object: &Object, out: &mut coherent::Builder) {
    if let Some(binding) = object.memory_binding.get() {
        if object_gpu_writable(object) {
            out.binding(binding);
        }
    }
    if matches!(
        object.kind,
        Kind::ImageView | Kind::BufferView | Kind::Framebuffer
    ) {
        for dependency in object.deps.borrow().iter() {
            write_bindings(dependency, out);
        }
    }
}
pub(super) struct DescriptorSnapshot {
    pub(super) _roots: Vec<Arc<Object>>,
    pub(super) scope: coherent::Scope,
    pub(super) write_scope: coherent::Scope,
}
impl DescriptorSnapshot {
    pub(super) fn new(roots: Vec<Arc<Object>>, writable: Vec<Arc<Object>>) -> Self {
        let mut scope = coherent::Scope::default();
        for object in &roots {
            binding_scope(object, &mut scope);
        }
        let mut write_scope = coherent::Scope::default();
        for object in &writable {
            write_binding_scope(object, &mut write_scope);
        }
        Self {
            _roots: roots,
            scope,
            write_scope,
        }
    }
}
struct Combined {
    snapshots: Vec<Weak<DescriptorSnapshot>>,
    scope: coherent::Scope,
    write_scope: coherent::Scope,
}
pub(super) struct Recording {
    // These roots keep their immutable transitive closure alive even after a
    // timeline-complete command buffer resets before its private fence signals.
    roots: Vec<Arc<Object>>,
    pending: Vec<usize>,
    write_roots: Vec<Arc<Object>>,
    write_pending: Vec<usize>,
    finished: bool,
    scope: coherent::Scope,
    write_scope: coherent::Scope,
    sets: Vec<Arc<Object>>,
    children: Vec<Arc<Object>>,
    combined: RefCell<Option<Combined>>,
}
impl Default for Recording {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            pending: Vec::new(),
            write_roots: Vec::new(),
            write_pending: Vec::new(),
            finished: false,
            scope: Default::default(),
            write_scope: Default::default(),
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
        self.write_roots.clear();
        self.write_pending.clear();
        self.finished = false;
        self.sets.clear();
        self.children.clear();
        self.scope = Default::default();
        self.write_scope = Default::default();
    }

    pub(super) fn retain(&mut self, object: &Arc<Object>, position: usize, writable: bool) {
        self.combined.get_mut().take();
        match object.kind {
            Kind::DescriptorSet => self.sets.push(object.clone()),
            Kind::CommandBuffer => self.children.push(object.clone()),
            _ => {
                self.pending.push(position);
                if writable {
                    self.write_pending.push(position);
                }
                self.finished = false;
            }
        }
    }
    pub(super) fn mark_writable(&mut self, object: &Arc<Object>) {
        if matches!(object.kind, Kind::DescriptorSet | Kind::CommandBuffer) {
            return;
        }
        self.combined.get_mut().take();
        self.write_roots.push(object.clone());
        self.finished = false;
    }
    pub(super) fn finish(&mut self, deps: &[Arc<Object>]) {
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

        let mut write_scope = coherent::Builder::default();
        for object in &self.write_roots {
            write_bindings(object, &mut write_scope);
        }
        for position in self.write_pending.drain(..) {
            let object = &deps[position];
            write_bindings(object, &mut write_scope);
            self.write_roots.push(object.clone());
        }
        self.write_scope = write_scope.finish();
        self.finished = true;
    }
    fn combined(&self) -> (coherent::Scope, coherent::Scope) {
        let mut cached = self.combined.borrow_mut();
        if let Some(old) = cached.as_ref() {
            if self
                .sets
                .iter()
                .zip(&old.snapshots)
                .all(|(set, snapshot)| set.descriptors().borrow().snapshot_matches(snapshot))
            {
                return (old.scope.clone(), old.write_scope.clone());
            }
        }
        let snapshots: Vec<_> = self
            .sets
            .iter()
            .map(|set| set.descriptors().borrow_mut().snapshot())
            .collect();
        let mut scope = self.scope.clone();
        let mut write_scope = self.write_scope.clone();
        for snapshot in &snapshots {
            scope.extend(&snapshot.scope);
            write_scope.extend(&snapshot.write_scope);
        }
        let result = (scope.clone(), write_scope.clone());
        *cached = Some(Combined {
            snapshots: snapshots.iter().map(Arc::downgrade).collect(),
            scope,
            write_scope,
        });
        result
    }
}
pub(super) struct Capture {
    pub(super) commands: Vec<Arc<Object>>,
    pub(super) sets: Vec<Arc<Object>>,
    pub(super) scope: coherent::Scope,
    pub(super) write_scope: coherent::Scope,
    recordings: Vec<Arc<Recording>>,
    snapshots: Vec<Arc<DescriptorSnapshot>>,
}
impl Capture {
    pub(super) fn new(mut pending: Vec<Arc<Object>>) -> Self {
        let mut commands: dependencies::Dependencies<Object> = Vec::new().into();
        let mut sets: dependencies::Dependencies<Object> = Vec::new().into();
        let mut recordings = Vec::new();

        let mut scope = coherent::Scope::default();
        let mut write_scope = coherent::Scope::default();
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
                    let (current, current_write) = recording.combined();
                    scope.extend(&current);
                    write_scope.extend(&current_write);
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
            write_scope,
            recordings,
            snapshots,
        }
    }
}
// Submission owns Capture: both immutable recording roots and descriptor-slot
// snapshots outlive resets/updates until the original bookkeeping fence retires.

pub(super) struct Holds {
    _recordings: Vec<Arc<Recording>>,
    _snapshots: Vec<Arc<DescriptorSnapshot>>,
}
impl Capture {
    pub(super) fn into_parts(
        self,
    ) -> (
        Vec<Arc<Object>>,
        Vec<Arc<Object>>,
        coherent::Scope,
        coherent::Scope,
        Holds,
    ) {
        (
            self.commands,
            self.sets,
            self.scope,
            self.write_scope,
            Holds {
                _recordings: self.recordings,
                _snapshots: self.snapshots,
            },
        )
    }
}
