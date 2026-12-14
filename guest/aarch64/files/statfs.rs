// SPDX-License-Identifier: GPL-3.0-or-later
//! Select a mount once. Retain its grant while awaiting the volume
//! snapshot, then copy into the issuing task even if the fd was replaced.
use super::{memory, vectors, wait::Progress, Files, Object, Root, CWD};
use alloc::rc::Rc;
use trames_kernel::files::statfs::{self, Capacity};

const ARCHIVE: u64 = 1;
const VOLUME: u64 = 2;
const VALID: u64 = 32;
const RDONLY: u64 = 1;
const NOSUID: u64 = 2;
impl Files {
    pub(super) fn device(&self, id: usize) -> u64 {
        if self.root.writable(id) || self.root.writable_dir(id) {
            VOLUME
        } else {
            ARCHIVE
        }
    }
}

pub(super) struct Query {
    at: u64,
    result: Option<[u8; statfs::SIZE]>,
    pin: Option<Rc<()>>,
}
impl Query {
    pub(super) fn new(files: &Files, n: u32, args: [u64; 6]) -> Result<Self, u32> {
        let mut query = Self {
            at: args[1],
            result: None,
            pin: None,
        };
        if n == 43 {
            return Ok(query.node(files, files.lookup(CWD, args[0], true, false)?));
        }
        let (magic, device) = match &files.slot(args[0] as u32)?.open.object {
            Object::Node(id) => return Ok(query.node(files, *id)),
            Object::Pipe(_) => (statfs::PIPE, 6),
            Object::Stream(_) => (statfs::PIPE, 3),
            Object::Socket(_) => (statfs::SOCKET, 8),
            Object::Event(_) | Object::Watch(_) | Object::Epoll(_) => (statfs::ANON_INODE, 9),
        };
        query.result = Some(Capacity::default().encode(magic, device, VALID));
        Ok(query)
    }
    fn node(mut self, files: &Files, id: usize) -> Self {
        if files.device(id) == VOLUME {
            self.pin = files.root.pin(id);
        } else {
            let (size, nodes) = files.root.archive_size();
            let capacity = Capacity {
                bytes: size.next_multiple_of(4096),
                nodes,
                ..Default::default()
            };
            self.result = Some(capacity.encode(statfs::TRAMES, ARCHIVE, VALID | NOSUID | RDONLY));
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
        self.result = Some(capacity.encode(statfs::TRAMES, VOLUME, VALID | NOSUID));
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
