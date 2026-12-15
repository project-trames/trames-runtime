// SPDX-License-Identifier: GPL-3.0-or-later
//! The mount descriptor selects the live filesystem. A copied handle
//! neither pins a name nor retains the access rights of its issuer.
use super::*;
use trames_kernel::files::{
    handle::{self, Format},
    permission::DAC_READ_SEARCH,
};

/// Check the anchor before faulting in a second page of opaque bytes.
/// No file-table borrow survives a wait. Decode rechecks on resumption.
pub(crate) fn can_import(fd: u32) -> bool {
    FILES.0.borrow().as_ref().unwrap().handle_anchor(fd).is_ok()
}

/// The target may disappear or move while the output faults. Retain the
/// selected identity and mount only, never a borrowed path or a file pin.
pub(super) struct Export {
    dst: u64,
    mount: u64,
    id: u64,
    unique: bool,
    bytes: [u8; 20],
}

impl Export {
    pub(super) fn copy(&self, root: &Root) -> wait::Progress {
        use wait::Progress::{Page, Ready};
        let cold = memory::has_cold();
        if cold {
            if let Some(page) = vectors::pending_range(root, self.dst, 8, false) {
                return Page(page);
            }
        }
        let mut header = [0; 8];
        if let Err(e) = memory::read(self.dst, &mut header) {
            return Ready(Err(e));
        }
        let capacity = u32::from_le_bytes(header[..4].try_into().unwrap());
        let mut out = self.bytes;
        let len = match handle::output(&mut out, capacity) {
            Ok(len) => len,
            Err(e) => return Ready(Err(e)),
        };
        let size = if self.unique { 8 } else { 4 };
        if cold {
            if let Some(page) = vectors::pending_range(root, self.mount, size, true)
                .or_else(|| vectors::pending_range(root, self.dst, len, true))
            {
                return Page(page);
            }
        }
        // Linux publishes the mount ID first, including on EOVERFLOW.
        let id = self.id + if self.unique { 1 << 31 } else { 0 };
        let result = memory::store(self.mount, &id.to_le_bytes()[..size])
            .and_then(|_| memory::store(self.dst, &out[..len]));
        Ready(result.and(if len == 8 { Err(75) } else { Ok(0) }))
    }
}

impl Files {
    fn handle_anchor(&self, fd: u32) -> Result<Option<usize>, u32> {
        let id = if fd == CWD {
            Some(self.cwd)
        } else {
            // A path-only FD can be named with AT_EMPTY_PATH. Linux uses
            // the ordinary (non-O_PATH) fd lookup for the import anchor.
            let open = &self.slot(fd)?.open;
            if open.flags.path_only() {
                return Err(9);
            }
            match open.object {
                Object::Node(id) => Some(id),
                _ => None,
            }
        };
        if !process::has_cap(DAC_READ_SEARCH) {
            return Err(1);
        }
        Ok(id)
    }

    fn handle_format(&self, id: usize) -> Format {
        match self.root.mounted(id) {
            Some(m) if self.root.domain(id) || m.tree.magic == 0x62656572 => Format::Kernfs,
            Some(m) => m.ram.map_or(Format::Identity, |serial| {
                Format::Shmem(self.handle_generation ^ serial as u32)
            }),
            // The archive and provider have no persistent reverse lookup.
            _ => Format::Identity,
        }
    }

    fn handle_target(&self, fd: u32, at: u64, flags: u32) -> Result<(Format, u64, u64, bool), u32> {
        let synthetic = |bytes: [u8; 128], mount: Option<usize>| {
            let ino = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
            let dev = u64::from_le_bytes(bytes[..8].try_into().unwrap());
            (
                Format::Identity,
                ino,
                mount.map_or(dev, |id| self.mount_id(id)),
                false,
            )
        };
        let id = if at != 0 && empty_path(at, flags)? {
            if fd == CWD {
                self.cwd
            } else {
                let slot = self.slot(fd)?;
                match &slot.open.object {
                    Object::Node(id) => {
                        if let Some(c) = &slot.open.control {
                            self.root.group_check(*id, c.inode)?;
                        }
                        *id
                    }
                    Object::Info(i) => return Ok(synthetic(i.stat(), Some(i.dir))),
                    _ => return Ok(synthetic(self.slot_stat(slot)?, None)),
                }
            }
        } else {
            match self.lookup_leaf(fd, at, flags & handle::FOLLOW != 0)? {
                Leaf::Missing(..) => return Err(2),
                Leaf::Node(id) => id,
                Leaf::Info(i) => return Ok(synthetic(i.stat(), Some(i.dir))),
            }
        };
        Ok((
            self.handle_format(id),
            self.root.number(id),
            self.mount_id(id),
            self.root.node(id).kind() == DIR,
        ))
    }

    pub(super) fn name_handle(
        &self,
        [fd, at, dst, mount, flags, _]: [u64; 6],
    ) -> Result<Export, u32> {
        let flags = flags as u32;
        if !handle::valid(flags) {
            return Err(22);
        }
        let (format, ino, id, dir) = self.handle_target(fd as u32, at, flags)?;
        Ok(Export {
            dst,
            mount,
            id,
            unique: flags & handle::UNIQUE != 0,
            bytes: format
                .export(flags)?
                .encode(ino, flags & handle::CONNECT != 0, dir),
        })
    }

    pub(super) fn open_handle(
        &mut self,
        [fd, at, flags, ..]: [u64; 6],
    ) -> Result<pipe::Opened, u32> {
        let mut header = [0; 8];
        memory::read(at, &mut header)?;
        let header = u64::from_le_bytes(header);
        let len = handle::length(header)?;
        let anchor = self.handle_anchor(fd as u32)?;
        let mut payload = [0; handle::MAX];
        memory::read(at.checked_add(8).ok_or(14u32)?, &mut payload[..len])?;
        let anchor = anchor.ok_or(116u32)?;
        let key = self
            .handle_format(anchor)
            .decode((header >> 32) as u32, &payload[..len])?;
        let id = self
            .root
            .by_number(anchor, key.ino, key.connected)
            .ok_or(116u32)?;
        if key.directory && self.root.node(id).kind() != DIR {
            return Err(116);
        }
        crate::files::sysctl::admit(1)?;
        let n = self.table.available(0, process::nofile()).ok_or(24u32)?;
        let flags = OpenHow::legacy(flags as u32, 0).map_err(|_| 22u32)?.flags();
        if flags & open::TMPFILE_BIT != 0 {
            return Err(22);
        }
        if flags & O_CREAT != 0 && flags & 0x80 != 0 {
            return Err(17);
        }
        let opened = self.open_node(id, flags, false)?;
        self.finish_open(n, opened)
    }
}
