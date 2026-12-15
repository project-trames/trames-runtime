// SPDX-License-Identifier: GPL-3.0-or-later
//! fstat, newfstatat and statx select the same live object and attributes.
use super::*;
use trames_kernel::files::statx;

type Attributes = ([u8; 128], Option<usize>);
impl Files {
    pub(super) fn slot_stat(&self, slot: &Slot) -> Result<[u8; 128], u32> {
        self.description_stat(&slot.open)
    }
    fn description_stat(&self, open: &Description) -> Result<[u8; 128], u32> {
        Ok(match &open.object {
            Object::Info(info) => info.stat(),
            Object::Pid(h) => h.0.stat(),
            Object::Pipe(end) => end.stat(),
            Object::Socket(s) => s.stat(),
            Object::Fs(_)
            | Object::Event(_)
            | Object::Watch(_)
            | Object::Epoll(_)
            | Object::Ring(_) => event::stat(),
            Object::Stream(channel) => {
                let mut out = stream_stat(*channel);
                self.streams[*channel as usize].fill(&mut out);
                out
            }
            Object::Node(id) => {
                let mut bytes = self.node_stat(*id, open.control.as_ref().map(|c| c.owner))?;
                if let Some(ref c) = open.control {
                    bytes[8..16].copy_from_slice(&c.inode.to_le_bytes());
                    if self.root.group_check(*id, c.inode).is_err() {
                        bytes[20..24].fill(0)
                    }
                }
                bytes
            }
        })
    }

    pub(super) fn stat_object(
        &self,
        open: Option<&Description>,
        cwd: usize,
    ) -> Result<Attributes, u32> {
        let Some(open) = open else {
            return Ok((self.node_stat(cwd, None)?, Some(cwd)));
        };
        let node = match &open.object {
            Object::Info(info) => Some(info.dir),
            Object::Node(id) => Some(*id),
            _ => None,
        };
        Ok((self.description_stat(open)?, node))
    }
    pub(super) fn stat_leaf(&self, leaf: Leaf) -> Result<Attributes, u32> {
        match leaf {
            Leaf::Node(id) => Ok((self.node_stat(id, None)?, Some(id))),
            Leaf::Info(info) => Ok((info.stat(), Some(info.dir))),
            Leaf::Missing(..) => Err(2),
        }
    }
    pub(super) fn stat_name(
        &self,
        base: usize,
        open: Option<&Description>,
        name: &[u8],
        flags: u32,
        mask: u32,
    ) -> Result<[u8; 256], u32> {
        if !statx::valid(flags, mask) {
            return Err(22);
        }
        let attributes = if name.is_empty() && flags & 0x1000 != 0 {
            self.stat_object(open, base)?
        } else {
            let dir = if let Some(open) = open {
                self.open_base(open)?
            } else {
                base
            };
            self.stat_leaf(self.leaf(dir, name, flags & 0x100 == 0, process::check_execute)?)?
        };
        Ok(self.extended_stat(attributes, mask))
    }
    pub(super) fn extended_stat(&self, (bytes, node): Attributes, mask: u32) -> [u8; 256] {
        // Bind aliases share a device, but each attachment has its own ID.
        let mount = node.map_or_else(
            || u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            |id| self.mount_id(id),
        );
        let unique = (node.is_some() || mount == fdinfo::DEVICE).then_some((1 << 31) + mount);
        let root = node.is_some_and(|id| {
            if self.root.mounted(id).is_some() {
                // Generated proc leaves borrow their parent for mount selection.
                return self.root.mount_root(id)
                    && self.root.node(id).kind()
                        == (u32::from_le_bytes(bytes[16..20].try_into().unwrap()) & 0o170000);
            }
            id == 0
                || self.root.node(id).name == b"/proc"
                || self.root.writable_dir(id) && !self.root.writable(id)
        });
        statx::encode(&bytes, mask, mount, unique, root)
    }
    fn node_stat(&self, id: usize, opener: Option<u32>) -> Result<[u8; 128], u32> {
        let mut bytes = stat(
            self.device(id),
            self.root.number(id),
            self.root.links(id)?,
            self.root.task_node(id, opener),
            self.root.length(id) as u64,
        );
        self.root.stat_times(id, &mut bytes);
        if let Some(pts) = self.root.pts(id) {
            pts.stat(id, &mut bytes);
        }
        if let Some(r) = self.root.ram(id) {
            bytes[64..72].copy_from_slice(&((r.allocated(id) / 512) as u64).to_le_bytes());
        }
        Ok(bytes)
    }
}

// Canonical 128-byte stat layout shared with the Hosted file layer, with stable mount-local inode numbers.
fn stat(device: u64, number: u64, links: u32, node: Node<'_>, size: u64) -> [u8; 128] {
    let mut bytes = [0; 128];
    bytes[..8].copy_from_slice(&device.to_le_bytes());
    bytes[8..16].copy_from_slice(&number.to_le_bytes());
    bytes[16..20].copy_from_slice(&node.mode.to_le_bytes());
    bytes[20..24].copy_from_slice(&links.to_le_bytes());
    bytes[24..28].copy_from_slice(&node.uid.to_le_bytes());
    bytes[28..32].copy_from_slice(&node.gid.to_le_bytes());
    if node.kind() == NULL {
        let dev: u64 = match node.name {
            b"/dev/random" => 0x108,
            b"/dev/urandom" => 0x109,
            b"/dev/tty" => 0x500,
            b"/dev/console" => 0x501,
            b"/dev/ptmx" | b"/dev/pts/ptmx" => 0x502,
            _ => 0x103,
        };
        bytes[32..40].copy_from_slice(&dev.to_le_bytes())
    }
    bytes[48..56].copy_from_slice(&size.to_le_bytes());
    bytes[56..60].copy_from_slice(&4096u32.to_le_bytes());
    bytes[64..72].copy_from_slice(&size.div_ceil(512).to_le_bytes());
    for i in [72, 88, 104] {
        bytes[i..i + 8].copy_from_slice(&node.time.to_le_bytes())
    }
    bytes
}
