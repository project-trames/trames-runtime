// SPDX-License-Identifier: GPL-3.0-or-later
//! Copy all caller-owned paths and vectors before replacing the mappings.
use super::{memory, path, process, Files, FILES, MAX_PATH};
use crate::exec::{Image, Stage, Start};
use alloc::{boxed::Box, vec, vec::Vec};
use trames_execution::Aarch64Abi;

pub enum Launch {
    Parked,
    Started(Start),
    Unmappable,
}

pub(super) struct Pending {
    name: Vec<u8>,
    strings: Vec<u8>,
    soft: u64,
    argc: usize,
    envc: usize,
    entropy: [u8; 16],
    stage: Stage,
}

#[inline(never)]
pub fn execve(args: [u64; 6]) -> Result<Launch, u32> {
    let mut name = vec![0; MAX_PATH];
    let len = path(args[0], &mut name)?.len();
    if len == 0 {
        return Err(2);
    }
    name.truncate(len);
    let soft = process::stack_limit();
    let mut strings = Vec::new();
    // Pack directly from the reverse copy order without one allocation per
    // retained string. No user pointers survive an external filesystem wait.
    let [argc, envc] = crate::exec::vectors(
        [args[1], args[2]],
        soft,
        &name,
        memory::read,
        |e| e,
        |_, value| {
            strings.try_reserve(value.len() + 1).map_err(|_| 12u32)?;
            strings.push(0);
            strings.extend(value.iter().rev().copied());
            Ok(())
        },
    )?;
    strings.reverse();
    let pending = Box::new(Pending {
        name,
        strings,
        soft,
        argc,
        envc,
        entropy: memory::entropy::sample(),
        stage: Stage::default(),
    });
    pending.advance(FILES.0.borrow_mut().as_mut().unwrap())
}

impl Pending {
    #[inline(never)]
    pub(super) fn advance(mut self: Box<Self>, files: &mut Files) -> Result<Launch, u32> {
        if files.root.pending() {
            files.defer_exec(self, true);
            return Ok(Launch::Parked);
        }
        let identity = process::ExecIdentity::new()?;
        let readable = core::cell::Cell::new(true);
        let image = Image {
            stage: &mut self.stage,
            root: &files.root,
            cwd: files.cwd,
            name: &self.name,
            strings: &self.strings,
            soft: self.soft,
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
            return Ok(Launch::Parked);
        }
        if let Some((id, pos)) = self.stage.missing.take() {
            files.root.fetch(id, pos)?;
            files.defer_exec(self, false);
            return Ok(Launch::Parked);
        }
        let Some((start, _)) = launched? else {
            return Ok(Launch::Unmappable);
        };
        files.install_image(crate::schedule::current().tgid, self.stage.inputs);
        memory::sync_code();
        files.close_exec();
        process::exec(identity, readable.get(), &self.name);
        Ok(Launch::Started(start))
    }
}
