// SPDX-License-Identifier: GPL-3.0-or-later
//! Copy all caller-owned paths and vectors before replacing the mappings.
use super::{memory, path, process, Files, FILES, MAX_PATH};
use crate::exec::{Image, Stage, Start, MAX_ITEMS};
use alloc::{boxed::Box, vec, vec::Vec};
use trames_execution::Aarch64Abi;

fn vector(mut at: u64, bytes: &mut [u8], used: &mut usize, limit: usize) -> Result<usize, u32> {
    if at == 0 {
        return Ok(0);
    }
    for n in 0..=limit {
        let mut ptr = [0; 8];
        memory::read(at, &mut ptr)?;
        let string = u64::from_le_bytes(ptr);
        if string == 0 {
            return Ok(n);
        }
        if n == limit {
            return Err(7);
        }
        let len = path(string, &mut bytes[*used..])
            .map_err(|e| if e == 36 { 7 } else { e })?
            .len();
        *used += len + 1;
        at = at.checked_add(8).ok_or(14u32)?;
    }
    unreachable!()
}

pub(super) struct Pending {
    name: Vec<u8>,
    strings: Vec<u8>,
    argc: usize,
    envc: usize,
    entropy: [u8; 16],
    stage: Stage,
}

#[inline(never)]
pub fn execve(args: [u64; 6]) -> Result<Option<Start>, u32> {
    let mut name = vec![0; MAX_PATH];
    let len = path(args[0], &mut name)?.len();
    if len == 0 {
        return Err(2);
    }
    name.truncate(len);
    let mut strings = vec![0; 4096];
    let mut used = 0;
    let mut argc = vector(args[1], &mut strings, &mut used, MAX_ITEMS)?;
    if argc == 0 {
        argc = 1;
        used = 1
    }
    let envc = vector(args[2], &mut strings, &mut used, MAX_ITEMS - argc)?;
    strings.truncate(used);
    let pending = Box::new(Pending {
        name,
        strings,
        argc,
        envc,
        entropy: memory::entropy::sample(),
        stage: Stage::default(),
    });
    pending.advance(FILES.0.borrow_mut().as_mut().unwrap())
}

impl Pending {
    #[inline(never)]
    pub(super) fn advance(mut self: Box<Self>, files: &mut Files) -> Result<Option<Start>, u32> {
        if files.root.pending() {
            files.defer_exec(self, true);
            return Ok(None);
        }
        let identity = process::ExecIdentity::new()?;
        let readable = core::cell::Cell::new(true);
        let image = Image {
            // SAFETY: the active bank is isolated. The exclusive Files borrow
            // covers the entire launch, and no scratch reference escapes it.
            scratch: unsafe { memory::scratch() },
            stage: &mut self.stage,
            root: &files.root,
            cwd: files.cwd,
            name: &self.name,
            strings: &self.strings,
            argc: self.argc,
            envc: self.envc,
            ids: identity.ids(),
        };
        let launched = image
            .launch::<Aarch64Abi>(
                memory::install,
                |inode| {
                    let fsuid = process::check_execute(inode)?;
                    if !inode.directory && process::access(inode, 4).is_err() {
                        readable.set(false)
                    }
                    Ok(fsuid)
                },
                // Resolve the pinned inode before close-on-exec, even after unlink.
                |name| files.descriptor_node(name),
                Some((
                    |heap| {
                        crate::schedule::release_robust();
                        memory::replace(heap);
                    },
                    self.entropy,
                )),
            )
            .map_err(|e| if e >= 0xe000 { 8 } else { e });
        if files.root.query_needed() {
            let wait = files.root.submit_query()?;
            files.defer_exec(self, wait);
            return Ok(None);
        }
        if let Some((id, pos)) = self.stage.missing.take() {
            files.root.fetch(id, pos)?;
            files.defer_exec(self, false);
            return Ok(None);
        }
        let (start, _) = launched?;
        files.install_image(crate::schedule::current().tgid, self.stage.inputs);
        memory::sync_code();
        files.close_exec();
        process::exec(identity, readable.get(), &self.name);
        Ok(Some(start))
    }
}
