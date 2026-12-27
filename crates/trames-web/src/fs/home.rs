// SPDX-License-Identifier: GPL-3.0-or-later
//! The IndexedDB boundary only sees descendants of /home/demo. Links
//! are stored as links, never followed while exporting or importing.
use super::{DIR, HOME, KIND, LINK, REG};
use crate::{session, EINVAL, INPUT};

#[link(wasm_import_module = "env")]
extern "C" {
    fn home_file(
        name: *const u8,
        n: usize,
        data: *const u8,
        size: usize,
        mode: u32,
        stamp: f64,
        version: u32,
    );
}

#[no_mangle]
pub extern "C" fn file_count() -> usize {
    session(|s| s.fs.nodes.len())
}
#[no_mangle]
pub extern "C" fn fs_epoch() -> u32 {
    session(|s| s.fs.disk.epoch.get())
}
#[no_mangle]
pub extern "C" fn visit_home() {
    session(|s| {
        for (path, node) in &s.fs.nodes {
            let Some(relative) = path.strip_prefix("/home/demo/") else {
                continue;
            };
            let data = node.data.borrow();
            // SAFETY: synchronous read-only visitor, copies changed data before
            // returning and cannot call back into the interpreter.
            unsafe {
                home_file(
                    relative.as_ptr(),
                    relative.len(),
                    data.as_ptr(),
                    data.len(),
                    node.mode.get(),
                    node.modified.get() as f64,
                    node.version.get(),
                );
            }
        }
    })
}
#[no_mangle]
pub extern "C" fn empty_home() {
    session(|s| {
        s.fs.nodes
            .retain(|name, _| !name.starts_with("/home/demo/"))
    })
}
#[no_mangle]
pub extern "C" fn restore_file(n: usize, size: usize, mode: u32, stamp: f64) -> i32 {
    INPUT.with_borrow(|buf| {
        if n == 0 || n >= 4096 - HOME.len() - 1 || buf.len() < n || size > buf.len() - n {
            return EINVAL;
        }
        let Ok(name) = std::str::from_utf8(&buf[..n]) else {
            return EINVAL;
        };
        if name.contains('\0')
            || name
                .split('/')
                .any(|part| part.len() > 255 || matches!(part, "" | "." | ".."))
        {
            return EINVAL;
        }
        let path = format!("{HOME}/{name}");
        let data = &buf[n..n + size];
        session(|s| {
            let kind = mode & KIND;
            let result = match kind {
                DIR if size == 0 => s.fs.create(&path, mode),
                REG => s.fs.add(&path, mode, data),
                LINK if size > 0
                    && size < 4096
                    && !data.contains(&0)
                    && std::str::from_utf8(data).is_ok() =>
                {
                    s.fs.add(&path, mode, data)
                }
                _ => return EINVAL,
            };
            match result {
                Ok(node) => {
                    node.modified.set(stamp as u64);
                    0
                }
                Err(e) => e,
            }
        })
    })
}
