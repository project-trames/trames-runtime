// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux execution-domain word. Every new task inherits an independent value.
use crate::files::Errno;
use core::sync::atomic::{AtomicU32, Ordering};

const DOMAIN: u32 = 0xff;
const LINUX32: u32 = 8;
const UNAME26: u32 = 0x0020000;
const SHORT_INODE: u32 = 0x1000000;
const WHOLE_SECONDS: u32 = 0x2000000;

#[derive(Default)]
pub struct Personality(AtomicU32);
impl Personality {
    pub fn call(&self, word: u64) -> Result<u64, Errno> {
        let word = word as u32;
        if word == u32::MAX {
            return Ok(self.0.load(Ordering::Relaxed) as u64);
        }
        // AArch32 EL0 and flags requiring a different memory or signal ABI
        // are unsupported. The legacy inode/time bits are inert on AArch64.
        if word & DOMAIN == LINUX32 || word & !(DOMAIN | SHORT_INODE | WHOLE_SECONDS | UNAME26) != 0
        {
            return Err(Errno(22));
        }
        Ok(self.0.swap(word, Ordering::Relaxed) as u64)
    }
    pub fn fork(&self) -> Self {
        Self(AtomicU32::new(self.0.load(Ordering::Relaxed)))
    }
    pub fn uname26(&self) -> bool {
        self.0.load(Ordering::Relaxed) & UNAME26 != 0
    }
}
