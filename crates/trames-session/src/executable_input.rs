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
    fn mapping(
        &self,
        offset: u64,
    ) -> Result<Option<Arc<dyn trames_memory::PageBacking>>, ElfError> {
        // Installing the first file mapping can wait for direct inode
        // readers. Let the ELF cursor resume this segment with the same OFD.
        trames_vfs::resource_attempt(|| self.read.mapping(offset))
            .map_err(|wait| ElfError::Memory(wait.fault(offset)))?
            .map_err(|e| ElfError::Interpreter(e.0))
    }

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

#[cfg(test)]
pub(crate) fn image(words: &[u32]) -> alloc::vec::Vec<u8> {
    let mut bytes = alloc::vec![0u8; 256 + words.len() * 4];
    bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    for (at, n) in [(16, 2u16), (18, 183), (52, 64), (54, 56), (56, 1)] {
        bytes[at..at + 2].copy_from_slice(&n.to_le_bytes());
    }
    for (at, n) in [(20, 1u32), (64, 1), (68, 5)] {
        bytes[at..at + 4].copy_from_slice(&n.to_le_bytes());
    }
    let len = bytes.len() as u64;
    for (at, n) in [
        (24, 0x400100u64),
        (32, 64),
        (80, 0x400000),
        (96, len),
        (104, len),
        (112, 4096),
    ] {
        bytes[at..at + 8].copy_from_slice(&n.to_le_bytes());
    }
    for (i, n) in words.iter().enumerate() {
        bytes[256 + i * 4..260 + i * 4].copy_from_slice(&n.to_le_bytes());
    }
    bytes
}

#[test]
fn executable_faults_keep_the_accepted_inode_and_zero_only_the_bss_tail() {
    use trames_memory::{Permissions, PAGE_SIZE};
    use trames_vfs::{Vfs, AT_FDCWD};
    let mut vfs = Vfs::default();
    let mut bytes = image(&[0xd503201f]);
    let payload = 8 * PAGE_SIZE;
    bytes.resize(payload as usize + 4096, 0x55);
    bytes[96..104].copy_from_slice(&(payload + 1).to_le_bytes());
    bytes[104..112].copy_from_slice(&(payload + 2 * PAGE_SIZE).to_le_bytes());
    vfs.import_executable(b"/exe", bytes).unwrap();
    vfs.link_at(AT_FDCWD, b"/exe", AT_FDCWD, b"/original")
        .unwrap();
    let file = vfs.executable_file_at(AT_FDCWD, b"/exe", 0).unwrap();
    let access = file.begin_execution().unwrap();
    let mut input = crate::executable_input::open(&access).unwrap();
    input.prepare::<trames_elf::Aarch64Abi>().unwrap();
    let mut loader = trames_elf::Loader::from_inputs(
        input,
        1 << 20,
        Some(vfs.executable_mapping(&file)),
        None,
        trames_memory::ADDRESS_LIMIT,
    )
    .unwrap();
    let loaded = loader.run().unwrap().unwrap();
    drop(loader);
    let mut memory = loaded.memory;
    // Only the partial page has been copied. Complete pages and BSS
    // have not been faulted by the loader.
    assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
    vfs.unlink_at(AT_FDCWD, b"/exe", false).unwrap();
    vfs.import_executable(b"/exe", image(&[0])).unwrap();
    assert_eq!(
        vfs.open_at(AT_FDCWD, b"/original", 2, 0),
        Err(trames_vfs::Errno(26))
    );
    assert_eq!(memory.fetch_u32(loaded.entry).unwrap(), 0xd503201f);
    let base = 0x400000;
    assert_eq!(memory.read_u64(base + payload).unwrap(), 0x55);
    assert_eq!(memory.read_u64(base + payload + PAGE_SIZE).unwrap(), 0);
    let at = base + PAGE_SIZE * 6;
    assert!(memory.write(at, &[7]).is_err());
    memory.protect(at, PAGE_SIZE, Permissions::RW).unwrap();
    let mut child = memory.try_fork().unwrap();
    child.write(at, &[7]).unwrap();
    assert_eq!(child.read_u64(at).unwrap(), 0x5555555555555507);
    assert_eq!(memory.read_u64(at).unwrap(), 0x5555555555555555);
    drop(child);
    drop(memory);
    drop(access);
    vfs.truncate_at(b"/original", 0).unwrap();
}
