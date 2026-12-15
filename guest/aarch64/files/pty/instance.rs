// SPDX-License-Identifier: GPL-3.0-or-later
//! One devpts namespace per mount. The index never owns the open file.
use super::*;
use crate::root::mount_index as index;
use alloc::{collections::BTreeMap, rc::Weak, vec::Vec};
use trames_kernel::files::{permission::Inode, terminal::devpts::DevptsOptions};

struct Entry {
    name: Vec<u8>,
    inode: Inode,
    pair: Weak<Pair>,
}
impl Entry {
    fn visible(&self) -> bool {
        self.pair.upgrade().is_some_and(|p| p.alive.get())
    }
}

pub(crate) struct Instance {
    options: DevptsOptions,
    fixed: [Inode; 2],
    slaves: BTreeMap<usize, Entry>,
}
impl Instance {
    pub fn new(options: DevptsOptions) -> Self {
        Self {
            options,
            fixed: [
                Inode {
                    mode: DIR | 0o755,
                    uid: 0,
                    gid: 0,
                    directory: true,
                },
                Inode {
                    mode: NULL | options.ptmxmode,
                    uid: 0,
                    gid: 0,
                    directory: false,
                },
            ],
            slaves: BTreeMap::new(),
        }
    }
    pub fn reconfigure(&mut self, o: DevptsOptions) {
        self.options = o;
        self.fixed[1].mode = NULL | o.ptmxmode;
    }
    pub fn node(&self, id: usize) -> Node<'_> {
        let (name, i): (&[u8], _) = match index(id) {
            0 => (b"/dev/pts", self.fixed[0]),
            1 => (b"/dev/pts/ptmx", self.fixed[1]),
            _ => {
                let e = &self.slaves[&index(id)];
                (&e.name, e.inode)
            }
        };
        Node {
            name,
            mode: i.mode,
            uid: i.uid,
            gid: i.gid,
            time: 0,
            data: b"",
        }
    }
    pub fn attributes(&mut self, id: usize, inode: Inode) {
        match index(id) {
            i @ 0..=1 => self.fixed[i] = inode,
            _ => self.slaves.get_mut(&index(id)).unwrap().inode = inode,
        }
    }
    pub fn ino(&self, id: usize) -> u64 {
        (index(id) + 1) as u64
    }
    pub fn stat(&self, id: usize, out: &mut [u8; 128]) {
        let offset = index(id) as u64;
        out[8..16].copy_from_slice(&self.ino(id).to_le_bytes());
        if offset >= 2 {
            let number = offset - 2;
            let dev = 0x8800 | (number & 255) | ((number & !255) << 12);
            out[32..40].copy_from_slice(&dev.to_le_bytes());
            if !self.slaves[&index(id)].visible() {
                out[20..24].fill(0);
            }
        }
    }
    pub fn child(&self, via: usize, name: &[u8]) -> Option<usize> {
        if name == b"ptmx" {
            return Some(via - index(via) + 1);
        }
        if name.is_empty()
            || name.len() > 4
            || name.len() > 1 && name[0] == b'0'
            || !name.iter().all(u8::is_ascii_digit)
        {
            return None;
        }
        let n = name
            .iter()
            .fold(0usize, |a, b| a * 10 + (b - b'0') as usize);
        let id = 2 + n;
        self.slaves
            .get(&id)?
            .visible()
            .then_some(via - index(via) + id)
    }
    pub fn next(&self, via: usize, pos: u64) -> Option<(usize, &[u8], u64)> {
        let start = (pos - 2) as usize;
        self.slaves.range(start..).find_map(|(&id, e)| {
            e.visible()
                .then(|| (via - index(via) + id, &e.name[9..], id as u64 + 3))
        })
    }
    pub(super) fn slave(&self, id: usize) -> Result<Rc<Pair>, u32> {
        self.slaves
            .get(&index(id))
            .and_then(|e| e.pair.upgrade())
            .filter(|p| p.alive.get())
            .ok_or(5)
    }
    pub(super) fn is_ptmx(&self, id: usize) -> bool {
        index(id) == 1
    }
    pub(super) fn allocate(&mut self, via: usize, pin: Rc<()>) -> Result<Rc<Pair>, u32> {
        let o = self.options;
        // Retain an unlinked inode until the last slave or path reference
        // disappears. fstat on it must never observe a replacement pair.
        self.slaves.retain(|_, e| e.pair.strong_count() != 0);
        if self.slaves.len() >= o.max as usize {
            return Err(28);
        }
        if crate::arena::metadata_room() < 32768 {
            return Err(12);
        }
        let first = 2;
        let id = self
            .slaves
            .keys()
            .zip(first..)
            .find_map(|(&key, want)| (key != want).then_some(want))
            .unwrap_or(first + self.slaves.len());
        let number = (id - first) as u32;
        let mut inode = process::permission::new_inode(NULL | o.mode, false, None);
        inode.uid = o.uid.unwrap_or(inode.uid);
        inode.gid = o.gid.unwrap_or(inode.gid);
        let pair = Rc::new(Pair::new(via - index(via) + id, number, pin));
        self.slaves.insert(
            id,
            Entry {
                name: alloc::format!("/dev/pts/{number}").into_bytes(),
                inode,
                pair: Rc::downgrade(&pair),
            },
        );
        Ok(pair)
    }
}
