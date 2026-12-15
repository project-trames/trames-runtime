// SPDX-License-Identifier: GPL-3.0-or-later
//! Match the superblock selected by the accepted description or path.
//! In particular, never issue a host quota ioctl on a virtual device.
use super::*;
use trames_kernel_files::quota;

impl Vfs {
    pub(super) fn quota_fd(&self, fd: u32, command: u32) -> Result<()> {
        let file = self.descriptor(fd)?;
        let open = file.open.borrow();
        let readonly = open.mount.as_ref().is_some_and(|mount| mount.readonly());
        Err(quota::descriptor(command, readonly))
    }

    pub(super) fn quota_device(&self, file: Option<&[u8]>, device: Result<&[u8]>) -> Result<()> {
        // Linux retains an error for the quota file until after it has
        // selected a quota-capable superblock. A pending lookup must
        // complete first, even when the second import failed.
        let _file = if let Some(path) = file {
            let result = self.resolve_entry_policy(AT_FDCWD, path, true, true, 0, true);
            if let Some(query) = &self.query {
                if query.deferred() {
                    return Err(Errno(11));
                }
                // Only QUOTAON consumes a completed pathname error and
                // proceeds to another lookup. Other calls can still retry
                // a cold metadata miss without replaying a cached error.
                if let (Err(error), Some(paths)) = (&result, &query.topology_paths) {
                    let mut paths = paths.borrow_mut();
                    if let Some(key) = paths.pending.take() {
                        paths.accepted.insert(key, Err(*error));
                    }
                }
            }
            Some(result)
        } else {
            None
        };
        let (path, target) = self.resolve_entry_policy(AT_FDCWD, device?, true, true, 0, true)?;
        let check = |node: &NodeRef, mount: Option<&mounts::MountData>| {
            quota::device(node.borrow().mode, mount.map_or(0, |m| m.flags.get()))
        };
        Err(match target {
            Some(ResolvedTarget::Descriptor(handle)) => {
                let open = handle.borrow();
                open.node
                    .as_ref()
                    .map_or(Errno(15), |n| check(n, open.mount.as_deref()))
            }
            Some(ResolvedTarget::Inode(file)) => {
                check(&file.node, file.mount.as_ref().map(|m| &*m.shared))
            }
            None => check(&self.node(&path)?, path.mount.as_ref().map(|m| &*m.shared)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quota_descriptor_keeps_original_mount_through_remount_and_reuse() {
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/mounted", 0o755).unwrap();
        v.mount(None, b"/mounted", Some(b"tmpfs"), 0, None).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/mounted", 0x200000, 0).unwrap();
        let paths = v.path_queries();
        let work = paths.namespace_work(NamespaceCall::QuotaFd {
            fd,
            command: 0x80000700,
        });
        v.mount(None, b"/mounted", None, 32 | mounts::MS_RDONLY, None)
            .unwrap();
        assert_eq!(v.quota_fd(fd, 0x80000700), Err(Errno(30)));
        assert_eq!(v.quota_fd(fd, 0x80000400), Err(Errno(38)));
        v.umount(b"/mounted", 2).unwrap();
        assert_eq!(v.quota_fd(fd, 0x80000900), Err(Errno(30)));
        v.close(fd).unwrap();
        assert_eq!(v.open_at(AT_FDCWD, b"/mounted", 0x200000, 0).unwrap(), fd);
        assert_eq!(v.quota_fd(fd, 0x80000700), Err(Errno(38)));
        let FileOutcome::Complete(reply) = work.run() else {
            panic!("quota lookup must be local")
        };
        assert_eq!(reply.result.err(), Some(Errno(30)));
    }
}
