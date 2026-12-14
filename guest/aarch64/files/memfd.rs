// SPDX-License-Identifier: GPL-3.0-or-later
//! Anonymous shmem uses the regular inode, mapping and OFD lifetime.
//! No directory entry, store grant or host descriptor is constructed.
use super::{
    file_now, memory, path, process, Files, Object, ResultCode, FILE, O_CLOEXEC, O_LARGEFILE,
};
use trames_kernel::files::memfd;

impl Files {
    pub(super) fn memfd_create(&mut self, addr: u64, flags: u32) -> ResultCode {
        memfd::validate_flags(flags).map_err(|e| e.0)?;
        let mut bytes = [0; memfd::NAME_MAX + 1];
        let name = path(addr, &mut bytes).map_err(|e| if e == 36 { 22 } else { e })?;
        crate::files::sysctl::admit(1)?;
        let fd = self.table.available(0, process::nofile()).ok_or(24u32)?;
        let (mode, seals) = memfd::initial(flags);
        let inode = process::permission::new_inode(mode, false, None);
        let root = self.root.shmem(inode)?;
        let id = self
            .root
            .ram_mut(root)?
            .anonymous(inode, name, seals, file_now())?;
        // Pin the orphan before any other allocation can trigger a reap.
        let close = if flags & memfd::CLOEXEC != 0 {
            O_CLOEXEC
        } else {
            0
        };
        let mut slot = self.node_slot(id, 2 | O_LARGEFILE | close, None);
        self.hub.anonymous(&self.root, &mut slot);
        self.table.insert(fd, slot);
        Ok(fd.into())
    }

    pub(super) fn seals(&mut self, fd: u32, add: Option<u32>) -> ResultCode {
        let open = &self.slot(fd)?.open;
        if open.flags.path_only() {
            return Err(9);
        }
        let Object::Node(id) = open.object else {
            return Err(22);
        };
        if self.root.node(id).kind() != FILE {
            return Err(22);
        }
        let current = self.root.ram(id).ok_or(22u32)?.seals(id);
        let Some(add) = add else {
            return Ok(current.into());
        };
        let next = memfd::addition(
            current,
            add,
            matches!(open.flags.get() & 3, 1 | 2),
            self.root.node(id).mode,
        )
        .map_err(|e| e.0)?;
        // A write-capable shared VMA retains VM_MAYWRITE across mprotect,
        // fork and close. FUTURE_WRITE alone leaves these mappings intact.
        if next & !current & memfd::WRITE != 0 {
            let ino = self.root.number(id);
            if memory::has_shared_writer(|d| {
                matches!(d.object, Object::Node(other)
                if self.root.number(other) == ino)
            }) {
                return Err(16);
            }
        }
        self.root.ram_mut(id)?.seal(id, next);
        Ok(0)
    }
}
