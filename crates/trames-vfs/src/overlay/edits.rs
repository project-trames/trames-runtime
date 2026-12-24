// SPDX-License-Identifier: GPL-3.0-or-later
//! An overlay transaction changes a small subset of the upper store. Stage
//! those names first, then exchange each one with its rollback value under
//! the existing backing filesystem write guard.
use super::*;

#[derive(Default)]
pub(super) struct Edits(BTreeMap<Vec<u8>, Option<NodeRef>>);
impl Edits {
    pub(super) fn insert(&mut self, path: Vec<u8>, node: NodeRef) {
        self.0.insert(path, Some(node));
    }
    pub(super) fn remove_tree(&mut self, paths: &Tree, path: Vec<u8>) {
        use core::ops::Bound::{Included, Unbounded};
        let mut prefix = path.clone();
        if prefix != b"/" {
            prefix.push(b'/');
        }
        self.0.insert(path, None);
        for (key, _) in paths
            .range::<[u8], _>((Included(prefix.as_slice()), Unbounded))
            .take_while(|(k, _)| k.starts_with(&prefix))
        {
            self.0.insert(key.clone(), None);
        }
        for (_, value) in self
            .0
            .range_mut(prefix.clone()..)
            .take_while(|(k, _)| k.starts_with(&prefix))
        {
            *value = None;
        }
    }
    pub(super) fn apply(&mut self, paths: &mut path_cache::Index) {
        for (path, value) in &mut self.0 {
            *value = match value.take() {
                Some(node) => paths.insert(path.clone(), node),
                None => paths.remove(path),
            };
        }
    }
    // The caller may have updated links on a shared upper inode already.
    // Count actual names for existing objects, including aliases outside
    // upper. A newly installed object has no names outside the edit set.
    pub(super) fn links(&self, fs: &Filesystem) -> BTreeMap<usize, Links> {
        let mut links = BTreeMap::new();
        for (path, old) in &self.0 {
            let new = fs.paths.get(path);
            if old
                .as_ref()
                .zip(new)
                .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
            {
                continue;
            }
            for node in old.iter().chain(new) {
                links.entry(pointer(node)).or_insert_with(|| Links {
                    node: node.clone(),
                    before: node.borrow().links,
                    after: 0,
                    tracked: false,
                });
            }
            if let Some(n) = new {
                links.get_mut(&pointer(n)).unwrap().after += 1;
            }
        }
        if links.is_empty() {
            return links;
        }
        let mut recount = false;
        for weak in &fs.inodes {
            if let Some(link) = links.get_mut(&(weak.as_ptr() as usize)) {
                link.tracked = true;
                recount = true;
            }
        }
        if recount {
            for l in links.values_mut() {
                l.after = 0;
            }
            for n in fs.paths.values() {
                if let Some(l) = links.get_mut(&pointer(n)) {
                    l.after += 1;
                }
            }
        }
        links
    }
}
pub(super) struct Links {
    pub node: NodeRef,
    pub before: u32,
    pub after: u32,
    pub tracked: bool,
}
