// SPDX-License-Identifier: GPL-3.0-or-later
//! Namespace operations resolve parent directories in the Guest. Only
//! validated single components travel to the directory grant.
use super::*;

impl Files {
    fn parent<'a>(&self, start: usize, name: &'a [u8]) -> Result<(usize, &'a [u8]), u32> {
        if name.is_empty() {
            return Err(2);
        }
        let split = name.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1);
        let (prefix, part) = name.split_at(split);
        let dir = if prefix.is_empty() {
            start
        } else {
            self.resolve(start, prefix, true)?
        };
        let node = self.root.node(dir);
        if node.kind() != DIR {
            return Err(20);
        }
        if part.is_empty() {
            return Err(2);
        }
        if part.len() > 255 {
            return Err(36);
        }
        process::access(node.inode(), 3)?;
        Ok((dir, part))
    }
    pub(super) fn create_tmpfile(&mut self, dir: usize, how: OpenHow) -> Result<usize, u32> {
        let parent = self.root.node(dir);
        if parent.kind() != DIR {
            return Err(20);
        }
        if self.root.read_only(dir) {
            return Err(30);
        }
        process::access(parent.inode(), 3)?;
        // A persistent volume needs explicit unnamed-object support. Never
        // emulate it with a visible staging name or an unrelated tmpfs.
        if self.root.ram(dir).is_none() {
            return Err(95);
        }
        let inode =
            process::permission::new_inode(how.mode() & !self.mask, false, Some(parent.inode()));
        self.root
            .ram_mut(dir)?
            .temporary(dir, inode, how.flags(), file_now())
    }
    pub(super) fn create_leaf(
        &mut self,
        start: usize,
        path: &[u8],
        mode: u32,
        kind: u32,
    ) -> Result<usize, u32> {
        let (dir, part) = self.parent(start, path)?;
        if self.root.domain(dir) {
            if kind != DIR {
                return Err(1);
            }
            if !process::sys_admin() {
                return Err(13);
            }
            return self.root.group_create(dir, part);
        }
        if !self.root.writable_dir(dir) {
            return Err(30);
        }
        let inode = process::permission::new_inode(
            mode & 0o7777 & !self.mask,
            kind == DIR,
            Some(self.root.node(dir).inode()),
        );
        if self.root.ram(dir).is_some() {
            let id = self
                .root
                .ram_mut(dir)?
                .create(dir, part, inode, kind, &[], file_now())?;
            self.hub
                .edit(crate::root::Edit::Create(self.root.entry(id), false));
            return Ok(id);
        }
        self.root.create(dir, part, inode, kind)
    }
    fn start_at(&self, fd: u64, name: &[u8]) -> Result<usize, u32> {
        match name.first() {
            None => Err(2),
            Some(b'/') => Ok(0),
            _ => self.base(fd as u32),
        }
    }
    fn add_link(&mut self, n: u32, a: [u64; 6]) -> ResultCode {
        let mut original = [0; MAX_PATH];
        let (source, target, fd, at) = if n == 36 {
            let target = path(a[0], &mut original)?;
            if target.is_empty() {
                return Err(2);
            }
            (None, target, a[1], a[2])
        } else {
            let flags = a[4] as u32;
            if flags & !0x1400 != 0 {
                return Err(22);
            }
            let id = self.lookup(a[0] as u32, a[1], flags & 0x400 != 0, flags & 0x1000 != 0)?;
            if self.root.node(id).kind() == DIR {
                return Err(1);
            }
            if !self.root.writable(id) {
                return Err(18);
            }
            (Some(id), &[][..], a[2], a[3])
        };
        let mut bytes = [0; MAX_PATH];
        let name = path(at, &mut bytes)?;
        let start = self.start_at(fd, name)?;
        let (dir, part) = self.parent(start, name)?;
        if matches!(part, b"." | b"..") {
            return Err(17);
        }
        if !self.root.writable_dir(dir) {
            return Err(if source.is_some() { 18 } else { 30 });
        }
        if source.is_some_and(|id| self.mount_id(id) != self.mount_id(dir)) {
            return Err(18);
        }
        if self.root.ram(dir).is_some() {
            match self.root.child(dir, part) {
                Ok(_) => return Err(17),
                Err(2) => (),
                Err(e) => return Err(e),
            }
            let next = if let Some(id) = source {
                process::permission::link(self.root.node(id).inode())?;
                self.root.ram_mut(dir)?.link(id, dir, part)?
            } else {
                let inode =
                    process::permission::new_inode(0o777, false, Some(self.root.node(dir).inode()));
                self.root
                    .ram_mut(dir)?
                    .create(dir, part, inode, LINK, target, file_now())?
            };
            self.hub.edit(crate::root::Edit::Create(
                self.root.entry(next),
                source.is_some(),
            ));
            return Ok(0);
        }
        if let Some(id) = source {
            process::permission::link(self.root.node(id).inode())?;
            self.root.link(id, dir, part)?
        } else {
            let inode =
                process::permission::new_inode(0o777, false, Some(self.root.node(dir).inode()));
            self.root.symlink(dir, part, target, inode)?
        }
        Ok(0)
    }
    pub(super) fn namespace(&mut self, n: u32, a: [u64; 6]) -> ResultCode {
        if matches!(n, 36 | 37) {
            return self.add_link(n, a);
        }
        let flags = match n {
            35 => a[2] as u32,
            276 => a[4] as u32,
            _ => 0,
        };
        if n == 35 && flags & !0x200 != 0 || n == 276 && flags > 2 {
            return Err(22);
        }
        let mut bytes = [0; MAX_PATH];
        let raw = path(a[1], &mut bytes)?;
        let start = self.start_at(a[0], raw)?;
        let name = trim(raw);
        // Never follow the final link for a namespace edit, even with
        // a trailing slash. Otherwise unlinkat could remove its target.
        let found = self.resolve(start, name, false);
        if matches!(n, 33 | 34) {
            match found {
                Ok(_) => return Err(17),
                Err(2) => {}
                Err(e) => return Err(e),
            }
            let mode = a[2] as u32;
            let kind = if n == 34 {
                DIR
            } else {
                if raw.len() != name.len() {
                    return Err(2);
                }
                match mode & 0o170000 {
                    0 | FILE => FILE,
                    SOCK => SOCK,
                    DIR => return Err(1),
                    FIFO => FIFO,
                    0o020000 | 0o060000 => return Err(95),
                    _ => return Err(22),
                }
            };
            self.create_leaf(start, name, mode, kind)?;
            return Ok(0);
        }
        let id = found?;
        let directory = self.root.node(id).kind() == DIR;
        if !directory && raw.len() != name.len() {
            return Err(20);
        }
        if n == 35 && flags == 0 && directory {
            return Err(21);
        }
        if n == 35 && flags != 0 && !directory {
            return Err(20);
        }
        if name == b"/" || self.root.mount_root(id) {
            return Err(16);
        }
        let (old_dir, part) = self.parent(start, name)?;
        match part {
            b"." if n == 35 => return Err(22),
            b".." if n == 35 => return Err(39),
            b"." | b".." => return Err(16),
            _ => (),
        }
        if self.root.domain(id) {
            if n != 35 {
                return Err(95);
            }
            if !process::sys_admin() {
                return Err(13);
            }
            self.root.group_remove(id)?;
            return Ok(0);
        }
        if !self.root.writable(id) {
            return Err(30);
        }
        process::permission::remove(self.root.node(old_dir).inode(), self.root.node(id).inode())?;
        if n == 35 {
            if self.root.ram(id).is_some() {
                self.root
                    .ram_mut(id)?
                    .unlink(id, |edit| self.hub.edit(edit))?;
            } else {
                self.root.unlink(id)?;
            }
            return Ok(0);
        }
        let raw = path(a[3], &mut bytes)?;
        let start = self.start_at(a[2], raw)?;
        let to = trim(raw);
        if raw.len() != to.len() && !directory {
            return Err(20);
        }
        if to == b"/" {
            return Err(16);
        }
        let (dir, part) = self.parent(start, to)?;
        if matches!(part, b"." | b"..") {
            return Err(16);
        }
        if !self.root.writable_dir(dir) || self.mount_id(id) != self.mount_id(dir) {
            return Err(18);
        }
        // Resolve before submission so a cold destination and a cached
        // one receive the same sticky and cross-directory checks.
        let moved = old_dir != dir;
        if moved && directory {
            process::access(self.root.node(id).inode(), 2)?;
        }
        match self.root.child(dir, part) {
            Ok(other) => {
                if self.root.mount_root(other) {
                    return Err(16);
                }
                if flags == 1 {
                    return Err(17);
                }
                if !self.root.writable(other) {
                    return Err(30);
                }
                let target = self.root.node(other);
                process::permission::remove(self.root.node(dir).inode(), target.inode())?;
                if flags == 2 && moved && target.kind() == DIR {
                    process::access(target.inode(), 2)?;
                }
            }
            Err(2) if flags != 2 => (),
            Err(e) => return Err(e),
        }
        if self.root.ram(id).is_some() {
            self.root
                .ram_mut(id)?
                .rename(id, dir, part, flags, |edit| self.hub.edit(edit))?;
        } else {
            self.root.rename(id, dir, part, flags)?;
        }
        Ok(0)
    }
}

fn trim(path: &[u8]) -> &[u8] {
    let end = path.iter().rposition(|&b| b != b'/').map_or(1, |i| i + 1);
    &path[..end]
}
