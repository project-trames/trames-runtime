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
            self.root.resolve(start, prefix, true, process::access)?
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
    pub(super) fn create_leaf(
        &mut self,
        start: usize,
        path: &[u8],
        mode: u32,
        kind: u32,
    ) -> Result<usize, u32> {
        let (dir, part) = self.parent(start, path)?;
        if !self.root.writable_dir(dir) {
            return Err(30);
        }
        // The current v4 grant has a fixed owner. Never silently map a
        // non-root creator to root on disk.
        if !process::root_owner() {
            return Err(95);
        }
        self.root.create(dir, part, mode & 0o777 & !self.mask, kind)
    }
    pub(super) fn namespace(&mut self, n: u32, a: [u64; 6]) -> ResultCode {
        let flags = match n {
            35 => a[2] as u32,
            276 => a[4] as u32,
            _ => 0,
        };
        if (n == 35 && flags & !0x200 != 0) || (n == 276 && !matches!(flags, 0..=2)) {
            return Err(22);
        }
        let mut bytes = [0; MAX_PATH];
        let name = path(a[1], &mut bytes)?;
        if name.is_empty() {
            return Err(2);
        }
        let start = if name[0] == b'/' {
            0
        } else {
            self.base(a[0] as u32)?
        };
        let found = self.root.resolve(start, name, false, process::access);
        if n == 33 {
            match found {
                Ok(_) => return Err(17),
                Err(2) => {}
                Err(e) => return Err(e),
            }
            let mode = a[2] as u32;
            let kind = match mode & 0o170000 {
                0 | FILE => FILE,
                SOCK => SOCK,
                DIR => return Err(1),
                0o010000 | 0o020000 | 0o060000 => return Err(95),
                _ => return Err(22),
            };
            self.create_leaf(start, name, mode, kind)?;
            return Ok(0);
        }
        let id = found?;
        let dir = self.root.node(id).kind() == DIR;
        if n == 35 {
            if flags == 0 && dir {
                return Err(21);
            }
            if flags != 0 && !dir {
                return Err(20);
            }
        }
        if !self.root.writable(id) {
            return Err(30);
        }
        self.parent(start, name)?;
        if !process::root_owner() {
            return Err(95);
        }
        if n == 35 {
            self.root.unlink(id)?;
            return Ok(0);
        }
        let to = path(a[3], &mut bytes)?;
        if to.is_empty() {
            return Err(2);
        }
        let start = if to[0] == b'/' {
            0
        } else {
            self.base(a[2] as u32)?
        };
        if to.ends_with(b"/") {
            return Err(20);
        }
        let (dir, part) = self.parent(start, to)?;
        if matches!(part, b"." | b"..") {
            return Err(16);
        }
        if !self.root.writable_dir(dir) {
            return Err(18);
        }
        self.root.rename(id, part, flags)?;
        Ok(0)
    }
}
