// SPDX-License-Identifier: GPL-3.0-or-later
//! Describe the requested VMAs, independently of residency, dirty tracking
//! and temporary read-only translations for copy on write.
use super::*;
use trames_execution::memory::maps::Record;

pub(crate) fn bind_image(files: crate::files::ExecFiles) {
    with_map(|m| {
        // Publish one interval per actual ELF run. Page descriptors retain
        // only the data needed to resolve image faults and provenance.
        for (first, end) in m.dense_runs() {
            let page = &m.pages[first];
            let change = match page.origin {
                Origin::Program | Origin::Interpreter => Change::Backed(page.rights),
                _ => Change::Anonymous(page.rights),
            };
            sparse::image(address(first)..address(end), change);
        }
        m.image = Some(files);
    });
}

// proc_maps_open pins an address-space identity, never a reusable PID or
// bank by itself. A vfork child initially selects its parent's identity.
pub(crate) struct Maps {
    space: Option<(usize, u64)>,
    row: usize,
    auxv: bool,
    pin: alloc::rc::Weak<()>,
}

impl Maps {
    pub(crate) fn open(
        bank: Option<usize>,
        row: usize,
        auxv: bool,
        pin: alloc::rc::Weak<()>,
    ) -> Self {
        // SAFETY: the scheduler selected a live address space on the only
        // dynamic CPU. No reference is kept across the return to userspace.
        let space = bank.map(|id| (id, unsafe { (*metadata(id)).generation }));
        Self {
            space,
            row,
            auxv,
            pin,
        }
    }

    pub(crate) fn read(&self, root: &Root) -> Result<Vec<u8>, u32> {
        // An unreaped zombie or a replaced mm is at EOF. A reaped PID
        // is ESRCH even after another process has reused its bank.
        if !root.maps_alive(self.row, &self.pin) {
            return Err(3);
        }
        let Some((bank, generation)) = self.space else {
            return Ok(Vec::new());
        };
        // An open maps descriptor can outlive the final mm reference
        // while a zombie still owns the proc row. Never follow a freed run.
        if !spaces::exists(bank) {
            return Ok(Vec::new());
        }
        // SAFETY: no concurrent edits, scheduling, provider I/O or access
        // to user buffers until the entire metadata walk has returned.
        let map = unsafe { &*metadata(bank) };
        let mut out = Vec::new();
        if map.generation != generation || map.image.is_none() {
            return Ok(out);
        }
        if self.auxv {
            out.try_reserve(map.aux_len).map_err(|_| 12u32)?;
            out.extend_from_slice(&map.aux[..map.aux_len]);
            return Ok(out);
        }
        let mut anonymous = |start, end, rights, label: &[u8]| {
            Record {
                start,
                end,
                rights,
                shared: false,
                offset: 0,
                device: 0,
                inode: 0,
                label,
                anon_name: None,
            }
            .append(&mut out)
            .map_err(|_| 12u32)
        };
        // The signal return page is executable by EL0. Do not expose any
        // supervisor mappings, guard pages or the identity-mapped archive.
        anonymous(
            0x1d0000,
            0x1d1000,
            Permissions {
                read: true,
                write: false,
                execute: true,
            },
            b"",
        )?;
        for (first, end) in map.dense_runs() {
            let p = &map.pages[first];
            let mut row = Record {
                start: address(first),
                end: address(end),
                rights: Permissions {
                    read: p.rights.read && !p.write_only,
                    ..p.rights
                },
                shared: p.sharing != Sharing::Private,
                offset: p.offset,
                device: 0,
                inode: 0,
                label: b"",
                anon_name: None,
            };
            let image = map.image.as_ref().unwrap();
            let open = match p.origin {
                Origin::Vacant => unreachable!(),
                Origin::Program => Some(&image.0),
                Origin::Interpreter => image.1.as_ref(),
                Origin::File => p.open.as_ref(),
                Origin::Ring => {
                    ring_label(&mut row);
                    None
                }
                Origin::Heap => {
                    row.label = b"[heap]";
                    None
                }
                Origin::Anonymous => {
                    if row.shared {
                        let r = map.shmem.get(row.start).unwrap();
                        shared_label(&mut row, r.object().unwrap());
                    }
                    None
                }
            };
            let label;
            if let Some(file) = open {
                let id = file.image_path(root);
                row.device = root.device(id);
                row.inode = root.number(id);
                label = root.file_label(id)?;
                row.label = label.as_ref();
            }
            map.append(row, &mut out)?;
        }
        sparse::visit(bank, |range, rights, backing, stack| {
            let mut row = Record {
                start: range.start,
                end: range.end,
                rights,
                shared: false,
                offset: 0,
                device: 0,
                inode: 0,
                label: b"",
                anon_name: None,
            };
            if stack {
                row.label = b"[stack]";
            }
            let label;
            if let Some(region) = backing {
                row.offset = region.offset(row.start);
                row.shared = region.sharing != Sharing::Private;
                if region.ring() {
                    ring_label(&mut row);
                } else if let Some(file) = &region.open {
                    let id = file.image_path(root);
                    row.device = root.device(id);
                    row.inode = root.number(id);
                    label = root.file_label(id)?;
                    row.label = label.as_ref();
                } else {
                    shared_label(&mut row, region.object().unwrap());
                }
            }
            map.append(row, &mut out)
        })?;
        Ok(out)
    }
}

fn ring_label(row: &mut Record<'_>) {
    row.device = 9;
    row.label = b"anon_inode:[io_uring]";
}

fn shared_label(row: &mut Record<'_>, object: &shmem::Object) {
    // The internal shmem device is shared with memfd. Ramfs inode
    // numbers have bit 63 set, anonymous mapping serials start at one.
    row.device = 16;
    row.inode = object.inode;
    row.label = b"/dev/zero (deleted)";
}

impl Map {
    fn append<'a>(&'a self, mut row: Record<'a>, out: &mut Vec<u8>) -> Result<(), u32> {
        let Some(names) = &self.names else {
            return row.append(out).map_err(|_| 12);
        };
        let end = row.end;
        let original = row.label;
        while row.start < end {
            (row.end, row.anon_name) = names.piece(row.start, end);
            row.label = if row.anon_name.is_some() {
                if row.shared {
                    b"[anon_shmem:"
                } else {
                    b"[anon:"
                }
            } else {
                original
            };
            row.append(out).map_err(|_| 12u32)?;
            if row.shared {
                row.offset += row.end - row.start;
            }
            row.start = row.end;
        }
        Ok(())
    }
}

impl Map {
    fn dense_runs(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        let mut pages = self
            .touched
            .indices()
            .filter(|&i| self.pages[i].origin != Origin::Vacant)
            .peekable();
        core::iter::from_fn(move || {
            let first = pages.next()?;
            let p = &self.pages[first];
            let mut end = first + 1;
            while pages
                .next_if(|&i| {
                    i == end && p.continues(&self.pages[i], (i - first) as u64 * PAGE_SIZE)
                })
                .is_some()
            {
                end += 1;
            }
            Some((first, end))
        })
    }
}

impl Page {
    fn continues(&self, next: &Self, delta: u64) -> bool {
        if self.rights != next.rights
            || self.write_only != next.write_only
            || self.sharing != next.sharing
            || self.origin != next.origin
        {
            return false;
        }
        match self.origin {
            Origin::Vacant => false,
            Origin::Ring => self.offset + delta == next.offset,
            Origin::Anonymous if self.sharing == Sharing::Writable => {
                self.offset + delta == next.offset
            }
            Origin::Anonymous | Origin::Heap => true,
            Origin::Program | Origin::Interpreter => self.offset + delta == next.offset,
            Origin::File => {
                self.offset + delta == next.offset
                    && Rc::ptr_eq(self.open.as_ref().unwrap(), next.open.as_ref().unwrap())
            }
        }
    }
}
