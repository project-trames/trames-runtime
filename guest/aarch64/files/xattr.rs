// SPDX-License-Identifier: GPL-3.0-or-later
//! The issuer resolves and authorizes the inode. Only a persistent volume
//! needs a transfer. Copy a completed read once, even if output faults later.
use super::{
    wait::{Call, Progress},
    *,
};
use crate::root::{
    Attribute::{self, *},
    Edit,
};
use alloc::vec::Vec;
use trames_kernel::files::xattr::{self as attrs, Attributes, MAX};

struct Request {
    op: Attribute,
    name: Vec<u8>,
    at: u64,
    size: u64,
    flags: u32,
}

fn indirect(addr: u64, len: u64) -> Result<(u64, u64, u32), u32> {
    if len < 16 {
        return Err(22);
    }
    if len > 4096 {
        return Err(7);
    }
    let mut head = [0u8; 16];
    memory::read(addr, &mut head)?;
    let mut offset = 16;
    while offset < len {
        let mut tail = [0; 128];
        let n = (len - offset).min(128) as usize;
        memory::read(addr.checked_add(offset).ok_or(14u32)?, &mut tail[..n])?;
        if tail[..n].iter().any(|&x| x != 0) {
            return Err(7);
        }
        offset += n as u64;
    }
    Ok((
        u64::from_le_bytes(head[..8].try_into().unwrap()),
        u32::from_le_bytes(head[8..12].try_into().unwrap()) as u64,
        u32::from_le_bytes(head[12..].try_into().unwrap()),
    ))
}

impl Request {
    fn import(n: u32, [_, b, c, d, e, f]: [u64; 6]) -> Result<Self, u32> {
        let op = match n {
            5..=7 | 463 => Set,
            8..=10 | 464 => Get,
            11..=13 | 465 => List,
            _ => Remove,
        };
        if n >= 463 && c as u32 & !0x1100 != 0 {
            return Err(22);
        }
        let (at, size, flags) = match (n, op) {
            (463 | 464, _) => indirect(e, f)?,
            (465, _) => (d, e, 0),
            (_, List) => (b, c, 0),
            (_, Set) => (c, d, e as u32),
            (_, Get) => (c, d, 0),
            (_, Remove) => (0, 0, 0),
        };
        if flags & !3 != 0 || op == Get && flags != 0 {
            return Err(22);
        }
        let name = if op == List {
            Vec::new()
        } else {
            let mut bytes = [0; 256];
            let key = path(if n >= 463 { d } else { b }, &mut bytes).map_err(|e| {
                if e == 36 {
                    34
                } else {
                    e
                }
            })?;
            if key.is_empty() {
                return Err(34);
            }
            key.to_vec()
        };
        if op == Set && size > MAX as u64 {
            return Err(7);
        }
        Ok(Self {
            op,
            name,
            at,
            size,
            flags,
        })
    }
    fn write(&self) -> bool {
        matches!(self.op, Set | Remove)
    }
    fn authorize(&self, node: Node<'_>) -> Result<(), u32> {
        if self.op == List {
            return Ok(());
        }
        let name = &self.name;
        let write = self.write();
        if name.starts_with(b"trusted.") {
            if !process::sys_admin() {
                return Err(if write { 1 } else { 61 });
            }
            return if attrs::trusted_attribute(name) {
                Ok(())
            } else {
                Err(22)
            };
        }
        if !attrs::user_attribute(name) {
            if !write && (name.starts_with(b"security.") || name.starts_with(b"system.")) {
                return Err(61);
            }
            return Err(95);
        }
        if !matches!(node.kind(), DIR | FILE) {
            return Err(if write { 1 } else { 61 });
        }
        process::access(node.inode(), if write { 2 } else { 4 })?;
        if write
            && node.kind() == DIR
            && node.mode & 0o1000 != 0
            && !process::permission::owner(node.inode())
        {
            return Err(1);
        }
        Ok(())
    }
    fn read(&self, map: &Attributes) -> Result<Vec<u8>, u32> {
        let mut bytes = Vec::new();
        if self.op == Get {
            let value = map.get(&self.name).ok_or(61u32)?;
            bytes.try_reserve_exact(value.len()).map_err(|_| 12u32)?;
            bytes.extend_from_slice(value);
        } else {
            for name in map.keys() {
                bytes.extend_from_slice(name);
                bytes.push(0);
            }
        }
        Ok(bytes)
    }
}

pub(super) struct Reply {
    at: u64,
    size: u64,
    hide_trusted: bool,
    data: Option<Vec<u8>>,
    _pin: Option<Rc<()>>,
}
impl Reply {
    pub(super) fn receive(&mut self, mut data: Vec<u8>) {
        if self.hide_trusted {
            let mut start = 0;
            let mut end = 0;
            while let Some(n) = data[start..].iter().position(|&b| b == 0) {
                if !data[start..start + n].starts_with(b"trusted.") {
                    data.copy_within(start..=start + n, end);
                    end += n + 1;
                }
                start += n + 1;
            }
            data.truncate(end);
        }
        self.data = Some(data);
    }
    pub(super) fn pending(&self) -> bool {
        self.data.is_none()
    }
    pub(super) fn copy(&self, root: &Root) -> Progress {
        let bytes = self.data.as_ref().unwrap();
        let len = bytes.len() as u64;
        if self.size == 0 || len == 0 {
            return Progress::Ready(Ok(len));
        }
        if self.size < len {
            return Progress::Ready(Err(34));
        }
        if memory::has_cold() {
            if let Some(page) = vectors::pending_range(root, self.at, bytes.len(), true) {
                return Progress::Page(page);
            }
        }
        Progress::Ready(memory::store(self.at, bytes).map(|()| len))
    }
}

impl Files {
    fn xattr_node(&self, n: u32, [a, b, c, ..]: [u64; 6]) -> Result<Option<usize>, u32> {
        let fd = a as u32;
        let classic_fd = matches!(n, 7 | 10 | 13 | 16);
        if classic_fd || n >= 463 && empty_path(b, c as u32)? {
            if !classic_fd && fd == CWD {
                return Ok(Some(self.cwd));
            }
            let open = &self.slot(fd)?.open;
            if open.flags.get() & O_PATH != 0 {
                return Err(9);
            }
            return Ok(match open.object {
                Object::Node(id) => Some(id),
                _ => None,
            });
        }
        let (base, addr, follow) = if n >= 463 {
            (fd, b, c & 0x100 == 0)
        } else {
            (CWD, a, !matches!(n, 6 | 9 | 12 | 15))
        };
        match self.lookup_leaf(base, addr, follow)? {
            Leaf::Node(id) => Ok(Some(id)),
            Leaf::Missing(..) => Err(2),
            Leaf::Info(_) => Ok(None),
        }
    }
    pub(super) fn xattr(&mut self, n: u32, args: [u64; 6]) -> Result<Outcome, u32> {
        if crate::arena::metadata_room() < 8192 {
            return Err(12);
        }
        let req = Request::import(n, args)?;
        let target = self.xattr_node(n, args);
        if self.root.query_needed() {
            return Ok(self.query(Call::Path(n, args)));
        }
        let Some(id) = target? else {
            return match req.op {
                List => Ok(Outcome::Ready(Ok(0))),
                Get => Err(61),
                _ => Err(95),
            };
        };
        if req.write() && self.root.read_only(id) {
            return Err(30);
        }
        req.authorize(self.root.node(id))?;
        let domain = self.root.domain(id);
        let ram = self.root.ram(id).is_some();
        let disk = !domain && !ram && (self.root.writable(id) || self.root.writable_dir(id));
        if disk && self.root.pending() {
            return Ok(Outcome::Wait);
        }
        let mut value = Vec::new();
        if req.op == Set && req.size != 0 {
            value
                .try_reserve_exact(req.size as usize)
                .map_err(|_| 12u32)?;
            value.resize(req.size as usize, 0);
            memory::read(req.at, &mut value)?;
        }
        let mut reply = Reply {
            at: req.at,
            size: req.size,
            hide_trusted: req.op == List && !process::sys_admin(),
            data: None,
            _pin: None,
        };
        if disk {
            reply._pin = self.root.pin(id);
            self.root
                .post_xattr(id, req.op, &req.name, &value, req.flags)?;
        } else if req.write() {
            let map = if domain {
                self.root.group_xattrs(id)?
            } else if ram {
                self.root.ram_mut(id)?.xattrs_mut(id)
            } else {
                return Err(30);
            };
            attrs::update(map, req.name, (req.op == Set).then_some(value), req.flags)?;
            if ram {
                self.root.ram_mut(id)?.times_mut(id).changed(file_now());
            }
            self.hub.edit(Edit::Attributes(self.root.entry(id)));
            return Ok(Outcome::Ready(Ok(0)));
        } else {
            let bytes = if domain && !self.root.control(id) {
                req.read(self.root.group_xattrs(id)?)?
            } else if let Some(ram) = self.root.ram(id) {
                req.read(ram.xattrs(id))?
            } else if req.op == List {
                Vec::new()
            } else {
                return Err(61);
            };
            reply.receive(bytes);
        }
        Ok(self.drive(Call::Xattr(reply)))
    }
}
