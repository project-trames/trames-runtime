// SPDX-License-Identifier: GPL-3.0-or-later
//! Decode AArch64 fstat, newfstatat and statx registers.
use super::*;
use trames_kernel::files::statx;

impl Files {
    pub(super) fn stat_at(&self, n: u32, a: [u64; 6]) -> ResultCode {
        let fd = a[0] as u32;
        let (flags, output) = match n {
            80 if fd == CWD => return Err(9),
            80 => (0, a[1]),
            79 if a[3] as u32 & !0x1900 == 0 => (a[3] as u32, a[2]),
            291 if statx::valid(a[2] as u32, a[3] as u32) => (a[2] as u32, a[4]),
            _ => return Err(22),
        };
        let attributes = if n == 80 || empty_path(a[1], flags)? {
            self.stat_object(
                if fd == CWD {
                    None
                } else {
                    Some(&self.slot(fd)?.open)
                },
                self.cwd,
            )?
        } else {
            self.stat_leaf(self.lookup_leaf(fd, a[1], flags & 0x100 == 0)?)?
        };
        if n == 291 {
            memory::store(output, &self.extended_stat(attributes, a[3] as u32))?;
        } else {
            memory::store(output, &attributes.0)?;
        }
        Ok(0)
    }
}
