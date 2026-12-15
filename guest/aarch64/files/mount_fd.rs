// SPDX-License-Identifier: GPL-3.0-or-later
//! Descriptor mount API. The context survives dup, fork and descriptor
//! transfer. Only move_mount publishes the detached root in the namespace.
use super::*;
use crate::root::Tree;
use alloc::{boxed::Box, vec::Vec};
use trames_kernel::files::{mount::*, permission::Inode};

const EMPTY: u32 = 0x1000;
const RECURSIVE: u32 = 0x8000;
const NOFOLLOW_PATH: u32 = 0x100;
const NO_AUTOMOUNT: u32 = 0x800;

#[derive(Clone, Copy)]
enum Phase {
    Failed,
    Parameters,
    Created(usize),
    Reconfigure(usize),
}
pub(super) struct Context {
    kind: &'static [u8],
    owner: Inode,
    phase: Phase,
    hold: Option<Rc<()>>,
    readonly: Option<bool>,
    source: bool,
    data: Vec<u8>,
}

impl Context {
    fn parameter(&mut self, key: &[u8], value: Option<&[u8]>) -> Result<(), u32> {
        match (key, value) {
            (b"ro" | b"rw", None) => {
                self.readonly = Some(key == b"ro");
                return Ok(());
            }
            (b"source", Some(_)) if !self.source && matches!(self.phase, Phase::Parameters) => {
                self.source = true;
                return Ok(());
            }
            (_, None) if self.kind == b"cgroup2" => {}
            (b"newinstance", None) if self.kind == b"devpts" => {}
            (_, Some(v)) if !v.is_empty() && !v.contains(&b',') => {}
            _ => return Err(22),
        }
        if key.is_empty() || key.iter().any(|b| matches!(b, b',' | b'=')) {
            return Err(22);
        }
        let mut option = key.to_vec();
        if let Some(v) = value {
            option.push(b'=');
            option.extend_from_slice(v);
        }
        Tree::new(self.kind, &option, self.owner).map_err(|e| if e == 95 { 22 } else { e })?;
        // Repeated settings replace the previous spelling. Keep a single
        // bounded option page, including aliases for the tmpfs byte limit.
        let mut next = Vec::new();
        for old in self.data.split(|b| *b == b',') {
            let name = old.split(|b| *b == b'=').next().unwrap();
            if name.is_empty()
                || name == key
                || matches!(name, b"size" | b"nr_blocks") && matches!(key, b"size" | b"nr_blocks")
            {
                continue;
            }
            next.extend_from_slice(old);
            next.push(b',');
        }
        if next.len() + option.len() >= MAX_PATH {
            return Err(7);
        }
        next.extend_from_slice(&option);
        self.data = next;
        Ok(())
    }
    fn configure(&mut self, files: &mut Files, a: [u64; 6]) -> ResultCode {
        let cmd = a[1] as u32;
        match (self.phase, cmd) {
            (Phase::Failed, _)
            | (Phase::Created(_), _)
            | (Phase::Parameters, 7)
            | (Phase::Reconfigure(_), 6 | 8) => return Err(16),
            (Phase::Parameters, 6 | 8) => {
                let tree = Tree::new(self.kind, &self.data, self.owner)?;
                let id = files.root.detached_tree(tree, None, 0)?;
                if files.root.ram_root(id).is_some() && self.readonly == Some(true) {
                    files.root.reconfigure(id, &[], self.readonly)?;
                }
                self.hold = Some(files.root.mounted(id).unwrap().context.clone());
                self.phase = Phase::Created(id);
            }
            (Phase::Reconfigure(id), 7) => {
                // The command commits once. A failed transition must be
                // retried with a new fspick, even after writers disappear.
                self.phase = Phase::Failed;
                if self.readonly == Some(true) {
                    let m = files.root.mounted(id).unwrap();
                    if m.flags & MS_RDONLY == 0 {
                        if m.writers_active() {
                            return Err(16);
                        }
                        check_writers(&files.root, m.serial)?;
                    }
                }
                files.root.reconfigure(id, &self.data, self.readonly)?;
                if files.root.visible_mount(id) {
                    files.root.mount_events().wake();
                }
                self.phase = Phase::Reconfigure(id);
                self.data.clear();
                self.readonly = None;
            }
            _ => {
                let mut buf = [0; MAX_PATH];
                let key = path(a[2], &mut buf)?.to_vec();
                let value = if cmd == 1 {
                    Some(path(a[3], &mut buf)?)
                } else {
                    None
                };
                self.parameter(&key, value)?;
            }
        }
        Ok(0)
    }
    fn mount(&mut self, files: &mut Files, a: [u64; 6]) -> ResultCode {
        let flags = a[1] as u32;
        let attrs = fsmount_flags(flags, a[2] as u32).map_err(|e| e.0)?;
        let id = match self.phase {
            Phase::Parameters => return Err(22),
            Phase::Reconfigure(_) | Phase::Failed => return Err(16),
            Phase::Created(id) => id,
        };
        files.root.change_mounts(
            id,
            false,
            Attributes {
                set: attrs
                    | if files.root.domain(id) && self.readonly == Some(true) {
                        MS_RDONLY
                    } else {
                        0
                    },
                clear: ATTRS,
                propagation: 0,
                idmap: false,
            },
            check_writers,
        )?;
        // As on Linux, descriptor exhaustion consumes the creation.
        self.phase = Phase::Reconfigure(id);
        self.data.clear();
        self.readonly = None;
        let fd = files.mount_number()?;
        Ok(files.tree_fd(fd, id, flags != 0))
    }
}

fn check_writers(root: &Root, serial: u64) -> Result<(), u32> {
    if memory::has_shared_writer(
        |d| matches!(d.object,Object::Node(id) if root.mounted(id).is_some_and(|m|m.serial==serial)),
    ) {
        return Err(16);
    }
    Ok(())
}

impl Files {
    fn mount_number(&self) -> Result<u32, u32> {
        crate::files::sysctl::admit(1)?;
        self.table.available(0, process::nofile()).ok_or(24)
    }
    fn tree_fd(&mut self, fd: u32, id: usize, cloexec: bool) -> u64 {
        let flags = O_PATH | if cloexec { O_CLOEXEC } else { 0 };
        let slot = self.node_slot(id, flags, None);
        self.table.insert(fd, slot);
        fd.into()
    }
    fn context_fd(
        &mut self,
        kind: &'static [u8],
        pick: Option<usize>,
        cloexec: bool,
    ) -> ResultCode {
        let fd = self.mount_number()?;
        let ctx = Context {
            kind,
            owner: process::permission::new_inode(0, true, None),
            phase: pick.map_or(Phase::Parameters, Phase::Reconfigure),
            hold: pick.map(|id| self.root.mounted(id).unwrap().context.clone()),
            readonly: None,
            source: false,
            data: Vec::new(),
        };
        let slot = Slot::new(
            Object::Fs(Box::new(RefCell::new(ctx))),
            if cloexec { O_CLOEXEC } else { 0 },
        );
        self.table.insert(fd, slot);
        Ok(fd.into())
    }
    fn mount_attribute(&mut self, a: [u64; 6]) -> ResultCode {
        let flags = a[2] as u32;
        if flags & !(NOFOLLOW_PATH | NO_AUTOMOUNT | EMPTY | RECURSIVE) != 0 || a[4] < 32 {
            return Err(22);
        }
        if a[4] > 4096 {
            return Err(7);
        }
        let mut bytes = [0; 4096];
        memory::read(a[3], &mut bytes[..a[4] as usize])?;
        if bytes[32..].iter().any(|&v| v != 0) {
            return Err(7);
        }
        let word = |i| u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        let attrs = Attributes::decode(word(0), word(8), word(16)).map_err(|e| e.0)?;
        if attrs.is_empty() {
            return Ok(0);
        }
        // User namespace descriptors are not available in this profile.
        if attrs.idmap {
            return Err(95);
        }
        let id = self.lookup(
            a[0] as u32,
            a[1],
            flags & NOFOLLOW_PATH == 0,
            flags & EMPTY != 0,
        )?;
        self.root
            .change_mounts(id, flags & RECURSIVE != 0, attrs, check_writers)?;
        if self.root.visible_mount(id) {
            self.root.mount_events().wake();
        }
        Ok(0)
    }
    pub(super) fn mount_fd(&mut self, n: u32, a: [u64; 6]) -> ResultCode {
        let fd = a[0] as u32;
        let flags = a[2] as u32;
        if (n != 428 || flags & 1 != 0) && !process::sys_admin() {
            return Err(1);
        }
        match n {
            428 => {
                if flags & !(1 | O_CLOEXEC | NOFOLLOW_PATH | NO_AUTOMOUNT | EMPTY | RECURSIVE) != 0
                    || flags & RECURSIVE != 0 && flags & 1 == 0
                {
                    return Err(22);
                }
                let id = self.lookup(fd, a[1], flags & NOFOLLOW_PATH == 0, flags & EMPTY != 0)?;
                let number = self.mount_number()?;
                if flags & 1 == 0 {
                    let (id, end) = if self.root.node(id).kind() == NULL {
                        self.pty_open(id, O_PATH)?
                    } else {
                        (id, None)
                    };
                    let mut slot = self.node_slot(id, O_PATH | (flags & O_CLOEXEC), end);
                    if slot.open.retired.is_some() {
                        self.hub.open(&self.root, &mut slot);
                    }
                    self.table.insert(number, slot);
                    return Ok(number.into());
                }
                let copy = self.root.clone_tree(id, flags & RECURSIVE != 0)?;
                Ok(self.tree_fd(number, copy, flags & O_CLOEXEC != 0))
            }
            429 => {
                let f = a[4] as u32;
                if f & !0x77 != 0 {
                    return Err(22);
                }
                let src = self.lookup(fd, a[1], f & 1 != 0, f & 4 != 0)?;
                let dst = self.lookup(flags, a[3], f & 0x10 != 0, f & 0x40 != 0)?;
                self.root.move_tree(src, dst)?;
                if self.root.visible_mount(src) {
                    self.root.mount_events().wake();
                }
                Ok(0)
            }
            430 => {
                let f = a[1] as u32;
                if f & !1 != 0 {
                    return Err(22);
                }
                let mut buf = [0; MAX_PATH];
                let kind = path(a[0], &mut buf)?;
                let tree = Tree::new(kind, &[], process::permission::new_inode(0, true, None))?;
                self.context_fd(tree.kind(), None, f != 0)
            }
            431 | 432 => {
                if n == 431 && !valid_config(fd, a[1] as u32, a[2], a[3], a[4] as i32) {
                    return Err(22);
                }
                let open = self.slot(fd)?.open.clone();
                let Object::Fs(cell) = &open.object else {
                    return Err(22);
                };
                let mut context = cell.borrow_mut();
                if n == 431 {
                    context.configure(self, a)
                } else {
                    context.mount(self, a)
                }
            }
            433 => {
                if flags & !15 != 0 {
                    return Err(22);
                }
                let id = self.lookup(fd, a[1], flags & 2 == 0, flags & 8 != 0)?;
                let m = self
                    .root
                    .mounted(id)
                    .filter(|m| m.is_root(id))
                    .ok_or(22u32)?;
                self.context_fd(m.tree.kind(), Some(id), flags & 1 != 0)
            }
            442 => self.mount_attribute(a),
            _ => unreachable!(),
        }
    }
}
