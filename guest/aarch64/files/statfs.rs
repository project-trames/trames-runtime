// SPDX-License-Identifier: GPL-3.0-or-later
//! Select a mount once. Retain its grant while awaiting the volume
//! snapshot, then copy into the issuing task even if the fd was replaced.
use super::{fdinfo, memory, vectors, wait::Progress, Files, Leaf, Object, Root, CWD};
use alloc::rc::Rc;
use trames_kernel::files::statfs::{self, Capacity};

const ARCHIVE: u64 = 1;
const VOLUME: u64 = 2;
const VALID: u64 = 32;
const RDONLY: u64 = 1;
const NOSUID: u64 = 2;
impl Files {
    // The immutable launch archive reports ST_RDONLY even without
    // an explicit mount. Built-in procfs and the grant are separate.
    pub(super) fn quota_readonly(&self, id: usize) -> bool {
        self.root.read_only(id) || (self.root.mounted(id).is_none() && self.device(id) == ARCHIVE)
    }
    pub(super) fn device(&self, id: usize) -> u64 {
        self.root.device(id)
    }
}
impl Root {
    pub(crate) fn device(&self, id: usize) -> u64 {
        if let Some(m) = self.mounted(id) {
            return m.tree.device;
        }
        if self.writable(id) || self.writable_dir(id) {
            VOLUME
        } else if self.proc_numeric(id)
            || self.proc_sys_path(id).is_some()
            || matches!(
                self.node(id).name,
                b"/proc"
                    | b"/proc/cmdline"
                    | b"/proc/filesystems"
                    | b"/proc/loadavg"
                    | b"/proc/meminfo"
                    | b"/proc/uptime"
                    | b"/proc/self"
                    | b"/proc/self/fd"
                    | b"/proc/self/exe"
                    | b"/proc/self/maps"
                    | b"/proc/self/auxv"
                    | b"/proc/self/stat"
                    | b"/proc/self/status"
                    | b"/proc/self/comm"
                    | b"/proc/self/cgroup"
                    | b"/proc/mounts"
                    | b"/proc/self/mounts"
                    | b"/proc/self/mountinfo"
                    | b"/proc/self/fdinfo"
            )
        {
            fdinfo::DEVICE
        } else {
            ARCHIVE
        }
    }
}

pub(super) struct Query {
    at: u64,
    flags: u64,
    result: Option<[u8; statfs::SIZE]>,
    pin: Option<Rc<()>>,
}
impl Query {
    pub(super) fn new(files: &Files, n: u32, args: [u64; 6]) -> Result<Self, u32> {
        let mut query = Self {
            at: args[1],
            flags: 0,
            result: None,
            pin: None,
        };
        if n == 43 {
            return match files.lookup_leaf(CWD, args[0], true)? {
                Leaf::Node(id) => Ok(query.node(files, id)),
                Leaf::Info(info) => Ok(query.node(files, info.dir)),
                Leaf::Missing(..) => Err(2),
            };
        }
        let (magic, device) = match &files.slot(args[0] as u32)?.open.object {
            Object::Node(id) => return Ok(query.node(files, *id)),
            Object::Info(info) => return Ok(query.node(files, info.dir)),
            Object::Pid(_) => (0x50494446, 10),
            Object::Pipe(_) => (statfs::PIPE, 6),
            Object::Stream(_) => (statfs::PIPE, 3),
            Object::Socket(_) => (statfs::SOCKET, 8),
            Object::Fs(_)
            | Object::Event(_)
            | Object::Watch(_)
            | Object::Epoll(_)
            | Object::Ring(_) => (statfs::ANON_INODE, 9),
        };
        query.result = Some(Capacity::default().encode(magic, device, VALID));
        Ok(query)
    }
    fn procfs(mut self) -> Self {
        self.result =
            Some(Capacity::default().encode(0x9fa0, fdinfo::DEVICE, VALID | NOSUID | 4 | 8));
        self
    }
    fn node(mut self, files: &Files, id: usize) -> Self {
        if let Some(m) = files.root.mounted(id).filter(|m| !m.tree.launch()) {
            if files.root.internal_shmem(id) {
                self.result = Some(statfs::shmem(m.tree.device));
                return self;
            }
            self.result = Some(
                files
                    .root
                    .ram_root(id)
                    .map_or_else(Capacity::default, |r| r.capacity())
                    .encode(
                        m.tree.magic,
                        m.tree.device,
                        trames_kernel::files::mount::statfs_flags(
                            m.flags | u64::from(files.root.read_only(id)),
                        ),
                    ),
            );
            return self;
        }
        if files.device(id) == fdinfo::DEVICE {
            return self.procfs();
        }
        if files.device(id) == VOLUME {
            self.pin = files.root.pin(id);
            self.flags =
                trames_kernel::files::mount::statfs_flags(files.root.volume_flags(id).unwrap());
        } else {
            let (size, nodes) = files.root.archive_size();
            let capacity = Capacity {
                bytes: size.next_multiple_of(4096),
                nodes,
                ..Default::default()
            };
            let flags = files.root.mounted(id).map_or(VALID | NOSUID, |m| {
                trames_kernel::files::mount::statfs_flags(m.flags)
            });
            self.result = Some(capacity.encode(statfs::TRAMES, ARCHIVE, flags | RDONLY));
        }
        self
    }
    pub(super) fn needs_capacity(&self) -> bool {
        self.result.is_none()
    }
    pub(super) fn receive(&mut self, [bytes, available, nodes, free_nodes]: [u64; 4]) {
        self.pin = None;
        let capacity = Capacity {
            bytes,
            available,
            nodes,
            free_nodes,
        };
        self.result = Some(capacity.encode(statfs::TRAMES, VOLUME, self.flags));
    }
    pub(super) fn copy(&self, root: &Root) -> Progress {
        let data = self.result.as_ref().unwrap();
        if memory::has_cold() {
            if let Some(page) = vectors::pending_range(root, self.at, data.len(), true) {
                return Progress::Page(page);
            }
        }
        Progress::Ready(memory::store(self.at, data).map(|()| 0))
    }
}
