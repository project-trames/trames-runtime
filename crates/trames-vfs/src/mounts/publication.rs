// SPDX-License-Identifier: GPL-3.0-or-later
//! Registration of trees between attach admission and publication of their
//! namespace or descriptor. Invalidation must not miss an owner in transition.
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use trames_shared::{collections::CatalogMap, state::Catalog};

type Versions<A> = Catalog<Arc<Publications<A>>>;
pub(super) struct Drafts<A>(Arc<Versions<A>>);
impl<A> Default for Drafts<A> {
    fn default() -> Self {
        Self(Default::default())
    }
}
pub(super) type Publications<A> = CatalogMap<(u64, usize), (Weak<A>, usize)>;
pub(super) struct Publication<A> {
    source: Arc<Versions<A>>,
    owner: usize,
    mounts: Vec<u64>,
}
impl<A> Drop for Publication<A> {
    fn drop(&mut self) {
        self.source.edit(|entries| {
            let publishing = Arc::make_mut(entries);
            for mount in &self.mounts {
                let key = (*mount, self.owner);
                let Some((_, count)) = publishing.get_mut(&key) else {
                    continue;
                };
                *count -= 1;
                if *count == 0 {
                    publishing.remove(&key);
                }
            }
        });
    }
}

impl<A> Drafts<A> {
    pub(super) fn begin(&self, admin: &Arc<A>, mounts: Vec<u64>) -> Publication<A> {
        let owner = Arc::as_ptr(admin) as usize;
        self.0.edit(|entries| {
            let publishing = Arc::make_mut(entries);
            for &mount in &mounts {
                let key = (mount, owner);
                if let Some((_, count)) = publishing.get_mut(&key) {
                    *count += 1;
                } else {
                    publishing.insert(key, (Arc::downgrade(admin), 1));
                }
            }
        });
        Publication {
            source: self.0.clone(),
            owner,
            mounts,
        }
    }
    /// Plan invalidation without retaining an index guard across a namespace
    /// read. Pinning the version forces even a begin/end pair to replace it.
    pub(super) fn observe<R>(&self, plan: impl Fn(&Publications<A>) -> R) -> R {
        loop {
            let version = self.0.inspect(Arc::clone);
            let result = plan(&version);
            if self.0.inspect(|now| Arc::ptr_eq(now, &version)) {
                return result;
            }
        }
    }
}
