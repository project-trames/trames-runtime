// SPDX-License-Identifier: GPL-3.0-or-later
//! One OOM adjustment per signal group, independent of proc file lifetimes.
use crate::{sysctl, Errno};
use core::sync::atomic::{AtomicU32, Ordering};

pub const INPUT_LIMIT: usize = 12;

// Score and privileged floor form one invariant. Updating them together
// prevents an unprivileged writer from replacing a newer floor.
#[derive(Default)]
pub struct Adjustment(AtomicU32);

fn pack(value: i32, minimum: i32) -> u32 {
    u32::from(value as i16 as u16) | (u32::from(minimum as i16 as u16) << 16)
}
fn unpack(pair: u32) -> (i32, i32) {
    (pair as u16 as i16 as i32, (pair >> 16) as u16 as i16 as i32)
}
impl Adjustment {
    pub fn snapshot(&self) -> (i32, i32) {
        unpack(self.0.load(Ordering::Relaxed))
    }
    pub fn fork(&self) -> Self {
        Self(AtomicU32::new(self.0.load(Ordering::Relaxed)))
    }
    pub fn points(&self, resident: usize, capacity: usize) -> u32 {
        let pages = (capacity / 4096) as i128;
        let adjustment = i128::from(self.snapshot().0);
        if pages == 0 || adjustment == -1000 {
            return 0;
        }
        // Guest swap and Linux page-table pages have no backing charge here.
        let badness = (resident / 4096) as i128 + adjustment * (pages / 1000);
        ((1000 + badness * 1000 / pages) * 2 / 3) as u32
    }
    pub fn write(&self, bytes: &[u8], privileged: bool) -> Result<usize, Errno> {
        // Linux fs/proc/base.c uses PROC_NUMBUF (13), strstrip and kstrtoint(0).
        let count = bytes.len().min(INPUT_LIMIT);
        let input = &bytes[..count];
        let input = input.split(|b| *b == 0).next().unwrap_or_default();
        let input = core::str::from_utf8(input)
            .map_err(|_| Errno(22))?
            .trim_ascii();
        let value = sysctl::parse_kernel_i32(input)?;
        if !(-1000..=1000).contains(&value) {
            return Err(Errno(22));
        }
        if privileged {
            self.0.store(pack(value, value), Ordering::Relaxed);
        } else {
            // Retest the floor if another writer changes it before commit.
            // A stale permission check must not overwrite a newer floor.
            self.0
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |pair| {
                    let (_, minimum) = unpack(pair);
                    (value >= minimum).then(|| pack(value, minimum))
                })
                .map_err(|_| Errno(13))?;
        }
        Ok(count)
    }
}
