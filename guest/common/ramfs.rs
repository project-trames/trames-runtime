// SPDX-License-Identifier: GPL-3.0-or-later
//! Resident single-owner tmpfs. Directory slots are distinct from inode
//! identities. An open path pins its slot even if another name replaces it.
use super::{Edit, Entry, Node, DIR, LINK};
use crate::memory::FileFrame;
use alloc::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    vec::Vec,
};
use trames_kernel::files::{
    permission::Inode,
    statfs::Capacity,
    times::{Stamp, Times},
    tmpfs::{Options, Sparse, PAGE},
};

struct Name {
    parent: usize,
    part: Vec<u8>,
    ino: u64,
    pin: Rc<()>,
}
#[derive(Default)]
struct Object {
    xattrs: trames_kernel::files::xattr::Attributes,
    mode: u32,
    uid: u32,
    gid: u32,
    times: Times,
    revision: u64,
    links: u32,
    refs: usize,
    children: BTreeMap<Vec<u8>, usize>,
    target: Vec<u8>,
    file: Sparse,
    // A promoted page has only one copy. The inode retains it across
    // munmap. Existing private mappings keep their COW behavior.
    shared: BTreeMap<usize, FileFrame>,
    shared_bytes: usize,
}
impl Object {
    fn allocated(&self) -> usize {
        self.file.allocated() + self.shared_bytes
    }
    fn span(&self, start: usize, end: usize) -> usize {
        if start >= end || self.shared.is_empty() {
            return 0;
        }
        self.shared
            .range(start.div_ceil(PAGE)..end.div_ceil(PAGE))
            .count()
            * PAGE
    }
    fn trim(&mut self) {
        let eof = self.file.size().div_ceil(PAGE);
        self.shared
            .retain(|i, frame| *i < eof || !frame.exclusive());
    }
    fn new(inode: Inode, kind: u32, link: &[u8], time: Stamp) -> Self {
        Self {
            mode: kind | (inode.mode & 0o7777),
            uid: inode.uid,
            gid: inode.gid,
            times: Times::new(time),
            links: if kind == DIR { 2 } else { 1 },
            refs: 1,
            target: link.to_vec(),
            ..Default::default()
        }
    }
}
pub struct Ram {
    root: usize,
    names: BTreeMap<usize, Name>,
    objects: BTreeMap<u64, Object>,
    dead: BTreeSet<usize>,
    next: u64,
    hint: usize,
    pub(super) readonly: bool,
    bytes: u64,
    used: u64,
    limit: usize,
}
impl Ram {
    pub(super) fn new(root: usize, serial: u64, options: Options, name: &[u8]) -> Self {
        let ino = (1 << 63) | (serial << 32);
        let inode = Inode {
            mode: options.mode,
            uid: options.uid.unwrap(),
            gid: options.gid.unwrap(),
            directory: true,
        };
        Self {
            root,
            names: BTreeMap::from([(
                root,
                Name {
                    parent: root,
                    part: name.into(),
                    ino,
                    pin: Rc::new(()),
                },
            )]),
            objects: BTreeMap::from([(ino, Object::new(inode, DIR, &[], crate::time::file_now()))]),
            dead: Default::default(),
            next: ino + 1,
            hint: root + super::mounts::FIXED,
            readonly: false,
            bytes: options.bytes,
            used: 0,
            limit: options
                .nodes
                .min(super::mounts::RAM_WIDTH - super::mounts::FIXED + 1),
        }
    }
    pub(super) fn reconfigure(&mut self, data: &[u8]) -> Result<(), u32> {
        let o = Options::parse(
            data,
            crate::arena::metadata_capacity() as u64,
            self.bytes,
            self.limit,
            0,
        )
        .map_err(|e| e.0)?;
        self.reap();
        let nodes = o
            .nodes
            .min(super::mounts::RAM_WIDTH - super::mounts::FIXED + 1);
        if o.bytes < self.used || nodes < self.objects.len() {
            return Err(22);
        }
        self.bytes = o.bytes;
        self.limit = nodes;
        Ok(())
    }
    pub fn capacity(&self) -> Capacity {
        Capacity {
            bytes: self.bytes,
            available: self.bytes - self.used,
            nodes: self.limit as u64,
            free_nodes: (self.limit - self.objects.len()) as u64,
        }
    }
    // Names and parent links are stored in the original instance's
    // coordinate space. Return each lookup in the issuing mount's view.
    fn key(&self, id: usize) -> usize {
        self.root + super::mounts::index(id)
    }
    fn view(&self, via: usize, key: usize) -> usize {
        via - super::mounts::index(via) + (key - self.root)
    }
    pub(super) fn pin(&self, id: usize) -> Rc<()> {
        self.names[&self.key(id)].pin.clone()
    }
    pub(super) fn number(&self, id: usize) -> u64 {
        self.names[&self.key(id)].ino
    }
    fn object(&self, id: usize) -> &Object {
        &self.objects[&self.number(id)]
    }
    fn object_mut(&mut self, id: usize) -> &mut Object {
        let ino = self.number(id);
        self.objects.get_mut(&ino).unwrap()
    }
    pub(super) fn node(&self, id: usize) -> Node<'_> {
        let o = self.object(id);
        Node {
            name: &self.names[&self.key(id)].part,
            data: &[],
            mode: o.mode,
            uid: o.uid,
            gid: o.gid,
            time: 0,
        }
    }
    pub(super) fn parent(&self, id: usize) -> usize {
        self.view(id, self.names[&self.key(id)].parent)
    }
    pub(super) fn relative(&self, id: usize, first: usize) -> Result<Vec<u8>, u32> {
        let mut id = self.key(id);
        let mut parts = Vec::new();
        while id != self.root + first {
            if id == self.root {
                return Err(2);
            }
            let n = &self.names[&id];
            if n.part.is_empty() {
                return Err(2);
            }
            parts.push(&n.part);
            id = n.parent;
        }
        let mut result = Vec::new();
        for part in parts.into_iter().rev() {
            result.push(b'/');
            result.extend_from_slice(part);
        }
        Ok(result)
    }
    pub(super) fn entry(&self, id: usize) -> Entry<'_> {
        let n = &self.names[&self.key(id)];
        let directory = self.node(id).kind() == DIR;
        Entry {
            id,
            inode: n.ino,
            parent: self.number(n.parent),
            name: &n.part,
            directory,
            last: directory || self.links(id) == 1,
        }
    }
    pub(super) fn links(&self, id: usize) -> u32 {
        self.object(id).links
    }
    pub(super) fn revision(&self, id: usize) -> u64 {
        self.object(id).revision
    }
    pub(super) fn target(&self, id: usize) -> &[u8] {
        &self.object(id).target
    }
    pub(super) fn length(&self, id: usize) -> usize {
        if self.node(id).kind() == LINK {
            self.target(id).len()
        } else {
            self.object(id).file.size()
        }
    }
    pub fn allocated(&self, id: usize) -> usize {
        self.object(id).allocated()
    }
    pub(super) fn range(&self, id: usize, at: usize) -> &[u8] {
        let o = self.object(id);
        if at >= o.file.size() {
            return &[];
        }
        if let Some(frame) = o.shared.get(&(at / PAGE)) {
            let start = at % PAGE;
            let count = (o.file.size() - at).min(PAGE - start);
            return &frame.resident_bytes()[start..start + count];
        }
        o.file.range(at)
    }
    pub(super) fn child(&self, dir: usize, part: &[u8]) -> Option<usize> {
        self.object(dir)
            .children
            .get(part)
            .map(|&id| self.view(dir, id))
    }
    pub(super) fn next(&self, dir: usize, pos: u64) -> Option<(usize, &[u8], u64)> {
        let start = self
            .root
            .checked_add((pos - 2) as usize)?
            .max(self.root + super::mounts::FIXED);
        self.names.range(start..).find_map(|(&id, n)| {
            (n.parent == self.key(dir) && !n.part.is_empty()).then_some((
                self.view(dir, id),
                n.part.as_slice(),
                (id - self.root) as u64 + 3,
            ))
        })
    }
    // Defer reclamation while an OFD, cwd, mapping or detached directory
    // still references the slot. Never reuse an inode number.
    /// Called only under frame pressure. Unmapped pages beyond EOF
    /// contain no file data and no longer need a reservation for growth.
    pub(super) fn reclaim_frames(&mut self) {
        for object in self.objects.values_mut() {
            object.trim();
        }
    }
    pub(super) fn reap(&mut self) {
        while let Some(id) = self.dead.iter().copied().find(|id| {
            Rc::strong_count(&self.names[id].pin) == 1
                && (self.node(*id).kind() != DIR
                    || !self.dead.iter().any(|child| self.parent(*child) == *id))
        }) {
            self.dead.remove(&id);
            let n = self.names.remove(&id).unwrap();
            self.hint = self.hint.min(id);
            let o = self.objects.get_mut(&n.ino).unwrap();
            o.refs -= 1;
            if o.refs == 0 {
                self.used -= o.allocated() as u64;
                self.objects.remove(&n.ino);
            }
        }
    }
    fn connect(&mut self, id: usize, parent: usize, part: Vec<u8>) {
        if self.node(id).kind() == DIR {
            self.object_mut(parent).links += 1;
        }
        let n = self.names.get_mut(&id).unwrap();
        n.parent = parent;
        n.part = part.clone();
        self.object_mut(parent).children.insert(part, id);
        self.object_mut(parent)
            .times
            .modified(crate::time::file_now());
    }
    fn disconnect(&mut self, id: usize) -> Vec<u8> {
        let parent = self.parent(id);
        if self.node(id).kind() == DIR {
            self.object_mut(parent).links -= 1;
        }
        let part = core::mem::take(&mut self.names.get_mut(&id).unwrap().part);
        self.object_mut(parent).children.remove(&part);
        let now = crate::time::file_now();
        self.object_mut(parent).times.modified(now);
        self.object_mut(id).times.changed(now);
        part
    }
    fn detach(&mut self, id: usize) {
        self.disconnect(id);
        if self.node(id).kind() == DIR {
            self.object_mut(id).links = 0;
        } else {
            self.object_mut(id).links -= 1;
        }
        self.dead.insert(id);
    }
    fn vacant(&mut self, dir: usize, part: &[u8]) -> Result<usize, u32> {
        if self.node(dir).name.is_empty() {
            return Err(2);
        }
        if part.len() > 255 {
            return Err(36);
        }
        if self.child(dir, part).is_some() {
            return Err(17);
        }
        self.reap();
        if crate::arena::metadata_room() < 24576 {
            return Err(12);
        }
        while self.names.contains_key(&self.hint) {
            self.hint += 1;
        }
        if self.hint >= self.root + super::mounts::RAM_WIDTH {
            return Err(28);
        }
        Ok(self.hint)
    }
    pub fn create(
        &mut self,
        dir: usize,
        part: &[u8],
        inode: Inode,
        kind: u32,
        target: &[u8],
        time: Stamp,
    ) -> Result<usize, u32> {
        let id = self.vacant(dir, part)?;
        if self.objects.len() >= self.limit {
            return Err(28);
        }
        let ino = self.next;
        self.next += 1;
        self.objects
            .insert(ino, Object::new(inode, kind, target, time));
        self.install(id, ino, self.key(dir), part);
        Ok(self.view(dir, id))
    }
    fn install(&mut self, id: usize, ino: u64, dir: usize, part: &[u8]) {
        self.names.insert(
            id,
            Name {
                parent: dir,
                ino,
                part: Vec::new(),
                pin: Rc::new(()),
            },
        );
        self.connect(id, dir, part.to_vec());
    }
    pub fn link(&mut self, source: usize, dir: usize, part: &[u8]) -> Result<usize, u32> {
        if self.links(source) == 0 {
            return Err(2);
        }
        let id = self.vacant(dir, part)?;
        let ino = self.number(source);
        let o = self.object_mut(source);
        o.links += 1;
        o.refs += 1;
        o.times.changed(crate::time::file_now());
        self.install(id, ino, self.key(dir), part);
        Ok(self.view(dir, id))
    }
    pub fn unlink(&mut self, id: usize, notify: impl FnOnce(Edit<'_>)) -> Result<(), u32> {
        if !self.object(id).children.is_empty() {
            return Err(39);
        }
        notify(Edit::Remove(self.entry(id)));
        self.detach(self.key(id));
        self.reap();
        Ok(())
    }
    fn below(&self, mut dir: usize, id: usize) -> bool {
        while dir != self.root {
            if dir == id {
                return true;
            }
            dir = self.parent(dir);
        }
        false
    }
    pub fn rename(
        &mut self,
        id: usize,
        dir: usize,
        part: &[u8],
        flags: u32,
        notify: impl FnOnce(Edit<'_>),
    ) -> Result<(), u32> {
        if flags > 2 {
            return Err(22);
        }
        if part.len() > 255 {
            return Err(36);
        }
        if self.node(dir).name.is_empty() {
            return Err(2);
        }
        let (id, dir) = (self.key(id), self.key(dir));
        let target = self.child(dir, part);
        let old = self.parent(id);
        if self.below(dir, id) {
            return Err(22);
        }
        if let Some(other) = target {
            if flags == 1 {
                return Err(17);
            }
            if self.number(id) == self.number(other) {
                return Ok(());
            }
            if flags == 2 {
                if self.below(old, other) {
                    return Err(22);
                }
            } else {
                let directory = self.node(id).kind() == DIR;
                if directory != (self.node(other).kind() == DIR) {
                    return Err(if directory { 20 } else { 21 });
                }
                if !self.object(other).children.is_empty() {
                    return Err(39);
                }
            }
        } else if flags == 2 {
            return Err(2);
        }
        if crate::arena::metadata_room() < 8192 {
            return Err(12);
        }
        notify(Edit::Move {
            source: self.entry(id),
            parent: self.number(dir),
            name: part,
            target: target.map(|t| self.entry(t)),
            exchange: flags == 2,
        });
        let before = self.disconnect(id);
        if let Some(other) = target {
            if flags == 2 {
                self.disconnect(other);
                self.connect(other, old, before);
            } else {
                self.detach(other);
            }
        }
        self.connect(id, dir, part.to_vec());
        self.reap();
        Ok(())
    }
    pub fn times(&self, id: usize) -> &Times {
        &self.object(id).times
    }
    pub fn times_mut(&mut self, id: usize) -> &mut Times {
        &mut self.object_mut(id).times
    }
    pub fn xattrs(&self, id: usize) -> &trames_kernel::files::xattr::Attributes {
        &self.object(id).xattrs
    }
    pub fn xattrs_mut(&mut self, id: usize) -> &mut trames_kernel::files::xattr::Attributes {
        &mut self.object_mut(id).xattrs
    }
    pub fn attributes(&mut self, id: usize, inode: Inode) {
        let o = self.object_mut(id);
        o.mode = (o.mode & !0o7777) | (inode.mode & 0o7777);
        o.uid = inode.uid;
        o.gid = inode.gid;
        o.times.changed(crate::time::file_now());
    }
    /// All frames have been populated and pinned by the mmap transaction.
    /// Reserve holes inside EOF before publishing any writable translation.
    pub fn share(&mut self, id: usize, at: usize, frames: &[FileFrame]) -> Result<(), u32> {
        self.reap();
        let free = self.bytes - self.used;
        let o = self.object_mut(id);
        o.trim();
        let first = at / PAGE;
        let end = o.file.size().div_ceil(PAGE);
        let mut holes = 0;
        let mut new = 0;
        for i in first..first + frames.len() {
            if !o.shared.contains_key(&i) {
                new += 1;
                if i < end && !o.file.contains_page(i) {
                    holes += 1;
                }
            }
        }
        if (holes * PAGE) as u64 > free {
            return Err(28);
        }
        if crate::arena::metadata_room() < new * 128 + 16384 {
            return Err(12);
        }
        for (i, f) in (first..).zip(frames) {
            if let alloc::collections::btree_map::Entry::Vacant(slot) = o.shared.entry(i) {
                o.file.release_page(i);
                slot.insert(f.clone());
                if i < end {
                    o.shared_bytes += PAGE;
                }
            }
        }
        self.used += (holes * PAGE) as u64;
        Ok(())
    }
    pub fn resize(&mut self, id: usize, end: u64, clear: u32, time: Stamp) -> Result<(), u32> {
        if end > i64::MAX as u64 {
            return Err(27);
        }
        self.reap();
        let free = self.bytes - self.used;
        let o = self.object_mut(id);
        let before = o.allocated();
        let end = end as usize;
        let old = o.file.size();
        if end > old {
            o.trim();
            let growth = o.span(old, end);
            if growth as u64 > free {
                return Err(28);
            }
            o.shared_bytes += growth;
        } else {
            o.shared_bytes -= o.span(end, old);
        }
        o.file.resize(end);
        if end < old {
            o.trim();
        }
        o.mode &= !clear;
        o.times.modified(time);
        o.revision += 1;
        let after = o.allocated();
        self.used = self.used - before as u64 + after as u64;
        Ok(())
    }
    pub fn write(
        &mut self,
        id: usize,
        at: u64,
        bytes: &[u8],
        clear: u32,
        time: Stamp,
    ) -> Result<usize, u32> {
        if at >= i64::MAX as u64 {
            return Err(27);
        }
        self.reap();
        let mut available = self.bytes - self.used;
        let o = self.object_mut(id);
        let before = o.allocated();
        let bytes = &bytes[..bytes.len().min((i64::MAX as u64 - at) as usize)];
        if (at as usize + bytes.len()).div_ceil(PAGE) > o.file.size().div_ceil(PAGE)
            && o.shared
                .last_key_value()
                .is_some_and(|(&i, _)| i >= o.file.size().div_ceil(PAGE))
        {
            o.trim();
        }
        let mut n = 0;
        while n < bytes.len() {
            let pos = at as usize + n;
            let count = (PAGE - pos % PAGE).min(bytes.len() - n);
            let growth = o.span(o.file.size(), pos + count);
            if growth as u64 > available {
                if n == 0 {
                    return Err(28);
                }
                break;
            }
            let old = o.file.allocated();
            if o.shared.contains_key(&(pos / PAGE)) {
                // memory::changed patches these frames once the prefix is known.
                o.file.resize(o.file.size().max(pos + count));
            } else if let Err(e) =
                o.file
                    .write(pos, &bytes[n..n + count], available - growth as u64, || {
                        crate::arena::metadata_room() >= 32768
                    })
            {
                if n == 0 {
                    return Err(e.0);
                }
                break;
            }
            o.shared_bytes += growth;
            available -= (growth + o.file.allocated() - old) as u64;
            n += count;
        }
        o.mode &= !clear;
        o.times.modified(time);
        o.revision += 1;
        self.used += (o.allocated() - before) as u64;
        Ok(n)
    }
}
