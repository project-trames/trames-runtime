// SPDX-License-Identifier: GPL-3.0-or-later
//! Accepted inode and its original cgroup/resource scope survive every retry.
use alloc::sync::Arc;
use trames_elf::{ElfError, Input};
use trames_vfs::{ExecutableRead, ExecutingFile};

struct Source {
    read: ExecutableRead,
    _access: Arc<ExecutingFile>,
}

impl trames_elf::Source for Source {
    fn read(&mut self, range: core::ops::Range<usize>) -> Result<alloc::vec::Vec<u8>, ElfError> {
        let offset = range.start as u64;
        match self
            .read
            .read_range(range)
            .map_err(|e| ElfError::Interpreter(e.0))?
        {
            Some(bytes) => Ok(bytes),
            None => Err(self
                .read
                .wait()
                .expect("retained executable read")
                .fault(offset)
                .into()),
        }
    }
}

pub(crate) fn open(access: &Arc<ExecutingFile>) -> Result<Input<'static>, trames_vfs::Errno> {
    let read = ExecutableRead::new(access.file().clone())?;
    Input::file(
        read.file_len(),
        Source {
            read,
            _access: access.clone(),
        },
    )
    .map_err(|_| trames_vfs::Errno(75))
}

/// Only for a byte image without a resolvable guest inode. This label is for
/// procfs display, never an authority for opening a file or granting access.
pub(crate) fn display(cwd: &[u8], path: &[u8]) -> alloc::vec::Vec<u8> {
    let mut out = alloc::vec![b'/'];
    let base = if path.starts_with(b"/") { &[][..] } else { cwd };
    for part in base.split(|&b| b == b'/').chain(path.split(|&b| b == b'/')) {
        match part {
            b"" | b"." => {}
            b".." => out.truncate(out.iter().rposition(|&b| b == b'/').unwrap().max(1)),
            _ => {
                if out.len() > 1 {
                    out.push(b'/');
                }
                out.extend_from_slice(part);
            }
        }
    }
    out
}

#[test]
fn unresolved_image_names_are_absolute_without_leaving_the_guest_root() {
    assert_eq!(display(b"/usr/bin", b"../lib/./app"), b"/usr/lib/app");
    assert_eq!(display(b"/home", b"../../bin/\xff"), b"/bin/\xff");
    assert_eq!(display(b"/home", b"/opt//app"), b"/opt/app");
}
