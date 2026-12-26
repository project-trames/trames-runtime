// SPDX-License-Identifier: GPL-3.0-or-later
//! Both local descriptors and board grants attach to the original VFS mounts,
//! open descriptions and inode data paths. A grant is never a syscall option.
use super::*;
use core::sync::atomic::AtomicBool;

pub(super) fn regular(file: &Arc<HostFile>, identity: (u64, u64), length: u64) -> Content {
    Content::File(storage::FileData::disk(storage::DiskObject {
        capabilities: None,
        #[cfg(any(target_os = "none", test))]
        issued: None,
        #[cfg(any(target_os = "none", test))]
        writeback: None,
        backing: Arc::new(storage::DiskBacking {
            length: length.into(),
            files: trames_shared::state::Slot::new(Default::default()),
            charge: trames_shared::Published::new(),
            preallocated_on_load: 0,
            dirty: Default::default(),
            remove_on_drop: AtomicBool::new(false),
            _store: None,
            host: Some(file.clone()),
            inode: identity.1,
        }),
    }))
}

impl OpenFile {
    pub(crate) fn sync(&self, data_only: bool) -> Result<()> {
        if data_only {
            self.file.sync_data()
        } else {
            self.file.sync_all()
        }
        .map_err(storage::host_errno)
    }
}

impl HostFs {
    pub(super) fn filesystem(self: &Arc<Self>) -> FsHandle {
        let mut filesystem = FsHandle::new(Filesystem {
            shared_budget: trames_shared::SharedBudget::default(),
            paths: BTreeMap::new().into(),
            live_inodes: Arc::new(()),
            inodes: Vec::new(),
            next_inode: 1,
            limits: StorageLimits {
                file_bytes: i64::MAX as u64,
                nodes: usize::MAX,
            },
            disk: None,
            volume: None,
        });
        filesystem.host = Some(self.clone());
        filesystem
    }
}
impl Vfs {
    pub(crate) fn host_for_node(&self, node: &NodeRef) -> Option<Arc<HostFile>> {
        node.host.get().cloned()
    }
    pub(super) fn mount_host_backend(&mut self, target: &[u8], backend: Arc<HostFs>) -> Result<()> {
        let readonly = backend.readonly();
        use mounts::{Attachment, Kind, MountInit, MS_NODEV, MS_NOSUID, MS_RDONLY};
        if self.mounts.is_none() {
            self.initialize_mounts()?;
        }
        let admin = self.mount_admin()?;
        let _lease = admin.for_caller()?;
        let target = self.mount_location(target, true)?;
        let node = self.node(&target)?;
        if matches!(node.borrow().content, Content::Directory) == backend.root.single_file {
            return Err(Errno(if backend.root.single_file { 21 } else { 20 }));
        }
        let filesystem = backend.filesystem();
        let root = backend.lookup(&filesystem, b"/")?;
        let mount = Arc::new(Mount::new(MountInit {
            idmap: None,
            id: mounts::new_mount_id()?,
            fs: filesystem,
            root,
            root_key: b"/".to_vec(),
            root_entry: None,
            kind: Kind::Host,
            display: Default::default(),
            namespace: None,
            pid_namespace: None,
            devpts: None,
            flags: Cell::new(MS_NODEV | MS_NOSUID | if readonly { MS_RDONLY } else { 0 }),
            writers: Arc::default(),
            parent: RefCell::new(Some(Attachment {
                parent: target.mount.ok_or(Errno(22))?,
                node,
                fuse_entry: None,
                fallback: target.key,
            })),
        }));
        self.publish_mounts(self.mounts.as_ref().unwrap(), vec![mount], || {})
    }
}

pub(super) fn validate_component(name: &[u8]) -> Result<()> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
        return Err(Errno(22));
    }
    if name.contains(&0) {
        return Err(Errno(22));
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct FileState {
    pub(super) handles: [Vec<alloc::sync::Weak<OpenFile>>; 4],
    pub(super) metadata: alloc::sync::Weak<OpenFile>,
}
impl FileState {
    pub(super) fn retained(&mut self, write: Option<bool>) -> Option<Arc<OpenFile>> {
        for access in [2u32, 0, 1, 3] {
            if write.is_some_and(|write| {
                if write {
                    !fd_can_write(access)
                } else {
                    !fd_can_read(access)
                }
            }) {
                continue;
            }
            let handles = &mut self.handles[access as usize];
            while let Some(handle) = handles.last() {
                if let Some(file) = handle.upgrade() {
                    return Some(file);
                }
                handles.pop();
            }
        }
        None
    }
}
