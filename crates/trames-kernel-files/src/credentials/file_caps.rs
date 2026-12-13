// SPDX-License-Identifier: GPL-3.0-or-later
//! V2 and V3 file capability records. Roots are stored in kernel ID space
//! after decoding against the originating namespace.
use super::{Namespace, Result};
use alloc::vec::Vec;

pub const NAME: &[u8] = b"security.capability";
const V2: u32 = 0x0200_0000;
const V3: u32 = 0x0300_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FileCaps {
    pub root: u32,
    pub permitted: u64,
    pub inheritable: u64,
    pub effective: bool,
}

impl FileCaps {
    /// For stored bytes and daemon replies. A setter separately needs
    /// authority over the inode and the mount's root ID conversion.
    pub fn decode(bytes: &[u8], ns: &impl Namespace) -> Result<Self> {
        let mut caps = Self::record(bytes)?;
        caps.root = ns.global(false, caps.root).ok_or(22u32)?;
        Ok(caps)
    }
    pub fn record(bytes: &[u8]) -> Result<Self> {
        if !matches!(bytes.len(), 20 | 24) {
            return Err(22);
        }
        let word = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
        let magic = word(0);
        let root = match (magic & !1, bytes.len()) {
            (V2, 20) => 0,
            (V3, 24) => word(20),
            _ => return Err(22),
        };
        Ok(Self {
            root,
            permitted: u64::from(word(4)) | (u64::from(word(12)) << 32),
            inheritable: u64::from(word(8)) | (u64::from(word(16)) << 32),
            effective: magic & 1 != 0,
        })
    }

    pub fn applies(self, ns: &impl Namespace) -> bool {
        ns.root_applies(self.root)
    }

    pub fn encode(self, ns: &impl Namespace) -> Result<Vec<u8>> {
        let root = match ns.local(false, self.root) {
            Some(root) => root,
            None if self.applies(ns) => 0,
            None => return Err(61),
        };
        let revision = if root == 0 { V2 } else { V3 };
        let mut bytes = Vec::with_capacity(if root == 0 { 20 } else { 24 });
        for word in [
            revision | u32::from(self.effective),
            self.permitted as u32,
            self.inheritable as u32,
            (self.permitted >> 32) as u32,
            (self.inheritable >> 32) as u32,
        ] {
            bytes.extend(word.to_le_bytes());
        }
        if root != 0 {
            bytes.extend(root.to_le_bytes());
        }
        Ok(bytes)
    }
}
