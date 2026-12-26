// SPDX-License-Identifier: GPL-3.0-or-later
//! The board transports inline data and per-grant handles. The original VFS
//! still owns path traversal, DAC, lifecycle, mmap and regular file work.
use super::*;
use crate::{fuse::NativeFilesystem, grant_wire as w, storage::provider::ObjectIo};
use alloc::sync::Weak;
use trames_shared::{io, state::Slot};
use w::{bytes, word};

#[path = "hostfs/attach.rs"]
mod attach;
#[path = "hostfs/path.rs"]
mod path;
use attach::validate_component;
use path::Pinned;
pub(super) use path::Position;
type Identity = (u64, u64);
struct Root {
    single_file: bool,
    readonly: bool,
    io: Arc<dyn NativeFilesystem>,
}
pub(super) struct HostFs {
    root: Arc<Root>,
    entries: Slot<BTreeMap<Identity, Weak<Inode>>>,
}

struct Handle {
    root: Arc<Root>,
    id: u64,
}
impl Drop for Handle {
    fn drop(&mut self) {
        let _ = self.root.io.request(w::CLOSE, self.id, &[]);
    }
}
#[derive(Clone)]
pub(super) struct File(Arc<Handle>);
pub(super) struct OpenFile {
    pub file: File,
}
fn io_error(e: Errno) -> io::Error {
    io::Error::other(e)
}
impl File {
    fn new(root: &Arc<Root>, id: u64) -> Self {
        Self(Arc::new(Handle {
            root: root.clone(),
            id,
        }))
    }
    fn call(&self, op: u32, data: &[u8]) -> Result<Vec<u8>> {
        self.0.root.io.request(op, self.0.id, data)
    }
    fn stat(&self) -> Result<[u8; 128]> {
        self.call(w::STAT, &[])?.try_into().map_err(|_| Errno(5))
    }
    pub(crate) fn try_clone(&self) -> io::Result<Self> {
        Ok(self.clone())
    }
    pub(crate) fn sync_data(&self) -> io::Result<()> {
        self.sync(true).map_err(io_error)
    }
    pub(crate) fn sync_all(&self) -> io::Result<()> {
        self.sync(false).map_err(io_error)
    }
}
impl ObjectIo for File {
    fn read_at(&self, bytes: &mut [u8], at: u64) -> io::Result<usize> {
        let mut request = [0; 12];
        request[..8].copy_from_slice(&at.to_le_bytes());
        request[8..].copy_from_slice(&(bytes.len().min(w::PAGE) as u32).to_le_bytes());
        let data = self.call(w::READ, &request).map_err(io_error)?;
        bytes
            .get_mut(..data.len())
            .ok_or_else(|| io_error(Errno(5)))?
            .copy_from_slice(&data);
        Ok(data.len())
    }
    fn write_at(&self, bytes: &[u8], at: u64) -> io::Result<usize> {
        let mut data = at.to_le_bytes().to_vec();
        data.extend(&bytes[..bytes.len().min(w::PAGE)]);
        let n = self.call(w::WRITE, &data).map_err(io_error)?;
        let n = word(&mut &n[..]).map_err(io_error)? as usize;
        if n > data.len() - 8 {
            return Err(io_error(Errno(5)));
        }
        Ok(n)
    }
    fn blocks(&self) -> Result<u64> {
        word(&mut &self.stat()?[64..])
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.call(w::RESIZE, &len.to_le_bytes())
            .map(drop)
            .map_err(io_error)
    }
    fn reserve(&self, offset: u64, end: u64) -> Result<()> {
        self.call(
            w::RESERVE,
            &[offset.to_le_bytes(), end.to_le_bytes()].concat(),
        )
        .map(drop)
    }
    fn sync_range(&self, offset: u64, length: u64, flags: u32) -> Result<()> {
        let mut data = [offset.to_le_bytes(), length.to_le_bytes()].concat();
        data.extend(flags.to_le_bytes());
        self.call(w::SYNC_RANGE, &data).map(drop)
    }
    fn sync(&self, data_only: bool) -> Result<()> {
        self.call(w::SYNC, &u32::from(data_only).to_le_bytes())
            .map(drop)
    }
}
pub(crate) fn sync_backing_range(file: &File, offset: u64, length: u64, flags: u32) -> Result<()> {
    file.sync_range(offset, length, flags)
}

fn u32_at(b: &[u8; 128], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn u64_at(b: &[u8; 128], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}
fn identity(b: &[u8; 128]) -> Identity {
    (u64_at(b, 0), u64_at(b, 8))
}
fn refresh(node: &NodeRef, b: &[u8; 128]) {
    let mut n = node.borrow_mut();
    n.mode = u32_at(b, 16);
    n.links = u32_at(b, 20);
    n.uid = u32_at(b, 24);
    n.gid = u32_at(b, 28);
    n.times = [72, 88, 104].map(|at| storage::Timestamp {
        seconds: u64_at(b, at) as i64,
        nanos: u32_at(b, at + 8),
    });
}

impl OpenFile {
    pub fn refresh_permissions(&self, node: &NodeRef) -> Result<()> {
        let stat = self.stat()?;
        refresh(node, &stat);
        Ok(())
    }
    pub fn stat(&self) -> Result<[u8; 128]> {
        self.file.stat()
    }
}

struct Reply {
    open: Arc<OpenFile>,
    stat: [u8; 128],
    target: Vec<u8>,
}
impl Root {
    fn entry(self: &Arc<Self>, op: u32, data: &[u8]) -> Result<Reply> {
        let buf = self.io.request(op, 0, data)?;
        let mut b = &buf[..];
        let open = Arc::new(OpenFile {
            file: File::new(self, word(&mut b)?),
        });
        let stat = w::take(&mut b, 128)?.try_into().unwrap();
        Ok(Reply {
            open,
            stat,
            target: b.to_vec(),
        })
    }
}

pub(super) struct HostFile {
    root: Arc<Root>,
    identity: Identity,
    key: Slot<Vec<u8>>,
    state: Slot<attach::FileState>,
    length: AtomicU64,
}
impl HostFile {
    pub fn key_hint(&self) -> Vec<u8> {
        self.key.with(|k| k.clone())
    }
    pub fn matches_stat(&self, stat: &[u8; 128]) -> bool {
        self.identity == identity(stat)
    }
    fn remember(&self, open: &Arc<OpenFile>, access: u32) {
        self.state.with(|state| {
            let handles = &mut state.handles[access as usize & 3];
            handles.retain(|f| f.strong_count() != 0);
            handles.push(Arc::downgrade(open));
        });
    }
    pub fn metadata_file(&self) -> Result<Arc<OpenFile>> {
        if let Some(open) = self
            .state
            .with(|s| s.metadata.upgrade().or_else(|| s.retained(None)))
        {
            return Ok(open);
        }
        let reply = self.root.entry(w::LOOKUP, &location(0, &self.key_hint()))?;
        if !self.matches_stat(&reply.stat) {
            return Err(Errno(2));
        }
        self.state
            .with(|s| s.metadata = Arc::downgrade(&reply.open));
        Ok(reply.open)
    }
    pub fn any_file(&self) -> Result<Arc<OpenFile>> {
        self.metadata_file()
    }
    fn acquire(&self, source: &OpenFile, access: u32) -> Result<Arc<OpenFile>> {
        let id = source.file.call(w::OPEN, &(access & 3).to_le_bytes())?;
        let open = Arc::new(OpenFile {
            file: File::new(&self.root, word(&mut &id[..])?),
        });
        self.remember(&open, access);
        Ok(open)
    }
    pub fn file(&self, write: bool) -> Result<Arc<OpenFile>> {
        if let Some(f) = self.state.with(|s| s.retained(Some(write))) {
            return Ok(f);
        }
        let source = self.metadata_file()?;
        self.acquire(&source, u32::from(write))
    }
    pub fn blocks(&self) -> Result<u64> {
        self.any_file()?.file.blocks()
    }
    pub fn len(&self) -> u64 {
        if let Ok(stat) = self.any_file().and_then(|f| f.stat()) {
            self.publish_length(u64_at(&stat, 48))
        }
        self.length.load(Ordering::Relaxed)
    }
    pub fn publish_length(&self, length: u64) {
        self.length.store(length, Ordering::Relaxed);
    }
    pub fn append(&self, data: &[u8]) -> Result<(usize, u64)> {
        let out = self
            .file(true)?
            .file
            .call(w::APPEND, &data[..data.len().min(w::PAGE)])?;
        let mut b = &out[..];
        Ok((word(&mut b)? as usize, word(&mut b)?))
    }
    fn change(&self, node: &NodeRef, op: u32, data: &[u8]) -> Result<()> {
        let f = self.metadata_file()?;
        f.file.call(op, data)?;
        f.refresh_permissions(node)
    }
    pub fn chmod(&self, node: &NodeRef, mode: u32) -> Result<()> {
        self.change(node, w::CHMOD, &mode.to_le_bytes())
    }
    pub fn chown(&self, node: &NodeRef, uid: u32, gid: u32) -> Result<()> {
        self.change(
            node,
            w::CHOWN,
            &[uid.to_le_bytes(), gid.to_le_bytes()].concat(),
        )
    }
    pub fn times(&self, node: &NodeRef, values: [Option<storage::Timestamp>; 2]) -> Result<()> {
        let mut data = Vec::new();
        for ts in values {
            data.extend(ts.map_or(0, |t| t.seconds).to_le_bytes());
            data.extend(ts.map_or(u32::MAX, |t| t.nanos).to_le_bytes());
        }
        self.change(node, w::TIMES, &data)
    }
}

fn location(id: u64, key: &[u8]) -> Vec<u8> {
    let mut data = id.to_le_bytes().to_vec();
    data.extend((key.len() as u32).to_le_bytes());
    data.extend(key);
    data
}
fn encode(path: &ResolvedPath) -> Vec<u8> {
    let id = path
        .host_position
        .as_ref()
        .and_then(|p| p.anchor())
        .map_or(0, |(p, _)| p.file.file.0.id);
    location(id, &path.key)
}

impl HostFs {
    pub fn readonly(&self) -> bool {
        self.root.readonly
    }
    pub fn reconfigure_writable(&self) -> Result<()> {
        if self.readonly() {
            Err(Errno(30))
        } else {
            Ok(())
        }
    }
    fn publish(&self, fs: &FsHandle, key: &[u8], reply: Reply) -> Result<Arc<Pinned>> {
        let Reply { open, stat, target } = reply;
        let id = identity(&stat);
        let kind = u32_at(&stat, 16) & 0o170000;
        let length = u64_at(&stat, 48);
        let existing = self.entries.with(|e| e.get(&id).and_then(Weak::upgrade));
        let mut created = false;
        let node = if let Some(node) = existing {
            node
        } else {
            let file = Arc::new(HostFile {
                root: self.root.clone(),
                identity: id,
                key: Slot::new(key.to_vec()),
                state: Default::default(),
                length: length.into(),
            });
            let content = match kind {
                0o040000 => Content::Directory,
                0o120000 => Content::Symlink(target),
                0o100000 => attach::regular(&file, id, length),
                _ => return Err(Errno(95)),
            };
            let candidate = Arc::new(Inode::new(Node {
                identity: 0,
                record_locks: Default::default(),
                whole_locks: Default::default(),
                notifications: Default::default(),
                path_hint: Default::default(),
                device: id.0,
                content,
                mode: u32_at(&stat, 16),
                uid: 0,
                gid: 0,
                volatile: false,
                inode: id.1,
                links: u32_at(&stat, 20),
                times: [storage::Timestamp::default(); 3],
                seals: None,
                xattrs: BTreeMap::new(),
            }));
            candidate.host.set(file).map_err(|_| Errno(5))?;
            self.entries.with(|e| {
                if let Some(existing) = e.get(&id).and_then(Weak::upgrade) {
                    existing
                } else {
                    e.insert(id, Arc::downgrade(&candidate));
                    created = true;
                    candidate
                }
            })
        };
        let file = node.host.get().ok_or(Errno(5))?;
        file.state.with(|s| s.metadata = Arc::downgrade(&open));
        file.key.with(|k| {
            if k != key {
                k.clear();
                k.extend(key);
            }
        });
        file.publish_length(length);
        refresh(&node, &stat);
        let collect = {
            let mut tree = fs.borrow_mut();
            tree.paths.insert(key.to_vec(), node.clone());
            if created {
                tree.track_inode(&node)?;
                tree.next_inode = tree.next_inode.wrapping_add(1);
            }
            let collect = created && tree.next_inode.is_multiple_of(1024);
            if collect {
                tree.inodes.retain(|i| i.strong_count() != 0);
            }
            collect
        };
        if collect {
            self.entries
                .with(|e| e.retain(|_, i| i.strong_count() != 0));
        }
        Ok(Arc::new(Pinned { node, file: open }))
    }
    fn lookup_child(
        &self,
        fs: &FsHandle,
        key: &[u8],
        parent: &Pinned,
        name: &[u8],
    ) -> Result<Arc<Pinned>> {
        let mut location_key = Vec::with_capacity(name.len() + 1);
        location_key.push(b'/');
        location_key.extend(name);
        let reply = self
            .root
            .entry(w::LOOKUP, &location(parent.file.file.0.id, &location_key))?;
        self.publish(fs, key, reply)
    }
    pub fn lookup(&self, fs: &FsHandle, key: &[u8]) -> Result<NodeRef> {
        let reply = self
            .root
            .entry(w::LOOKUP, &location(0, key))
            .inspect_err(|_| {
                fs.borrow_mut().paths.remove(key);
            })?;
        Ok(self.publish(fs, key, reply)?.node.clone())
    }
    pub fn lease_path(
        &self,
        fs: &FsHandle,
        path: &ResolvedPath,
        node: &NodeRef,
        flags: u32,
    ) -> Result<Option<Arc<OpenFile>>> {
        let host = node.host.get().ok_or(Errno(2))?;
        let entry = if let Some(pos) = &path.host_position {
            pos.pin(self, fs, &path.key)?.file.clone()
        } else {
            host.metadata_file()?
        };
        if flags & O_PATH != 0 {
            return Ok(Some(entry));
        }
        host.acquire(&entry, flags & 3).map(Some)
    }
    pub fn key_of(&self, fs: &FsHandle, node: &NodeRef) -> Result<Vec<u8>> {
        let host = node.host.get().ok_or(Errno(2))?;
        let key = host.metadata_file()?.file.call(w::KEY, &[])?;
        let old = host.key.with(|k| {
            if *k == key {
                None
            } else {
                Some(core::mem::replace(k, key.clone()))
            }
        });
        if let Some(old) = old {
            let mut tree = fs.borrow_mut();
            if node.directory {
                tree.paths.remove(&old);
            }
            tree.paths.insert(key.clone(), node.clone());
        }
        Ok(key)
    }
    pub fn stat_at(&self, key: &[u8]) -> Result<[u8; 128]> {
        Ok(self.root.entry(w::LOOKUP, &location(0, key))?.stat)
    }
    pub fn statfs(&self, flags: u64) -> Result<[u8; 120]> {
        self.root
            .io
            .request(w::STATFS, 0, &flags.to_le_bytes())?
            .try_into()
            .map_err(|_| Errno(5))
    }
    fn make(
        &self,
        fs: &FsHandle,
        path: &ResolvedPath,
        flags: u32,
        mode: u32,
        mask: u32,
        link: &[u8],
    ) -> Result<Arc<Pinned>> {
        let mut data = encode(path);
        for x in [flags, mode, mask] {
            data.extend(x.to_le_bytes());
        }
        data.extend(link);
        let pin = self.publish(fs, &path.key, self.root.entry(w::CREATE, &data)?)?;
        if mode & 0o170000 == 0o100000 {
            pin.node.host.get().unwrap().remember(&pin.file, flags);
        }
        Ok(pin)
    }
    pub fn create_open(
        &self,
        fs: &FsHandle,
        path: &ResolvedPath,
        flags: u32,
        mode: u32,
        mask: u32,
    ) -> Result<(NodeRef, Arc<OpenFile>)> {
        let pin = self.make(fs, path, flags, (mode & 0o7777) | 0o100000, mask, &[])?;
        Ok((pin.node.clone(), pin.file.clone()))
    }
    pub fn create(
        &self,
        fs: &FsHandle,
        path: &ResolvedPath,
        content: &Content,
        mode: u32,
        mask: u32,
    ) -> Result<NodeRef> {
        let (kind, target) = match content {
            Content::Directory => (0o040000, &[] as &[u8]),
            Content::Symlink(link) => (0o120000, &link[..]),
            Content::File(_) => (0o100000, &[][..]),
            _ => return Err(Errno(95)),
        };
        Ok(self
            .make(fs, path, 0, kind | (mode & 0o7777), mask, target)?
            .node
            .clone())
    }
    pub fn unlink(&self, _: &FsHandle, path: &ResolvedPath, directory: bool) -> Result<()> {
        let mut data = encode(path);
        data.extend(u32::from(directory).to_le_bytes());
        self.root.io.request(w::REMOVE, 0, &data).map(drop)
    }
    pub fn link(&self, _: &FsHandle, old: &ResolvedPath, new: &ResolvedPath) -> Result<()> {
        self.root
            .io
            .request(w::LINK, 0, &[encode(old), encode(new)].concat())
            .map(drop)
    }
    pub fn rename(
        &self,
        _: &FsHandle,
        old: &ResolvedPath,
        new: &ResolvedPath,
        flags: u32,
    ) -> Result<()> {
        let mut data = [encode(old), encode(new)].concat();
        data.extend(flags.to_le_bytes());
        self.root.io.request(w::RENAME, 0, &data).map(drop)
    }
    pub fn children(
        &self,
        fs: &FsHandle,
        path: &ResolvedPath,
    ) -> Result<BTreeMap<Vec<u8>, (u64, u8)>> {
        let node = self.lookup_path(fs, path)?;
        let file = node.host.get().ok_or(Errno(2))?.any_file()?;
        let result = file.file.call(w::LIST, &[])?;
        let mut b = &result[..];
        let len = word(&mut b)? as usize;
        let list = File::new(&self.root, word(&mut b)?);
        let mut data = Vec::new();
        data.try_reserve_exact(len).map_err(|_| Errno(12))?;
        while data.len() < len {
            let chunk = list.call(w::READDIR, &(data.len() as u64).to_le_bytes())?;
            if chunk.is_empty() || chunk.len() > len - data.len() {
                return Err(Errno(5));
            }
            data.extend(chunk);
        }
        let mut tree = BTreeMap::new();
        let mut b = &data[..];
        while !b.is_empty() {
            tree.insert(
                bytes(&mut b)?.to_vec(),
                (word(&mut b)?, w::take(&mut b, 1)?[0]),
            );
        }
        Ok(tree)
    }
}

impl Position {
    pub fn climb(&self, host: &HostFs, fs: &FsHandle, key: &[u8]) -> Result<(Vec<u8>, Arc<Self>)> {
        let current = self.pin(host, fs, key)?;
        let mut parent = host.key_of(fs, &current.node)?;
        parent.truncate(parent.iter().rposition(|&c| c == b'/').unwrap_or(0).max(1));
        let node = host.lookup(fs, &parent)?;
        let file = node.host.get().unwrap().any_file()?;
        Ok((parent, Self::inode(node, file)))
    }
}
impl Vfs {
    /// Attach a single indexed file or directory from the private board.
    pub fn mount_host_grant(
        &mut self,
        target: &[u8],
        readonly: bool,
        directory: bool,
        io: Arc<dyn NativeFilesystem>,
    ) -> Result<()> {
        let root = Arc::new(Root {
            readonly,
            single_file: !directory,
            io,
        });
        self.mount_host_backend(
            target,
            Arc::new(HostFs {
                root,
                entries: Default::default(),
            }),
        )
    }
}

/// Required exchange space for native grants. The transport validates the
/// final extent against its immutable per-CPU window.
pub fn grant_reply_capacity(op: u32, body: &[u8]) -> Option<usize> {
    match op {
        w::READ => Some(u32::from_le_bytes(body.get(8..12)?.try_into().ok()?) as usize),
        w::READDIR => Some(w::PAGE),
        w::LOOKUP | w::CREATE => Some(136 + MAX_PATH),
        _ => None,
    }
}
