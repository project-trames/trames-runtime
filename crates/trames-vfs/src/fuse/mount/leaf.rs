// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical daemon leaf identity, independent of any particular open handle.
use super::*;

pub(crate) struct Leaf {
    pub(super) node: u64,
    pub(super) _lookup: Arc<LookupLease>,
    pub(super) attr: Arc<inode::Attr>,
    pub(super) acl: posix::Cache,
    cache: (alloc::sync::Weak<identity::Index<Inode>>, (u64, u64)),
}
impl Drop for Leaf {
    fn drop(&mut self) {
        if let Some(cache) = self.cache.0.upgrade() {
            cache.release(self.cache.1);
        }
    }
}
impl Mounted {
    pub(super) fn leaf_inode(
        &self,
        reference: &LookupRef,
        generation: u64,
        parent: &NodeRef,
        attr: &mut [u8],
        version: u64,
        valid: (u64, u32),
    ) -> Result<NodeRef> {
        inode::validate(attr)?;
        let key = (reference.node, generation);
        let kind = u32::from_le_bytes(attr[60..64].try_into().unwrap()) & 0o170000;
        let reuse = |node: NodeRef, attr: &mut [u8]| -> Result<NodeRef> {
            if node.fuse_leaf.get().is_none() {
                return Err(Errno(5));
            }
            self.refresh_inode_at(&node, attr, version, valid, inode::Update::Lookup)?;
            Ok(node)
        };
        if let Some(node) = self.identities.known(key, Some(kind)) {
            return reuse(node, attr);
        }
        let cached_attr = self.fresh_attr(attr, valid)?;
        let word = |i| u32::from_le_bytes(attr[i..i + 4].try_into().unwrap());
        let node = Arc::new(Inode::new(Node {
            identity: 0,
            record_locks: Default::default(),
            whole_locks: Default::default(),
            notifications: Default::default(),
            path_hint: Default::default(),
            device: parent.borrow().device,
            content: match word(60) & 0o170000 {
                0o010000 => Content::Fifo(Pipe::new(trames_memory::new_backing_identity())),
                0o020000 | 0o060000 => {
                    pseudo::Device::node(word(76), word(60) & 0o170000 == 0o060000)
                }
                0o140000 => Content::Socket(ipc::PathBinding::default()),
                _ => Content::Fuse,
            },
            mode: word(60) & 0o177777,
            uid: self
                .namespace
                .to_global(false, word(68))
                .unwrap_or(u32::MAX),
            gid: self.namespace.to_global(true, word(72)).unwrap_or(u32::MAX),
            volatile: false,
            inode: u64::from_le_bytes(attr[..8].try_into().unwrap()),
            links: word(64),
            times: inode::times(attr),
            seals: None,
            xattrs: BTreeMap::new(),
        }));
        if cached_attr.kind_is_regular() {
            let _ = node.layout.set(cached_attr.layout.clone());
        }
        let _ = node.fuse_leaf.set(Arc::new(Leaf {
            node: reference.node,
            _lookup: reference.lease.clone(),
            attr: cached_attr,
            acl: Default::default(),
            cache: (Arc::downgrade(&self.identities), key),
        }));
        if let Some(winner) = self.identities.reconcile(key, kind, Some(&node)) {
            return reuse(winner, attr);
        }
        Ok(node)
    }
}
impl File {
    pub(crate) fn inode(&self) -> Option<NodeRef> {
        self.reference
            .directory
            .clone()
            .or_else(|| self.reference.leaf.clone())
    }
}
