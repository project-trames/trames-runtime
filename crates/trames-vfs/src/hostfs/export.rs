// SPDX-License-Identifier: GPL-3.0-or-later
//! Device side of the native grant protocol. Reuse HostFs for admission,
//! descriptor-relative walks, identity checks, mutations and uid mapping.
//! The table lock protects only handle lookup/publication, never file I/O.
use super::*;
use crate::{fuse::NativeFilesystem, grant_wire as w, storage::provider::ObjectIo};
use alloc::vec::Vec;
use w::{bytes, short, word};

#[derive(Clone)]
struct Handle {
    node: NodeRef,
    file: Arc<OpenFile>,
}
#[derive(Clone)]
enum Resource {
    File(Handle),
    List(Arc<Vec<u8>>),
}
#[derive(Default)]
struct Table {
    last: u64,
    entries: BTreeMap<u64, Resource>,
}
struct Export {
    host: Arc<HostFs>,
    fs: FsHandle,
    table: Mutex<Table>,
}

/// Consume one already opened grant. A single-file export never has a
/// directory handle and cannot be used as the base of any path operation.
pub fn export(file: File, readonly: bool) -> Result<Arc<dyn NativeFilesystem>> {
    export_as(file, readonly, 0, 0)
}

/// As in Vfs::mount_host_file, the owner substitution uses global IDs
/// in the kernel that consumes this grant, before namespace translation.
pub fn export_as(
    file: File,
    readonly: bool,
    uid: u32,
    gid: u32,
) -> Result<Arc<dyn NativeFilesystem>> {
    let host = HostFs::from_file(file, readonly, uid, gid)?;
    let fs = host.filesystem();
    Ok(Arc::new(Export {
        host,
        fs,
        table: Default::default(),
    }))
}

impl Export {
    fn insert(&self, value: Resource) -> Result<u64> {
        let mut t = self.table.lock().unwrap();
        let id = t.last.checked_add(1).ok_or(Errno(24))?;
        t.last = id;
        t.entries.insert(id, value);
        Ok(id)
    }
    fn handle(&self, id: u64) -> Result<Handle> {
        match self.table.lock().unwrap().entries.get(&id) {
            Some(Resource::File(h)) => Ok(h.clone()),
            _ => Err(Errno(9)),
        }
    }
    fn path(&self, b: &mut &[u8], mutating: bool) -> Result<ResolvedPath> {
        let parent = word(b)?;
        let key = bytes(b)?;
        if key.len() >= MAX_PATH || !key.starts_with(b"/") || key.contains(&0) {
            return Err(Errno(22));
        }
        if key == b"/" {
            if mutating || parent != 0 {
                return Err(Errno(16));
            }
        } else {
            if self.host.root.single_file {
                return Err(Errno(20));
            }
            for part in key[1..].split(|&c| c == b'/') {
                validate_component(part)?;
            }
        }
        let mut path = ResolvedPath::from(key.to_vec());
        if parent != 0 {
            let dir = self.handle(parent)?;
            if !dir.node.directory {
                return Err(Errno(20));
            }
            let name = key.rsplit(|&c| c == b'/').next().ok_or(Errno(22))?;
            // The host retains a full key hint for a future reopen. Access
            // itself stays anchored at the open parent, including after rename.
            let mut hint = dir.node.host.get().ok_or(Errno(5))?.key_hint();
            if hint != b"/" {
                hint.push(b'/');
            }
            hint.extend_from_slice(name);
            path.key = hint;
            let pos = Position::inode(dir.node, dir.file);
            path.host_position = Some(pos.child(name)?);
        }
        Ok(path)
    }
    fn publish(&self, node: NodeRef, file: Arc<OpenFile>) -> Result<Vec<u8>> {
        let stat = file.stat()?;
        if !node.host.get().ok_or(Errno(5))?.matches_stat(&stat) {
            return Err(Errno(2));
        }
        let mut out = Vec::with_capacity(8 + 128);
        out.extend([0; 8]);
        out.extend(stat);
        if let Content::Symlink(target) = &node.borrow().content {
            out.extend(target);
        }
        let id = self.insert(Resource::File(Handle { node, file }))?;
        out[..8].copy_from_slice(&id.to_le_bytes());
        Ok(out)
    }
    fn publish_node(&self, node: NodeRef) -> Result<Vec<u8>> {
        let file = node.host.get().ok_or(Errno(5))?.metadata_file()?;
        self.publish(node, file)
    }
    fn list(&self, h: Handle) -> Result<Vec<u8>> {
        if !h.node.directory {
            return Err(Errno(20));
        }
        let mut path = ResolvedPath::from(h.node.host.get().unwrap().key_hint());
        path.host_position = Some(Position::inode(h.node, h.file));
        let rows = self.host.children(&self.fs, &path)?;
        let mut data = Vec::new();
        for (name, (ino, kind)) in rows {
            data.extend((name.len() as u32).to_le_bytes());
            data.extend(name);
            data.extend(ino.to_le_bytes());
            data.push(kind);
        }
        let mut reply = (data.len() as u64).to_le_bytes().to_vec();
        reply.extend(self.insert(Resource::List(Arc::new(data)))?.to_le_bytes());
        Ok(reply)
    }
}

impl NativeFilesystem for Export {
    fn request(&self, op: u32, id: u64, mut b: &[u8]) -> Result<Vec<u8>> {
        if b.len() > w::PAGE + 4096 {
            return Err(Errno(7));
        }
        if self.host.readonly()
            && matches!(
                op,
                w::WRITE
                    | w::RESIZE
                    | w::RESERVE
                    | w::APPEND
                    | w::CHMOD
                    | w::CHOWN
                    | w::TIMES
                    | w::CREATE
                    | w::REMOVE
                    | w::RENAME
                    | w::LINK
            )
        {
            return Err(Errno(30));
        }
        match op {
            w::CLOSE => {
                let entry = self.table.lock().unwrap().entries.remove(&id);
                entry.ok_or(Errno(9))?;
                return Ok(Vec::new());
            }
            w::LOOKUP => {
                let path = self.path(&mut b, false)?;
                if let Some(pos) = &path.host_position {
                    let pin = pos.pin(&self.host, &self.fs, &path.key)?;
                    return self.publish(pin.node.clone(), pin.file.clone());
                }
                return self.publish_node(self.host.lookup(&self.fs, &path.key)?);
            }
            w::CREATE => {
                let path = self.path(&mut b, true)?;
                let flags = short(&mut b)?;
                let mode = short(&mut b)?;
                let mask = short(&mut b)?;
                let content = match mode & 0o170000 {
                    0o040000 => Content::Directory,
                    0o120000 if b.len() < MAX_PATH && !b.is_empty() && !b.contains(&0) => {
                        Content::Symlink(b.to_vec())
                    }
                    0o100000 => {
                        let (node, file) =
                            self.host
                                .create_open(&self.fs, &path, flags & 3, mode, mask)?;
                        return self.publish(node, file);
                    }
                    _ => return Err(Errno(95)),
                };
                return self.publish_node(self.host.create(&self.fs, &path, &content, mode, mask)?);
            }
            w::REMOVE | w::RENAME | w::LINK => {
                let src = self.path(&mut b, true)?;
                if op == w::REMOVE {
                    self.host.unlink(&self.fs, &src, short(&mut b)? != 0)?;
                } else {
                    let dst = self.path(&mut b, true)?;
                    if op == w::RENAME {
                        self.host.rename(&self.fs, &src, &dst, short(&mut b)?)?;
                    } else {
                        self.host.link(&self.fs, &src, &dst)?;
                    }
                }
                return Ok(Vec::new());
            }
            w::STATFS => return Ok(self.host.statfs(word(&mut b)?)?.to_vec()),
            w::READDIR => {
                let offset = word(&mut b)? as usize;
                let list = match self.table.lock().unwrap().entries.get(&id) {
                    Some(Resource::List(list)) => list.clone(),
                    _ => return Err(Errno(9)),
                };
                return Ok(list.get(offset..).ok_or(Errno(22))?
                    [..(list.len() - offset).min(w::PAGE)]
                    .to_vec());
            }
            _ => (),
        }
        let h = self.handle(id)?;
        let host = h.node.host.get().ok_or(Errno(5))?;
        match op {
            w::STAT => return Ok(h.file.stat()?.to_vec()),
            w::KEY => return self.host.key_of(&self.fs, &h.node),
            w::LIST => return self.list(h),
            w::OPEN => {
                let access = short(&mut b)?;
                if access > 2 {
                    return Err(Errno(22));
                }
                if access != 0 {
                    self.host.root.writable()?;
                }
                let file = if h.node.directory {
                    if access != 0 {
                        return Err(Errno(21));
                    }
                    // LOOKUP may hold only O_PATH. OPEN needs an independent
                    // descriptor that admits directory I/O and fsync, even
                    // after the accepted directory has been renamed.
                    let dir = open_at(&h.file.file, c".", libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
                    host.retain(dir, access)?
                } else if let Content::Symlink(_) = &h.node.borrow().content {
                    return Err(Errno(40));
                } else {
                    // Pin by the original descriptor even if its path has
                    // changed since lookup. Open admission still uses DAC.
                    let path = format!("/proc/self/fd/{}", h.file.file.as_raw_fd());
                    let file = std::fs::OpenOptions::new()
                        .read(access != 1)
                        .write(access != 0)
                        .open(path)
                        .map_err(errno)?;
                    host.retain(file, access)?
                };
                let id = self.insert(Resource::File(Handle { node: h.node, file }))?;
                return Ok(id.to_le_bytes().to_vec());
            }
            w::READ => {
                let offset = word(&mut b)?;
                let mut data = vec![0; (short(&mut b)? as usize).min(w::PAGE)];
                let n = ObjectIo::read_at(&h.file.file, &mut data, offset).map_err(errno)?;
                data.truncate(n);
                return Ok(data);
            }
            w::WRITE => {
                let offset = word(&mut b)?;
                let n = ObjectIo::write_at(&h.file.file, b, offset).map_err(errno)?;
                return Ok((n as u64).to_le_bytes().to_vec());
            }
            w::APPEND => {
                let (n, end) = host.append(b)?;
                let mut out = (n as u64).to_le_bytes().to_vec();
                out.extend(end.to_le_bytes());
                return Ok(out);
            }
            w::RESIZE => h.file.file.set_len(word(&mut b)?).map_err(errno)?,
            w::SYNC => ObjectIo::sync(&h.file.file, short(&mut b)? != 0)?,
            w::RESERVE => ObjectIo::reserve(&h.file.file, word(&mut b)?, word(&mut b)?)?,
            w::SYNC_RANGE => {
                ObjectIo::sync_range(&h.file.file, word(&mut b)?, word(&mut b)?, short(&mut b)?)?
            }
            w::CHMOD => host.chmod(&h.node, short(&mut b)?)?,
            w::CHOWN => host.chown(&h.node, short(&mut b)?, short(&mut b)?)?,
            w::TIMES => {
                let mut values = [None; 2];
                for v in &mut values {
                    let seconds = word(&mut b)? as i64;
                    let nanos = short(&mut b)?;
                    if nanos != u32::MAX {
                        if nanos >= 1_000_000_000 {
                            return Err(Errno(22));
                        }
                        *v = Some(storage::Timestamp { seconds, nanos });
                    }
                }
                host.times(&h.node, values)?;
            }
            _ => return Err(Errno(95)),
        }
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::Fixture;
    use super::*;
    fn path(id: u64, key: &[u8]) -> Vec<u8> {
        let mut b = id.to_le_bytes().to_vec();
        b.extend((key.len() as u32).to_le_bytes());
        b.extend(key);
        b
    }
    fn lookup(dev: &dyn NativeFilesystem, key: &[u8]) -> u64 {
        word(&mut &dev.request(w::LOOKUP, 0, &path(0, key)).unwrap()[..]).unwrap()
    }
    #[test]
    fn file_export_has_no_children_and_survives_replacement() {
        let temp = Fixture::new();
        let name = temp.0.join("file");
        std::fs::write(&name, b"original").unwrap();
        let dev = export(File::open(&name).unwrap(), true).unwrap();
        let root = lookup(&*dev, b"/");
        std::fs::rename(&name, temp.0.join("moved")).unwrap();
        std::fs::write(&name, b"replacement").unwrap();
        let id = word(&mut &dev.request(w::OPEN, root, &0u32.to_le_bytes()).unwrap()[..]).unwrap();
        let mut args = 0u64.to_le_bytes().to_vec();
        args.extend(32u32.to_le_bytes());
        assert_eq!(dev.request(w::READ, id, &args).unwrap(), b"original");
        assert_eq!(dev.request(w::WRITE, id, &args), Err(Errno(30)));
        assert_eq!(
            dev.request(w::OPEN, root, &1u32.to_le_bytes()),
            Err(Errno(30))
        );
        assert_eq!(
            dev.request(w::LOOKUP, 0, &path(0, b"/file")),
            Err(Errno(20))
        );
        dev.request(w::CLOSE, id, &[]).unwrap();
        assert_eq!(dev.request(w::READ, id, &args), Err(Errno(9)));
    }
    #[test]
    fn grant_paths_and_pinned_parent_are_checked_before_dispatch() {
        let temp = Fixture::new();
        let dir = temp.0.join("sub");
        std::fs::create_dir(&dir).unwrap();
        let dev = export(File::open(&temp.0).unwrap(), false).unwrap();
        let id = lookup(&*dev, b"/sub");
        std::fs::rename(&dir, temp.0.join("moved")).unwrap();
        std::fs::create_dir(&dir).unwrap();
        let open = dev.request(w::OPEN, id, &0u32.to_le_bytes()).unwrap();
        let directory = word(&mut &open[..]).unwrap();
        assert_eq!(
            dev.request(w::STAT, id, &[]),
            dev.request(w::STAT, directory, &[])
        );
        dev.request(w::SYNC, directory, &0u32.to_le_bytes())
            .unwrap();
        dev.request(w::CLOSE, directory, &[]).unwrap();
        assert_eq!(
            dev.request(w::OPEN, id, &1u32.to_le_bytes()),
            Err(Errno(21))
        );
        let mut args = path(id, b"/sub/created");
        for n in [2u32, 0o100644, 0o022] {
            args.extend(n.to_le_bytes());
        }
        let file = word(&mut &dev.request(w::CREATE, 0, &args).unwrap()[..]).unwrap();
        let mut write = 0u64.to_le_bytes().to_vec();
        write.extend(b"write through");
        dev.request(w::WRITE, file, &write).unwrap();
        assert_eq!(
            std::fs::read(temp.0.join("moved/created")).unwrap(),
            b"write through"
        );
        assert!(!dir.join("created").exists());
        for key in [b"/a/../b" as &[u8], b"/../b", b"/.", b"//", b"/a\0b", b"a"] {
            assert_eq!(dev.request(w::LOOKUP, 0, &path(0, key)), Err(Errno(22)));
        }
    }
}
