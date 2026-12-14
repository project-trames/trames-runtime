// SPDX-License-Identifier: GPL-3.0-or-later
//! Resolve and validate the entire request before changing the namespace.
//! A cold target/source can replay the call after provider completion.
use super::*;
use crate::root::Tree;
use trames_kernel::files::mount::*;

impl Files {
    pub(super) fn mount_id(&self, id: usize) -> u64 {
        self.root
            .mounted(id)
            .map_or_else(|| self.device(id), |m| m.serial)
    }
    pub(super) fn mount_call(&mut self, n: u32, a: [u64; 6]) -> ResultCode {
        if !process::sys_admin() {
            return Err(1);
        }
        if n == 39 {
            let flags = a[1] as u32 as u64;
            if !valid_umount(flags) {
                return Err(22);
            }
            let target = self.lookup(CWD, a[0], flags & NOFOLLOW == 0, false)?;
            self.root.detach_tree(target, flags & DETACH != 0)?;
            return Ok(0);
        }
        let options = normalize(a[3]);
        let flags = options.flags;
        if flags & !(ATTRS | BIND | REMOUNT) != 0 {
            return Err(95);
        }
        let target = self.root.cover(self.lookup(CWD, a[1], true, false)?);
        let mut buf = [0; MAX_PATH];
        if a[0] != 0 && flags & BIND == 0 {
            path(a[0], &mut buf)?;
        }
        if a[2] != 0 && flags & (REMOUNT | BIND) != 0 {
            path(a[2], &mut buf)?;
        }
        if flags & REMOUNT != 0 {
            if a[4] != 0 && !path(a[4], &mut buf)?.is_empty() {
                return Err(95);
            }
            self.root.remount(target, options)?;
        } else if flags & BIND != 0 {
            let id = self.lookup(CWD, a[0], true, false)?;
            if self.root.node(id).kind() != DIR {
                return Err(20);
            }
            let m = self.root.mounted(id).ok_or(95u32)?;
            self.root.attach_tree(target, m.tree, Some(id), m.flags)?;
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
            let tree = Tree::new(&kind, data, self.tty.is_some())?;
            let flags = if !options.strict_atime && flags & MS_NOATIME == 0 {
                flags | MS_RELATIME
            } else {
                flags
            };
            self.root.attach_tree(target, tree, None, flags)?;
        }
        Ok(0)
    }
}
