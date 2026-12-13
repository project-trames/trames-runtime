// SPDX-License-Identifier: GPL-3.0-or-later
use super::{Hierarchy, Result};
use alloc::vec::Vec;

#[derive(Clone, Copy)]
pub(super) struct Extent {
    pub first: u32,
    pub lower: u32,
    pub count: u32,
}

const SMALL: usize = 5;
const MAX_EXTENTS: usize = 340;

fn space(c: &u8) -> bool {
    c.is_ascii_whitespace() || *c == 11
}

// The Linux proc ABI parses unsigned decimal fields into u32. Validate
// ranges and authority on the resulting IDs, including a wrapped root.
fn number(field: Option<&[u8]>) -> Result<u32> {
    let mut value = 0u32;
    for &c in field.ok_or(22u32)? {
        if !c.is_ascii_digit() {
            return Err(22);
        }
        value = value.wrapping_mul(10).wrapping_add(u32::from(c - b'0'));
    }
    Ok(value)
}

pub(super) fn parse(bytes: &[u8]) -> Result<Vec<Extent>> {
    let mut entries = Vec::new();
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    for line in bytes.split(|&c| c == b'\n') {
        let mut fields = line.split(space).filter(|s| !s.is_empty());
        let first = number(fields.next())?;
        let lower = number(fields.next())?;
        let count = number(fields.next())?;
        if count == 0
            || fields.next().is_some()
            || entries.len() == MAX_EXTENTS
            || first.checked_add(count).is_none()
            || lower.checked_add(count).is_none()
            || entries.iter().any(|e: &Extent| {
                first < e.first + e.count && e.first < first + count
                    || lower < e.lower + e.count && e.lower < lower + count
            })
        {
            return Err(22);
        }
        entries.push(Extent {
            first,
            lower,
            count,
        });
    }
    Ok(entries)
}

// Small maps retain write order. Larger maps use a sorted lookup in each
// direction. All published lower IDs are global, including nested maps.
#[derive(Clone)]
pub(super) struct Map {
    pub forward: Vec<Extent>,
    reverse: Vec<Extent>,
}
impl Map {
    pub(super) const fn empty() -> Self {
        Self {
            forward: Vec::new(),
            reverse: Vec::new(),
        }
    }
    pub(super) fn flatten<N: Hierarchy>(
        parent: &N,
        group: bool,
        mut forward: Vec<Extent>,
    ) -> Result<Self> {
        for e in &mut forward {
            e.lower = match parent.layer() {
                None => e.lower,
                Some(layer) => layer
                    .map(group)
                    .and_then(|map| map.range(e.lower, e.count))
                    .ok_or(1u32)?,
            };
        }
        let mut reverse = Vec::new();
        if forward.len() > SMALL {
            forward.sort_unstable_by_key(|e| e.first);
            reverse = forward.clone();
            reverse.sort_unstable_by_key(|e| e.lower);
        }
        Ok(Self { forward, reverse })
    }

    fn range(&self, id: u32, count: u32) -> Option<u32> {
        let e = if self.forward.len() <= SMALL {
            self.forward
                .iter()
                .find(|e| id >= e.first && id - e.first < e.count)?
        } else {
            let end = self.forward.partition_point(|e| e.first <= id);
            self.forward[..end].last()?
        };
        let offset = id - e.first;
        if offset >= e.count || count > e.count - offset {
            return None;
        }
        Some(e.lower + offset)
    }

    pub(super) fn down(&self, id: u32) -> Option<u32> {
        self.range(id, 1)
    }
    pub(super) fn up(&self, id: u32) -> Option<u32> {
        let e = if self.reverse.is_empty() {
            self.forward
                .iter()
                .find(|e| id >= e.lower && id - e.lower < e.count)?
        } else {
            let end = self.reverse.partition_point(|e| e.lower <= id);
            self.reverse[..end].last()?
        };
        let offset = id - e.lower;
        (offset < e.count).then(|| e.first + offset)
    }
}

/// A mount freezes even the absence of a mapping. Later writes to the
/// original namespace cannot change the translation of an existing mount.
pub struct IdMapping([Map; 2]);
impl IdMapping {
    pub fn snapshot<N: Hierarchy>(namespace: &N) -> Self {
        Self([false, true].map(|group| {
            namespace
                .layer()
                .and_then(|layer| layer.map(group))
                .cloned()
                .unwrap_or_else(Map::empty)
        }))
    }
    pub fn down(&self, group: bool, id: u32) -> Option<u32> {
        self.0[group as usize].down(id)
    }
    pub fn up(&self, group: bool, id: u32) -> Option<u32> {
        self.0[group as usize].up(id)
    }
}
