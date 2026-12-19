// SPDX-License-Identifier: GPL-3.0-or-later
//! Weak lookup index over original mounts. A private resolver caches only the
//! index, never topology or owning mount references. Existing mounts expose
//! moves/detachment through their original parent resources without a refresh.
use super::*;
use alloc::sync::Weak;
use trames_shared::state::Catalog;

// Publish both indexes together. A cached path lookup pins only the weak
// topology list. A resource scan never extends a namespace's lifetime.
#[derive(Clone, Default)]
struct Index {
    mounts: Arc<Vec<Weak<Mount>>>,
    mounts_seen: Arc<trames_shared::collections::HashSet<usize>>,
    mounts_sweep: usize,
    resources: Arc<Vec<Weak<MountIdentity>>>,
    resources_seen: Arc<trames_shared::collections::HashSet<usize>>,
    resources_sweep: usize,
}
fn extend<T>(
    entries: &mut Arc<Vec<Weak<T>>>,
    seen: &mut Arc<trames_shared::collections::HashSet<usize>>,
    sweep: &mut usize,
    added: impl ExactSizeIterator<Item = Weak<T>>,
) {
    let entries = Arc::make_mut(entries);
    let seen = Arc::make_mut(seen);
    let force_sweep = added.len() == 0;
    if force_sweep || entries.len() >= *sweep {
        entries.retain(|entry| entry.strong_count() != 0);
        seen.clear();
        seen.reserve(entries.len());
        for old in entries.iter() {
            seen.insert(Weak::as_ptr(old) as usize);
        }
        *sweep = entries.len().saturating_mul(2).max(64);
    }
    for new in added {
        if seen.insert(Weak::as_ptr(&new) as usize) {
            entries.push(new);
        }
    }
}

struct Source {
    entries: Catalog<Index>,
    publishing: publication::Drafts<admin::Admin>,
    revision: AtomicU64,
}
impl Default for Source {
    fn default() -> Self {
        Self {
            entries: Catalog::default(),
            publishing: Default::default(),
            revision: AtomicU64::new(1),
        }
    }
}
pub(super) type Publications = publication::Publications<admin::Admin>;
#[derive(Default)]
pub(crate) struct Registry {
    source: Arc<Source>,
    observed: Cell<u64>,
    cache: RefCell<Option<Arc<Vec<alloc::sync::Weak<Mount>>>>>,
}
#[derive(Clone)]
pub(super) struct Snapshot(Arc<Source>);
impl Snapshot {
    pub(super) fn observe<R>(&self, plan: impl Fn(&Publications) -> R) -> R {
        self.0.publishing.observe(plan)
    }
    pub(super) fn mounts(&self) -> Vec<Arc<Mount>> {
        let entries = self.0.entries.inspect(|index| index.mounts.clone());
        entries
            .iter()
            .filter_map(alloc::sync::Weak::upgrade)
            .collect()
    }
}
impl Clone for Registry {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            observed: Cell::new(0),
            cache: RefCell::default(),
        }
    }
}
impl Registry {
    /// The original namespace admission protects these drafts until their
    /// namespace or anonymous-tree owner is published. This is a weak index;
    /// it holds no topology, namespace, OFD or administration lease itself.
    pub(super) fn publishing(
        &self,
        admin: &Arc<admin::Admin>,
        mounts: &[Arc<Mount>],
    ) -> publication::Publication<admin::Admin> {
        self.source
            .publishing
            .begin(admin, mounts.iter().map(|mount| mount.id).collect())
    }
    pub(super) fn snapshot(&self) -> Snapshot {
        Snapshot(self.source.clone())
    }
    pub(crate) fn borrow(&self) -> core::cell::Ref<'_, Vec<alloc::sync::Weak<Mount>>> {
        // Acquire pairs only with an actual index edit. Ordinary guest memory
        // and the parent topology do not use this cache's publication protocol.
        let revision = self.source.revision.load(Ordering::Acquire);
        if self.observed.get() != revision {
            let (entries, observed) = self.source.entries.inspect(|index| {
                (
                    index.mounts.clone(),
                    self.source.revision.load(Ordering::Relaxed),
                )
            });
            *self.cache.borrow_mut() = Some(entries);
            self.observed.set(observed);
        }
        core::cell::Ref::map(self.cache.borrow(), |cache| cache.as_deref().unwrap())
    }
    pub(crate) fn resources(&self) -> Arc<Vec<Weak<MountIdentity>>> {
        self.source.entries.inspect(|index| index.resources.clone())
    }
    pub(crate) fn register(&self, mounts: &[Arc<Mount>]) {
        for m in mounts {
            if let Some(a) = m.parent.borrow() {
                a.parent.push_child(m);
            }
        }
        // Discard the local pin so a sole Hosted writer edits in place.
        *self.cache.borrow_mut() = None;
        self.observed.set(0);
        self.source.entries.edit_and_publish(
            |index| {
                extend(
                    &mut index.resources,
                    &mut index.resources_seen,
                    &mut index.resources_sweep,
                    mounts.iter().map(|m| Arc::downgrade(&m.identity)),
                );
                extend(
                    &mut index.mounts,
                    &mut index.mounts_seen,
                    &mut index.mounts_sweep,
                    mounts.iter().map(Arc::downgrade),
                );
            },
            |_| {
                self.source.revision.fetch_add(1, Ordering::Release);
            },
        );
    }
}
