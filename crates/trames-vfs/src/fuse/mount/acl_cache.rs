// SPDX-License-Identifier: GPL-3.0-or-later
//! A fill owns exactly one version of a single access or default ACL.
//! Never release the last reference to a cached allocation inside the slot.
use super::{Errno, Result};
use alloc::{sync::Arc, vec::Vec};
use trames_shared::state::Slot;
#[derive(Clone, Copy)]
pub(super) enum Kind {
    Access = 0,
    Default = 1,
}
/// A request may return its own observation without owning a cache fill.
pub(super) struct Claim {
    kind: Kind,
    version: u64,
    owner: bool,
}
pub(super) enum Read {
    Cached(Option<Arc<Vec<u8>>>),
    Pending(Claim),
}
#[derive(Default)]
struct Cached {
    version: u64,
    uncached: bool,
    values: [Option<Option<Arc<Vec<u8>>>>; 2],
    filling: [bool; 2],
}
#[derive(Default)]
pub(super) struct Cache(Slot<Cached>);
impl Cache {
    pub(super) fn uncached() -> Self {
        Self(Slot::new(Cached {
            uncached: true,
            ..Cached::default()
        }))
    }
    pub(super) fn get(&self, kind: Kind) -> Option<Option<Arc<Vec<u8>>>> {
        self.0.with(|c| {
            if c.uncached {
                None
            } else {
                c.values[kind as usize].clone()
            }
        })
    }
    pub(super) fn begin(&self, kind: Kind) -> Read {
        self.0.with(|c| {
            let i = kind as usize;
            if !c.uncached {
                if let Some(value) = &c.values[i] {
                    return Read::Cached(value.clone());
                }
            }
            let owner = !c.uncached && !c.filling[i];
            c.filling[i] |= owner;
            Read::Pending(Claim {
                kind,
                version: c.version,
                owner,
            })
        })
    }
    pub(super) fn complete(&self, claim: Claim, value: &Result<Option<Arc<Vec<u8>>>>) {
        if !claim.owner {
            return;
        }
        let retired = self.0.with(|c| {
            if c.version != claim.version {
                return None;
            }
            let i = claim.kind as usize;
            c.filling[i] = false;
            c.values[i].replace(value.as_ref().ok()?.clone())
        });
        drop(retired);
    }
    pub(super) fn cancel(&self, claim: Claim) {
        self.complete(claim, &Err(Errno(4)));
    }
    pub(super) fn invalidate(&self) {
        let retired = self.0.with(|c| {
            c.version = c.version.wrapping_add(1);
            c.filling = [false; 2];
            core::mem::take(&mut c.values)
        });
        drop(retired);
    }
}
