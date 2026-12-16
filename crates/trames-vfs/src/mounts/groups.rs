// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{Errno, Result};
use alloc::sync::Arc;
use trames_shared::{collections::CatalogMap, state::Catalog};
// A detached tree and a slave's ancestry keep their IDs alive. Each guest
// recycles its own numbers after the last reference to a group disappears.
#[derive(Debug)]
pub(super) struct Group {
    pub(super) id: u64,
    pool: alloc::sync::Weak<Catalog<GroupIds>>,
}
impl PartialEq for Group {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.pool.ptr_eq(&other.pool)
    }
}
impl Eq for Group {}
impl Drop for Group {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            pool.edit(|ids| ids.unused.insert(self.id, ()));
        }
    }
}

#[derive(Default, Clone)]
struct GroupIds {
    last: u64,
    unused: CatalogMap<u64, ()>,
}
#[derive(Default)]
pub(super) struct Groups(Arc<Catalog<GroupIds>>);
impl Groups {
    pub(super) fn allocate(&self) -> Result<Arc<Group>> {
        let id = self.0.edit(|pool| -> Result<u64> {
            if let Some((&id, _)) = pool.unused.first_key_value() {
                pool.unused.remove(&id);
                return Ok(id);
            }
            pool.last = pool.last.checked_add(1).ok_or(Errno(28))?;
            Ok(pool.last)
        })?;
        Ok(Arc::new(Group {
            id,
            pool: Arc::downgrade(&self.0),
        }))
    }
}
