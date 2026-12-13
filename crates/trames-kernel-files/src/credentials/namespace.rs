// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest user namespace hierarchy, proc mappings and setgroups.
//! A deployment supplies the owning handle. Map publication, authority
//! checks and local/global translation need no host lock or executor.
mod map;
pub mod quota;
mod slot;
pub mod transition;
use super::{capabilities as caps, Identity, Namespace, Result};
use alloc::{string::String, vec::Vec};
use core::fmt::Write;
pub use map::IdMapping;
use map::Map;
use slot::Slot;

/// None denotes the initial namespace. Parent handles are immutable.
pub trait Hierarchy: Namespace {
    fn layer(&self) -> Option<&Layer<Self>>;
}

pub struct Layer<N> {
    parent: N,
    owner: u32,
    depth: u32,
    creator_setfcap: bool,
    maps: [Slot; 2],
}

impl<N: Hierarchy> Layer<N> {
    pub fn child(creator: &Identity<N>) -> Result<Self> {
        let parent = &creator.user_namespace;
        let depth = parent.layer().map_or(1, |n| n.depth + 1);
        if depth > 32 {
            return Err(28);
        }
        if parent.local(false, creator.euid).is_none() || parent.local(true, creator.egid).is_none()
        {
            return Err(1);
        }
        Ok(Self {
            parent: parent.clone(),
            owner: creator.euid,
            depth,
            creator_setfcap: creator.has_local_cap(caps::SETFCAP),
            maps: [Slot::new(true), Slot::new(groups_policy(parent))],
        })
    }
    pub fn parent(&self) -> &N {
        &self.parent
    }
    pub fn depth(&self) -> u32 {
        self.depth
    }
    pub fn owner(&self) -> u32 {
        self.owner
    }
    fn map(&self, group: bool) -> Option<&Map> {
        self.maps[group as usize].get()
    }
}

pub fn global<N: Hierarchy>(ns: &N, group: bool, id: u32) -> Option<u32> {
    match ns.layer() {
        None => (id != u32::MAX).then_some(id),
        Some(layer) => layer.map(group)?.down(id),
    }
}

pub fn local<N: Hierarchy>(ns: &N, group: bool, id: u32) -> Option<u32> {
    match ns.layer() {
        None => (id != u32::MAX).then_some(id),
        Some(layer) => layer.map(group)?.up(id),
    }
}

pub fn groups_policy<N: Hierarchy>(ns: &N) -> bool {
    ns.layer().is_none_or(|layer| layer.maps[1].allowed())
}

pub fn may_setgroups<N: Hierarchy>(ns: &N) -> bool {
    ns.layer().is_none_or(|layer| layer.maps[1].may_setgroups())
}

pub fn contains<N: Hierarchy>(ancestor: &N, mut target: &N) -> bool {
    while target != ancestor {
        let Some(layer) = target.layer() else {
            return false;
        };
        target = &layer.parent;
    }
    true
}

pub fn capable<N: Hierarchy>(mut target: &N, caller: &Identity<N>, cap: u32) -> bool {
    while target != &caller.user_namespace {
        let Some(layer) = target.layer() else {
            return false;
        };
        if layer.parent == caller.user_namespace && layer.owner == caller.euid {
            return true;
        }
        target = &layer.parent;
    }
    caller.has_local_cap(cap)
}

pub fn root_applies<N: Hierarchy>(mut ns: &N, root: u32) -> bool {
    while ns.global(false, 0) != Some(root) {
        let Some(layer) = ns.layer() else {
            return false;
        };
        ns = &layer.parent;
    }
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapKind {
    Uid,
    Gid,
    Groups,
}

pub fn authorized<N: Hierarchy>(ns: &N, caller: &Identity<N>) -> bool {
    caller.euid == ns.layer().map_or(0, Layer::owner) || capable(ns, caller, caps::SYS_ADMIN)
}

pub fn read<N: Hierarchy>(ns: &N, observer: &N, kind: MapKind) -> Vec<u8> {
    if kind == MapKind::Groups {
        return if groups_policy(ns) {
            b"allow\n".to_vec()
        } else {
            b"deny\n".to_vec()
        };
    }
    let group = kind == MapKind::Gid;
    let mut text = String::new();
    if let Some(layer) = ns.layer() {
        let viewer = if observer == ns {
            &layer.parent
        } else {
            observer
        };
        if let Some(map) = layer.map(group) {
            for e in &map.forward {
                let lower = viewer.local(group, e.lower).unwrap_or(u32::MAX);
                writeln!(text, "{:10} {:10} {:10}", e.first, lower, e.count).unwrap();
            }
        }
    } else {
        let lower = observer.local(group, 0).unwrap_or(u32::MAX);
        writeln!(text, "{:10} {:10} 4294967295", 0, lower).unwrap();
    }
    text.into_bytes()
}

/// The file's original opener and the current writer are independently
/// checked. Validate all input and translate to global IDs before publication.
pub fn write<N: Hierarchy>(
    ns: &N,
    opener: &Identity<N>,
    writer: &Identity<N>,
    kind: MapKind,
    bytes: &[u8],
    offset: u64,
) -> Result<usize> {
    let layer = ns.layer().ok_or(1u32)?;
    if offset != 0 || bytes.len() >= 4096 {
        return Err(22);
    }
    if &opener.user_namespace != ns && opener.user_namespace != layer.parent {
        return Err(1);
    }
    let text = bytes.split(|&c| c == 0).next().unwrap_or_default();
    if kind == MapKind::Groups {
        if !capable(ns, writer, caps::SYS_ADMIN) {
            return Err(1);
        }
        if bytes.len() >= 8 {
            return Err(22);
        }
        let slot = &layer.maps[1];
        match text.trim_ascii_end() {
            b"allow" if slot.allowed() => {}
            b"deny" => slot.deny()?,
            b"allow" => return Err(1),
            _ => return Err(22),
        }
        return Ok(bytes.len());
    }
    let group = kind == MapKind::Gid;
    let slot = &layer.maps[group as usize];
    let cap = if group { caps::SETGID } else { caps::SETUID };
    if slot.get().is_some() || !capable(ns, writer, cap) || !capable(ns, opener, cap) {
        return Err(1);
    }
    let entries = map::parse(text)?;
    let parent = &layer.parent;
    if !group && entries.iter().any(|e| e.lower == 0) {
        let root_allowed = if &opener.user_namespace == ns {
            layer.creator_setfcap
        } else {
            capable(parent, writer, caps::SETFCAP) && capable(parent, opener, caps::SETFCAP)
        };
        if !root_allowed {
            return Err(1);
        }
    }
    let privileged = capable(parent, writer, cap) && capable(parent, opener, cap);
    if !privileged {
        let own = if group { opener.egid } else { opener.euid };
        if entries.len() != 1
            || entries[0].count != 1
            || opener.euid != layer.owner
            || parent.global(group, entries[0].lower) != Some(own)
        {
            return Err(1);
        }
    }
    let map = Map::flatten(parent, group, entries)?;
    slot.publish(map, group && !privileged)?;
    Ok(bytes.len())
}
