// SPDX-License-Identifier: GPL-3.0-or-later
//! A restored regular file keeps one stable Arc identity across aliases.
//! The validated disk object owns the byte reservation before first access.
//! Namespace scans use the original metadata without creating a data lock,
//! watch routes, cache, open-file registration or overlay file description.
use super::*;

#[derive(Clone, Copy)]
pub(super) struct Header {
    pub device: u64,
    pub inode: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub times: [storage::Timestamp; 3],
    pub links: u32,
}
pub(super) enum Provider {
    Disk(Arc<storage::DiskBacking>),
    Lower(overlay::LayerFile),
}
pub(super) struct File {
    header: Header,
    provider: Provider,
    quota: Option<Arc<file_accounting::FileQuota>>,
    links: Vec<inotify::PendingLink>,
}
impl File {
    fn instantiate(self) -> Box<LiveInode> {
        let h = self.header;
        let data = match self.provider {
            Provider::Disk(backing) => storage::FileData::disk(storage::DiskObject {
                backing,
                capabilities: None,
                #[cfg(any(target_os = "none", test))]
                issued: None,
                #[cfg(any(target_os = "none", test))]
                writeback: None,
            }),
            Provider::Lower(layer) => storage::FileData::Layer(Arc::new(layer)),
        };
        let inode = Box::new(LiveInode::new(Node {
            identity: 0,
            record_locks: Default::default(),
            whole_locks: Default::default(),
            notifications: inotify::Marks::from_pending(self.links),
            path_hint: Default::default(),
            device: h.device,
            content: Content::File(data),
            mode: h.mode,
            uid: h.uid,
            gid: h.gid,
            inode: h.inode,
            links: h.links,
            times: h.times,
            volatile: false,
            xattrs: BTreeMap::new(),
            seals: None,
        }));
        if let Some(quota) = self.quota {
            let _ = inode.quota.set(quota);
        }
        inode
    }
}
impl core::ops::Deref for Inode {
    type Target = LiveInode;
    fn deref(&self) -> &LiveInode {
        if let Some(live) = self.live.get() {
            return live;
        }
        // Guest publication can build competing candidates. Claim the cold
        // record once under its own metadata lock; registration has side effects.
        // No disk IO or parent inode lock is required here.
        let mut pending = self.cold.borrow_mut();
        if let Some(file) = pending.file.take() {
            assert!(self.live.set(file.instantiate()).is_ok());
        }
        self.live.get().expect("published inode")
    }
}
impl Inode {
    pub(super) fn deferred(header: Header, provider: Provider) -> Self {
        Self {
            live: Default::default(),
            cold: MetadataCell::new(ColdInode {
                file: Some(Box::new(File {
                    header,
                    provider,
                    quota: None,
                    links: Vec::new(),
                })),
                ..Default::default()
            }),
        }
    }
    pub(super) fn header(&self) -> Option<Header> {
        if self.live.get().is_some() {
            return None;
        }
        self.cold.borrow().file.as_ref().map(|f| f.header)
    }
    pub(super) fn number(&self) -> u64 {
        self.header()
            .map_or_else(|| self.borrow().inode, |h| h.inode)
    }
    pub(super) fn directory_entry(&self) -> bool {
        self.live.get().is_some_and(|live| live.directory)
    }
    pub(super) fn restored_file(&self) -> bool {
        self.header().is_some() || matches!(self.borrow().content, Content::File(_))
    }
    pub(super) fn add_restored_link(&self) {
        if self.live.get().is_none() {
            if let Some(f) = self.cold.borrow_mut().file.as_mut() {
                f.header.links += 1;
                return;
            }
        }
        self.borrow_mut().links += 1;
    }
    pub(super) fn defer_link(&self, parent: &Arc<inotify::Source>, name: &[u8]) -> bool {
        if self.live.get().is_none() {
            if let Some(f) = self.cold.borrow_mut().file.as_mut() {
                if f.links.is_empty() {
                    f.links.reserve_exact(1);
                }
                f.links.push(inotify::PendingLink::new(parent, name));
                return true;
            }
        }
        false
    }
    pub(super) fn bind_deferred(&self, quota: &Arc<file_accounting::FileQuota>) -> bool {
        if self.live.get().is_none() {
            if let Some(f) = self.cold.borrow_mut().file.as_mut() {
                if let Provider::Disk(b) = &f.provider {
                    b.account().expect("original disk").bind(quota);
                }
                f.quota.get_or_insert_with(|| quota.clone());
                return true;
            }
        }
        false
    }
}

impl Inode {
    // If a source becomes live (e.g. a write through the original mount),
    // fall back to the ordinary path for dynamic size and link information.
    pub(super) fn deferred_stat(&self) -> Option<(Header, Arc<storage::DiskBacking>)> {
        if self.live.get().is_some() {
            return None;
        }
        let pending = self.cold.borrow();
        let f = pending.file.as_ref()?;
        let mut h = f.header;
        match &f.provider {
            Provider::Disk(b) => Some((h, b.clone())),
            Provider::Lower(layer) => {
                let source = layer.node.clone();
                drop(pending);
                let links = source.header()?.links;
                let (_, backing) = source.deferred_stat()?;
                if h.links != 0 {
                    h.links = links;
                }
                Some((h, backing))
            }
        }
    }
}

/// On-demand counts for one filesystem, including retained unlinked inodes.
/// Cache pages are counted at their original plain file, never at layer aliases.
#[derive(Debug, Default)]
pub struct NamespaceResidency {
    pub paths: usize,
    pub path_bytes: usize,
    pub deferred_disk: usize,
    pub deferred_lower: usize,
    pub live_inodes: usize,
    pub plain_read_caches: usize,
    pub plain_cache_pages: usize,
}
impl Vfs {
    pub fn namespace_residency(&self, path: &[u8]) -> Result<NamespaceResidency> {
        let at = self.resolve(AT_FDCWD, path)?;
        let fs = at.filesystem_ref(self).borrow();
        let mut stats = NamespaceResidency {
            paths: fs.paths.len(),
            path_bytes: fs.paths.keys().map(Vec::len).sum(),
            ..Default::default()
        };
        for node in fs.inodes.iter().filter_map(alloc::sync::Weak::upgrade) {
            if let Some(f) = node.cold.borrow().file.as_ref() {
                match f.provider {
                    Provider::Disk(_) => stats.deferred_disk += 1,
                    Provider::Lower(_) => stats.deferred_lower += 1,
                }
            } else {
                stats.live_inodes += 1;
                if let Content::File(storage::FileData::Plain(data)) = &node.borrow().content {
                    if let Some(pages) = data.cache_pages() {
                        stats.plain_read_caches += 1;
                        stats.plain_cache_pages += pages;
                    }
                }
            }
        }
        Ok(stats)
    }
}
