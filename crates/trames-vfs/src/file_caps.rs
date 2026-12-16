// SPDX-License-Identifier: GPL-3.0-or-later
//! Translate mount identities and authorize file capability writes.
use super::*;
pub(super) use task_credentials::file_caps::NAME;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct FileCaps(pub(super) task_credentials::FileCaps);
impl FileCaps {
    pub(super) fn translate(mut self, map: impl FnOnce(u32) -> Result<u32>) -> Result<Self> {
        self.0.root = map(self.0.root)?;
        if self.0.root == u32::MAX {
            return Err(Errno(75));
        }
        Ok(self)
    }
    pub(super) fn mapped(mut self, ids: mounts::idmap::Ids<'_>) -> Option<Self> {
        self.0.root = ids.visible(false, self.0.root);
        (self.0.root != u32::MAX).then_some(self)
    }
    pub(super) fn for_inode(
        bytes: &[u8],
        c: &Credentials,
        node: &Node,
        ids: mounts::idmap::Ids<'_>,
    ) -> Result<Self> {
        let mut caps = task_credentials::FileCaps::record(bytes).map_err(Errno)?;
        let (uid, gid) = ids.owner(node.uid, node.gid);
        if !c.inode_cap(capabilities::SETFCAP, uid, gid) {
            return Err(Errno(1));
        }
        caps.root = ids.capability_root(caps.root, bytes.len() == 20, c)?;
        Ok(Self(caps))
    }
    pub(super) fn parse(bytes: &[u8], ns: &UserNamespace) -> Result<Self> {
        task_credentials::FileCaps::decode(bytes, ns)
            .map(Self)
            .map_err(Errno)
    }
    pub(super) fn encode(self, ns: &UserNamespace) -> Result<Vec<u8>> {
        self.0.encode(ns).map_err(Errno)
    }
}

impl storage::FileData {
    pub(super) fn capabilities(&self) -> Result<Option<FileCaps>> {
        match self {
            Self::Plain(file) => file.capabilities(),
            Self::Mapped(data) => data.capabilities(),
            Self::Layer(file) => file.caps(),
            Self::Lower(node) => node.borrow().file_caps(),
            Self::Shared(_) => Ok(None),
        }
    }
    pub(super) fn edit_capabilities(&self, caps: Option<FileCaps>, flags: u32) -> Result<()> {
        match self {
            Self::Plain(file) => file.edit_capabilities(caps, flags),
            Self::Mapped(data) => data.edit_capabilities(caps, flags),
            Self::Layer(file) => file.edit_caps(caps, flags),
            _ => Err(Errno(95)),
        }
    }
    pub(super) fn has_writable_mappings(&self) -> bool {
        match self {
            Self::Mapped(data) => data.has_writable_mappings(),
            Self::Layer(file) => file
                .read(|data| Ok(data.has_writable_mappings()))
                .unwrap_or(true),
            Self::Lower(node) => match &node.borrow().content {
                Content::File(data) => data.has_writable_mappings(),
                _ => false,
            },
            _ => false,
        }
    }
    pub(super) fn edit_capabilities_after_sync(
        &self,
        caps: Option<FileCaps>,
        flags: u32,
    ) -> Result<()> {
        match self {
            Self::Plain(file) => file.edit_capabilities(caps, flags),
            Self::Mapped(data) => data.edit_capabilities_after_sync(caps, flags),
            Self::Layer(file) => file.edit_caps_after_sync(caps, flags),
            _ => Err(Errno(95)),
        }
    }
    pub(super) fn revoke_capabilities(&self) -> Result<()> {
        if let Self::Plain(file) = self {
            return file.revoke_capabilities();
        }
        if self.capabilities()?.is_none() {
            return Ok(());
        }
        self.edit_capabilities(None, 0)
    }
}
impl Node {
    pub(super) fn file_caps(&self) -> Result<Option<FileCaps>> {
        if let Some(caps) = overlay::projection::caps(self.identity) {
            return Ok(caps);
        }
        match &self.content {
            Content::File(data) => data.capabilities(),
            _ => Ok(None),
        }
    }
    pub(super) fn edit_caps(&self, caps: Option<FileCaps>, flags: u32) -> Result<()> {
        match &self.content {
            Content::File(data) => data.edit_capabilities(caps, flags),
            _ => Err(Errno(95)),
        }
    }
    pub(super) fn edit_caps_after_sync(&self, caps: Option<FileCaps>, flags: u32) -> Result<()> {
        match &self.content {
            Content::File(data) => data.edit_capabilities_after_sync(caps, flags),
            _ => Err(Errno(95)),
        }
    }
    pub(super) fn revoke_file_caps(&self) -> Result<()> {
        match &self.content {
            Content::File(data) => data.revoke_capabilities(),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_grants_respect_the_mount_bounding_set_and_no_new_privileges() {
        for nosuid in [false, true] {
            let mut fs = Vfs::default();
            fs.mkdir_at(AT_FDCWD, b"/bin", 0o755).unwrap();
            fs.mount(
                None,
                b"/bin",
                Some(b"tmpfs"),
                if nosuid { mounts::MS_NOSUID } else { 0 },
                None,
            )
            .unwrap();
            let path = b"/bin/test";
            let fd = fs.open_at(AT_FDCWD, path, 0x42, 0o755).unwrap();
            fs.close(fd).unwrap();
            let bit = 1u64 << capabilities::NET_BIND_SERVICE;
            let cap = FileCaps(task_credentials::FileCaps {
                root: 0,
                permitted: bit,
                effective: true,
                inheritable: 0,
            });
            let record = cap.encode(&fs.credentials.user_namespace).unwrap();
            fs.set_xattr(AT_FDCWD, Some(path), true, NAME, Some(&record), 0)
                .unwrap();
            for (bounded, restricted) in [(true, false), (false, true), (false, false)] {
                fs.credentials = Credentials::user(1000, 1000);
                if bounded {
                    fs.credentials.caps.bounding &= !bit;
                }
                if restricted {
                    fs.credentials.caps.no_new_privs.set();
                }
                let result = fs.apply_exec_credentials(path);
                if bounded && !nosuid {
                    assert_eq!(result, Err(Errno(1)));
                    continue;
                }
                result.unwrap();
                let gained = !restricted && !nosuid;
                assert_eq!(fs.credentials.caps.effective, if gained { bit } else { 0 });
                if gained {
                    assert!(fs.credentials.secure_exec());
                    assert_eq!(fs.dumpable(), 0);
                }
            }
        }
    }
}
