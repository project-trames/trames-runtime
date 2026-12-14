// SPDX-License-Identifier: GPL-3.0-or-later
//! Write-through object cache for the fixed single-vCPU launch. Only a
//! successful completion changes visible data. Reads never notify the host.
#[path = "store_abi.rs"]
mod abi;
use super::{Node, Root, DIR, FILE, SOCK};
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
    pins: [Rc<()>; MAX],
    cache: &'static mut [[u8; SIZE]; MAX],
}

impl Volume {
    pub(super) fn node(&self, id: usize) -> Node<'_> {
        let leaf = &self.leaves[id];
        Node {
            name: &leaf.name,
            data: &[],
            mode: leaf.mode,
            uid: 0,
            gid: 0,
            time: leaf.time,
        }
    }
    pub(super) fn lookup(&self, path: &[u8]) -> Option<usize> {
        self.leaves.iter().position(|leaf| leaf.name == path)
    }
    pub(super) fn next(&self, slot: usize) -> Option<(usize, &[u8], u64)> {
        self.leaves
            .iter()
            .enumerate()
            .skip(slot)
            .find_map(|(i, leaf)| {
                let name = leaf.name.strip_prefix(PREFIX)?;
                let id = self.base + i;
                Some((id, name, id as u64 + 3))
            })
    }
    fn retired(&self) -> u64 {
        let mut bits = 0;
        for (id, leaf) in self.leaves.iter().enumerate() {
            if leaf.name.is_empty() && Rc::strong_count(&self.pins[id]) == 1 {
                bits |= 1 << id;
            }
        }
        bits
    }
    fn token(&self, op: u64, id: usize) -> Option<u64> {
        if id == DIRECTORY_HANDLE {
            return Some(id as u64);
        }
        if matches!(op, CREATE | SOCKET) {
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
            pins: core::array::from_fn(|_| Rc::new(())),
            cache: unsafe { &mut *(CONTENT as *mut [[u8; SIZE]; MAX]) },
        };
        let names = unsafe { &*(INDEX as *const [[u8; RECORD]; MAX]) };
        for (id, rec) in names.iter().enumerate().take(count as usize) {
            let size = u64::from_le_bytes(rec[..8].try_into().ok()?) as usize;
            let mode = u32::from_le_bytes(rec[8..12].try_into().ok()?);
            let len = u32::from_le_bytes(rec[12..16].try_into().ok()?) as usize;
            let time = u64::from_le_bytes(rec[16..24].try_into().ok()?);
            if size > SIZE
                || !matches!(mode & !0o777, FILE | SOCK)
                || mode & !0o777 == SOCK && size != 0
                || len > NAME
                || !component(&rec[24..24 + len])
            {
                return None;
            }
            let name = [PREFIX, &rec[24..24 + len]].concat();
            if v.lookup(&name).is_some() {
                return None;
            }
            v.leaves.push(Leaf {
                name,
                token: id as u64,
                len: size,
                mode,
                time,
            });
        }
        self.1 = Some(v);
        Some(())
    }
    #[cfg(target_arch = "aarch64")]
    pub fn writable_dir(&self, id: usize) -> bool {
        self.1.as_ref().is_some_and(|v| v.dir == id)
    }
    pub fn writable(&self, id: usize) -> bool {
        self.1.as_ref().is_some_and(|v| id >= v.base)
    }
    pub fn data(&self, id: usize) -> &[u8] {
        if let Some(v) = &self.1 {
            if let Some(i) = id.checked_sub(v.base) {
                return &v.cache[i][..v.leaves[i].len];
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
                return v.base as u64 + v.leaves[i].token + 1;
            }
        }
        index as u64 + 1
    }
    pub fn create(&mut self, dir: usize, part: &[u8], mode: u32, kind: u32) -> Result<usize, u32> {
        let v = self.1.as_mut().filter(|v| v.dir == dir).ok_or(30u32)?;
        if !component(part) {
            return Err(36);
        }
        let id = (v.retired().trailing_zeros() as usize).min(v.leaves.len());
        if id == MAX {
            return Err(28);
        }
        let op = match kind {
            FILE => CREATE,
            SOCK => SOCKET,
            _ => return Err(95),
        };
        v.request(op, id, mode.into(), part)?;
        Ok(v.base + id)
    }
    pub fn unlink(&mut self, index: usize) -> Result<(), u32> {
        let (v, id) = self.grant(index)?;
        v.request(REMOVE, id, 0, &[])
    }
    pub fn rename(&mut self, index: usize, part: &[u8], flags: u32) -> Result<(), u32> {
        if !component(part) {
            return Err(36);
        }
        let (v, id) = self.grant(index)?;
        v.request(RENAME, id, flags.into(), part)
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
            CREATE | SOCKET if n == id => {
                let mode = if op == CREATE { FILE } else { SOCK } | arg as u32;
                let leaf = Leaf {
                    name: [PREFIX, bytes].concat(),
                    token: v.token(op, id).unwrap(),
                    len: 0,
                    mode,
                    time,
                };
                if id == v.leaves.len() {
                    v.leaves.push(leaf)
                } else {
                    v.leaves[id] = leaf;
                }
            }
            REMOVE if n == 0 => v.leaves[id].name.clear(),
            RENAME if n == 0 => {
                let name = [PREFIX, bytes].concat();
                let target = v.lookup(&name);
                if target != Some(id) {
                    let old = core::mem::replace(&mut v.leaves[id].name, name);
                    if let Some(other) = target {
                        v.leaves[other].name = if arg == 2 { old } else { Vec::new() };
                    }
                }
            }
            RESIZE if n == 0 => {
                let old = v.leaves[id].len;
                let end = arg as usize;
                if end > old {
                    v.cache[id][old..end].fill(0)
                }
                v.leaves[id].len = end;
                v.leaves[id].time = time;
            }
            WRITE if n > 0 && n <= len => {
                let at = arg as usize;
                let old = v.leaves[id].len;
                if at > old {
                    v.cache[id][old..at].fill(0)
                }
                v.cache[id][at..at + n].copy_from_slice(&bytes[..n]);
                v.leaves[id].len = old.max(at + n);
                v.leaves[id].time = time;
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
