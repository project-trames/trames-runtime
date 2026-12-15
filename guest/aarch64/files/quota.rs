// SPDX-License-Identifier: GPL-3.0-or-later
//! Device lookups stay in the caller's namespace. No provider receives
//! a quota request for the host filesystem holding the backing image.
use super::*;
use trames_kernel::files::quota::{self, Target};

impl Files {
    pub(super) fn quotactl(&self, n: u32, a: [u64; 6]) -> ResultCode {
        match quota::decode(n, a).map_err(|e| e.0)? {
            // There are no dirty per-ID quota tables to flush.
            Target::SyncAll => Ok(0),
            Target::Descriptor { fd, command } => {
                let open = &self.slot(fd)?.open;
                let readonly = match &open.object {
                    Object::Node(id) => {
                        self.quota_readonly(self.root.pinned_path(*id, open._mount.as_ref()))
                    }
                    Object::Info(info) => self.root.read_only(info.dir),
                    _ => false,
                };
                Err(quota::descriptor(command, readonly).0)
            }
            Target::Device { special, file } => {
                // QUOTAON resolves the quota file first, but its error
                // is only consumed by a successful block-device lookup.
                if let Some(at) = file {
                    let _ = self.lookup_leaf(CWD, at, true);
                    if self.root.query_needed() {
                        return Err(11);
                    }
                }
                let id = match self.lookup_leaf(CWD, special, true) {
                    Ok(Leaf::Node(id)) => id,
                    Ok(Leaf::Missing(..)) => return Err(2),
                    // A proc fd link to an anonymous open has no path node.
                    Ok(Leaf::Info(_)) | Err(6) => return Err(15),
                    Err(e) => return Err(e),
                };
                let flags = self.root.mounted(id).map_or(0, |m| m.flags)
                    | self.root.volume_flags(id).unwrap_or(0);
                Err(quota::device(self.root.node(id).mode, flags).0)
            }
        }
    }
}
