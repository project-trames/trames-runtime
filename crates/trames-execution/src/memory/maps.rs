// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux proc maps record shared by hosted and resident address spaces.
//! File names are byte strings. Only embedded newlines are escaped.
extern crate alloc;
use super::Permissions;
use alloc::{collections::TryReserveError, vec::Vec};
use core::fmt::{self, Write};

pub struct Record<'a> {
    pub start: u64,
    pub end: u64,
    pub rights: Permissions,
    pub shared: bool,
    pub offset: u64,
    pub device: u64,
    pub inode: u64,
    pub label: &'a [u8],
    pub anon_name: Option<&'a [u8]>,
}

struct Bytes<'a>(&'a mut Vec<u8>);
impl Write for Bytes<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

impl Record<'_> {
    pub fn append(&self, out: &mut Vec<u8>) -> Result<(), TryReserveError> {
        let dev = self.device;
        let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & 0xfffff000);
        let minor = (dev & 0xff) | ((dev >> 12) & 0xffffff00);
        let line = out.len();
        let extra = self.label.iter().filter(|&&b| b == b'\n').count() * 3;
        // Two u64 addresses, offset, two u32 device numbers, inode and separators.
        out.try_reserve(112 + self.label.len() + extra + self.anon_name.map_or(0, <[u8]>::len))?;
        write!(
            Bytes(out),
            "{:08x}-{:08x} {}{}{}{} {:08x} {major:02x}:{minor:02x} {} ",
            self.start,
            self.end,
            if self.rights.read { 'r' } else { '-' },
            if self.rights.write { 'w' } else { '-' },
            if self.rights.execute { 'x' } else { '-' },
            if self.shared { 's' } else { 'p' },
            self.offset,
            self.inode
        )
        .unwrap();
        if !self.label.is_empty() {
            out.resize(out.len().max(line + 73), b' ');
            for &b in self.label {
                if b == b'\n' {
                    out.extend_from_slice(b"\\012");
                } else {
                    out.push(b);
                }
            }
            if let Some(name) = self.anon_name {
                out.extend_from_slice(name);
                out.push(b']');
            }
        }
        out.push(b'\n');
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn raw_paths_high_addresses_and_split_device_numbers() {
        let mut b = Vec::new();
        let r = Record {
            start: 0x1_0000_0000,
            end: 0x1_0000_1000,
            rights: Permissions::RW,
            shared: true,
            offset: 0x1000,
            device: 0x1234,
            inode: 77,
            label: b"/x\n\xff",
            anon_name: None,
        };
        r.append(&mut b).unwrap();
        assert!(b.starts_with(b"100000000-100001000 rw-s 00001000 12:34 77 "));
        assert_eq!(&b[73..], b"/x\\012\xff\n");
        let next = b.len();
        Record {
            label: b"[anon:",
            anon_name: Some(b"name"),
            ..r
        }
        .append(&mut b)
        .unwrap();
        assert_eq!(&b[next + 73..], b"[anon:name]\n");
    }
}
