// SPDX-License-Identifier: GPL-3.0-or-later
//! Write-through object cache for the fixed single-vCPU launch. Only a
//! successful completion changes visible data. Reads never notify the host.
#[path = "store_abi.rs"]
mod abi;
use super::{Node, Root, DIR, FILE, LINK, SOCK};
pub(super) use abi::PREFIX;
use abi::*;
use alloc::{rc::Rc, vec::Vec};

struct Request {
    op: u64,
    id: usize,
    arg: u64,
    len: usize,
}

struct Leaf {
    name: Vec<u8>,
    token: u64,
    parent: usize,
    object: usize,
}

// Directory entries retain their own open grants. All aliases of one
// inode address the same data page range and metadata, even after unlink.
#[derive(Clone, Copy, Default)]
struct Object {
    token: u64,
    len: usize,
    mode: u32,
    time: u64,
}

pub(super) struct Volume {
    pub(super) dir: usize,
    pub(super) base: usize,
    epoch: u64,
    serial: u64,
    pending: Option<Request>,
    leaves: Vec<Leaf>,
    objects: [Object; MAX],
    pins: [Rc<()>; MAX],
    cache: &'static mut [[u8; SIZE]; MAX],
}

impl Volume {
    pub(super) fn node(&self, id: usize) -> Node<'_> {
        let leaf = &self.leaves[id];
        let object = self.objects[leaf.object];
        Node {
            name: &leaf.name,
            data: &[],
            mode: object.mode,
            uid: 0,
            gid: 0,
            time: object.time,
        }
    }
    pub(super) fn lookup(&self, parent: usize, name: &[u8]) -> Option<usize> {
        self.leaves
            .iter()
            .position(|leaf| leaf.parent == parent && leaf.name == name && !name.is_empty())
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
    fn retired(&self) -> u64 {
        let mut bits = 0;
        for (id, leaf) in self.leaves.iter().enumerate() {
            if leaf.name.is_empty() && Rc::strong_count(&self.pins[id]) == 1 {
                bits |= 1 << id;
            }
        }
        // An unlinked cwd or directory fd can still navigate "..".
        for (id, leaf) in self.leaves.iter().enumerate() {
            if self.objects[leaf.object].mode & 0o170000 != DIR || bits & (1 << id) != 0 {
                continue;
            }
            let mut parent = leaf.parent;
            while parent != self.dir {
                let slot = parent - self.base;
                bits &= !(1 << slot);
                parent = self.leaves[slot].parent;
            }
        }
        bits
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
    fn free_object(&self, slot: usize) -> usize {
        let mut used = 0u32;
        for (i, leaf) in self.leaves.iter().enumerate() {
            if i != slot {
                used |= 1 << leaf.object
            }
        }
        used.trailing_ones() as usize
    }
    fn token(&self, op: u64, id: usize) -> Option<u64> {
        if id == DIRECTORY_HANDLE {
            return Some(id as u64);
        }
        if matches!(op, CREATE | SOCKET | MKDIR | SYMLINK | HARDLINK) {
            return match self.leaves.get(id) {
                Some(old) => old.token.checked_add(GENERATION),
                None => Some(id as u64),
            };
        }
        self.leaves.get(id).map(|leaf| leaf.token)
    }

    fn request(&mut self, op: u64, id: usize, arg: u64, bytes: &[u8]) -> Result<(), u32> {
        assert!(self.pending.is_none());
        let handle = self.token(op, id).ok_or(5u32)?;
        self.serial = self.serial.checked_add(1).ok_or(5u32)?;
        let header = [
            VERSION,
            self.epoch,
            self.serial,
            op | (self.retired() << RETIRE_SHIFT),
            handle,
            arg,
            bytes.len() as u64,
            u64::MAX,
        ];
        assert!(bytes.len() <= SIZE);
        // SAFETY: the sole producer prepares this fixed window before
        // ringing the doorbell. Only the separate completion words are
        // writable by the provider until the matching interrupt.
        unsafe {
            (CONTROL as *mut [u64; 8]).write(header);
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
            len: bytes.len(),
        });
        Ok(())
    }
}

impl Root {
    /// # Safety
    /// Once during boot, with exclusive ownership of the supervisor
    /// window. A zero version means the read-only profile.
    pub unsafe fn attach(&mut self) -> Option<()> {
        let [version, epoch, count] = unsafe { (CONTROL as *const [u64; 3]).read() };
        if version == 0 {
            return Some(());
        }
        if version != VERSION || epoch == 0 || count > MAX as u64 {
            return None;
        }
        let dir = self.find(&PREFIX[..PREFIX.len() - 1]).ok()?;
        if self.node(dir).kind() != DIR || self.0.iter().any(|n| n.name.starts_with(PREFIX)) {
            return None;
        }
        // SAFETY: the loader grants these nonoverlapping private ranges.
        let mut v = Volume {
            dir,
            base: self.0.len(),
            epoch,
            serial: 0,
            pending: None,
            leaves: Vec::with_capacity(MAX),
            objects: [Object::default(); MAX],
            pins: core::array::from_fn(|_| Rc::new(())),
            cache: unsafe { &mut *(CONTENT as *mut [[u8; SIZE]; MAX]) },
        };
        let names = unsafe { &*(INDEX as *const [[u8; RECORD]; MAX]) };
        for (id, rec) in names.iter().enumerate().take(count as usize) {
            let size = u64::from_le_bytes(rec[..8].try_into().ok()?) as usize;
            let mode = u32::from_le_bytes(rec[8..12].try_into().ok()?);
            let len = u32::from_le_bytes(rec[12..16].try_into().ok()?) as usize;
            let time = u64::from_le_bytes(rec[16..24].try_into().ok()?);
            let raw_parent = u32::from_le_bytes(rec[PARENT..PARENT + 4].try_into().ok()?) as usize;
            let object = u32::from_le_bytes(rec[OWNER..OWNER + 4].try_into().ok()?) as usize;
            let parent = if raw_parent == DIRECTORY_HANDLE {
                dir
            } else {
                if raw_parent >= id || v.node(raw_parent).kind() != DIR {
                    return None;
                }
                v.base + raw_parent
            };
            if size > SIZE || len > NAME || object > id {
                return None;
            }
            let name = &rec[24..24 + len];
            if !component(name) || v.lookup(parent, name).is_some() {
                return None;
            }
            match mode & !0o777 {
                DIR if size == 0 && object == id => (),
                SOCK if size == 0 => (),
                LINK if size > 0 && size < 4096 && !v.cache[id][..size].contains(&0) => (),
                FILE => (),
                _ => return None,
            }
            if object == id {
                v.objects[id] = Object {
                    token: id as u64,
                    len: size,
                    mode,
                    time,
                };
            } else if v.leaves[object].object != object
                || v.objects[object].mode != mode
                || v.objects[object].len != size
                || v.cache[id][..size] != v.cache[object][..size]
            {
                return None;
            }
            v.leaves.push(Leaf {
                name: name.to_vec(),
                token: id as u64,
                parent,
                object,
            });
        }
        self.1 = Some(v);
        Some(())
    }
    #[cfg(target_arch = "aarch64")]
    pub fn writable_dir(&self, id: usize) -> bool {
        self.1
            .as_ref()
            .is_some_and(|v| v.dir == id || id >= v.base && v.node(id - v.base).kind() == DIR)
    }
    pub fn writable(&self, id: usize) -> bool {
        self.1.as_ref().is_some_and(|v| id >= v.base)
    }
    pub fn data(&self, id: usize) -> &[u8] {
        if let Some(v) = &self.1 {
            if let Some(i) = id.checked_sub(v.base) {
                let o = v.leaves[i].object;
                return &v.cache[o][..v.objects[o].len];
            }
        }
        self.0[id].data
    }
    // One pin per open description. dup, fork, parked calls and SCM_RIGHTS
    // all keep that description alive without a descriptor-table scan.
    pub fn pin(&self, index: usize) -> Option<Rc<()>> {
        let v = self.1.as_ref()?;
        Some(v.pins[index.checked_sub(v.base)?].clone())
    }
    pub fn number(&self, index: usize) -> u64 {
        if let Some(v) = self.1.as_ref() {
            if let Some(i) = index.checked_sub(v.base) {
                return v.base as u64 + v.objects[v.leaves[i].object].token + 1;
            }
        }
        index as u64 + 1
    }
    pub fn links(&self, index: usize) -> u32 {
        let Some(v) = &self.1 else { return 1 };
        if index == v.dir || index >= v.base && v.node(index - v.base).kind() == DIR {
            if index != v.dir && self.node(index).name.is_empty() {
                return 0;
            }
            return 2 + v
                .leaves
                .iter()
                .filter(|l| {
                    l.parent == index
                        && !l.name.is_empty()
                        && v.objects[l.object].mode & 0o170000 == DIR
                })
                .count() as u32;
        }
        if index < v.base {
            return 1;
        }
        let object = v.leaves[index - v.base].object;
        v.leaves
            .iter()
            .filter(|l| l.object == object && !l.name.is_empty())
            .count() as u32
    }
    pub fn create(&mut self, dir: usize, part: &[u8], mode: u32, kind: u32) -> Result<usize, u32> {
        let op = match kind {
            FILE => CREATE,
            SOCK => SOCKET,
            DIR => MKDIR,
            _ => return Err(95),
        };
        self.insert(dir, part, mode, op, &[])
    }
    pub fn symlink(&mut self, dir: usize, part: &[u8], target: &[u8]) -> Result<(), u32> {
        self.insert(dir, part, 0o777, SYMLINK, target).map(|_| ())
    }
    pub fn link(&mut self, index: usize, dir: usize, part: &[u8]) -> Result<(), u32> {
        let (v, id) = self.grant(index)?;
        // AT_EMPTY_PATH can reference a deleted dentry while a different
        // name still reaches this inode. Never resurrect the final unlink.
        let object = v.leaves[id].object;
        let source = v
            .leaves
            .iter()
            .find(|leaf| leaf.object == object && !leaf.name.is_empty())
            .ok_or(2u32)?;
        let token = source.token.to_le_bytes();
        self.insert(dir, part, 0, HARDLINK, &token).map(|_| ())
    }
    fn insert(
        &mut self,
        dir: usize,
        part: &[u8],
        mode: u32,
        op: u64,
        extra: &[u8],
    ) -> Result<usize, u32> {
        let v = self.1.as_mut().ok_or(30u32)?;
        let arg = v.location(dir, mode)?;
        if !component(part) {
            return Err(36);
        }
        if v.lookup(dir, part).is_some() {
            return Err(17);
        }
        let id = (v.retired().trailing_zeros() as usize).min(v.leaves.len());
        if id == MAX {
            return Err(28);
        }
        if extra.is_empty() {
            v.request(op, id, arg, part)?
        } else {
            v.request(op, id, arg, &[part, &[0], extra].concat())?
        }
        Ok(v.base + id)
    }
    pub fn unlink(&mut self, index: usize) -> Result<(), u32> {
        let (v, id) = self.grant(index)?;
        v.request(REMOVE, id, 0, &[])
    }
    pub fn rename(&mut self, index: usize, dir: usize, part: &[u8], flags: u32) -> Result<(), u32> {
        if !component(part) {
            return Err(36);
        }
        let (v, id) = self.grant(index)?;
        let arg = v.location(dir, flags)?;
        v.request(RENAME, id, arg, part)
    }
    fn grant(&mut self, index: usize) -> Result<(&mut Volume, usize), u32> {
        let v = self.1.as_mut().ok_or(30u32)?;
        let id = index.checked_sub(v.base).ok_or(30u32)?;
        Ok((v, id))
    }
    pub fn resize(&mut self, index: usize, len: u64) -> Result<(), u32> {
        let (v, id) = self.grant(index)?;
        if len > SIZE as u64 {
            return Err(27);
        }
        v.request(RESIZE, id, len, &[])
    }
    pub fn write(&mut self, index: usize, pos: u64, bytes: &[u8]) -> Result<(), u32> {
        let (v, id) = self.grant(index)?;
        if bytes.is_empty() {
            return Ok(());
        }
        if pos >= SIZE as u64 {
            return Err(27);
        }
        let bytes = &bytes[..bytes.len().min(SIZE - pos as usize)];
        v.request(WRITE, id, pos, bytes)
    }
    pub fn pending(&self) -> bool {
        self.1.as_ref().is_some_and(|v| v.pending.is_some())
    }

    pub fn complete(&mut self, time: u64) -> Option<Result<usize, u32>> {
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
        let Request { op, id, arg, len } = v.pending.take().unwrap();
        if status < 0 {
            return Some(Err(if status >= -4095 { (-status) as u32 } else { 5 }));
        }
        let n = status as usize;
        // SAFETY: this is still the submitted payload. No new packet
        // is published until all copies below have returned.
        let bytes = unsafe { core::slice::from_raw_parts((CONTROL + HEADER) as *const u8, len) };
        match op {
            CREATE | SOCKET | MKDIR | SYMLINK | HARDLINK if n == id => {
                let (parent, perm) = v.destination(arg);
                let (name, extra) = entry(op, bytes)?;
                let token = v.token(op, id)?;
                let object = if op == HARDLINK {
                    let source = u64::from_le_bytes(extra.try_into().ok()?);
                    v.leaves[(source % GENERATION) as usize].object
                } else {
                    let object = v.free_object(id);
                    let kind = match op {
                        CREATE => FILE,
                        SOCKET => SOCK,
                        MKDIR => DIR,
                        _ => LINK,
                    };
                    v.cache[object][..extra.len()].copy_from_slice(extra);
                    v.objects[object] = Object {
                        token,
                        len: extra.len(),
                        mode: kind | perm,
                        time,
                    };
                    object
                };
                let leaf = Leaf {
                    name: name.to_vec(),
                    token,
                    parent,
                    object,
                };
                if id == v.leaves.len() {
                    v.leaves.push(leaf)
                } else {
                    v.leaves[id] = leaf
                }
            }
            REMOVE if n == 0 => v.leaves[id].name.clear(),
            RENAME if n == 0 => {
                let (parent, flags) = v.destination(arg);
                let target = v.lookup(parent, bytes);
                if target.is_none_or(|i| v.leaves[i].object != v.leaves[id].object) {
                    let old_parent = core::mem::replace(&mut v.leaves[id].parent, parent);
                    let old = core::mem::replace(&mut v.leaves[id].name, bytes.to_vec());
                    if let Some(other) = target {
                        v.leaves[other].name = if flags == 2 {
                            v.leaves[other].parent = old_parent;
                            old
                        } else {
                            Vec::new()
                        };
                    }
                }
            }
            RESIZE if n == 0 => {
                let id = v.leaves[id].object;
                let old = v.objects[id].len;
                let end = arg as usize;
                if end > old {
                    v.cache[id][old..end].fill(0)
                }
                v.objects[id].len = end;
                v.objects[id].time = time;
            }
            WRITE if n > 0 && n <= len => {
                let at = arg as usize;
                let id = v.leaves[id].object;
                let old = v.objects[id].len;
                if at > old {
                    v.cache[id][old..at].fill(0)
                }
                v.cache[id][at..at + n].copy_from_slice(&bytes[..n]);
                v.objects[id].len = old.max(at + n);
                v.objects[id].time = time;
            }
            FLUSH | SYNC_VOLUME if n == 0 => {}
            _ => return Some(Err(5)),
        }
        Some(Ok(n))
    }
    pub fn sync_volume(&mut self) -> Result<(), u32> {
        if let Some(v) = &mut self.1 {
            v.request(SYNC_VOLUME, DIRECTORY_HANDLE, 0, &[])?;
        }
        Ok(())
    }

    pub fn flush(&mut self, index: usize, data_only: bool) -> Result<(), u32> {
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
