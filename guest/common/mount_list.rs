// SPDX-License-Identifier: GPL-3.0-or-later
//! Current Guest mount namespace. Build a snapshot on the first read, using
//! the same device and attachment numbers as statx and fdinfo.
use super::*;
use alloc::format;

fn escape(out: &mut Vec<u8>, path: &[u8]) {
    for &b in path {
        match b {
            b' ' => out.extend_from_slice(b"\\040"),
            b'\t' => out.extend_from_slice(b"\\011"),
            b'\n' => out.extend_from_slice(b"\\012"),
            b'\\' => out.extend_from_slice(b"\\134"),
            _ => out.push(b),
        }
    }
}

struct Entry<'a> {
    id: u64,
    parent: u64,
    device: u64,
    root: &'a [u8],
    path: &'a [u8],
    kind: &'a [u8],
    flags: u64,
    readonly: bool,
    state: &'a State,
}

impl Entry<'_> {
    fn emit(self, out: &mut Vec<u8>, info: bool) {
        if info {
            out.extend_from_slice(
                format!("{} {} 0:{} ", self.id, self.parent, self.device).as_bytes(),
            );
            escape(out, self.root);
        } else {
            out.extend_from_slice(self.kind);
        }
        out.push(b' ');
        escape(out, self.path);
        if !info {
            out.push(b' ');
            out.extend_from_slice(self.kind);
        }
        out.extend_from_slice(if self.readonly || self.flags & MS_RDONLY != 0 {
            b" ro"
        } else {
            b" rw"
        });
        for (bit, name) in [
            (MS_NOSUID, ",nosuid"),
            (MS_NODEV, ",nodev"),
            (MS_NOEXEC, ",noexec"),
            (MS_NOSYMFOLLOW, ",nosymfollow"),
            (MS_NOATIME, ",noatime"),
            (MS_NODIRATIME, ",nodiratime"),
            (MS_RELATIME, ",relatime"),
        ] {
            if self.flags & bit != 0 {
                out.extend_from_slice(name.as_bytes());
            }
        }
        if info {
            if let Some(group) = self.state.shared {
                out.extend_from_slice(format!(" shared:{group}").as_bytes());
            }
            if let Some(group) = self.state.master {
                out.extend_from_slice(format!(" master:{group}").as_bytes());
            }
            if self.state.unbindable {
                out.extend_from_slice(b" unbindable");
            }
            out.extend_from_slice(b" - ");
            out.extend_from_slice(self.kind);
            out.push(b' ');
            out.extend_from_slice(self.kind);
            out.extend_from_slice(if self.readonly { b" ro\n" } else { b" rw\n" });
        } else {
            out.extend_from_slice(b" 0 0\n");
        }
    }
}

impl Root {
    fn source_path(&self, m: &Mount, id: usize) -> Result<Vec<u8>, u32> {
        if m.first == 0 {
            Ok(b"/".to_vec())
        } else if m.tree.device == ARCHIVE {
            Ok(self.node(id).name.to_vec())
        } else if m.tree.device == STORE {
            self.store_relative(id, 0)
        } else if let Some(ram) = self.ram(id) {
            ram.relative(id, 0)
        } else if m.tree.magic == cgroup::MAGIC {
            self.3.domains.relative(id, 0)
        } else {
            let path = self.node(id).name;
            Ok(path
                .strip_prefix(m.tree.nodes[0].name)
                .ok_or(2u32)?
                .to_vec())
        }
    }

    fn parent_mount(&self, id: usize) -> u64 {
        if let Some(m) = self.mounted(id) {
            m.serial
        } else if self.writable_dir(id) {
            2
        } else if self.3.builtin_proc
            && (self.node(id).name == b"/proc" || self.node(id).name.starts_with(b"/proc/"))
        {
            11
        } else {
            1
        }
    }

    pub(crate) fn mount_list(&self, info: bool, root: usize) -> Result<Vec<u8>, u32> {
        let mut out = Vec::new();
        if self.namespace_root() == 0 {
            let launch = &self.3.views[&self.3.current].launch;
            if root == 0 {
                Entry {
                    id: 1,
                    parent: 1,
                    device: 1,
                    root: b"/",
                    path: b"/",
                    kind: b"trames",
                    flags: MS_NOSUID,
                    readonly: true,
                    state: &launch[0],
                }
                .emit(&mut out, info);
            }
            if let Some(volume) = &self.1 {
                if let Some(path) = self.relative_path(volume.dir, root)? {
                    Entry {
                        id: 2,
                        parent: 1,
                        device: 2,
                        root: b"/",
                        path: &path,
                        kind: b"trames",
                        flags: volume.flags,
                        readonly: volume.flags & MS_RDONLY != 0,
                        state: &launch[1],
                    }
                    .emit(&mut out, info);
                }
            }
            if self.3.builtin_proc {
                if let Some(path) = self.relative_path(self.find(b"/proc")?, root)? {
                    Entry {
                        id: 11,
                        parent: 1,
                        device: 11,
                        root: b"/",
                        path: &path,
                        kind: b"proc",
                        flags: MS_NOSUID | MS_NODEV | MS_NOEXEC,
                        readonly: false,
                        state: &launch[2],
                    }
                    .emit(&mut out, info);
                }
            }
        }
        // A detached subtree retains internal edges while an open file
        // pins it. None of those edges are visible to the namespace.
        for (i, item) in self.3.slots.iter().enumerate() {
            let Some(m) = item else { continue };
            if i == SHMEM || !self.3.local(i) {
                continue;
            }
            let covered = m.covered.ok_or(2u32)?;
            let id = base(i) + m.first;
            let Some(path) = self.relative_path(id, root)? else {
                continue;
            };
            Entry {
                id: m.serial,
                parent: if covered == TOP {
                    m.serial
                } else {
                    self.parent_mount(covered)
                },
                device: m.tree.device,
                root: &self.source_path(m, id)?,
                path: &path,
                kind: m.tree.kind(),
                flags: m.flags,
                readonly: m.tree.device == ARCHIVE || self.ram_root(id).is_some_and(|r| r.readonly),
                state: &m.state,
            }
            .emit(&mut out, info);
        }
        Ok(out)
    }
}
