// SPDX-License-Identifier: GPL-3.0-or-later
//! VFS owns inode attributes and ID mappings. Permission and inheritance
//! rules are shared by normal storage, anonymous files and daemon-backed I/O.
use super::*;
pub(super) use common::{chmod, extended, mode, name, normalize, ACCESS, DEFAULT};
use trames_kernel_files::acl as common;

pub(super) fn errno(error: common::Error) -> Errno {
    Errno(match error {
        common::Error::Invalid => 22,
        common::Error::Unsupported => 95,
        common::Error::Incomplete => 5,
    })
}
pub(super) fn decode(bytes: &[u8]) -> Result<()> {
    common::decode(bytes).map_err(errno)
}
pub(super) fn validate(bytes: &[u8]) -> Result<()> {
    common::validate(bytes).map_err(errno)
}
pub(super) fn translate(bytes: &mut [u8], map: impl FnMut(bool, u32) -> Result<u32>) -> Result<()> {
    common::translate(bytes, map)
}

pub(super) fn inherit(
    parent: Option<&Node>,
    content: &Content,
    mode: &mut u32,
    create: bool,
    v: &Vfs,
    path: &ResolvedPath,
) -> (Option<u32>, BTreeMap<Vec<u8>, Vec<u8>>) {
    let directory = matches!(content, Content::Directory);
    let group = parent.and_then(|p| {
        dac::inherit_group(&v.credentials, p.mode, directory, mode, || {
            path.ids(v).owner(p.uid, p.gid)
        })
        .then_some(p.gid)
    });
    let mut attrs = BTreeMap::new();
    if create && !matches!(content, Content::Symlink(_)) {
        let default = parent
            .and_then(|p| p.xattrs.get(DEFAULT))
            .map(Vec::as_slice);
        let inherited = common::inherit(default, directory, mode, v.umask());
        if let Some(bytes) = inherited.access {
            attrs.insert(ACCESS.to_vec(), bytes);
        }
        if let Some(bytes) = inherited.default {
            attrs.insert(DEFAULT.to_vec(), bytes.to_vec());
        }
    }
    (group, attrs)
}

#[cfg(test)]
mod tests;
