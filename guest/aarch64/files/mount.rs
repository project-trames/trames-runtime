// SPDX-License-Identifier: GPL-3.0-or-later
//! Resolve and validate the entire request before changing the namespace.
//! A cold target/source can replay the call after provider completion.
use super::*;
use crate::root::Tree;
use trames_kernel::files::mount::{
    propagation::{Change, MASK, REC},
    *,
};
const MOVE: u64 = 8192;

impl Files {
    pub(super) fn mount_id(&self, id: usize) -> u64 {
        self.root
            .mounted(id)
            .map_or_else(|| self.device(id), |m| m.serial)
    }
    pub(super) fn mount_call(&mut self, n: u32, a: [u64; 6]) -> ResultCode {
        if self.change_namespace(n, a)? {
            // A volume update is published only after provider sync and
            // revalidation of live references in root.complete().
            if self.root.pending() {
                self.resume = Some(Resume::Mount);
            } else {
                self.root.mount_events().wake();
            }
        }
        Ok(0)
    }
    fn change_namespace(&mut self, n: u32, a: [u64; 6]) -> Result<bool, u32> {
        if !process::sys_admin() {
            return Err(1);
        }
        if n == 41 {
            let new = self.lookup(CWD, a[0], true, false)?;
            let put = self.root.cover(self.lookup(CWD, a[1], true, false)?);
            self.pivot(new, put)?;
            return Ok(true);
        }
        if n == 39 {
            let flags = a[1] as u32 as u64;
            if !valid_umount(flags) {
                return Err(22);
            }
            let target = self
                .root
                .cover(self.lookup(CWD, a[0], flags & NOFOLLOW == 0, false)?);
            if self.root.volume_root(target) {
                self.root.update_volume(None)?;
            } else {
                self.root.detach_tree(target, flags & DETACH != 0)?;
            }
            return Ok(true);
        }
        let options = normalize(a[3]);
        let flags = options.flags;
        let mut buf = [0; MAX_PATH];
        if flags & MASK != 0 {
            // Linux copies even unused non-null mount arguments before
            // publishing a propagation change.
            for arg in [a[0], a[2], a[4]] {
                if arg != 0 {
                    path(arg, &mut buf)?;
                }
            }
            let change = Change::decode(flags & !REC).map_err(|e| e.0)?;
            if options.strict_atime {
                return Err(22);
            }
            let target = self.lookup(CWD, a[1], true, false)?;
            self.root.propagation(target, flags & REC != 0, change)?;
            return Ok(true);
        }
        if flags & !(ATTRS | BIND | REMOUNT | REC | MOVE) != 0 {
            return Err(95);
        }
        let target = self.root.cover(self.lookup(CWD, a[1], true, false)?);
        if flags & MOVE != 0 {
            if flags != MOVE {
                return Err(22);
            }
            let src = self.lookup(CWD, a[0], true, false)?;
            self.root.move_tree(src, target)?;
            return Ok(self.root.visible_mount(src));
        }
        if flags & REC != 0 && flags & BIND == 0 {
            return Err(22);
        }
        if a[0] != 0 && flags & BIND == 0 {
            path(a[0], &mut buf)?;
        }
        if a[2] != 0 && flags & (REMOUNT | BIND) != 0 {
            path(a[2], &mut buf)?;
        }
        if flags & REMOUNT != 0 {
            let data = if a[4] == 0 {
                &[][..]
            } else {
                path(a[4], &mut buf)?
            };
            if self.root.volume_root(target) {
                if !data.is_empty() || flags & (BIND | MS_NOSYMFOLLOW) != 0 {
                    return Err(95);
                }
                let keep = if options.preserve_atime {
                    self.root.volume_flags(target).unwrap() & ATIME_FLAGS
                } else {
                    0
                };
                self.root
                    .update_volume(Some((flags & ATTRS) | MS_NOSUID | keep))?;
                return Ok(true);
            }
            if flags & MS_RDONLY != 0 {
                if let Some(m) = self.root.mounted(target).filter(|m| {
                    m.is_root(target) && (m.ram.is_some() || self.root.store_view(target))
                }) {
                    if memory::has_shared_writer(|d| {
                        matches!(d.object, Object::Node(id)
                            if self.root.mounted(id).is_some_and(|p| p.serial == m.serial))
                    }) {
                        return Err(16);
                    }
                }
            }
            self.root.remount(target, options, data)?;
        } else if flags & BIND != 0 {
            let id = self.lookup(CWD, a[0], true, false)?;
            if (self.root.node(id).kind() == DIR) != (self.root.node(target).kind() == DIR) {
                return Err(20);
            }
            let copy = self.root.clone_tree(id, flags & REC != 0)?;
            self.root.move_tree(copy, target)?;
            return Ok(self.root.visible_mount(copy));
        } else {
            if a[2] == 0 {
                return Err(22);
            }
            let kind = path(a[2], &mut buf)?.to_vec();
            let data = if a[4] == 0 {
                &[][..]
            } else {
                path(a[4], &mut buf)?
            };
            let tree = Tree::new(&kind, data, process::permission::new_inode(0, true, None))?;
            let flags = if !options.strict_atime && flags & MS_NOATIME == 0 {
                flags | MS_RELATIME
            } else {
                flags
            };
            self.root.attach_tree(target, tree, flags)?;
        }
        Ok(true)
    }
}
