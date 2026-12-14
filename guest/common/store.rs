// SPDX-License-Identifier: GPL-3.0-or-later
//! Write-through object cache for the fixed single-vCPU launch. Only a
//! successful completion changes visible data. Reads never notify the host.
#[path = "store_abi.rs"]
mod abi;
use super::{Node, Root, DIR, FILE};
pub(super) use abi::PREFIX;
use abi::*;

pub(super) struct Volume {
    pub(super) dir: usize,
    pub(super) base: usize,
    epoch: u64,
    serial: u64,
    notify: fn(),
    names: &'static mut [[u8; RECORD]],
    cache: &'static mut [[u8; SIZE]; MAX],
    lengths: [usize; MAX],
}

impl Volume {
    // Each name becomes immutable for the rest of the mount. The
    // remaining records stay private until their creation succeeds.
    fn publish(&mut self, id: usize, len: usize, size: usize, mode: u32, time: u64) -> Node {
        let (entry, tail) = core::mem::take(&mut self.names).split_first_mut().unwrap();
        self.names = tail;
        entry[24 - PREFIX.len()..24].copy_from_slice(PREFIX);
        self.lengths[id] = size;
        Node {
            name: &entry[24 - PREFIX.len()..24 + len],
            data: &[],
            mode,
            uid: 0,
            gid: 0,
            time,
        }
    }

    fn request(&mut self, op: u64, id: usize, arg: u64, bytes: &[u8]) -> Result<usize, u32> {
        self.serial = self.serial.checked_add(1).ok_or(5u32)?;
        let header = [
            VERSION,
            self.epoch,
            self.serial,
            op,
            id as u64,
            arg,
            bytes.len() as u64,
            u64::MAX,
        ];
        assert!(bytes.len() <= SIZE);
        // SAFETY: the packet is disjoint from names, cache and user
        // memory. No RAM reference to it survives notification. The
        // device owns only the fixed response word while stopped.
        let result = unsafe {
            (CONTROL as *mut [u64; 8]).write(header);
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                (CONTROL + HEADER) as *mut u8,
                bytes.len(),
            );
            (self.notify)();
            ((CONTROL + 56) as *const i64).read_volatile()
        };
        match result {
            -4095..=-1 => Err((-result) as u32),
            n if n >= 0 => Ok(n as usize),
            _ => Err(5),
        }
    }
}

impl Root {
    /// # Safety
    /// Once during boot, with exclusive ownership of the supervisor
    /// window. A zero version means the read-only profile.
    pub unsafe fn attach(&mut self, notify: fn()) -> Option<()> {
        let [version, epoch, count] = unsafe { (CONTROL as *const [u64; 3]).read() };
        if version == 0 {
            return Some(());
        }
        if version != VERSION
            || epoch == 0
            || count > MAX as u64
            || self.0.capacity() - self.0.len() < MAX
        {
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
            notify,
            names: unsafe { &mut *(INDEX as *mut [[u8; RECORD]; MAX]) },
            cache: unsafe { &mut *(CONTENT as *mut [[u8; SIZE]; MAX]) },
            lengths: [0; MAX],
        };
        for id in 0..count as usize {
            let rec = &v.names[0];
            let size = u64::from_le_bytes(rec[..8].try_into().ok()?) as usize;
            let mode = u32::from_le_bytes(rec[8..12].try_into().ok()?);
            let len = u32::from_le_bytes(rec[12..16].try_into().ok()?) as usize;
            let time = u64::from_le_bytes(rec[16..24].try_into().ok()?);
            if size > SIZE || mode & !0o777 != FILE || len > NAME || !component(&rec[24..24 + len])
            {
                return None;
            }
            let node = v.publish(id, len, size, mode, time);
            if self.0[v.base..].iter().any(|n| n.name == node.name) {
                return None;
            }
            self.0.push(node);
        }
        self.1 = Some(v);
        Some(())
    }
    pub fn writable(&self, id: usize) -> bool {
        self.1.as_ref().is_some_and(|v| id >= v.base)
    }
    pub fn data(&self, id: usize) -> &[u8] {
        if let Some(v) = &self.1 {
            if let Some(i) = id.checked_sub(v.base) {
                return &v.cache[i][..v.lengths[i]];
            }
        }
        self.0[id].data
    }
    pub fn create(&mut self, dir: usize, part: &[u8], mode: u32, time: u64) -> Result<usize, u32> {
        let v = self.1.as_mut().filter(|v| v.dir == dir).ok_or(30u32)?;
        if !component(part) {
            return Err(36);
        }
        let index = self.0.len();
        let id = index - v.base;
        if id == MAX {
            return Err(28);
        }
        if v.request(CREATE, id, mode.into(), part)? != id {
            return Err(5);
        }
        v.names[0][24..24 + part.len()].copy_from_slice(part);
        self.0.push(v.publish(id, part.len(), 0, FILE | mode, time));
        Ok(index)
    }
    fn grant(&mut self, index: usize) -> Result<(&mut Volume, usize), u32> {
        let v = self.1.as_mut().ok_or(30u32)?;
        let id = index.checked_sub(v.base).ok_or(30u32)?;
        Ok((v, id))
    }
    pub fn resize(&mut self, index: usize, len: u64, time: u64) -> Result<(), u32> {
        let (v, id) = self.grant(index)?;
        if len > SIZE as u64 {
            return Err(27);
        }
        v.request(RESIZE, id, len, &[])?;
        let old = v.lengths[id];
        if len as usize > old {
            v.cache[id][old..len as usize].fill(0);
        }
        v.lengths[id] = len as usize;
        self.0[index].time = time;
        Ok(())
    }
    pub fn write(&mut self, index: usize, pos: u64, bytes: &[u8], time: u64) -> Result<usize, u32> {
        let (v, id) = self.grant(index)?;
        if bytes.is_empty() {
            return Ok(0);
        }
        if pos >= SIZE as u64 {
            return Err(27);
        }
        let at = pos as usize;
        let bytes = &bytes[..bytes.len().min(SIZE - at)];
        let n = v.request(WRITE, id, pos, bytes)?;
        if n == 0 || n > bytes.len() {
            return Err(5);
        }
        let old = v.lengths[id];
        if at > old {
            v.cache[id][old..at].fill(0)
        }
        v.cache[id][at..at + n].copy_from_slice(&bytes[..n]);
        v.lengths[id] = old.max(at + n);
        self.0[index].time = time;
        Ok(n)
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
                return v
                    .request(FLUSH, DIRECTORY_HANDLE, data_only.into(), &[])
                    .map(|_| ());
            }
        }
        if !self.writable(index) {
            return Ok(());
        }
        let (v, id) = self.grant(index)?;
        v.request(FLUSH, id, data_only.into(), &[]).map(|_| ())
    }
}
