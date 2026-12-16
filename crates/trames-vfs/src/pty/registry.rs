// SPDX-License-Identifier: GPL-3.0-or-later
//! Terminal identities live as long as references to the pair. A devpts
//! number and global charge instead belong to actual open endpoints.
use super::devpts;
use alloc::sync::{Arc, Weak};
use trames_shared::{collections::CatalogMap, intervals::Ranges, state::Catalog};

struct Index<T> {
    used: Ranges,
    pairs: CatalogMap<u32, Weak<T>>,
}
impl<T> Default for Index<T> {
    fn default() -> Self {
        Self {
            used: Default::default(),
            pairs: Default::default(),
        }
    }
}
impl<T> Clone for Index<T> {
    fn clone(&self) -> Self {
        Self {
            used: self.used.clone(),
            pairs: self.pairs.clone(),
        }
    }
}
pub(crate) struct Registry<T> {
    pub(crate) limits: Arc<devpts::Limits>,
    index: Catalog<Index<T>>,
}
impl<T> Default for Registry<T> {
    fn default() -> Self {
        Self {
            limits: Arc::default(),
            index: Default::default(),
        }
    }
}

fn take(used: &mut Ranges, start: u64, end: u32) -> Option<u32> {
    let free = used.end_at(start).unwrap_or(start);
    if free >= u64::from(end) {
        return None;
    }
    used.insert(free, free + 1);
    Some(free as u32)
}
fn release(used: &mut Ranges, number: u32) {
    let start = u64::from(number);
    used.remove(start, start + 1);
}
impl<T> Registry<T> {
    pub(crate) fn get(&self, id: u32) -> Option<Arc<T>> {
        self.index
            .inspect(|index| index.pairs.get(&id).and_then(Weak::upgrade))
    }
    pub(crate) fn live(&self) -> alloc::vec::Vec<Arc<T>> {
        self.index.inspect(|index| {
            index
                .pairs
                .iter()
                .filter_map(|(_, pair)| pair.upgrade())
                .collect()
        })
    }
    pub(crate) fn embed(&self, pair: &Arc<T>) {
        self.index
            .edit(|index| index.pairs.insert(0, Arc::downgrade(pair)));
    }
    pub(crate) fn reserve(self: &Arc<Self>) -> Option<Identity<T>> {
        // Zero belongs to the embedding. The task interface uses MAX for no tty.
        let id = self
            .index
            .edit(|index| take(&mut index.used, 1, u32::MAX))?;
        Some(Identity {
            registry: self.clone(),
            id,
        })
    }
}
pub(crate) struct Identity<T> {
    registry: Arc<Registry<T>>,
    pub(crate) id: u32,
}
impl<T> Identity<T> {
    pub(crate) fn publish(&self, pair: &Arc<T>) {
        self.registry
            .index
            .edit(|index| index.pairs.insert(self.id, Arc::downgrade(pair)));
    }
}
impl<T> Drop for Identity<T> {
    fn drop(&mut self) {
        self.registry.index.edit(|index| {
            release(&mut index.used, self.id);
            index.pairs.remove(&self.id)
        });
    }
}

#[derive(Default)]
pub(crate) struct Numbers(Catalog<Ranges>);
pub(crate) struct Number {
    _charge: devpts::Charge,
    pool: Option<Arc<Numbers>>,
    pub(crate) value: u32,
}
impl Numbers {
    pub(crate) fn allocate(
        self: &Arc<Self>,
        charge: devpts::Charge,
        max: u32,
    ) -> Option<Arc<Number>> {
        // Linux 7.0 passes max - 1 as the inclusive unsigned IDA bound.
        let end = if max == 0 { devpts::MAX_PTYS } else { max };
        let value = self.0.edit(|used| take(used, 0, end))?;
        Some(Arc::new(Number {
            _charge: charge,
            pool: Some(self.clone()),
            value,
        }))
    }
}
impl Number {
    pub(crate) fn compatibility(charge: devpts::Charge, id: u32) -> Arc<Self> {
        Arc::new(Self {
            _charge: charge,
            pool: None,
            value: id,
        })
    }
}
impl Drop for Number {
    fn drop(&mut self) {
        if let Some(pool) = &self.pool {
            pool.0.edit(|used| release(used, self.value));
        }
    }
}
