// SPDX-License-Identifier: GPL-3.0-or-later
//! Resident single-owner tmpfs. Directory slots are distinct from inode
//! identities. An open path pins its slot even if another name replaces it.
use super::{Edit, Entry, Node, DIR, LINK};
use crate::memory::FileFrame;
use alloc::{collections::BTreeMap, rc::Rc, vec::Vec};
use core::cell::Cell;
use trames_kernel::files::{
    memfd,
    open::tmpfile,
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
    // Only anonymous descriptions need this pin. Their synthetic label
    // follows a directory rename without making the inode a child entry.
    anonymous_parent: Option<Rc<()>>,
}
#[derive(Default)]
struct Object {
    seals: Option<u32>,
    tmpfile: u8,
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
    // A KEEP_SIZE page beyond EOF stays owned by Sparse even if an
    // inactive mapping already pins a frame there. Transfer its charge
    // exactly once when the frame becomes accessible.
    fn growth(&self, start: usize, end: usize) -> usize {
        if start >= end || self.shared.is_empty() {
            return 0;
        }
        self.shared
            .range(start.div_ceil(PAGE)..end.div_ceil(PAGE))
            .filter(|(i, _)| !self.file.contains_page(**i))
            .count()
            * PAGE
    }
    fn promote(&mut self, start: usize, end: usize) {
        if start >= end || self.shared.is_empty() {
            return;
        }
        for (&i, _) in self.shared.range(start.div_ceil(PAGE)..end.div_ceil(PAGE)) {
            self.file.release_page(i);
            self.shared_bytes += PAGE;
        }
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
// Closing an anonymous OFD can happen under the descriptor or page
// table borrow. Queue the final release without allocating, reaching
// back into Root, or scanning all live memfds on every write.
const WORDS: usize = super::mounts::RAM_WIDTH.div_ceil(64);
const _: () = assert!(WORDS <= 64);
pub(crate) struct Retired {
    pending: Cell<u64>,
    slots: [Cell<u64>; WORDS],
}
impl Retired {
    pub(crate) fn mark(&self, id: usize) {
        let i = super::mounts::index(id);
        let bits = &self.slots[i / 64];
        bits.set(bits.get() | 1 << (i % 64));
        self.pending.set(self.pending.get() | 1 << (i / 64));
    }
    fn pop(&self) -> Option<usize> {
        let pending = self.pending.get();
        if pending == 0 {
            return None;
        }
        let i = pending.trailing_zeros() as usize;
        let word = self.slots[i].get();
        self.slots[i].set(word & (word - 1));
        if word.is_power_of_two() {
            self.pending.set(pending & (pending - 1));
        }
        Some(i * 64 + word.trailing_zeros() as usize)
    }
}
pub struct Ram {
    retired: Option<Rc<Retired>>,
    root: usize,
    names: BTreeMap<usize, Name>,
    objects: BTreeMap<u64, Object>,
    dead: BTreeMap<usize, Vec<u8>>,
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
                    anonymous_parent: None,
                },
            )]),
            objects: BTreeMap::from([(ino, Object::new(inode, DIR, &[], crate::time::file_now()))]),
            dead: Default::default(),
            retired: None,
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
            crate::memory::usage().0 as u64,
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
    // Handles identify an inode, not a reusable name slot. Prefer a live
    // alias; a removed name can still be held by an open description.
    pub(super) fn by_number(&self, via: usize, first: usize, ino: u64) -> Option<usize> {
        self.objects.get(&ino)?;
        let mut pinned = None;
        for (&key, name) in &self.names {
            if name.ino != ino || first != 0 && !self.below(key, self.root + first) {
                continue;
            }
            let id = self.view(via, key);
            if key == self.root || !name.part.is_empty() {
                return Some(id);
            }
            if Rc::strong_count(&name.pin) > 1 {
                pinned = Some(id);
            }
        }
        pinned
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
                parts.push(self.tmp_label(id).ok_or(2u32)?);
            } else {
                parts.push(n.part.as_slice());
            }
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
        while let Some(index) = self.retired.as_ref().and_then(|r| r.pop()) {
            let id = self.root + index;
            // A second OFD opened through proc may still hold the pin.
            // Its final drop will mark this slot again. Mappings and
            // queued SCM_RIGHTS retain the OFD itself.
            if Rc::strong_count(&self.names[&id].pin) != 1 {
                continue;
            }
            self.release_name(id);
        }
        while let Some(id) = self.dead.keys().copied().find(|id| {
            Rc::strong_count(&self.names[id].pin) == 1
                && (self.node(*id).kind() != DIR
                    || !self.dead.keys().any(|child| self.parent(*child) == *id))
        }) {
            self.dead.remove(&id);
            self.release_name(id);
        }
    }
    fn release_name(&mut self, id: usize) {
        let n = self.names.remove(&id).unwrap();
        self.hint = self.hint.min(id);
        let o = self.objects.get_mut(&n.ino).unwrap();
        o.refs -= 1;
        if o.refs == 0 {
            self.used -= o.allocated() as u64;
            self.objects.remove(&n.ino);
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
    pub(super) fn detached_name(&self, id: usize) -> Option<&[u8]> {
        self.dead.get(&self.key(id)).map(Vec::as_slice)
    }
    fn detach(&mut self, id: usize) {
        let name = self.disconnect(id);
        if self.node(id).kind() == DIR {
            self.object_mut(id).links = 0;
        } else {
            self.object_mut(id).links -= 1;
        }
        self.dead.insert(id, name);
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
        self.reserve_name()
    }
    fn reserve_name(&mut self) -> Result<usize, u32> {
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
    // Only anonymous slots join the OFD retirement queue. Named aliases
    // use ordinary unlink/reap even when the same inode began as O_TMPFILE.
    pub(crate) fn retirement(&self, id: usize) -> Option<&Rc<Retired>> {
        let queue = self.retired.as_ref()?;
        self.names[&self.key(id)]
            .anonymous_parent
            .as_ref()
            .map(|_| queue)
    }
    pub(crate) fn tmp_label(&self, id: usize) -> Option<&[u8]> {
        self.retirement(id)?;
        let o = self.object(id);
        (o.tmpfile != 0).then_some(o.target.as_slice())
    }
    pub fn anonymous(
        &mut self,
        inode: Inode,
        name: &[u8],
        seals: u32,
        time: Stamp,
    ) -> Result<usize, u32> {
        let mut o = Object::new(inode, super::FILE, &[], time);
        o.seals = Some(seals);
        o.target = [b"/memfd:".as_slice(), name, b" (deleted)"].concat();
        self.orphan(self.root, o)
    }
    pub fn temporary(
        &mut self,
        dir: usize,
        inode: Inode,
        flags: u32,
        time: Stamp,
    ) -> Result<usize, u32> {
        if self.node(dir).name.is_empty() {
            return Err(2);
        }
        let mut o = Object::new(inode, super::FILE, &[], time);
        o.tmpfile = tmpfile::initial(flags);
        o.target = alloc::format!("#{}", self.next).into_bytes();
        self.orphan(dir, o)
    }
    fn orphan(&mut self, dir: usize, mut o: Object) -> Result<usize, u32> {
        let id = self.reserve_name()?;
        if self.objects.len() >= self.limit {
            return Err(28);
        }
        let ino = self.next;
        self.next += 1;
        o.links = 0;
        self.objects.insert(ino, o);
        self.names.insert(
            id,
            Name {
                parent: self.key(dir),
                part: Vec::new(),
                ino,
                pin: Rc::new(()),
                anonymous_parent: Some(self.pin(dir)),
            },
        );
        self.retired.get_or_insert_with(|| {
            Rc::new(Retired {
                pending: Cell::new(0),
                slots: [const { Cell::new(0) }; WORDS],
            })
        });
        Ok(self.view(dir, id))
    }
    pub fn memfd_target(&self, id: usize) -> Option<&[u8]> {
        let o = self.object(id);
        o.seals.map(|_| o.target.as_slice())
    }
    pub fn seals(&self, id: usize) -> u32 {
        self.object(id).seals.unwrap_or(memfd::SEAL)
    }
    pub fn seal(&mut self, id: usize, next: u32) {
        let o = self.object_mut(id);
        debug_assert!(o.seals.is_some());
        o.seals = Some(next);
    }
    pub fn write_len(&self, id: usize, offset: u64, len: usize) -> Result<usize, u32> {
        let o = self.object(id);
        match o.seals {
            None => Ok(len),
            Some(s) => memfd::write_len(s, o.file.size() as u64, offset, len).map_err(|e| e.0),
        }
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
                anonymous_parent: None,
            },
        );
        self.connect(id, dir, part.to_vec());
    }
    pub fn link(&mut self, source: usize, dir: usize, part: &[u8]) -> Result<usize, u32> {
        let object = self.object(source);
        if !tmpfile::may_link(object.tmpfile, object.links) {
            return Err(2);
        }
        let id = self.vacant(dir, part)?;
        let ino = self.number(source);
        let o = self.object_mut(source);
        o.tmpfile &= !tmpfile::LINKABLE;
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
                slot.insert(f.clone());
                if i < end {
                    o.file.release_page(i);
                    o.shared_bytes += PAGE;
                }
            }
        }
        self.used += (holes * PAGE) as u64;
        Ok(())
    }
    pub fn allocate(
        &mut self,
        id: usize,
        start: usize,
        end: usize,
        keep: bool,
        clear: u32,
        time: Stamp,
    ) -> Result<(), u32> {
        self.reap();
        let free = self.bytes - self.used;
        let o = self.object_mut(id);
        let old = o.file.size();
        memfd::check_allocation(o.seals.unwrap_or(0), old as u64, end as u64).map_err(|e| e.0)?;
        let size = if keep { old } else { old.max(end) };
        o.trim();
        let available = free.checked_sub(o.growth(old, size) as u64).ok_or(28u32)?;
        let before = o.allocated();
        o.file
            .reserve(
                start..end,
                available,
                |i| i < size.div_ceil(PAGE) && o.shared.contains_key(&i),
                || crate::arena::metadata_room() >= 32768,
            )
            .map_err(|e| e.0)?;
        if size > old {
            o.promote(old, size);
            o.file.resize(size);
        }
        o.mode &= !clear;
        o.times.modified(time);
        o.revision += 1;
        self.used += (o.allocated() - before) as u64;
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
        let old = o.file.size();
        if let Some(s) = o.seals {
            memfd::check_size(s, old as u64, end).map_err(|e| e.0)?;
        }
        let end = end as usize;
        if end > old {
            o.trim();
            let growth = o.growth(old, end);
            if growth as u64 > free {
                return Err(28);
            }
            o.promote(old, end);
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
        let bytes = &bytes[..self.write_len(id, at, bytes.len())?];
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
            let previous = o.file.size();
            let growth = o.growth(previous, pos + count);
            if growth as u64 > available {
                if n == 0 {
                    return Err(28);
                }
                break;
            }
            let old = o.allocated();
            if o.shared.contains_key(&(pos / PAGE)) {
                // memory::changed patches these frames once the prefix is known.
                if pos + count > previous {
                    o.file.resize(pos + count);
                }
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
            o.promote(previous, pos + count);
            available -= (o.allocated() - old) as u64;
            n += count;
        }
        o.mode &= !clear;
        o.times.modified(time);
        o.revision += 1;
        self.used += (o.allocated() - before) as u64;
        Ok(n)
    }
}
