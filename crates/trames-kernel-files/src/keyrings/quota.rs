// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux key accounting. The description and object belong to the key,
//! each link belongs to its parent. A pending read holds the same charge.
use super::*;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[derive(Clone, Copy)]
pub enum Setting {
    Count(bool),
    Bytes(bool),
}
impl Setting {
    pub fn at(path: &[u8]) -> Option<Self> {
        match path {
            b"/proc/sys/kernel/keys/maxkeys" => Some(Self::Count(false)),
            b"/proc/sys/kernel/keys/root_maxkeys" => Some(Self::Count(true)),
            b"/proc/sys/kernel/keys/maxbytes" => Some(Self::Bytes(false)),
            b"/proc/sys/kernel/keys/root_maxbytes" => Some(Self::Bytes(true)),
            _ => None,
        }
    }
}
impl<N: Domain> KeyRegistry<N> {
    fn setting(&self, setting: Setting) -> &AtomicU32 {
        match setting {
            Setting::Count(root) => &self.limits[root as usize],
            Setting::Bytes(root) => &self.bytes[root as usize],
        }
    }
    pub fn read(&self, setting: Setting) -> u32 {
        self.setting(setting).load(Relaxed)
    }
    pub fn write(&self, setting: Setting, bytes: &[u8], position: u64) -> Result<usize> {
        let (value, n) = crate::sysctl::unsigned(bytes, position, 1, i32::MAX as u64)?;
        if let Some(value) = value {
            self.setting(setting).store(value as u32, Relaxed);
        }
        Ok(n)
    }
}

// A single atomic reservation keeps the object and byte limits consistent
// even when the final reference is released outside the graph lock.
const OBJECT: u64 = 1 << 32;
pub(super) const LINK_BYTES: usize = 4;
pub(super) type Usage = AtomicU64;

pub(super) struct Charge {
    usage: Arc<Usage>,
    bytes: AtomicU32,
}
impl Charge {
    pub(super) fn new<N: Domain>(
        registry: &KeyRegistry<N>,
        index: &mut Index<N>,
        uid: u32,
        bytes: usize,
        overrun: bool,
    ) -> Result<Self> {
        let bytes = u32::try_from(bytes).map_err(|_| Errno(122))?;
        let usage = index.accounts.entry(uid).or_default();
        let usage = usage.upgrade().unwrap_or_else(|| {
            let counter = Arc::new(Usage::new(0));
            *usage = Arc::downgrade(&counter);
            counter
        });
        let root = uid == 0;
        let objects = registry.limit(root);
        let limit = registry.read(Setting::Bytes(root));
        usage
            .try_update(Relaxed, Relaxed, |old| {
                let count = ((old >> 32) as u32).checked_add(1)?;
                let total = (old as u32).checked_add(bytes)?;
                (overrun || (count <= objects && total <= limit))
                    .then_some((u64::from(count) << 32) | u64::from(total))
            })
            .map_err(|_| Errno(122))?;
        Ok(Self {
            usage,
            bytes: AtomicU32::new(bytes),
        })
    }
    // The caller holds the link or payload guard. Only growth needs
    // admission, so lowering a limit never prevents reclaim.
    pub(super) fn grow(&self, bytes: usize, limit: u32) -> Result<()> {
        let delta = u32::try_from(bytes).map_err(|_| Errno(122))?;
        self.usage
            .try_update(Relaxed, Relaxed, |old| {
                let total = (old as u32).checked_add(delta)?;
                (total <= limit).then_some(old + u64::from(delta))
            })
            .map_err(|_| Errno(122))?;
        self.bytes.fetch_add(delta, Relaxed);
        Ok(())
    }
    pub(super) fn refund(&self, bytes: usize) {
        self.bytes.fetch_sub(bytes as u32, Relaxed);
        self.usage.fetch_sub(bytes as u64, Relaxed);
    }
}
impl Drop for Charge {
    fn drop(&mut self) {
        self.usage
            .fetch_sub(OBJECT + u64::from(*self.bytes.get_mut()), Relaxed);
    }
}
