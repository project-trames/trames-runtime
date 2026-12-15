// SPDX-License-Identifier: GPL-3.0-or-later
//! Write-through object cache for the fixed single-vCPU launch. Only a
//! successful completion changes visible data. Cold reads fetch one aligned
//! block into a fixed-size cache shared by all names of each inode.
#[path = "store_abi.rs"]
mod abi;
use super::{Node, Root, DIR, FIFO, FILE, LINK, SOCK};
pub(super) use abi::PREFIX;
pub use abi::SIZE as BLOCK_SIZE;
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Attribute {
    Set,
    Get,
    List,
    Remove,
}
use abi::*;
use alloc::{boxed::Box, collections::BTreeMap, rc::Rc, vec::Vec};
use core::cell::RefCell;
use trames_kernel::files::{
    permission::Inode,
    times::{Times, Update},
};
#[path = "store/directory.rs"]
mod directory;
use directory::{Cursor, Query};

/// A committed namespace edit borrows the original names only during
/// delivery. Inode numbers are shared by all aliases and include generation.
#[derive(Clone, Copy)]
pub struct Entry<'a> {
    pub id: usize,
    pub inode: u64,
    pub parent: u64,
    pub name: &'a [u8],
    pub directory: bool,
    pub last: bool,
}
pub enum Edit<'a> {
    Unmount(u64),
    Create(Entry<'a>, bool),
    Attributes(Entry<'a>),
    Resize(Entry<'a>),
    Times(Entry<'a>, u32),
    Remove(Entry<'a>),
    Move {
        source: Entry<'a>,
        parent: u64,
        name: &'a [u8],
        target: Option<Entry<'a>>,
        exchange: bool,
    },
}

struct Request {
    op: u64,
    id: usize,
    arg: u64,
    attributes: u64,
    len: usize,
}

struct Leaf {
    name: Rc<[u8]>,
    token: u64,
    parent: usize,
    object: usize,
}

// Directory entries retain their own open grants. All aliases of one
// inode address the same data page range and metadata, even after unlink.
#[derive(Default)]
struct Object {
    links: u32,
    cursor: Cursor,
    refs: usize,
    revision: u64,
    link: Vec<u8>,
    token: u64,
    len: usize,
    mode: u32,
    owner: u64,
    times: Times,
}

enum MountUpdate {
    Remount(u64),
    Unmount,
}

pub(super) struct Volume {
    pub(super) original: (u32, u32, u32),
    pub(super) flags: u64,
    anchor: Rc<()>,
    writers: Rc<()>,
    update: Option<MountUpdate>,
    pub(super) dir: usize,
    parent: u64,
    basename: Box<[u8]>,
    root_times: Times,
    pub(super) base: usize,
    epoch: u64,
    serial: u64,
    pending: Option<Request>,
    leaves: Vec<Box<Leaf>>,
    objects: Vec<Box<Object>>,
    query: RefCell<Option<Query>>,
    root: Cursor,
    root_links: Option<u32>,
    negative: Vec<(usize, Vec<u8>)>,
    detached: BTreeMap<usize, Rc<[u8]>>,
    free_objects: Vec<usize>,
    pins: Vec<Rc<()>>,
    blocks: Cache,
}

// The inode token includes its generation. Reusing a directory slot
// cannot make an old cache entry match the new file. Unwritten tails
// are zero, including after a shrink followed by an extension.
struct Cache {
    tags: [Option<(u64, usize)>; BLOCKS],
    next: usize,
    bytes: &'static mut [[u8; SIZE]; BLOCKS],
}
impl Cache {
    fn slot(&self, token: u64, base: usize) -> Option<usize> {
        self.tags.iter().position(|&tag| tag == Some((token, base)))
    }
    fn install(&mut self, token: u64, base: usize, data: &[u8]) {
        let slot = self.next;
        self.next = (slot + 1) % BLOCKS;
        self.tags[slot] = Some((token, base));
        self.bytes[slot][..data.len()].copy_from_slice(data);
        self.bytes[slot][data.len()..].fill(0);
    }
    fn truncate(&mut self, token: u64, end: usize) {
        for (i, tag) in self.tags.iter_mut().enumerate() {
            if let Some((key, base)) = *tag {
                if key != token {
                    continue;
                }
                if base >= end {
                    *tag = None
                } else if end - base < SIZE {
                    self.bytes[i][end - base..].fill(0)
                }
            }
        }
    }
    fn patch(&mut self, token: u64, old: usize, mut pos: usize, mut data: &[u8]) {
        while !data.is_empty() {
            let start = pos % SIZE;
            let base = pos - start;
            let n = data.len().min(SIZE - start);
            // A partial overwrite of a cold block does not establish
            // the missing prefix or suffix. Fetch it on the next read.
            if self.slot(token, base).is_none()
                && (base >= old || start == 0 && n >= old.saturating_sub(base).min(SIZE))
            {
                self.install(token, base, &[]);
            }
            if let Some(i) = self.slot(token, base) {
                self.bytes[i][start..start + n].copy_from_slice(&data[..n]);
            }
            data = &data[n..];
            pos += n;
        }
    }
}
impl Volume {
    fn check_update(&self, update: &MountUpdate) -> Result<(), u32> {
        use trames_kernel::files::mount::MS_RDONLY;
        let busy = match update {
            MountUpdate::Remount(flags) => {
                *flags & MS_RDONLY != 0 && Rc::strong_count(&self.writers) > 1
            }
            MountUpdate::Unmount => {
                Rc::strong_count(&self.anchor) > 1
                    || self.pins.iter().any(|pin| Rc::strong_count(pin) > 1)
            }
        };
        if busy {
            Err(16)
        } else {
            Ok(())
        }
    }

    fn number(&self, index: usize) -> u64 {
        if index == self.dir {
            return index as u64 + 1;
        }
        self.base as u64 + self.objects[self.leaves[index - self.base].object].token + 1
    }
    fn entry(&self, id: usize) -> Entry<'_> {
        if id == DIRECTORY_HANDLE {
            return Entry {
                id: self.dir,
                inode: self.dir as u64 + 1,
                parent: self.parent,
                name: &self.basename,
                directory: true,
                last: false,
            };
        }
        let leaf = &self.leaves[id];
        let o = &self.objects[leaf.object];
        let directory = o.mode & 0o170000 == DIR;
        Entry {
            id: self.base + id,
            inode: self.number(self.base + id),
            parent: self.number(leaf.parent),
            name: &leaf.name,
            directory,
            last: directory || o.links == 1,
        }
    }

    pub(super) fn node(&self, id: usize) -> Node<'_> {
        let leaf = &self.leaves[id];
        let object = &self.objects[leaf.object];
        Node {
            name: &leaf.name,
            data: &[],
            mode: object.mode,
            uid: unpack(object.owner).0,
            gid: unpack(object.owner).1,
            time: 0,
        }
    }
    pub(super) fn parent(&self, id: usize) -> usize {
        self.leaves[id - self.base].parent
    }
    pub(super) fn next(&self, dir: usize, slot: usize) -> Option<(usize, &[u8], u64)> {
        self.leaves
            .iter()
            .enumerate()
            .skip(slot)
            .find_map(|(i, leaf)| {
                if leaf.parent != dir || leaf.name.is_empty() {
                    return None;
                }
                let id = self.base + i;
                Some((id, &leaf.name[..], id as u64 + 3))
            })
    }
    // SAFETY: EL1 owns the bitmap until the doorbell. Only unlinked
    // grants are retired. A detached cwd still needs its parent chain.
    fn retirement(&self) -> (usize, usize) {
        let Some(&last) = self.detached.keys().next_back() else {
            return (self.leaves.len(), 0);
        };
        let count = last / 64 + 1;
        let words = unsafe { core::slice::from_raw_parts_mut(RETIRED as *mut u64, count) };
        words.fill(0);
        for &id in self.detached.keys() {
            // Keep one canonical token while an unvisited hardlink still
            // names this inode. The next lookup installs its own grant,
            // after which the tombstone can be recycled normally.
            let object = &self.objects[self.leaves[id].object];
            if (object.links == 0 || object.refs > 1) && Rc::strong_count(&self.pins[id]) == 1 {
                words[id / 64] |= 1 << (id % 64);
            }
        }
        // Pinned mappings and descriptors can still print a removed
        // dentry. Keep detached parent names until all such pins retire.
        for &id in self.detached.keys() {
            let leaf = &self.leaves[id];
            if words[id / 64] & (1 << (id % 64)) != 0 {
                continue;
            }
            let mut parent = leaf.parent;
            while parent != self.dir {
                let slot = parent - self.base;
                if !self.leaves[slot].name.is_empty() {
                    break;
                }
                words[slot / 64] &= !(1 << (slot % 64));
                parent = self.leaves[slot].parent;
            }
        }
        let first = words
            .iter()
            .enumerate()
            .find(|(_, w)| **w != 0)
            .map_or(self.leaves.len(), |(i, w)| {
                i * 64 + w.trailing_zeros() as usize
            });
        (
            first,
            words.iter().rposition(|w| *w != 0).map_or(0, |n| n + 1),
        )
    }
    fn location(&self, dir: usize, value: u32) -> Result<u64, u32> {
        let tag = if dir == self.dir {
            None
        } else {
            let id = dir.checked_sub(self.base).ok_or(30u32)?;
            if self.node(id).kind() != DIR {
                return Err(20);
            }
            if self.leaves[id].name.is_empty() {
                return Err(2);
            }
            Some(self.leaves[id].token)
        };
        location(tag, value).ok_or(75)
    }
    fn destination(&self, arg: u64) -> (usize, u32) {
        let (token, value) = split_location(arg);
        (
            token.map_or(self.dir, |t| self.base + (t % GENERATION) as usize),
            value,
        )
    }
    fn reserve(&mut self, n: usize) -> Result<(), u32> {
        if self.leaves.len() + n > MAX {
            return Err(28);
        }
        self.leaves.try_reserve(n).map_err(|_| 12u32)?;
        self.objects.try_reserve(n).map_err(|_| 12u32)?;
        let needed = (self.leaves.len() + n).saturating_sub(self.pins.len());
        self.pins.try_reserve(needed).map_err(|_| 12u32)?;
        // Bound metadata growth before the provider can publish new grants.
        // A page holds at most SIZE bytes of variable data. Allow for
        // buddy rounding, the slot, the inode and directory index nodes.
        if crate::arena::metadata_room() < 2 * SIZE + n * 1024 {
            return Err(12);
        }
        while self.pins.len() < self.leaves.len() + n {
            self.pins.push(Rc::new(()));
        }
        Ok(())
    }
    fn add_object(&mut self, obj: Object) -> usize {
        if let Some(id) = self.free_objects.pop() {
            *self.objects[id] = obj;
            id
        } else {
            let id = self.objects.len();
            self.objects.push(Box::new(obj));
            id
        }
    }
    fn token(&self, op: u64, id: usize) -> Option<u64> {
        if id == DIRECTORY_HANDLE {
            return Some(id as u64);
        }
        if matches!(op, CREATE | SOCKET | MAKE_FIFO | MKDIR | SYMLINK | HARDLINK) {
            return match self.leaves.get(id) {
                Some(old) => old.token.checked_add(GENERATION),
                None => Some(id as u64),
            };
        }
        self.leaves.get(id).map(|leaf| leaf.token)
    }

    fn request(&mut self, op: u64, id: usize, arg: u64, bytes: &[u8]) -> Result<(), u32> {
        self.submit(op, id, arg, bytes, 0)
    }
    fn submit(
        &mut self,
        op: u64,
        id: usize,
        arg: u64,
        bytes: &[u8],
        attributes: u64,
    ) -> Result<(), u32> {
        assert!(self.pending.is_none());
        if self.flags & trames_kernel::files::mount::MS_RDONLY != 0
            && !matches!(
                op,
                FLUSH | SYNC_VOLUME | READ | LOOKUP | LIST | ROOT_STAT | CAPACITY | XGET | XLIST
            )
        {
            return Err(30);
        }
        let handle = self.token(op, id).ok_or(5u32)?;
        self.serial = self.serial.checked_add(1).ok_or(5u32)?;
        let header = [
            VERSION,
            self.epoch,
            self.serial,
            op,
            handle,
            arg,
            bytes.len() as u64,
            u64::MAX,
            if matches!(op, READ | LOOKUP | LIST | ROOT_STAT) {
                0
            } else {
                self.retirement().1 as u64
            },
            attributes,
        ];
        assert!(bytes.len() <= SIZE);
        // SAFETY: the sole producer prepares this fixed window before
        // ringing the doorbell. Only the separate response and completion words are
        // writable by the provider until the matching interrupt.
        unsafe {
            (CONTROL as *mut [u64; HEADER / 8]).write(header);
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                (CONTROL + HEADER) as *mut u8,
                bytes.len(),
            );
        }
        self.pending = Some(Request {
            op,
            id,
            arg,
            attributes,
            len: bytes.len(),
        });
        Ok(())
    }
}

// The VFS also clears set-ID bits during the same disk transaction.
// Preserve a non-executable SGID only for a member of the original group.
fn drop_bits(mask: u32, gid: u32) -> u64 {
    if mask == 0 {
        0
    } else {
        pack(mask, if mask & 0o2000 == 0 { gid } else { u32::MAX })
    }
}
impl Root {
    /// # Safety
    /// Once during boot, with exclusive ownership of the supervisor
    /// window. A zero version means the read-only profile.
    pub unsafe fn attach(&mut self) -> Option<()> {
        let [version, epoch, cold, mode, owner] = unsafe { (CONTROL as *const [u64; 5]).read() };
        // Optional destination in the immutable EL1 launch header. The
        // storage provider still exports the same private tree by handle.
        let len = unsafe { (0x11f0d0 as *const usize).read() };
        if version == 0 {
            return (len == 0).then_some(());
        }
        if version != VERSION || epoch == 0 || cold > 1 || mode & !0o7777 != u64::from(DIR) {
            return None;
        }
        let path = match len {
            0 => &PREFIX[..PREFIX.len() - 1],
            // SAFETY: the header ends at 0x120000, before argv.
            1..=0xf00 => unsafe { core::slice::from_raw_parts(0x11f100 as *const u8, len) },
            _ => return None,
        };
        // Exact immutable archive entry, no symlink following, no shadowing.
        let dir = self.find(path).ok()?;
        if dir == 0
            || self.node(dir).kind() != DIR
            || self.0.iter().any(|n| {
                n.name
                    .strip_prefix(path)
                    .is_some_and(|tail| tail.starts_with(b"/"))
            })
        {
            return None;
        }
        let parent = self.number(self.parent_id(dir).ok()?);
        let basename = Box::from(path.rsplit(|&b| b == b'/').next()?);
        let original = (self.0[dir].mode, self.0[dir].uid, self.0[dir].gid);
        self.0[dir].mode = mode as u32;
        (self.0[dir].uid, self.0[dir].gid) = unpack(owner);
        // SAFETY: the loader grants these nonoverlapping private ranges.
        let v = Volume {
            dir,
            parent,
            basename,
            original,
            flags: trames_kernel::files::mount::MS_NOSUID,
            anchor: Rc::new(()),
            writers: Rc::new(()),
            update: None,
            // SAFETY: the provider supplied the root stat before boot.
            root_times: Times::decode(unsafe { &*((CONTROL + 40) as *const [u8; 48]) }).ok()?,
            base: super::mounts::STORE_BASE,
            epoch,
            serial: 0,
            pending: None,
            leaves: Vec::new(),
            objects: Vec::new(),
            pins: Vec::new(),
            query: RefCell::new(None),
            root: Cursor::new(cold == 0),
            root_links: (cold == 0).then_some(2),
            negative: Vec::new(),
            detached: BTreeMap::new(),
            free_objects: Vec::new(),
            blocks: Cache {
                tags: [None; BLOCKS],
                next: 0,
                bytes: unsafe { &mut *(CONTENT as *mut [[u8; SIZE]; BLOCKS]) },
            },
        };
        self.1 = Some(v);
        Some(())
    }
    #[cfg(target_arch = "aarch64")]
    pub fn writable_dir(&self, id: usize) -> bool {
        let id = self.grant_id(id);
        if self.ram(id).is_some() {
            return self.node(id).kind() == DIR;
        }
        self.1
            .as_ref()
            .is_some_and(|v| v.dir == id || id >= v.base && v.node(id - v.base).kind() == DIR)
    }
    pub fn writable(&self, id: usize) -> bool {
        let id = self.grant_id(id);
        if self.ram(id).is_some() {
            return !self.mount_root(id) || self.node(id).kind() != DIR;
        }
        self.1.as_ref().is_some_and(|v| id >= v.base)
    }
    pub(super) fn detached_name(&self, id: usize) -> Option<&[u8]> {
        if let Some(r) = self.ram(id) {
            return r.detached_name(id);
        }
        let v = self.1.as_ref()?;
        v.detached
            .get(&self.grant_id(id).checked_sub(v.base)?)
            .map(|s| s.as_ref())
    }
    pub fn length(&self, id: usize) -> usize {
        let id = self.grant_id(id);
        if let Some(r) = self.ram(id) {
            return r.length(id);
        }
        if let Some(v) = &self.1 {
            if let Some(i) = id.checked_sub(v.base) {
                return v.objects[v.leaves[i].object].len;
            }
        }
        self.node(id).data.len()
    }
    pub fn link_data(&self, id: usize) -> &[u8] {
        let id = self.grant_id(id);
        if let Some(r) = self.ram(id) {
            return r.target(id);
        }
        if let Some(v) = &self.1 {
            if let Some(i) = id.checked_sub(v.base) {
                return &v.objects[v.leaves[i].object].link;
            }
        }
        self.node(id).data
    }
    // Some(empty) is EOF, None is a miss. Static data remains contiguous.
    pub fn range(&self, id: usize, pos: usize) -> Option<&[u8]> {
        let id = self.grant_id(id);
        if let Some(r) = self.ram(id) {
            return Some(r.range(id, pos));
        }
        if let Some(v) = &self.1 {
            if let Some(i) = id.checked_sub(v.base) {
                let o = &v.objects[v.leaves[i].object];
                if pos >= o.len {
                    return Some(&[]);
                }
                let offset = pos % SIZE;
                let slot = v.blocks.slot(o.token, pos - offset)?;
                return Some(&v.blocks.bytes[slot][offset..SIZE.min(o.len - (pos - offset))]);
            }
        }
        Some(self.node(id).data.get(pos..).unwrap_or_default())
    }
    pub fn fetch(&mut self, index: usize, pos: usize) -> Result<(), u32> {
        let (v, id) = self.grant(index)?;
        v.request(READ, id, (pos - pos % SIZE) as u64, &[])
    }
    // One pin per open description. dup, fork, parked calls and SCM_RIGHTS
    // all keep that description alive without a descriptor-table scan.
    pub fn pin(&self, index: usize) -> Option<Rc<()>> {
        let index = self.grant_id(index);
        if self.proc_numeric(index) {
            return Some(self.proc_pin(index));
        }
        if self.domain(index) {
            return Some(self.3.domains.pin(index));
        }
        if let Some(r) = self.ram(index) {
            return Some(r.pin(index));
        }
        if let Some(m) = self.mounted(index) {
            return Some(m.pin.clone());
        }
        let v = self.1.as_ref()?;
        if index == v.dir {
            return Some(v.anchor.clone());
        }
        Some(v.pins[index.checked_sub(v.base)?].clone())
    }
    pub fn revision(&self, index: usize) -> u64 {
        let index = self.grant_id(index);
        if let Some(r) = self.ram(index) {
            return r.revision(index);
        }
        let Some(v) = &self.1 else { return 0 };
        index
            .checked_sub(v.base)
            .map_or(0, |i| v.objects[v.leaves[i].object].revision)
    }
    pub fn entry(&self, index: usize) -> Entry<'_> {
        let index = self.grant_id(index);
        if let Some(r) = self.ram(index).filter(|_| !self.mount_root(index)) {
            return r.entry(index);
        }
        if let Some(v) = &self.1 {
            if index >= v.base {
                return v.entry(index - v.base);
            }
        }
        let node = self.node(index);
        Entry {
            id: index,
            inode: self.number(index),
            parent: if index == 0 {
                0
            } else {
                self.number(self.parent_id(index).unwrap())
            },
            name: node.name.rsplit(|&b| b == b'/').next().unwrap(),
            directory: node.kind() == DIR,
            last: false,
        }
    }
    pub fn number(&self, index: usize) -> u64 {
        if self.proc_numeric(index) {
            return self.proc_number(index);
        }
        if let Some(v) = self.1.as_ref() {
            if index >= v.base {
                return v.number(index);
            }
        }
        if let Some(m) = self.mounted(index) {
            return m.number(self, index);
        }
        self.builtin_inode(index).unwrap_or(index as u64 + 1)
    }
    pub fn links(&self, index: usize) -> Result<u32, u32> {
        let index = self.grant_id(index);
        if let Some(r) = self.ram(index) {
            return Ok(r.links(index));
        }
        let Some(v) = &self.1 else { return Ok(1) };
        if index == v.dir {
            return v.root_links.ok_or_else(|| v.need(ROOT_STAT, index, &[]));
        }
        if index < v.base {
            return Ok(1);
        }
        Ok(v.objects[v.leaves[index - v.base].object].links)
    }
    pub fn create(
        &mut self,
        dir: usize,
        part: &[u8],
        inode: Inode,
        kind: u32,
    ) -> Result<usize, u32> {
        let op = match kind {
            FILE => CREATE,
            SOCK => SOCKET,
            FIFO => MAKE_FIFO,
            DIR => MKDIR,
            _ => return Err(95),
        };
        self.insert(dir, part, Some(inode), op, &[])
    }
    pub fn symlink(
        &mut self,
        dir: usize,
        part: &[u8],
        target: &[u8],
        inode: Inode,
    ) -> Result<(), u32> {
        self.insert(dir, part, Some(inode), SYMLINK, target)
            .map(|_| ())
    }
    pub fn link(&mut self, index: usize, dir: usize, part: &[u8]) -> Result<(), u32> {
        let (v, id) = self.grant(index)?;
        // AT_EMPTY_PATH can reference a deleted dentry while a different
        // name still reaches this inode. Never resurrect the final unlink.
        let object = v.leaves[id].object;
        if v.objects[object].links == 0 {
            return Err(2);
        }
        let source = v
            .leaves
            .iter()
            .find(|leaf| leaf.object == object && !leaf.name.is_empty())
            .unwrap_or(&v.leaves[id]);
        let token = source.token.to_le_bytes();
        self.insert(dir, part, None, HARDLINK, &token).map(|_| ())
    }
    fn insert(
        &mut self,
        dir: usize,
        part: &[u8],
        inode: Option<Inode>,
        op: u64,
        extra: &[u8],
    ) -> Result<usize, u32> {
        if self.store_view(dir) && self.read_only(dir) {
            return Err(30);
        }
        let view = dir;
        let dir = self.grant_id(dir);
        let v = self.1.as_mut().ok_or(30u32)?;
        let (mode, owner) = inode.map_or((0, 0), |i| (i.mode & 0o7777, pack(i.uid, i.gid)));
        let arg = v.location(dir, mode)?;
        if !component(part) {
            return Err(36);
        }
        if v.lookup(dir, part).is_some() {
            return Err(17);
        }
        let id = v.retirement().0;
        v.reserve(usize::from(id == v.leaves.len()))?;
        if id == MAX {
            return Err(28);
        }
        if extra.is_empty() {
            v.submit(op, id, arg, part, owner)?
        } else {
            v.submit(op, id, arg, &[part, &[0], extra].concat(), owner)?
        }
        let real = v.base + id;
        Ok(self.in_view(view, real))
    }
    pub fn unlink(&mut self, index: usize) -> Result<(), u32> {
        if self.store_view(index) && self.read_only(index) {
            return Err(30);
        }
        let (v, id) = self.grant(index)?;
        v.request(REMOVE, id, 0, &[])
    }
    pub fn rename(&mut self, index: usize, dir: usize, part: &[u8], flags: u32) -> Result<(), u32> {
        if self.store_view(index) && self.read_only(index) {
            return Err(30);
        }
        let dir = self.grant_id(dir);
        if !component(part) {
            return Err(36);
        }
        let (v, id) = self.grant(index)?;
        let arg = v.location(dir, flags)?;
        v.request(RENAME, id, arg, part)
    }
    fn grant(&mut self, index: usize) -> Result<(&mut Volume, usize), u32> {
        let index = self.grant_id(index);
        let v = self.1.as_mut().ok_or(30u32)?;
        let id = index.checked_sub(v.base).ok_or(30u32)?;
        Ok((v, id))
    }
    pub fn stat_times(&self, index: usize, stat: &mut [u8; 128]) {
        let index = self.grant_id(index);
        if let Some(r) = self.ram(index) {
            r.times(index).fill(stat);
        } else if let Some(v) = &self.1 {
            if index == v.dir {
                v.root_times.fill(stat);
            } else if index >= v.base {
                v.objects[v.leaves[index - v.base].object].times.fill(stat);
            }
        }
    }
    pub fn set_times(&mut self, index: usize, update: Update) -> Result<(), u32> {
        if self.store_view(index) && self.read_only(index) {
            return Err(30);
        }
        let index = self.grant_id(index);
        let v = self.1.as_mut().ok_or(30u32)?;
        let id = if index == v.dir {
            DIRECTORY_HANDLE
        } else {
            index.checked_sub(v.base).ok_or(30u32)?
        };
        v.request(UTIMENS, id, 0, &update.encode())
    }
    pub fn post_xattr(
        &mut self,
        index: usize,
        action: Attribute,
        name: &[u8],
        value: &[u8],
        flags: u32,
    ) -> Result<(), u32> {
        let index = self.grant_id(index);
        let v = self.1.as_mut().ok_or(30u32)?;
        let id = if index == v.dir {
            DIRECTORY_HANDLE
        } else {
            index.checked_sub(v.base).ok_or(30u32)?
        };
        let op = match action {
            Attribute::Set => XSET,
            Attribute::Get => XGET,
            Attribute::List => XLIST,
            Attribute::Remove => XREMOVE,
        };
        if value.len() > XATTR_SIZE || name.len() > NAME {
            return Err(7);
        }
        if op == XSET {
            // SAFETY: the storage slot has no outstanding job. EL1 owns
            // this mapped window until the request is published.
            assert!(v.pending.is_none());
            unsafe {
                core::ptr::copy_nonoverlapping(value.as_ptr(), XATTR as *mut u8, value.len())
            };
        }
        v.request(op, id, pack(value.len() as u32, flags), name)
    }
    pub fn attributes(&mut self, index: usize, next: Inode, owner: bool) -> Result<(), u32> {
        if self.store_view(index) && self.read_only(index) {
            return Err(30);
        }
        let index = self.grant_id(index);
        let old = self.node(index).inode();
        let v = self.1.as_mut().ok_or(30u32)?;
        let id = if index == v.dir {
            DIRECTORY_HANDLE
        } else {
            index.checked_sub(v.base).ok_or(30u32)?
        };
        if owner {
            v.submit(
                CHOWN,
                id,
                pack(next.uid, next.gid),
                &[],
                drop_bits(old.mode & !next.mode, old.gid),
            )
        } else {
            v.request(CHMOD, id, u64::from(next.mode & 0o7777), &[])
        }
    }
    pub fn allocate(
        &mut self,
        index: usize,
        start: u64,
        end: u64,
        keep: bool,
        clear: u32,
    ) -> Result<(), u32> {
        if self.store_view(index) && self.read_only(index) {
            return Err(30);
        }
        let (v, id) = self.grant(index)?;
        let op = if keep { KEEP_SIZE } else { ALLOCATE };
        v.submit(
            op,
            id,
            end,
            &start.to_le_bytes(),
            drop_bits(clear, v.node(id).gid),
        )
    }
    pub fn resize(&mut self, index: usize, len: u64, clear: u32) -> Result<(), u32> {
        if self.store_view(index) && self.read_only(index) {
            return Err(30);
        }
        let (v, id) = self.grant(index)?;
        if len > LIMIT {
            return Err(27);
        }
        v.submit(RESIZE, id, len, &[], drop_bits(clear, v.node(id).gid))
    }
    pub fn write(&mut self, index: usize, pos: u64, bytes: &[u8], clear: u32) -> Result<(), u32> {
        if self.store_view(index) && self.read_only(index) {
            return Err(30);
        }
        let (v, id) = self.grant(index)?;
        if bytes.is_empty() {
            return Ok(());
        }
        if pos >= LIMIT {
            return Err(27);
        }
        let bytes = &bytes[..bytes.len().min((LIMIT - pos) as usize)];
        v.submit(WRITE, id, pos, bytes, drop_bits(clear, v.node(id).gid))
    }
    /// Direction of the submitted data transfer. Metadata traffic and
    /// cache hits do not contribute to a task's block I/O counters.
    pub fn pending_write(&self) -> Option<bool> {
        match self.1.as_ref()?.pending.as_ref()?.op {
            READ => Some(false),
            WRITE => Some(true),
            _ => None,
        }
    }
    pub fn pending(&self) -> bool {
        self.1.as_ref().is_some_and(|v| v.pending.is_some())
    }

    pub fn complete(
        &mut self,
        changed: impl FnOnce(u64, usize, usize, &[u8]),
        capacity: impl FnOnce([u64; 4]),
        mut edit: impl FnMut(Edit<'_>),
    ) -> Option<Result<usize, u32>> {
        use core::sync::atomic::{AtomicU64, Ordering};
        let v = self.1.as_mut()?;
        v.pending.as_ref()?;
        // SAFETY: matching aligned atomic words in the provider. A
        // delayed or duplicated SPI never completes a different request.
        let serial = unsafe { &*(COMPLETION as *const AtomicU64) };
        if serial.load(Ordering::Acquire) != v.serial {
            return None;
        }
        let status =
            unsafe { &*((COMPLETION + 8) as *const AtomicU64) }.load(Ordering::Relaxed) as i64;
        let Request {
            op,
            id,
            arg,
            len,
            attributes,
        } = v.pending.take().unwrap();
        let update = v.update.take();
        if status < 0 {
            return Some(Err(if status >= -4095 { (-status) as u32 } else { 5 }));
        }
        let n = status as usize;
        // SAFETY: this is still the submitted payload. No new packet
        // is published until all copies below have returned.
        let bytes = unsafe { core::slice::from_raw_parts((CONTROL + HEADER) as *const u8, len) };
        match op {
            LOOKUP | LIST if n != 0 && n <= SIZE => {
                // SAFETY: the matching serial publishes this bounded response.
                let data = unsafe { core::slice::from_raw_parts(RESPONSE as *const u8, n) };
                return Some(v.receive(op, arg, bytes, data));
            }
            UTIMENS if n == 0 => {
                let pair = Update::decode(bytes.try_into().unwrap());
                let update = Update::new(Some(pair)).unwrap().unwrap();
                edit(Edit::Times(v.entry(id), update.event()));
            }
            XGET | XLIST if n <= XATTR_SIZE => {}
            XSET | XREMOVE if n == 0 => edit(Edit::Attributes(v.entry(id))),
            CAPACITY if n == CAPACITY_SIZE => {
                // SAFETY: the matching release-published serial makes
                // exactly four little-endian words available until reuse.
                let data = unsafe { (RESPONSE as *const [u64; 4]).read() }.map(u64::from_le);
                if data[1] > data[0] || data[3] > data[2] {
                    return Some(Err(5));
                }
                capacity(data);
            }
            ROOT_STAT if (2..=u32::MAX as usize).contains(&n) => v.root_links = Some(n as u32),
            CREATE | SOCKET | MAKE_FIFO | MKDIR | SYMLINK | HARDLINK if n == id => {
                let (parent, perm) = v.destination(arg);
                let (name, extra) = entry(op, bytes)?;
                let token = v.token(op, id)?;
                if let Some(old) = v.leaves.get(id) {
                    v.detached.remove(&id);
                    v.objects[old.object].refs -= 1;
                    if v.objects[old.object].refs == 0 {
                        v.free_objects.push(old.object);
                    }
                    v.negative.retain(|(dir, _)| *dir != v.base + id);
                }
                let object = if op == HARDLINK {
                    let source = u64::from_le_bytes(extra.try_into().ok()?);
                    let index = v.leaves[(source % GENERATION) as usize].object;
                    v.objects[index].links += 1;
                    index
                } else {
                    let kind = match op {
                        CREATE => FILE,
                        SOCKET => SOCK,
                        MAKE_FIFO => FIFO,
                        MKDIR => DIR,
                        _ => LINK,
                    };
                    if kind == DIR {
                        v.adjust(parent, true);
                    }
                    v.add_object(Object {
                        refs: 0,
                        links: if kind == DIR { 2 } else { 1 },
                        cursor: Cursor::new(true),
                        revision: 0,
                        link: extra.to_vec(),
                        token,
                        len: extra.len(),
                        mode: kind | perm,
                        owner: attributes,
                        times: Times::default(),
                    })
                };
                v.objects[object].refs += 1;
                let leaf = Leaf {
                    name: name.into(),
                    token,
                    parent,
                    object,
                };
                v.register(parent, leaf.name.clone(), id);
                if id == v.leaves.len() {
                    v.leaves.push(Box::new(leaf))
                } else {
                    *v.leaves[id] = leaf
                }
                edit(Edit::Create(v.entry(id), op == HARDLINK));
            }
            CHMOD | CHOWN if n == 0 => {
                if id == DIRECTORY_HANDLE {
                    let dir = &mut self.0[v.dir];
                    if op == CHMOD {
                        dir.mode = DIR | arg as u32
                    } else {
                        (dir.uid, dir.gid) = unpack(arg)
                    }
                } else {
                    let o = &mut v.objects[v.leaves[id].object];
                    if op == CHMOD {
                        o.mode = (o.mode & !0o7777) | arg as u32
                    } else {
                        o.owner = arg;
                        o.mode &= !(attributes as u32);
                    }
                }
                edit(Edit::Attributes(v.entry(id)));
            }
            REMOVE if n == 0 => {
                edit(Edit::Remove(v.entry(id)));
                v.detach(id)
            }
            RENAME if n == 0 => {
                let (parent, flags) = v.destination(arg);
                let target = v.lookup(parent, bytes);
                if target.is_none_or(|i| v.leaves[i].object != v.leaves[id].object) {
                    edit(Edit::Move {
                        source: v.entry(id),
                        parent: v.number(parent),
                        name: bytes,
                        target: target.map(|i| v.entry(i)),
                        exchange: flags == 2,
                    });
                    let old_dir = v.leaves[id].parent;
                    if v.node(id).kind() == DIR {
                        v.adjust(old_dir, false);
                        v.adjust(parent, true);
                    }
                    if let Some(other) = target {
                        if flags == 2 {
                            if v.node(other).kind() == DIR {
                                v.adjust(parent, false);
                                v.adjust(old_dir, true);
                            }
                        } else {
                            v.detach(other);
                        }
                    }
                    let old = v.forget(id);
                    v.leaves[id].parent = parent;
                    v.leaves[id].name = bytes.into();
                    if let Some(other) = target.filter(|_| flags == 2) {
                        v.forget(other);
                        v.leaves[other].parent = old_dir;
                        v.leaves[other].name = old.clone();
                        v.register(old_dir, old, other);
                    }
                    v.register(parent, v.leaves[id].name.clone(), id);
                }
            }
            RESIZE | ALLOCATE | KEEP_SIZE if n == 0 => {
                edit(Edit::Resize(v.entry(id)));
                let id = v.leaves[id].object;
                let old = v.objects[id].len;
                let end = match op {
                    KEEP_SIZE => old,
                    ALLOCATE => old.max(arg as usize),
                    _ => arg as usize,
                };
                if end < old {
                    v.blocks.truncate(v.objects[id].token, end)
                }
                v.objects[id].mode &= !(attributes as u32);
                v.objects[id].revision = v.serial;
                if end != old || op == RESIZE {
                    changed(v.base as u64 + v.objects[id].token + 1, old, end, &[]);
                }
                v.objects[id].len = end;
            }
            WRITE if n > 0 && n <= len => {
                let at = arg as usize;
                let id = v.leaves[id].object;
                let old = v.objects[id].len;
                v.blocks.patch(v.objects[id].token, old, at, &bytes[..n]);
                v.objects[id].mode &= !(attributes as u32);
                v.objects[id].revision = v.serial;
                changed(
                    v.base as u64 + v.objects[id].token + 1,
                    old,
                    at,
                    &bytes[..n],
                );
                v.objects[id].len = old.max(at + n);
            }
            READ => {
                let o = &v.objects[v.leaves[id].object];
                let base = arg as usize;
                if n == 0 || n != SIZE.min(o.len.saturating_sub(base)) {
                    return Some(Err(5));
                }
                // SAFETY: the provider copied into this fixed response
                // area before release-publishing the matching serial.
                let data = unsafe { core::slice::from_raw_parts(RESPONSE as *const u8, n) };
                v.blocks.install(o.token, base, data);
            }
            SYNC_VOLUME if n == 0 => {
                if let Some(update) = update {
                    // Cached opens and chdir can race the provider round trip.
                    // Publish only after both sync and the second check succeed.
                    if let Err(e) = v.check_update(&update) {
                        return Some(Err(e));
                    }
                    match update {
                        MountUpdate::Remount(flags) => v.flags = flags,
                        MountUpdate::Unmount => {
                            edit(Edit::Unmount(v.number(v.dir)));
                            for obj in &v.objects {
                                if obj.refs != 0 {
                                    edit(Edit::Unmount(v.base as u64 + obj.token + 1));
                                }
                            }
                            let node = &mut self.0[v.dir];
                            (node.mode, node.uid, node.gid) = v.original;
                            self.1 = None;
                            return Some(Ok(0));
                        }
                    }
                }
            }
            FLUSH if n == 0 => {}
            _ => return Some(Err(5)),
        }
        if returns_times(op) {
            // SAFETY: the same release-published serial covers the complete
            // stat triplet. Neither reads nor directory replies enter here.
            let raw = unsafe { &*(RESPONSE as *const [u8; 48]) };
            let times = match Times::decode(raw) {
                Ok(t) => t,
                Err(e) => return Some(Err(e)),
            };
            if id == DIRECTORY_HANDLE {
                v.root_times = times;
            } else {
                v.objects[v.leaves[id].object].times = times;
            }
        }
        Some(Ok(n))
    }
    pub fn capacity(&mut self) -> Result<(), u32> {
        // Include the retirement bitmap so a final close is accounted
        // for before the provider samples its remaining budget.
        self.1
            .as_mut()
            .ok_or(5u32)?
            .request(CAPACITY, DIRECTORY_HANDLE, 0, &[])
    }
    pub fn volume_root(&self, id: usize) -> bool {
        self.1.as_ref().is_some_and(|v| id == v.dir)
    }
    pub fn volume_flags(&self, id: usize) -> Option<u64> {
        if self.store_view(id) {
            let ro = self.1.as_ref()?.flags & trames_kernel::files::mount::MS_RDONLY;
            return Some(self.mounted(id)?.flags | ro);
        }
        self.1
            .as_ref()
            .filter(|v| id == v.dir || id >= v.base)
            .map(|v| v.flags)
    }
    pub fn volume_writer(&self, id: usize) -> Option<Rc<()>> {
        let id = self.grant_id(id);
        self.1
            .as_ref()
            .filter(|v| id >= v.base)
            .map(|v| v.writers.clone())
    }
    pub(super) fn volume_changing(&self) -> bool {
        self.1.as_ref().is_some_and(|v| v.update.is_some())
    }
    // This launch has one fixed provider grant. Its archive directory
    // can be uncovered only after the last path or description is gone.
    pub fn update_volume(&mut self, flags: Option<u64>) -> Result<(), u32> {
        // The external grant has a single flag set and completion owner.
        // Never unmount it or change its policy behind another namespace.
        if self.multiple_mount_spaces() || self.grant_busy(flags) {
            return Err(16);
        }
        let v = self.1.as_mut().ok_or(22u32)?;
        let update = flags.map_or(MountUpdate::Unmount, MountUpdate::Remount);
        v.check_update(&update)?;
        v.request(SYNC_VOLUME, DIRECTORY_HANDLE, 0, &[])?;
        v.update = Some(update);
        Ok(())
    }
    pub fn sync_volume(&mut self) -> Result<(), u32> {
        if let Some(v) = &mut self.1 {
            v.request(SYNC_VOLUME, DIRECTORY_HANDLE, 0, &[])?;
        }
        Ok(())
    }

    pub fn flush(&mut self, index: usize, data_only: bool) -> Result<(), u32> {
        let index = self.grant_id(index);
        if self.ram(index).is_some() {
            return Ok(());
        }
        if let Some(v) = &mut self.1 {
            if index == v.dir {
                return v.request(FLUSH, DIRECTORY_HANDLE, data_only.into(), &[]);
            }
        }
        if !self.writable(index) {
            return Ok(());
        }
        let (v, id) = self.grant(index)?;
        v.request(FLUSH, id, data_only.into(), &[])
    }
}

// Called only by the issuing continuation at serial acquisition, before
// another job can reuse either window. No borrowed RAM crosses a yield.
pub fn xattr_reply(n: usize) -> Result<Vec<u8>, u32> {
    if n > XATTR_SIZE {
        return Err(5);
    }
    let address = if n > SIZE { XATTR } else { RESPONSE };
    let mut out = Vec::new();
    out.try_reserve_exact(n).map_err(|_| 12u32)?;
    // SAFETY: matching completion publishes n bytes to a fixed EL1 window.
    out.extend_from_slice(unsafe { core::slice::from_raw_parts(address as *const u8, n) });
    Ok(out)
}
