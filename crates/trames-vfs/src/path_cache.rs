// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-executor bounded name cache under the original filesystem read guard.
//! Only namespace edits invalidate it; inode attributes remain live.
use super::*;
use core::ops::{Deref, DerefMut};
const SLOTS: usize = 256;
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
struct Entry {
    owner: u64,
    generation: u64,
    key: Vec<u8>,
    node: Option<alloc::sync::Weak<Inode>>,
}
trames_shared::thread_local! {
    static CACHE: RefCell<Vec<Option<Entry>>> = RefCell::new((0..SLOTS).map(|_| None).collect());
}
pub(super) struct Index {
    entries: BTreeMap<Vec<u8>, NodeRef>,
    identity: u64,
    generation: u64,
    pending: std::sync::Mutex<Pending>,
}
impl From<BTreeMap<Vec<u8>, NodeRef>> for Index {
    fn from(entries: BTreeMap<Vec<u8>, NodeRef>) -> Self {
        Self {
            entries,
            identity: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            generation: 0,
            pending: Default::default(),
        }
    }
}
impl Index {
    #[cfg(all(test, feature = "hostfs", unix))]
    pub(super) fn generation_for_test(&self) -> u64 {
        self.generation
    }
    /// Caller already owns the candidate node. The cached Weak keeps its
    /// allocation from reuse, so identity comparison needs no strong RMW.
    #[cfg(all(feature = "hostfs", unix))]
    pub(super) fn points_to(&self, key: &[u8], node: &NodeRef) -> bool {
        let hash = key.iter().fold(self.identity, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
        });
        CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            let slot = &mut cache[hash as usize & (SLOTS - 1)];
            if let Some(entry) = slot.as_ref().filter(|e| {
                e.owner == self.identity && e.generation == self.generation && e.key == key
            }) {
                return entry
                    .node
                    .as_ref()
                    .is_some_and(|weak| weak.as_ptr() == Arc::as_ptr(node));
            }
            let current = self.entries.get(key);
            let matches = current.is_some_and(|current| Arc::ptr_eq(current, node));
            *slot = Some(Entry {
                owner: self.identity,
                generation: self.generation,
                key: key.to_vec(),
                node: current.map(Arc::downgrade),
            });
            matches
        })
    }
    pub(super) fn cached(&self, key: &[u8]) -> Option<NodeRef> {
        let hash = key.iter().fold(self.identity, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
        });
        CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            let slot = &mut cache[hash as usize & (SLOTS - 1)];
            if let Some(entry) = slot.as_ref().filter(|e| {
                e.owner == self.identity && e.generation == self.generation && e.key == key
            }) {
                match &entry.node {
                    None => return None,
                    Some(node) => {
                        if let Some(node) = node.upgrade() {
                            return Some(node);
                        }
                    }
                }
            }
            let node = self.entries.get(key).cloned();
            *slot = Some(Entry {
                owner: self.identity,
                generation: self.generation,
                key: key.to_vec(),
                node: node.as_ref().map(Arc::downgrade),
            });
            node
        })
    }
}
impl Deref for Index {
    type Target = BTreeMap<Vec<u8>, NodeRef>;
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}
impl DerefMut for Index {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // The original FS write guard excludes readers. Unknown bulk edits
        // use a cold full logical diff; normal insert/remove record exact keys.
        let pending = self.pending.get_mut().unwrap();
        if pending.enabled {
            pending.all = true;
            pending.keys.clear();
            pending.renames.clear();
        }
        self.invalidate();
        &mut self.entries
    }
}
impl<'a> IntoIterator for &'a Index {
    type Item = (&'a Vec<u8>, &'a NodeRef);
    type IntoIter = alloc::collections::btree_map::Iter<'a, Vec<u8>, NodeRef>;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter()
    }
}
// Namespace mutations already own the FS write guard. Weak old identities
// preserve hardlink metadata without retaining rolled-back files or quota.
#[derive(Default)]
pub(super) struct Pending {
    pub enabled: bool,
    pub all: bool,
    pub keys: Vec<(Vec<u8>, Option<alloc::sync::Weak<Inode>>)>,
    pub renames: Vec<(Vec<u8>, Vec<u8>, bool)>,
}
impl Pending {
    fn key(&mut self, key: &[u8], old: Option<&NodeRef>) {
        if !self.enabled || self.all || !self.renames.is_empty() {
            return;
        }
        if self.keys.iter().any(|(at, _)| at == key) {
            return;
        }
        if self.keys.len() == 64 {
            self.all = true;
            self.keys.clear();
            return;
        }
        self.keys.push((key.to_vec(), old.map(Arc::downgrade)));
    }
    pub fn clear(&mut self) {
        self.all = false;
        self.keys.clear();
        self.renames.clear();
    }
}
impl Index {
    pub(super) fn journal(&self) -> std::sync::MutexGuard<'_, Pending> {
        let mut pending = self.pending.lock().unwrap();
        if !pending.enabled {
            pending.enabled = true;
            pending.all = true;
        }
        pending
    }
    pub(super) fn journal_rename(&mut self, from: &[u8], to: &[u8], exchange: bool) {
        let pending = self.pending.get_mut().unwrap();
        if !pending.enabled || pending.all {
            return;
        }
        pending.key(from, self.entries.get(from));
        pending.key(to, self.entries.get(to));
        pending.renames.push((from.to_vec(), to.to_vec(), exchange));
    }
    fn invalidate(&mut self) {
        if self.generation == u64::MAX {
            self.identity = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            self.generation = 0;
        } else {
            self.generation += 1;
        }
    }
    pub(super) fn insert(&mut self, key: Vec<u8>, node: NodeRef) -> Option<NodeRef> {
        self.pending
            .get_mut()
            .unwrap()
            .key(&key, self.entries.get(&key));
        self.invalidate();
        self.entries.insert(key, node)
    }
    pub(super) fn remove<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<NodeRef>
    where
        Vec<u8>: core::borrow::Borrow<Q>,
    {
        if let Some((at, old)) = self.entries.get_key_value(key) {
            self.pending.get_mut().unwrap().key(at, Some(old));
        }
        self.invalidate();
        self.entries.remove(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn warm_names_follow_replacement_permissions_links_and_negative_entries() {
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/hot", 0o755).unwrap();
        v.import_file(b"/hot/a", b"a".to_vec()).unwrap();
        for _ in 0..4 {
            v.stat_at(AT_FDCWD, b"/hot/a").unwrap();
            assert_eq!(v.stat_at(AT_FDCWD, b"/hot/missing"), Err(Errno(2)));
        }
        let old = v.node(b"/hot/a").unwrap();
        v.rename_at(AT_FDCWD, b"/hot/a", AT_FDCWD, b"/hot/missing", 0)
            .unwrap();
        assert_eq!(v.stat_at(AT_FDCWD, b"/hot/a"), Err(Errno(2)));
        assert!(Arc::ptr_eq(&old, &v.node(b"/hot/missing").unwrap()));
        v.import_file(b"/hot/a", b"replacement".to_vec()).unwrap();
        assert!(!Arc::ptr_eq(&old, &v.node(b"/hot/a").unwrap()));
        v.link_at(AT_FDCWD, b"/hot/a", AT_FDCWD, b"/hot/link")
            .unwrap();
        assert!(Arc::ptr_eq(
            &v.node(b"/hot/link").unwrap(),
            &v.node(b"/hot/a").unwrap()
        ));
        // Metadata is never copied into the name cache.
        let node = v.node(b"/hot/a").unwrap();
        node.borrow_mut().mode = 0o100640;
        assert_eq!(v.node(b"/hot/a").unwrap().borrow().mode, 0o100640);
    }
}
