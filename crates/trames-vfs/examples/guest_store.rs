// SPDX-License-Identifier: GPL-3.0-or-later
//! Host adapter for the isolated, single-vCPU persistence fixture.
//! VFS owns the existing v4 lock, recovery, quota, objects and journal.
#![recursion_limit = "512"]
extern crate alloc;
use std::panic::catch_unwind;
#[path = "../../../guest/common/store_abi.rs"]
mod abi;
use abi::*;
// Reuse the session disk executor without pulling in a CPU or session.
#[path = "../../trames-session/src/workers/disk_queue.rs"]
mod disk_queue;
use std::{
    collections::BTreeMap,
    ffi::{c_char, c_void, CStr},
    path::Path,
    slice,
};
use std::{sync::mpsc, time::Instant};
use trames_vfs::{DiskOptions, Errno, StorageLimits, Vfs};

type Result<T> = std::result::Result<T, Errno>;
const DIRECTORY: u32 = 0x4000;
const NOFOLLOW: u32 = 0x8000;
const PATH_ONLY: u32 = 0x200000;
const ROOT: i32 = -100;
const CREATE_EXCLUSIVE_RDWR: u32 = 0x40 | 0x80 | 2;

// The adapter holds VFS files, never a host UNIX socket. A socket node
// persists but only the running Guest can associate it with an endpoint.
struct Grant {
    token: u64,
    parent: usize,
    object: u64,
    directory: bool,
    path_only: bool,
    inode: Option<u64>,
    name: Option<Vec<u8>>,
    fd: Option<u32>,
}
struct Store {
    fs: Vfs,
    directory: u32,
    files: Vec<Grant>,
    names: BTreeMap<(usize, Vec<u8>), usize>,
    // Disk inode -> canonical token and number of retained grants.
    aliases: BTreeMap<u64, (u64, usize)>,
    epoch: u64,
    serial: u64,
}

impl Store {
    fn open(path: &Path, budget: u64, ram: &mut [u8]) -> Result<Self> {
        let options = DiskOptions {
            limits: Some(StorageLimits {
                file_bytes: budget,
                ..StorageLimits::disk()
            }),
            ..Default::default()
        };
        let mut fs = Vfs::open_disk(path, options)?;
        fs.set_umask(0);
        let dir = &PREFIX[..PREFIX.len() - 1];
        match fs.mkdir_at(ROOT, dir, 0o1777) {
            Ok(()) | Err(Errno(17)) => (),
            Err(e) => return Err(e),
        }
        let directory = fs.open_at(ROOT, dir, DIRECTORY | NOFOLLOW, 0)?;
        // Only probe for emptiness. No descendant grant or symlink
        // bytes exist until an explicit component or directory request.
        let cold = !fs.disk_child_names(directory, &[], 1)?.is_empty();
        let files = Vec::new();
        let mut nonce = [0; 8];
        trames_shared::entropy::fill(&mut nonce).map_err(|_| Errno(5))?;
        let epoch = u64::from_le_bytes(nonce).max(1);
        ram[COMPLETION..COMPLETION + 16].fill(0);
        ram[CONTROL..CONTROL + 8].copy_from_slice(&VERSION.to_le_bytes());
        ram[CONTROL + 8..CONTROL + 16].copy_from_slice(&epoch.to_le_bytes());
        ram[CONTROL + 16..CONTROL + 24].copy_from_slice(&u64::from(cold).to_le_bytes());
        let stat = fs.stat_fd(directory)?;
        let mode = u32::from_le_bytes(stat[16..20].try_into().unwrap());
        ram[CONTROL + 24..CONTROL + 32].copy_from_slice(&pack(mode, 0).to_le_bytes());
        ram[CONTROL + 32..CONTROL + 40].copy_from_slice(&stat[24..32]);
        ram[CONTROL + 40..CONTROL + 88].copy_from_slice(&stat[72..120]);
        Ok(Self {
            fs,
            directory,
            files,
            names: BTreeMap::new(),
            aliases: BTreeMap::new(),
            epoch,
            serial: 0,
        })
    }
    fn forget_slot(&mut self, id: usize) {
        let grant = &self.files[id];
        if let Some(name) = &grant.name {
            self.names.remove(&(grant.parent, name.clone()));
        }
        if let Some(ino) = grant.inode {
            let (_, refs) = self.aliases.get_mut(&ino).unwrap();
            *refs -= 1;
            if *refs == 0 {
                self.aliases.remove(&ino);
            }
        }
    }
    fn publish(&mut self, id: usize, grant: Grant) {
        if id < self.files.len() {
            self.forget_slot(id);
        }
        if let Some(ino) = grant.inode {
            self.aliases.entry(ino).or_insert((grant.object, 0)).1 += 1;
        }
        let key = (grant.parent, grant.name.clone().unwrap());
        assert!(self.names.insert(key, id).is_none());
        if id == self.files.len() {
            self.files.push(grant);
        } else {
            self.files[id] = grant;
        }
    }
    fn directory_fd(&self, id: usize) -> Result<i32> {
        if id == DIRECTORY_HANDLE {
            return Ok(self.directory as i32);
        }
        self.files
            .get(id)
            .filter(|g| g.directory && g.name.is_some())
            .and_then(|g| g.fd)
            .map(|fd| fd as i32)
            .ok_or(Errno(9))
    }
    fn live(&self, token: u64) -> Result<usize> {
        let id = (token % GENERATION) as usize;
        self.files
            .get(id)
            .filter(|g| g.token == token && g.name.is_some())
            .map(|_| id)
            .ok_or(Errno(9))
    }
    fn destination(&self, arg: u64) -> Result<(usize, i32, u32)> {
        let (token, value) = split_location(arg);
        debug_assert_eq!(location(token, value), Some(arg));
        let id = token
            .map(|t| self.live(t))
            .transpose()?
            .unwrap_or(DIRECTORY_HANDLE);
        Ok((id, self.directory_fd(id)?, value))
    }
    fn create(&mut self, id: usize, handle: u64, op: u64, arg: u64, bytes: &[u8]) -> Result<usize> {
        let (parent, dir, mode) = self.destination(arg)?;
        let (name, extra) = entry(op, bytes).ok_or(Errno(22))?;
        if mode > 0o7777 {
            return Err(Errno(22));
        }
        let mut object = handle;
        let mut path_only = matches!(op, SOCKET | MAKE_FIFO | SYMLINK);
        let mut inode = None;
        let fd = match op {
            SOCKET | MAKE_FIFO | MKDIR | SYMLINK => {
                let flags = match op {
                    SOCKET | MAKE_FIFO => {
                        let kind = if op == SOCKET { 0o140000 } else { 0o010000 };
                        self.fs.mknod_at(dir, name, kind | mode, 0)?;
                        PATH_ONLY
                    }
                    MKDIR => {
                        self.fs.mkdir_at(dir, name, mode)?;
                        DIRECTORY
                    }
                    SYMLINK if mode == 0o777 => {
                        self.fs.symlink_at(extra, dir, name)?;
                        PATH_ONLY
                    }
                    _ => return Err(Errno(22)),
                };
                // Retain the inode even after rename, unlink or name reuse.
                match self.fs.open_at(dir, name, flags | NOFOLLOW, 0) {
                    Ok(fd) => Some(fd),
                    Err(e) => {
                        self.fs.unlink_at(dir, name, op == MKDIR)?;
                        return Err(e);
                    }
                }
            }
            HARDLINK if mode == 0 => {
                let token = u64::from_le_bytes(extra.try_into().unwrap());
                let alias = self
                    .files
                    .get((token % GENERATION) as usize)
                    .filter(|g| g.token == token)
                    .ok_or(Errno(9))?;
                if alias.directory {
                    return Err(Errno(1));
                }
                let (from, original) = match &alias.name {
                    Some(name) => (self.directory_fd(alias.parent)?, name.clone()),
                    None => (
                        ROOT,
                        self.fs
                            .disk_link_in_tree(PREFIX, alias.inode.ok_or(Errno(2))?)?,
                    ),
                };
                object = alias.object;
                path_only = alias.path_only;
                inode = alias.inode;
                let copy = alias.fd.map(|fd| self.fs.dup(fd, 0, false)).transpose()?;
                if let Err(e) = self.fs.link_at(from, &original, dir, name) {
                    if let Some(fd) = copy {
                        self.fs.close(fd)?
                    }
                    return Err(e);
                }
                copy
            }
            CREATE => Some(
                self.fs
                    .open_at(dir, name, NOFOLLOW | CREATE_EXCLUSIVE_RDWR, mode)?,
            ),
            _ => return Err(Errno(22)),
        };
        let grant = Grant {
            token: handle,
            parent,
            object,
            directory: op == MKDIR,
            path_only,
            inode,
            name: Some(name.to_vec()),
            fd,
        };
        self.publish(id, grant);
        Ok(id)
    }
    // A page grants only direct children. Its byte cursor is independent
    // of VFS fd positions and remains meaningful across namespace edits.
    fn query(&mut self, op: u64, arg: u64, key: &[u8], reply: &mut Vec<u8>) -> Result<usize> {
        let (parent, dir, room) = self.destination(arg)?;
        let room = room as usize;
        if !(1..=PAGE).contains(&room)
            || self.files.len() + room > MAX
            || !(component(key) || op == LIST && key.is_empty())
        {
            return Err(Errno(22));
        }
        let first = self.files.len();
        let result = self.fill_page(parent, dir, op, key, room, reply);
        if result.is_err() {
            // The Guest never saw these provisional slots.
            while self.files.len() > first {
                self.forget_slot(self.files.len() - 1);
                if let Some(fd) = self.files.pop().unwrap().fd {
                    self.fs.close(fd)?;
                }
            }
            reply.clear();
        }
        result
    }

    fn fill_page(
        &mut self,
        parent: usize,
        dir: i32,
        op: u64,
        key: &[u8],
        room: usize,
        reply: &mut Vec<u8>,
    ) -> Result<usize> {
        let first = self.files.len();
        let mut after = key.to_vec();
        let mut end = false;
        'pages: loop {
            let names = if op == LOOKUP {
                vec![key.to_vec()]
            } else {
                self.fs.disk_child_names(dir as u32, &after, PAGE)?
            };
            let last = op == LOOKUP || names.len() < PAGE;
            for name in names {
                if !component(&name) {
                    return Err(Errno(22));
                }
                after.clone_from(&name);
                if self.names.contains_key(&(parent, name.clone())) {
                    if op == LOOKUP {
                        return Err(Errno(17));
                    }
                    continue;
                }
                if self.files.len() - first >= room {
                    break 'pages;
                }
                let stat = match self.fs.stat_at_flags(dir, &name, true) {
                    Err(Errno(2)) if op == LOOKUP => break 'pages,
                    other => other?,
                };
                let mode = u32::from_le_bytes(stat[16..20].try_into().unwrap());
                let kind = mode & !0o7777;
                let size = if kind == 0o040000 {
                    0
                } else {
                    u64::from_le_bytes(stat[48..56].try_into().unwrap())
                };
                let links = u32::from_le_bytes(stat[20..24].try_into().unwrap());
                let ino = u64::from_le_bytes(stat[8..16].try_into().unwrap());
                if links == 0 {
                    return Err(Errno(22));
                }
                let token = self.files.len() as u64;
                let object = self.aliases.get(&ino).map_or(token, |&(token, _)| token);
                if kind != 0o040000 && links > 1 && object == token {
                    self.fs.disk_link_in_tree(PREFIX, ino)?;
                }
                let data = match kind {
                    0o040000 if object == token => Vec::new(),
                    0o100000 if size <= LIMIT => Vec::new(),
                    0o120000 if size > 0 && size < 4096 => {
                        let bytes = self.fs.readlink_at(dir, &name)?;
                        if bytes.len() as u64 != size || bytes.contains(&0) {
                            return Err(Errno(22));
                        }
                        bytes
                    }
                    0o140000 | 0o010000 if size == 0 => Vec::new(),
                    _ => return Err(Errno(22)),
                };
                if reply.len() + RECORD + name.len() + data.len() >= SIZE {
                    break 'pages;
                }
                let fd = match kind {
                    0o040000 => Some(self.fs.open_at(dir, &name, DIRECTORY | NOFOLLOW, 0)?),
                    0o100000 => Some(self.fs.open_at(dir, &name, NOFOLLOW | 2, 0)?),
                    _ => Some(self.fs.open_at(dir, &name, PATH_ONLY | NOFOLLOW, 0)?),
                };
                reply.extend_from_slice(&size.to_le_bytes());
                reply.extend_from_slice(&stat[16..24]);
                reply.extend_from_slice(&object.to_le_bytes());
                reply.extend_from_slice(&(name.len() as u16).to_le_bytes());
                reply.extend_from_slice(&stat[24..32]);
                reply.extend_from_slice(&stat[72..120]);
                reply.extend_from_slice(&name);
                reply.extend_from_slice(&data);
                self.publish(
                    token as usize,
                    Grant {
                        token,
                        parent,
                        object,
                        directory: kind == 0o040000,
                        path_only: matches!(kind, 0o120000 | 0o140000 | 0o010000),
                        inode: Some(ino),
                        name: Some(name),
                        fd,
                    },
                );
            }
            if last {
                end = op == LIST;
                break;
            }
        }
        reply.push(u8::from(end));
        Ok(reply.len())
    }

    fn granted_fd(&self, handle: u64) -> Result<u32> {
        if handle == DIRECTORY_HANDLE as u64 {
            return Ok(self.directory);
        }
        self.files
            .get((handle % GENERATION) as usize)
            .filter(|g| g.token == handle)
            .and_then(|g| g.fd)
            .ok_or(Errno(9))
    }

    fn xattr(
        &mut self,
        handle: u64,
        op: u64,
        arg: u64,
        name: &[u8],
        value: &[u8],
        reply: &mut Vec<u8>,
    ) -> Result<usize> {
        use trames_kernel_files::xattr::{trusted_attribute, user_attribute};
        if name.len() > NAME
            || name.contains(&0)
            || (op != XLIST && !user_attribute(name) && !trusted_attribute(name))
        {
            return Err(Errno(22));
        }
        let (fd, path) = if handle == DIRECTORY_HANDLE as u64 {
            (self.directory as i32, None)
        } else {
            let grant = self
                .files
                .get((handle % GENERATION) as usize)
                .filter(|g| g.token == handle)
                .ok_or(Errno(9))?;
            let fd = grant.fd.ok_or(Errno(9))?;
            if grant.path_only {
                // The private VFS does not accept f*xattr on O_PATH.
                // Use only the owner's current direct child, never follow
                // its target or accept a pathname from the packet.
                (
                    self.directory_fd(grant.parent)?,
                    Some(grant.name.as_deref().ok_or(Errno(2))?),
                )
            } else {
                (fd as i32, None)
            }
        };
        let (len, flags) = unpack(arg);
        match op {
            XGET if arg == 0 => *reply = self.fs.get_xattr(fd, path, false, name)?,
            XLIST if arg == 0 && name.is_empty() => {
                *reply = self.fs.list_xattrs(fd, path, false)?
            }
            XSET if len as usize == value.len() && value.len() <= XATTR_SIZE && flags & !3 == 0 => {
                self.fs
                    .set_xattr(fd, path, false, name, Some(value), flags)?
            }
            XREMOVE if arg == 0 => self.fs.set_xattr(fd, path, false, name, None, 0)?,
            _ => return Err(Errno(22)),
        }
        if reply.len() > XATTR_SIZE {
            return Err(Errno(7));
        }
        Ok(reply.len())
    }

    fn apply(
        &mut self,
        packet: &[u8; HEADER + SIZE],
        bitmap: &[u64],
        value: &[u8],
        reply: &mut Vec<u8>,
    ) -> Result<usize> {
        let [version, epoch, serial, op, handle, arg, length, pending, retired, attributes] =
            std::array::from_fn(|i| {
                u64::from_le_bytes(packet[i * 8..i * 8 + 8].try_into().unwrap())
            });
        if self.epoch == 0
            || version != VERSION
            || epoch != self.epoch
            || self.serial.checked_add(1) != Some(serial)
            || pending != u64::MAX
        {
            return Err(Errno(71));
        }
        self.serial = serial;
        // The adapter is the sole owner of this isolated VFS. Scope
        // credential overrides to one job, including every error path.
        let (lo, hi) = unpack(attributes);
        let ids = &mut self.fs.credentials;
        let saved = (ids.fsuid, ids.fsgid, ids.caps.effective);
        match op {
            CREATE | MKDIR | SOCKET | MAKE_FIFO | SYMLINK if lo != u32::MAX && hi != u32::MAX => {
                ids.fsuid = lo;
                ids.fsgid = hi;
            }
            WRITE | RESIZE | ALLOCATE | KEEP_SIZE | CHOWN if lo != 0 && lo & !0o6000 == 0 => {
                ids.caps.effective &= !(1 << 4); // CAP_FSETID
                ids.fsgid = hi;
            }
            _ if attributes != 0 => return Err(Errno(22)),
            _ => (),
        }
        let result = self.execute(
            packet,
            bitmap,
            value,
            reply,
            [op, handle, arg, length, retired],
        );
        let ids = &mut self.fs.credentials;
        (ids.fsuid, ids.fsgid, ids.caps.effective) = saved;
        result
    }

    fn metadata(&mut self, fd: u32, op: u64, arg: u64) -> Result<usize> {
        match op {
            CHMOD if arg <= 0o7777 => self.fs.chmod_fd_at(fd, arg as u32)?,
            CHOWN => {
                let (uid, gid) = unpack(arg);
                self.fs.chown_fd_at(fd, uid, gid)?;
            }
            _ => return Err(Errno(22)),
        }
        Ok(0)
    }

    fn execute(
        &mut self,
        packet: &[u8; HEADER + SIZE],
        bitmap: &[u64],
        value: &[u8],
        reply: &mut Vec<u8>,
        [op, handle, arg, length, retired]: [u64; 5],
    ) -> Result<usize> {
        let retiring = |id: usize| {
            bitmap
                .get(id / 64)
                .is_some_and(|word| word & (1 << (id % 64)) != 0)
        };
        let slots = || {
            bitmap.iter().enumerate().flat_map(|(i, &bits)| {
                let mut remaining = bits;
                std::iter::from_fn(move || {
                    if remaining == 0 {
                        return None;
                    }
                    let id = i * 64 + remaining.trailing_zeros() as usize;
                    remaining &= remaining - 1;
                    Some(id)
                })
            })
        };
        if retired != bitmap.len() as u64
            || bitmap.len() > self.files.len().div_ceil(64)
            || slots().any(|i| self.files.get(i).is_none_or(|g| g.name.is_some()))
        {
            return Err(Errno(22));
        }
        // Final close is piggybacked on the next request. Quota for an
        // unlinked file is released before the next write is admitted.
        for id in slots() {
            if let Some(fd) = self.files[id].fd.take() {
                self.fs.close(fd)?;
            }
        }
        if op == UTIMENS {
            use trames_kernel_files::times::Update;
            if length != 32 || arg != 0 {
                return Err(Errno(22));
            }
            let pair = Update::decode(packet[HEADER..HEADER + 32].try_into().unwrap());
            Update::new(Some(pair)).map_err(Errno)?.ok_or(Errno(22))?;
            // The caller already resolved symlinks and checked O_PATH.
            // Always target the retained inode, including after unlink.
            let fd = self.granted_fd(handle)?;
            self.fs
                .set_times_flags(fd as i32, Some(b""), Some(pair), 0x1000)?;
            return Ok(0);
        }
        if matches!(op, XSET | XGET | XLIST | XREMOVE) && length <= NAME as u64 {
            return self.xattr(
                handle,
                op,
                arg,
                &packet[HEADER..HEADER + length as usize],
                value,
                reply,
            );
        }
        if handle == DIRECTORY_HANDLE as u64 && matches!(op, LOOKUP | LIST) && length <= NAME as u64
        {
            return self.query(op, arg, &packet[HEADER..HEADER + length as usize], reply);
        }
        if handle == DIRECTORY_HANDLE as u64 && length == 0 {
            return match op {
                CHMOD | CHOWN => self.metadata(self.directory, op, arg),
                CAPACITY if arg == 0 => {
                    let c = self.fs.capacity();
                    for value in [
                        c.budget_bytes,
                        c.available_bytes,
                        c.node_limit as u64,
                        c.node_limit.saturating_sub(c.nodes_used) as u64,
                    ] {
                        reply.extend_from_slice(&value.to_le_bytes());
                    }
                    Ok(CAPACITY_SIZE)
                }
                ROOT_STAT if arg == 0 => {
                    let stat = self.fs.stat_fd(self.directory)?;
                    Ok(u32::from_le_bytes(stat[20..24].try_into().unwrap()) as usize)
                }
                SYNC_VOLUME if arg == 0 => self.fs.sync().map(|_| 0),
                FLUSH if arg <= 1 => self.fs.sync_fd(self.directory, arg == 1).map(|_| 0),
                _ => Err(Errno(22)),
            };
        }
        let id = (handle % GENERATION) as usize;
        if id >= MAX || length > SIZE as u64 {
            return Err(Errno(22));
        }
        let bytes = &packet[HEADER..HEADER + length as usize];
        if matches!(op, CREATE | SOCKET | MAKE_FIFO | MKDIR | SYMLINK | HARDLINK) {
            let fresh = id == self.files.len() && handle == id as u64;
            let reuse = self
                .files
                .get(id)
                .is_some_and(|g| retiring(id) && g.token.checked_add(GENERATION) == Some(handle));
            if !(fresh || reuse) {
                return Err(Errno(22));
            }
            return self.create(id, handle, op, arg, bytes);
        }
        let grant = self
            .files
            .get(id)
            .filter(|g| g.token == handle)
            .ok_or(Errno(9))?;
        if op == REMOVE && arg == 0 && bytes.is_empty() {
            let name = grant.name.as_deref().ok_or(Errno(2))?;
            self.fs
                .unlink_at(self.directory_fd(grant.parent)?, name, grant.directory)?;
            self.names.remove(&(grant.parent, name.to_vec()));
            self.files[id].name = None;
            return Ok(0);
        }
        if op == RENAME && component(bytes) {
            let (parent, to, flags) = self.destination(arg)?;
            let old = grant.name.as_deref().ok_or(Errno(2))?;
            let dest = self.names.get(&(parent, bytes.to_vec())).copied();
            self.fs
                .rename_at(self.directory_fd(grant.parent)?, old, to, bytes, flags)?;
            if dest.is_none_or(|i| self.files[i].object != grant.object) {
                let original = (grant.parent, old.to_vec());
                self.names.remove(&original);
                self.names.insert((parent, bytes.to_vec()), id);
                if let Some(other) = dest.filter(|_| flags == 2) {
                    self.names.insert(original, other);
                }
                let old_parent = std::mem::replace(&mut self.files[id].parent, parent);
                let old = self.files[id].name.replace(bytes.to_vec());
                if let Some(target) = dest {
                    self.files[target].name = if flags == 2 {
                        self.files[target].parent = old_parent;
                        old
                    } else {
                        None
                    };
                }
            }
            return Ok(0);
        }
        if matches!(op, CHMOD | CHOWN) && length == 0 {
            return self.metadata(grant.fd.ok_or(Errno(9))?, op, arg);
        }
        if matches!(op, REMOVE | RENAME) || grant.directory && op != FLUSH {
            return Err(Errno(22));
        }
        let fd = grant.fd.ok_or(Errno(9))?;
        match op {
            READ if length == 0 && arg < LIMIT && arg.is_multiple_of(SIZE as u64) => {
                *reply = self.fs.pread(fd, SIZE, arg)?;
                Ok(reply.len())
            }
            WRITE if length > 0 && arg <= LIMIT - length => self.fs.pwrite(fd, bytes, arg),
            RESIZE if length == 0 && arg <= LIMIT => self.fs.truncate_fd(fd, arg).map(|_| 0),
            ALLOCATE | KEEP_SIZE if length == 8 && arg <= LIMIT => {
                let start = u64::from_le_bytes(bytes.try_into().unwrap());
                let len = arg.checked_sub(start).ok_or(Errno(22))?;
                self.fs
                    .allocate_fd(fd, u64::from(op == KEEP_SIZE), start, len)
                    .map(|_| 0)
            }
            FLUSH if length == 0 && arg <= 1 => self.fs.sync_fd(fd, arg == 1).map(|_| 0),
            _ => Err(Errno(22)),
        }
    }
}

type Signal = extern "C" fn(u64, i64, u64, *const u8, usize, bool);

struct Job {
    value: Vec<u8>,
    bitmap: Vec<u64>,
    owner: Box<Store>,
    packet: Box<[u8; HEADER + SIZE]>,
    send: mpsc::Sender<Box<Store>>,
    signal: Signal,
    delay: u32,
}
impl Job {
    fn finish(self, status: i64, started: Instant, reply: &[u8], times: bool) {
        let serial = u64::from_le_bytes(self.packet[16..24].try_into().unwrap());
        // The next submission may arrive as soon as the interrupt is visible.
        // Return ownership first. This queue has a single possible grant.
        if self.send.send(self.owner).is_ok() {
            (self.signal)(
                serial,
                status,
                started.elapsed().as_nanos() as u64,
                reply.as_ptr(),
                reply.len(),
                times,
            );
        }
    }
}

impl disk_queue::Work for Job {
    fn run(mut self) {
        let start = Instant::now();
        if self.delay != 0 {
            std::thread::sleep(std::time::Duration::from_millis(self.delay.into()));
        }
        let mut reply = Vec::new();
        let op = u64::from_le_bytes(self.packet[24..32].try_into().unwrap());
        let times = returns_times(op);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.owner
                .apply(&self.packet, &self.bitmap, &self.value, &mut reply)
                .inspect(|_| {
                    if times {
                        // A committed edit retains its grant until at least the
                        // next submission. Never report a retryable failure
                        // after commit if the owner lost that invariant.
                        let handle = u64::from_le_bytes(self.packet[32..40].try_into().unwrap());
                        let fd = self.owner.granted_fd(handle).expect("committed grant");
                        let stat = self.owner.fs.stat_fd(fd).expect("committed stat");
                        reply.extend_from_slice(&stat[72..120]);
                    }
                })
        }));
        let status = match outcome {
            Ok(Ok(n)) => n as i64,
            Ok(Err(e)) => -i64::from(e.0),
            // Unknown commit state. Never retry against this owner.
            Err(_) => {
                self.owner.epoch = 0;
                -5
            }
        };
        self.finish(
            status,
            start,
            if status >= 0 { &reply } else { &[] },
            times && status >= 0,
        );
    }
    fn fail(mut self) {
        self.owner.epoch = 0;
        self.finish(-5, Instant::now(), &[], false)
    }
    fn may_run_inline(&self) -> bool {
        false
    }
}
struct Device {
    queue: disk_queue::Queue<Job>,
    send: mpsc::Sender<Box<Store>>,
    receive: mpsc::Receiver<Box<Store>>,
}
impl Device {
    fn new(store: Store) -> Self {
        let (send, receive) = mpsc::channel();
        assert!(send.send(Box::new(store)).is_ok());
        Self {
            queue: disk_queue::Queue::new(1),
            send,
            receive,
        }
    }
}

// SAFETY: arm.c supplies a live C path and exclusive, stopped VM RAM.
// Only its single run loop owns the returned allocation.
#[no_mangle]
unsafe extern "C" fn store_open(path: *const c_char, budget: u64, ram: *mut u8) -> *mut c_void {
    let Ok(path) = unsafe { CStr::from_ptr(path) }.to_str() else {
        return std::ptr::null_mut();
    };
    let ram = unsafe { slice::from_raw_parts_mut(ram, CONTENT + BLOCKS * SIZE) };
    match Store::open(Path::new(path), budget, ram) {
        Ok(store) => Box::into_raw(Box::new(Device::new(store))).cast(),
        Err(e) => {
            eprintln!("store open {e:?}");
            std::ptr::null_mut()
        }
    }
}
#[no_mangle]
unsafe extern "C" fn store_call(
    device: *mut c_void,
    ram: *const u8,
    signal: Signal,
    delay: u32,
) -> bool {
    // SAFETY: arm.c stops the sole vCPU while copying this fixed window.
    // No pointer into RAM or Guest frame is passed to the worker.
    let device = unsafe { &*device.cast::<Device>() };
    let Ok(owner) = device.receive.try_recv() else {
        return false;
    };
    let packet = Box::new(unsafe { ram.add(CONTROL).cast::<[u8; HEADER + SIZE]>().read() });
    let words = u64::from_le_bytes(packet[64..72].try_into().unwrap()) as usize;
    // SAFETY: bounded fixed EL1 bitmap, copied before resuming the vCPU.
    let bitmap = unsafe {
        slice::from_raw_parts(ram.add(RETIRED).cast::<u64>(), words.min(MAX.div_ceil(64)))
    }
    .to_vec();
    let op = u64::from_le_bytes(packet[24..32].try_into().unwrap());
    let len = u32::from_le_bytes(packet[40..44].try_into().unwrap()) as usize;
    let value = if op == XSET && len <= XATTR_SIZE {
        // SAFETY: the stopped CPU owns this fixed, bounded supervisor window.
        unsafe { slice::from_raw_parts(ram.add(XATTR), len) }.to_vec()
    } else {
        Vec::new()
    };
    device.queue.submit(Job {
        value,
        bitmap,
        owner,
        packet,
        send: device.send.clone(),
        signal,
        delay,
    });
    true
}
#[no_mangle]
unsafe extern "C" fn store_close(device: *mut c_void) {
    // SAFETY: once after the last run. Drain while the GIC and the
    // completion area are still valid, including on exit_group.
    let device = unsafe { Box::from_raw(device.cast::<Device>()) };
    device.queue.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(std::path::PathBuf);
    impl Temp {
        fn new() -> Self {
            let mut tag = [0; 8];
            trames_shared::entropy::fill(&mut tag).unwrap();
            let path =
                std::env::temp_dir().join(format!("trames-object-{:x}", u64::from_le_bytes(tag)));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap()
        }
    }

    fn send(
        s: &mut Store,
        op: u64,
        id: u64,
        arg: u64,
        data: &[u8],
        change: impl FnOnce(&mut [u64; 10]),
    ) -> Result<usize> {
        let mut msg = [
            VERSION,
            s.epoch,
            s.serial + 1,
            op,
            id,
            arg,
            data.len() as u64,
            u64::MAX,
            0,
            0,
        ];
        change(&mut msg);
        let bitmap = if msg[8] == 0 { vec![] } else { vec![msg[8]] };
        msg[8] = bitmap.len() as u64;
        let mut packet = [0; HEADER + SIZE];
        for (chunk, value) in packet.chunks_exact_mut(8).zip(msg) {
            chunk.copy_from_slice(&value.to_le_bytes())
        }
        packet[HEADER..HEADER + data.len()].copy_from_slice(data);
        s.apply(&packet, &bitmap, &[], &mut Vec::new())
    }

    fn query(s: &mut Store, dir: Option<u64>, op: u64, part: &[u8]) -> Result<Vec<u8>> {
        let mut packet = [0; HEADER + SIZE];
        let room = if op == LOOKUP { 1 } else { PAGE as u32 };
        let header = [
            VERSION,
            s.epoch,
            s.serial + 1,
            op,
            DIRECTORY_HANDLE as u64,
            location(dir, room).unwrap(),
            part.len() as u64,
            u64::MAX,
            0,
        ];
        for (out, n) in packet.chunks_exact_mut(8).zip(header) {
            out.copy_from_slice(&n.to_le_bytes());
        }
        packet[HEADER..HEADER + part.len()].copy_from_slice(part);
        let mut reply = Vec::new();
        let n = s.apply(&packet, &[], &[], &mut reply)?;
        assert_eq!(n, reply.len());
        assert!(n > 0 && n <= SIZE);
        Ok(reply)
    }
    fn list(s: &mut Store, dir: Option<u64>) -> usize {
        let mut after = Vec::new();
        let mut pages = 0;
        loop {
            let before = s.files.len();
            let reply = query(s, dir, LIST, &after).unwrap();
            pages += 1;
            if reply.last() == Some(&1) {
                return pages;
            }
            assert!(s.files.len() > before);
            after = s.files.last().unwrap().name.clone().unwrap();
        }
    }
    #[test]
    fn capacity_uses_volume_quota_after_retiring_closed_grants() {
        let temp = Temp::new();
        let mut ram = vec![0; CONTENT + SIZE * BLOCKS];
        let mut s = Store::open(&temp.0, 8192, &mut ram).unwrap();
        let root = DIRECTORY_HANDLE as u64;
        let snapshot = |s: &mut Store, retire: bool| {
            let mut packet = [0; HEADER + SIZE];
            let words = [
                VERSION,
                s.epoch,
                s.serial + 1,
                CAPACITY,
                root,
                0,
                0,
                u64::MAX,
                u64::from(retire),
            ];
            for (chunk, n) in packet.chunks_exact_mut(8).zip(words) {
                chunk.copy_from_slice(&n.to_le_bytes())
            }
            let mut reply = Vec::new();
            assert_eq!(
                s.apply(&packet, if retire { &[1] } else { &[] }, &[], &mut reply),
                Ok(CAPACITY_SIZE)
            );
            assert_eq!(reply.len(), CAPACITY_SIZE);
            let data: [u64; 4] = std::array::from_fn(|i| {
                u64::from_le_bytes(reply[i * 8..][..8].try_into().unwrap())
            });
            data
        };
        assert_eq!(send(&mut s, CAPACITY, root, 1, b"", |_| {}), Err(Errno(22)));
        assert_eq!(
            send(&mut s, CAPACITY, root, 0, b"x", |_| {}),
            Err(Errno(22))
        );
        let initial = snapshot(&mut s, false);
        assert_eq!(initial[..2], [8192, 8192]);
        assert_eq!(send(&mut s, CREATE, 0, 0o600, b"data", |_| {}), Ok(0));
        assert_eq!(send(&mut s, WRITE, 0, 0, b"data", |_| {}), Ok(4));
        assert_eq!(send(&mut s, REMOVE, 0, 0, b"", |_| {}), Ok(0));
        assert_eq!(snapshot(&mut s, false)[1], 8188);
        assert_eq!(snapshot(&mut s, true), initial);
    }

    #[test]
    fn symlinks_span_pages_without_a_boot_budget() {
        let temp = Temp::new();
        let mut ram = vec![0; CONTENT + BLOCKS * SIZE];
        let mut s = Store::open(&temp.0, 1048576, &mut ram).unwrap();
        let payload = |slot| [format!("s{slot}\0").as_bytes(), &[b'x'; 4095]].concat();
        for slot in 0..32 {
            assert_eq!(
                send(&mut s, SYMLINK, slot, 0o777, &payload(slot), |_| {}),
                Ok(slot as usize)
            );
        }
        let alias = [b"other\0".as_slice(), &0u64.to_le_bytes()].concat();
        assert_eq!(send(&mut s, HARDLINK, 32, 0, &alias, |_| {}), Ok(32));
        assert_eq!(send(&mut s, REMOVE, 0, 0, b"", |_| {}), Ok(0));
        assert_eq!(
            send(&mut s, SYMLINK, 33, 0o777, &payload(33), |_| {}),
            Ok(33)
        );
        drop(s);
        let mut s = Store::open(&temp.0, 1048576, &mut ram).unwrap();
        assert!(s.files.is_empty());
        assert_eq!(list(&mut s, None), 33);
        assert_eq!(s.files.len(), 33);
    }
    #[test]
    fn lazy_lookup_never_delegates_an_external_alias() {
        let temp = Temp::new();
        let mut ram = vec![0; CONTENT + BLOCKS * SIZE];
        let mut s = Store::open(&temp.0, 1048576, &mut ram).unwrap();
        s.fs.open_at(ROOT, b"/outside", CREATE_EXCLUSIVE_RDWR, 0o644)
            .unwrap();
        s.fs.link_at(ROOT, b"/outside", ROOT, b"/tmp/alias")
            .unwrap();
        s.fs.open_at(ROOT, b"/tmp/a", CREATE_EXCLUSIVE_RDWR, 0o644)
            .unwrap();
        drop(s);
        let mut s = Store::open(&temp.0, 1048576, &mut ram).unwrap();
        assert_eq!(query(&mut s, None, LOOKUP, b".."), Err(Errno(22)));
        assert_eq!(query(&mut s, None, LOOKUP, b"alias"), Err(Errno(18)));
        assert_eq!(query(&mut s, None, LIST, b""), Err(Errno(18)));
        assert!(s.files.is_empty());
        assert_eq!(query(&mut s, None, LOOKUP, b"missing").unwrap(), vec![0]);
        query(&mut s, None, LOOKUP, b"a").unwrap();
        assert_eq!(s.files.len(), 1);
    }
    #[test]
    fn reads_are_bounded_and_boot_never_materializes_regular_contents() {
        let temp = Temp::new();
        let mut ram = vec![0xa5; CONTENT + BLOCKS * SIZE];
        let mut s = Store::open(&temp.0, 1048576, &mut ram).unwrap();
        for slot in 0..96u64 {
            let name = format!("file{slot:02}");
            assert_eq!(
                send(&mut s, CREATE, slot, 0o600, name.as_bytes(), |_| {}),
                Ok(slot as usize)
            );
        }
        let offset = (SIZE * 21) as u64;
        let last = 63u64;
        assert_eq!(send(&mut s, WRITE, last, offset + 3, b"end", |_| {}), Ok(3));
        drop(s);
        let mut s = Store::open(&temp.0, 1048576, &mut ram).unwrap();
        assert!(ram[RETIRED..].iter().all(|&b| b == 0xa5));
        assert!(s.files.is_empty());
        query(&mut s, None, LOOKUP, b"file63").unwrap();
        assert_eq!(s.files.len(), 1);
        assert_eq!(list(&mut s, None), 3);
        assert_eq!(s.files.len(), 96);
        let id = s
            .files
            .iter()
            .position(|g| g.name.as_deref() == Some(b"file63"))
            .unwrap() as u64;
        assert_eq!(
            send(&mut s, READ, id, offset + 1, b"", |_| {}),
            Err(Errno(22))
        );
        assert_eq!(send(&mut s, READ, id, offset, b"x", |_| {}), Err(Errno(22)));
        assert_eq!(
            send(&mut s, READ, id + GENERATION, offset, b"", |_| {}),
            Err(Errno(9))
        );
        for (at, expected) in [
            (0, vec![0; SIZE]),
            (offset, b"\0\0\0end".to_vec()),
            (offset + SIZE as u64, Vec::new()),
        ] {
            let mut packet = [0; HEADER + SIZE];
            let req = [VERSION, s.epoch, s.serial + 1, READ, id, at, 0, u64::MAX, 0];
            for (out, value) in packet.chunks_exact_mut(8).zip(req) {
                out.copy_from_slice(&value.to_le_bytes())
            }
            let mut reply = Vec::new();
            assert_eq!(s.apply(&packet, &[], &[], &mut reply), Ok(expected.len()));
            assert_eq!(reply, expected);
        }
        let last = id;
        assert_eq!(send(&mut s, REMOVE, last, 0, b"", |_| {}), Ok(0));
        assert_eq!(
            send(&mut s, CREATE, GENERATION + last, 0o600, b"reused", |h| h
                [8] =
                1 << last),
            Ok(last as usize)
        );
    }

    #[test]
    fn tree_reopens_without_following_links_and_rejects_stale_directories() {
        let temp = Temp::new();
        let mut ram = vec![0; CONTENT + SIZE * BLOCKS];
        let mut s = Store::open(&temp.0, 128, &mut ram).unwrap();
        let inside = |id, mode| location(Some(id), mode).unwrap();
        assert_eq!(send(&mut s, MKDIR, 0, 0o755, b"dir", |_| {}), Ok(0));
        assert_eq!(
            send(&mut s, CREATE, 1, inside(0, 0o644), b"file", |_| {}),
            Ok(1)
        );
        assert_eq!(send(&mut s, WRITE, 1, 0, b"abc", |_| {}), Ok(3));
        assert_eq!(
            send(
                &mut s,
                SYMLINK,
                2,
                inside(0, 0o777),
                b"symlink\0../alias",
                |_| {}
            ),
            Ok(2)
        );
        assert_eq!(
            send(&mut s, CREATE, 3, inside(2, 0o600), b"escape", |_| {}),
            Err(Errno(9))
        );
        let alias = [b"alias\0".as_slice(), &1u64.to_le_bytes()].concat();
        assert_eq!(send(&mut s, HARDLINK, 3, 0, &alias, |_| {}), Ok(3));
        assert_eq!(send(&mut s, REMOVE, 0, 0, b"", |_| {}), Err(Errno(39)));
        assert_eq!(send(&mut s, RENAME, 0, 0, b"moved", |_| {}), Ok(0));
        assert_eq!(send(&mut s, WRITE, 3, 3, b"d", |_| {}), Ok(1));
        drop(s);
        let mut s = Store::open(&temp.0, 128, &mut ram).unwrap();
        assert_eq!(list(&mut s, None), 1);
        assert_eq!(s.files.len(), 2);
        let parent = s.files.iter().find(|g| g.directory).unwrap().token;
        let reply = query(&mut s, Some(parent), LIST, b"").unwrap();
        assert!(reply.windows(8).any(|w| w == b"../alias"));
        let slot = |name: &[u8]| {
            s.files
                .iter()
                .position(|g| g.name.as_deref() == Some(name))
                .unwrap()
        };
        let (dir, file, link, alias) = (
            slot(b"moved"),
            slot(b"file"),
            slot(b"symlink"),
            slot(b"alias"),
        );
        assert_eq!(s.files[file].object, s.files[alias].object);
        assert_eq!(s.files[file].parent, dir);
        assert_eq!(send(&mut s, READ, file as u64, 0, b"", |_| {}), Ok(4));
        for id in [file, link, dir] {
            assert_eq!(send(&mut s, REMOVE, id as u64, 0, b"", |_| {}), Ok(0));
        }
        let reuse = 1u64 << dir;
        assert_eq!(
            send(&mut s, MKDIR, dir as u64 + GENERATION, 0o755, b"new", |m| {
                m[8] = reuse
            }),
            Ok(dir)
        );
        assert_eq!(
            send(
                &mut s,
                CREATE,
                4,
                inside(dir as u64, 0o644),
                b"stale",
                |_| {}
            ),
            Err(Errno(9))
        );
        assert_eq!(
            send(
                &mut s,
                CREATE,
                4,
                inside(dir as u64 + GENERATION, 0o644),
                b"ok",
                |_| {}
            ),
            Ok(4)
        );
    }

    #[test]
    fn extent_requests_validate_ranges_generations_and_quota() {
        let temp = Temp::new();
        let mut ram = vec![0; CONTENT + SIZE * BLOCKS];
        let mut s = Store::open(&temp.0, 4096, &mut ram).unwrap();
        send(&mut s, CREATE, 0, 0o600, b"f", |_| {}).unwrap();
        send(&mut s, WRITE, 0, 0, b"abc", |_| {}).unwrap();
        let start = 1u64.to_le_bytes();
        for op in [ALLOCATE, KEEP_SIZE] {
            assert_eq!(
                send(&mut s, op, GENERATION, 4, &start, |_| {}),
                Err(Errno(9))
            );
            for (end, data) in [
                (0, &start[..]),
                (1, &start[..]),
                (4, &start[..7]),
                (LIMIT + 1, &start[..]),
            ] {
                assert_eq!(send(&mut s, op, 0, end, data, |_| {}), Err(Errno(22)));
            }
            assert_eq!(send(&mut s, op, 0, 16384, &start, |_| {}), Err(Errno(28)));
        }
        send(&mut s, KEEP_SIZE, 0, 4096, &start, |_| {}).unwrap();
        assert_eq!(send(&mut s, READ, 0, 0, b"", |_| {}), Ok(3));
        send(&mut s, ALLOCATE, 0, 4096, &start, |_| {}).unwrap();
        send(&mut s, ALLOCATE, 0, 2, &start, |_| {}).unwrap();
        assert_eq!(send(&mut s, READ, 0, 0, b"", |_| {}), Ok(4096));
        assert_eq!(s.fs.pread(s.files[0].fd.unwrap(), 4, 0).unwrap(), b"abc\0");
    }

    #[test]
    fn times_validate_the_entire_pair_and_reject_retired_generations() {
        let temp = Temp::new();
        let mut ram = vec![0; CONTENT + SIZE * BLOCKS];
        let mut s = Store::open(&temp.0, 16, &mut ram).unwrap();
        assert_eq!(send(&mut s, CREATE, 0, 0o600, b"f", |_| {}), Ok(0));
        let mut data = [0; 32];
        data[..8].copy_from_slice(&(-42i64).to_le_bytes());
        data[8..16].copy_from_slice(&19u64.to_le_bytes());
        assert_eq!(
            send(&mut s, UTIMENS, GENERATION, 0, &data, |_| {}),
            Err(Errno(9))
        );
        assert_eq!(
            send(&mut s, UTIMENS, 0, 0, &data[..31], |_| {}),
            Err(Errno(22))
        );
        assert_eq!(send(&mut s, UTIMENS, 0, 0, &data, |_| {}), Ok(0));
        let fd = s.granted_fd(0).unwrap();
        let stat = s.fs.stat_fd(fd).unwrap();
        assert_eq!(&stat[72..104], &data);
        data[0] = 1;
        data[24..].copy_from_slice(&1_000_000_000u64.to_le_bytes());
        assert_eq!(send(&mut s, UTIMENS, 0, 0, &data, |_| {}), Err(Errno(22)));
        assert_eq!(&s.fs.stat_fd(fd).unwrap()[72..120], &stat[72..120]);
    }

    #[test]
    fn attributes_check_generation_namespace_and_payload_before_commit() {
        let temp = Temp::new();
        let mut ram = vec![0; CONTENT + SIZE * BLOCKS];
        let mut s = Store::open(&temp.0, 16, &mut ram).unwrap();
        assert_eq!(send(&mut s, CREATE, 0, 0o600, b"a", |_| {}), Ok(0));
        let key = b"user.k";
        assert_eq!(
            send(&mut s, XSET, GENERATION, 0, key, |_| {}),
            Err(Errno(9))
        );
        assert_eq!(send(&mut s, XSET, 0, 1, key, |_| {}), Err(Errno(22)));
        assert_eq!(
            send(&mut s, XSET, 0, 0, b"security.capability", |_| {}),
            Err(Errno(22))
        );
        assert_eq!(
            send(&mut s, XSET, 0, 0, b"user.a\0b", |_| {}),
            Err(Errno(22))
        );
        assert_eq!(send(&mut s, XGET, 0, 0, key, |_| {}), Err(Errno(61)));
        assert_eq!(send(&mut s, XSET, 0, 0, key, |_| {}), Ok(0));
        assert_eq!(send(&mut s, XLIST, 0, 0, b"", |_| {}), Ok(key.len() + 1));
        assert_eq!(send(&mut s, XREMOVE, 0, 0, key, |_| {}), Ok(0));
    }

    #[test]
    fn metadata_uses_the_open_grant_and_restores_credentials_on_failure() {
        let temp = Temp::new();
        let mut ram = vec![0; CONTENT + SIZE * BLOCKS];
        let mut s = Store::open(&temp.0, 16, &mut ram).unwrap();
        let owner = pack(123, 456);
        send(&mut s, CREATE, 0, 0o6755, b"a", |h| h[9] = owner).unwrap();
        assert_eq!(
            send(&mut s, CREATE, 1, 0o600, b"a", |h| h[9] = owner),
            Err(Errno(17))
        );
        assert_eq!(s.fs.credentials.fsuid, 0);
        assert_eq!(s.fs.credentials.fsgid, 0);
        assert_eq!(send(&mut s, CHMOD, 0, 0o10000, b"", |_| {}), Err(Errno(22)));
        assert_eq!(send(&mut s, CHOWN, 0, 0, b"x", |_| {}), Err(Errno(22)));
        send(&mut s, REMOVE, 0, 0, b"", |_| {}).unwrap();
        send(&mut s, CREATE, 1, 0o600, b"a", |_| {}).unwrap();
        send(&mut s, CHOWN, 0, pack(100, 200), b"", |_| {}).unwrap();
        send(&mut s, CHMOD, 0, 0o611, b"", |_| {}).unwrap();
        let stat = s.fs.stat_fd(s.files[0].fd.unwrap()).unwrap();
        assert_eq!(&stat[24..32], &pack(100, 200).to_le_bytes());
        let replacement = s.fs.stat_fd(s.files[1].fd.unwrap()).unwrap();
        assert_eq!(&replacement[24..32], &[0; 8]);
        assert_eq!(&replacement[16..20], &0o100600u32.to_le_bytes());
        send(&mut s, CREATE, GENERATION, 0o600, b"b", |h| h[8] = 1).unwrap();
        assert_eq!(send(&mut s, CHMOD, 0, 0o777, b"", |_| {}), Err(Errno(9)));
        assert_eq!(send(&mut s, CHOWN, 0, owner, b"", |_| {}), Err(Errno(9)));
    }
    #[test]
    fn fifo_is_only_a_metadata_grant_across_reopen() {
        let temp = Temp::new();
        let mut ram = vec![0; CONTENT + SIZE * BLOCKS];
        let mut s = Store::open(&temp.0, 16, &mut ram).unwrap();
        assert_eq!(send(&mut s, MAKE_FIFO, 0, 0o640, b"queue", |_| {}), Ok(0));
        assert!(s.files[0].path_only);
        assert_eq!(send(&mut s, WRITE, 0, 0, b"x", |_| {}), Err(Errno(9)));
        drop(s);
        let mut s = Store::open(&temp.0, 16, &mut ram).unwrap();
        list(&mut s, None);
        assert_eq!(s.files.len(), 1);
        assert!(s.files[0].path_only);
        assert_eq!(send(&mut s, WRITE, 0, 0, b"x", |_| {}), Err(Errno(9)));
        assert_eq!(send(&mut s, REMOVE, 0, 0, b"", |_| {}), Ok(0));
    }
    #[test]
    fn nodes_survive_reopen_and_stale_handles_cannot_edit_replacements() {
        let temp = Temp::new();
        let mut ram = vec![0; CONTENT + SIZE * BLOCKS];
        let mut s = Store::open(&temp.0, 16, &mut ram).unwrap();
        assert_eq!(send(&mut s, SOCKET, 0, 0o755, b"sock", |_| {}), Ok(0));
        assert_eq!(send(&mut s, WRITE, 0, 0, b"x", |_| {}), Err(Errno(9)));
        assert_eq!(
            send(&mut s, RENAME, 0, 0, b"../other", |_| {}),
            Err(Errno(22))
        );
        assert_eq!(send(&mut s, CREATE, 1, 0o600, b"file", |_| {}), Ok(1));
        assert_eq!(send(&mut s, WRITE, 1, 0, b"abc", |_| {}), Ok(3));
        let retired = 2;
        assert_eq!(
            send(&mut s, REMOVE, 1, 0, b"", |m| m[8] = retired),
            Err(Errno(22))
        );
        assert_eq!(send(&mut s, RENAME, 0, 1, b"file", |_| {}), Err(Errno(17)));
        assert_eq!(send(&mut s, RENAME, 0, 2, b"file", |_| {}), Ok(0));
        assert_eq!(send(&mut s, RENAME, 0, 0, b"sock", |_| {}), Ok(0));
        assert_eq!(send(&mut s, WRITE, 1, 3, b"d", |_| {}), Ok(1));
        assert_eq!(
            send(&mut s, CREATE, GENERATION + 1, 0o600, b"new", |_| {}),
            Err(Errno(22))
        );
        assert_eq!(
            send(&mut s, CREATE, GENERATION + 1, 0o600, b"new", |m| m[8] =
                retired),
            Ok(1)
        );
        assert_eq!(send(&mut s, REMOVE, 1, 0, b"", |_| {}), Err(Errno(9)));
        assert_eq!(send(&mut s, WRITE, 1, 0, b"bad", |_| {}), Err(Errno(9)));
        assert_eq!(
            send(&mut s, WRITE, GENERATION + 1, 0, b"new", |_| {}),
            Ok(3)
        );
        drop(s);
        let mut s = Store::open(&temp.0, 16, &mut ram).unwrap();
        list(&mut s, None);
        assert_eq!(s.files.len(), 2);
        let id = s
            .files
            .iter()
            .position(|g| g.name.as_deref() == Some(b"sock"))
            .unwrap();
        assert_eq!(s.files[id].name.as_deref(), Some(b"sock".as_slice()));
        assert_eq!(send(&mut s, REMOVE, id as u64, 0, b"", |_| {}), Ok(0));
        drop(s);
        let mut s = Store::open(&temp.0, 16, &mut ram).unwrap();
        list(&mut s, None);
        assert_eq!(s.files.len(), 1);
    }
    #[test]
    fn grants_are_exclusive_and_reject_stale_or_invalid_transfers() {
        let temp = Temp::new();
        let mut ram = vec![0; CONTENT + SIZE * BLOCKS];
        let mut s = Store::open(&temp.0, 8, &mut ram).unwrap();
        assert!(matches!(Store::open(&temp.0, 8, &mut ram), Err(Errno(16))));
        let epoch = s.epoch;
        for name in [
            b"".as_slice(),
            b".",
            b"..",
            b"/etc",
            b"a/b",
            b"a\0b",
            &[b'x'; NAME + 1],
        ] {
            assert_eq!(send(&mut s, CREATE, 0, 0o644, name, |_| {}), Err(Errno(22)));
        }
        assert_eq!(send(&mut s, CREATE, 0, 0o644, b"note", |_| {}), Ok(0));
        assert_eq!(send(&mut s, WRITE, 0, 0, b"first", |_| {}), Ok(5));
        for i in [0, 1, 2, 7] {
            assert_eq!(
                send(&mut s, WRITE, 0, 0, b"wrong", |m| m[i] ^= 1),
                Err(Errno(71))
            );
        }
        assert_eq!(
            send(&mut s, WRITE, 0, 0, b"wrong", |m| m[2] -= 1),
            Err(Errno(71))
        );
        assert_eq!(
            send(&mut s, WRITE, 0, 0, b"wrong", |m| m[6] = u64::MAX),
            Err(Errno(22))
        );
        assert_eq!(send(&mut s, WRITE, 1, 0, b"wrong", |_| {}), Err(Errno(9)));
        for (op, id, arg) in [
            (WRITE, 0, u64::MAX),
            (WRITE, 0, LIMIT - 4),
            (WRITE, MAX as u64, 0),
            (WRITE, u64::MAX, 0),
            (RESIZE, 0, 1),
            (FLUSH, 0, 0),
            (0, 0, 0),
        ] {
            assert_eq!(send(&mut s, op, id, arg, b"wrong", |_| {}), Err(Errno(22)));
        }
        assert_eq!(send(&mut s, RESIZE, 0, 9, b"", |_| {}), Err(Errno(28)));
        assert_eq!(send(&mut s, FLUSH, 0, 0, b"", |_| {}), Ok(0));
        drop(s);
        let mut next = Store::open(&temp.0, 8, &mut ram).unwrap();
        assert_eq!(
            send(&mut next, WRITE, 0, 0, b"stale", |m| m[1] = epoch),
            Err(Errno(71))
        );
        drop(next);
        // Read through the ordinary Hosted API after closing the device.
        let v = Vfs::open_disk(&temp.0, DiskOptions::default()).unwrap();
        let mut data = Vec::new();
        v.export_writer(b"/tmp/note", &mut data).unwrap();
        assert_eq!(data, b"first");
    }
}
