// SPDX-License-Identifier: GPL-3.0-or-later
//! Copy all caller-owned paths and vectors before replacing the mappings.
use super::{memory, path, process, FILES, MAX_PATH};
use crate::exec::{Image, Start, MAX_ITEMS};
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

// None means retry after the pending namespace/content update. Nothing
// has been copied or committed yet.
#[inline(never)]
pub fn execve(args: [u64; 6]) -> Result<Option<Start>, u32> {
    let entropy = memory::entropy::sample();
    let mut owner = FILES.0.borrow_mut();
    let files = owner.as_mut().unwrap();
    if files.root.pending() {
        files.defer_exec(args[0], true);
        return Ok(None);
    }
    let mut filename = [0; MAX_PATH];
    let name = path(args[0], &mut filename)?;
    if name.is_empty() {
        return Err(2);
    }
    let mut strings = [0; 4096];
    let mut used = 0;
    let mut argc = vector(args[1], &mut strings, &mut used, MAX_ITEMS)?;
    if argc == 0 {
        argc = 1;
        used = 1
    }
    let envc = vector(args[2], &mut strings, &mut used, MAX_ITEMS - argc)?;
    let missing = core::cell::Cell::new(None);
    let image = Image {
        missing: &missing,
        root: &files.root,
        cwd: files.cwd,
        name,
        strings: &strings[..used],
        argc,
        envc,
        ids: process::ids(),
    };
    let launched = image
        .launch::<Aarch64Abi>(
            memory::install,
            process::access,
            Some((
                |heap| {
                    crate::schedule::release_robust();
                    memory::replace(heap);
                },
                entropy,
            )),
        )
        .map_err(|e| if e >= 0xe000 { 8 } else { e });
    if let Some((id, pos)) = missing.get() {
        files.root.fetch(id, pos)?;
        files.defer_exec(args[0], false);
        return Ok(None);
    }
    let (start, _) = launched?;
    memory::sync_code();
    drop(files.table.take_exec());
    process::exec();
    Ok(Some(start))
}
