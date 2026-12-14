// SPDX-License-Identifier: GPL-3.0-or-later
//! Host adapter for the isolated, single-vCPU persistence fixture.
//! VFS owns the existing v4 lock, recovery, quota, objects and journal.
#![recursion_limit = "512"]
#[path = "../../../guest/common/store_abi.rs"]
mod abi;
use abi::*;
// Reuse the session disk executor without pulling in a CPU or session.
#[path = "../../trames-session/src/workers/disk_queue.rs"]
mod disk_queue;
use std::{
    ffi::{c_char, c_void, CStr},
    path::Path,
    slice,
};
use std::{sync::mpsc, time::Instant};
use trames_vfs::{DiskOptions, Errno, StorageLimits, Vfs};

type Result<T> = std::result::Result<T, Errno>;
const DIRECTORY: u32 = 0x4000;
const NOFOLLOW: u32 = 0x8000;
const ROOT: i32 = -100;
const CREATE_EXCLUSIVE_RDWR: u32 = 0x40 | 0x80 | 2;

// The adapter holds VFS files, never a host UNIX socket. A socket node
// persists but only the running Guest can associate it with an endpoint.
struct Grant {
    token: u64,
    parent: usize,
    object: u64,
    directory: bool,
    link_size: usize,
    name: Option<Vec<u8>>,
    fd: Option<u32>,
}
struct Store {
    fs: Vfs,
    directory: u32,
    files: Vec<Grant>,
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
        let mut files = Vec::with_capacity(MAX);
        let mut links_end = CONTENT;
        let mut dirs = vec![(DIRECTORY_HANDLE, directory)];
        let mut identities = Vec::new();
        while let Some((parent, fd)) = dirs.pop() {
            loop {
                let entries = fs.getdents(fd, 4096)?;
                if entries.is_empty() {
                    break;
                }
                let mut rest = entries.as_slice();
                while !rest.is_empty() {
                    let len = u16::from_le_bytes(rest[16..18].try_into().unwrap()) as usize;
                    let (ent, tail) = rest.split_at(len);
                    rest = tail;
                    let name = ent[19..].split(|&b| b == 0).next().unwrap();
                    if matches!(name, b"." | b"..") {
                        continue;
                    }
                    if !component(name) || files.len() == MAX || !matches!(ent[18], 4 | 8 | 10 | 12)
                    {
                        return Err(Errno(22));
                    }
                    let dir = fd as i32;
                    let stat = fs.stat_at_flags(dir, name, true)?;
                    let mode = u32::from_le_bytes(stat[16..20].try_into().unwrap());
                    let size = u64::from_le_bytes(stat[48..56].try_into().unwrap());
                    let links = u32::from_le_bytes(stat[20..24].try_into().unwrap());
                    let identity = u64::from_le_bytes(stat[8..16].try_into().unwrap());
                    if mode & !0o777 != (ent[18] as u32) << 12 || stat[24..32] != [0; 8] {
                        return Err(Errno(22));
                    }
                    let slot = files.len();
                    let owner = identities
                        .iter()
                        .position(|&(ino, _)| ino == identity)
                        .unwrap_or(slot);
                    let (opened, data) = match ent[18] {
                        4 if owner == slot => {
                            let child = fs.open_at(dir, name, DIRECTORY | NOFOLLOW, 0)?;
                            dirs.push((slot, child));
                            (Some(child), Vec::new())
                        }
                        8 if size <= LIMIT => {
                            // Regular contents never travel in the boot index.
                            let child = fs.open_at(dir, name, NOFOLLOW | 2, 0)?;
                            (Some(child), Vec::new())
                        }
                        10 if size > 0 && size < 4096 => {
                            let bytes = fs.readlink_at(dir, name)?;
                            if bytes.len() as u64 != size || bytes.contains(&0) {
                                return Err(Errno(22));
                            }
                            (None, bytes)
                        }
                        12 if size == 0 => (None, Vec::new()),
                        _ => return Err(Errno(22)),
                    };
                    identities.push((identity, links));
                    let at = INDEX + slot * RECORD;
                    let rec = &mut ram[at..at + RECORD];
                    let length = if ent[18] == 4 { 0 } else { size };
                    rec[..8].copy_from_slice(&length.to_le_bytes());
                    rec[8..12].copy_from_slice(&stat[16..20]);
                    rec[12..16].copy_from_slice(&(name.len() as u32).to_le_bytes());
                    rec[16..24].copy_from_slice(&stat[88..96]);
                    rec[24..24 + name.len()].copy_from_slice(name);
                    rec[PARENT..PARENT + 4].copy_from_slice(&(parent as u32).to_le_bytes());
                    rec[OWNER..OWNER + 4].copy_from_slice(&(owner as u32).to_le_bytes());
                    if owner == slot && !data.is_empty() {
                        let end = links_end + data.len();
                        if end > CONTENT + BLOCKS * SIZE {
                            return Err(Errno(28));
                        }
                        ram[links_end..end].copy_from_slice(&data);
                        links_end = end;
                    }
                    files.push(Grant {
                        token: slot as u64,
                        parent,
                        object: owner as u64,
                        directory: ent[18] == 4,
                        link_size: data.len(),
                        name: Some(name.to_vec()),
                        fd: opened,
                    });
                }
            }
        }
        // Reject aliases outside the granted tree.
        for (id, &(ino, links)) in identities.iter().enumerate() {
            if !files[id].directory
                && identities.iter().filter(|(n, _)| *n == ino).count() != links as usize
            {
                return Err(Errno(22));
            }
        }
        let mut nonce = [0; 8];
        getrandom::fill(&mut nonce).map_err(|_| Errno(5))?;
        let epoch = u64::from_le_bytes(nonce).max(1);
        ram[COMPLETION..COMPLETION + 16].fill(0);
        ram[CONTROL..CONTROL + 8].copy_from_slice(&VERSION.to_le_bytes());
        ram[CONTROL + 8..CONTROL + 16].copy_from_slice(&epoch.to_le_bytes());
        ram[CONTROL + 16..CONTROL + 24].copy_from_slice(&(files.len() as u64).to_le_bytes());
        Ok(Self {
            fs,
            directory,
            files,
            epoch,
            serial: 0,
        })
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
        if mode > 0o777 {
            return Err(Errno(22));
        }
        let mut object = handle;
        let mut link_size = 0;
        let fd = match op {
            SOCKET => {
                self.fs.mknod_at(dir, name, 0o140000 | mode, 0)?;
                None
            }
            MKDIR => {
                self.fs.mkdir_at(dir, name, mode)?;
                match self.fs.open_at(dir, name, DIRECTORY | NOFOLLOW, 0) {
                    Ok(fd) => Some(fd),
                    Err(e) => {
                        self.fs.unlink_at(dir, name, true)?;
                        return Err(e);
                    }
                }
            }
            SYMLINK if mode == 0o777 => {
                // A successful edit must still fit on the next boot.
                // Only distinct, linked symlink inodes occupy boot bytes.
                let mut seen = std::collections::BTreeSet::new();
                let used: usize = self
                    .files
                    .iter()
                    .filter(|g| g.link_size != 0 && g.name.is_some() && seen.insert(g.object))
                    .map(|g| g.link_size)
                    .sum();
                link_size = extra.len();
                if used + link_size > BLOCKS * SIZE {
                    return Err(Errno(28));
                }
                self.fs.symlink_at(extra, dir, name)?;
                None
            }
            HARDLINK if mode == 0 => {
                let source = self.live(u64::from_le_bytes(extra.try_into().unwrap()))?;
                let alias = &self.files[source];
                if alias.directory {
                    return Err(Errno(1));
                }
                let from = self.directory_fd(alias.parent)?;
                object = alias.object;
                link_size = alias.link_size;
                let copy = alias.fd.map(|fd| self.fs.dup(fd, 0, false)).transpose()?;
                if let Err(e) = self
                    .fs
                    .link_at(from, alias.name.as_deref().unwrap(), dir, name)
                {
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
            link_size,
            name: Some(name.to_vec()),
            fd,
        };
        if id == self.files.len() {
            self.files.push(grant)
        } else {
            self.files[id] = grant
        }
        Ok(id)
    }
    fn apply(&mut self, packet: &[u8; HEADER + SIZE], reply: &mut Vec<u8>) -> Result<usize> {
        let [version, epoch, serial, op, handle, arg, length, pending, retired] =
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
        if self.files.len() < 64 && retired >> self.files.len() != 0
            || self
                .files
                .iter()
                .enumerate()
                .any(|(id, g)| retired & (1 << id) != 0 && g.name.is_some())
        {
            return Err(Errno(22));
        }
        // Final close is piggybacked on the next request. Quota for an
        // unlinked file is released before the next write is admitted.
        for (id, grant) in self.files.iter_mut().enumerate() {
            if retired & (1 << id) != 0 {
                if let Some(fd) = grant.fd.take() {
                    self.fs.close(fd)?;
                }
            }
        }
        if handle == DIRECTORY_HANDLE as u64 && length == 0 {
            return match op {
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
        if matches!(op, CREATE | SOCKET | MKDIR | SYMLINK | HARDLINK) {
            let fresh = id == self.files.len() && handle == id as u64;
            let reuse = self.files.get(id).is_some_and(|g| {
                retired & (1 << id) != 0 && g.token.checked_add(GENERATION) == Some(handle)
            });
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
            self.files[id].name = None;
            return Ok(0);
        }
        if op == RENAME && component(bytes) {
            let (parent, to, flags) = self.destination(arg)?;
            let old = grant.name.as_deref().ok_or(Errno(2))?;
            let dest = self
                .files
                .iter()
                .position(|g| g.parent == parent && g.name.as_deref() == Some(bytes));
            self.fs
                .rename_at(self.directory_fd(grant.parent)?, old, to, bytes, flags)?;
            if dest.is_none_or(|i| self.files[i].object != grant.object) {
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
            FLUSH if length == 0 && arg <= 1 => self.fs.sync_fd(fd, arg == 1).map(|_| 0),
            _ => Err(Errno(22)),
        }
    }
}

type Signal = extern "C" fn(u64, i64, u64, *const u8, usize);

struct Job {
    owner: Box<Store>,
    packet: Box<[u8; HEADER + SIZE]>,
    send: mpsc::Sender<Box<Store>>,
    signal: Signal,
    delay: u32,
}
impl Job {
    fn finish(self, status: i64, started: Instant, reply: &[u8]) {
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
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.owner.apply(&self.packet, &mut reply)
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
        self.finish(status, start, if status > 0 { &reply } else { &[] });
    }
    fn fail(mut self) {
        self.owner.epoch = 0;
        self.finish(-5, Instant::now(), &[])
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
    device.queue.submit(Job {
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
            getrandom::fill(&mut tag).unwrap();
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
        change: impl FnOnce(&mut [u64; 9]),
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
        ];
        change(&mut msg);
        let mut packet = [0; HEADER + SIZE];
        for (chunk, value) in packet.chunks_exact_mut(8).zip(msg) {
            chunk.copy_from_slice(&value.to_le_bytes())
        }
        packet[HEADER..HEADER + data.len()].copy_from_slice(data);
        s.apply(&packet, &mut Vec::new())
    }

    #[test]
    fn link_budget_counts_live_inodes_before_commit() {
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
            Err(Errno(28))
        );
        assert_eq!(send(&mut s, REMOVE, 32, 0, b"", |_| {}), Ok(0));
        assert_eq!(
            send(&mut s, SYMLINK, 33, 0o777, &payload(33), |_| {}),
            Ok(33)
        );
        drop(s);
        assert_eq!(
            Store::open(&temp.0, 1048576, &mut ram).unwrap().files.len(),
            32
        );
    }
    #[test]
    fn reads_are_bounded_and_boot_never_materializes_regular_contents() {
        let temp = Temp::new();
        let mut ram = vec![0xa5; CONTENT + BLOCKS * SIZE];
        let mut s = Store::open(&temp.0, 1048576, &mut ram).unwrap();
        for slot in 0..MAX as u64 {
            let name = format!("file{slot:02}");
            assert_eq!(
                send(&mut s, CREATE, slot, 0o600, name.as_bytes(), |_| {}),
                Ok(slot as usize)
            );
        }
        let offset = (SIZE * 21) as u64;
        let last = MAX as u64 - 1;
        assert_eq!(send(&mut s, WRITE, last, offset + 3, b"end", |_| {}), Ok(3));
        drop(s);
        let mut s = Store::open(&temp.0, 1048576, &mut ram).unwrap();
        assert!(ram[CONTENT..].iter().all(|&b| b == 0xa5));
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
            assert_eq!(s.apply(&packet, &mut reply), Ok(expected.len()));
            assert_eq!(reply, expected);
        }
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
        assert_eq!(&ram[CONTENT..][..8], b"../alias");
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
        assert_eq!(s.files.len(), 2);
        let id = s.files.iter().position(|g| g.fd.is_none()).unwrap();
        assert_eq!(s.files[id].name.as_deref(), Some(b"sock".as_slice()));
        assert_eq!(send(&mut s, REMOVE, id as u64, 0, b"", |_| {}), Ok(0));
        drop(s);
        assert_eq!(Store::open(&temp.0, 16, &mut ram).unwrap().files.len(), 1);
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
