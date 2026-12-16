// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold product import into an unpublished guest store. Never extracts on host.
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};
#[cfg(unix)]
use trames_platform::fs::OpenOptionsExt;
use trames_vfs::{
    rootfs::{Entry, Index, Kind},
    Vfs, AT_FDCWD, MAX_PATH,
};

pub(super) fn temporary() -> Result<File> {
    temporary_in(&std::env::temp_dir())
}
fn temporary_in(directory: &Path) -> Result<File> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    for _ in 0..32 {
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = directory.join(format!("trames-rootfs-{}-{id}", std::process::id()));
        #[cfg(unix)]
        let created = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path);
        #[cfg(windows)]
        let created = trames_platform::private_temporary_file(&path);
        match created {
            Ok(file) => {
                fs::remove_file(path)?;
                return Ok(file);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err("cannot allocate rootfs snapshot".into())
}

fn copy_bounded(input: &mut impl Read, output: &mut File, limit: u64) -> Result<()> {
    if io::copy(&mut input.take(limit.saturating_add(1)), output)? > limit {
        return Err("rootfs exceeds this store's storage capacity".into());
    }
    output.seek(SeekFrom::Start(0))?;
    Ok(())
}
/// Snapshot before hashing/reading, including directory symlinks as links.
/// Only index metadata stays in RAM; archive and decompression use temp files.
pub fn install(source: &Path, vfs: &mut Vfs, expected: Option<&str>) -> Result<String> {
    install_in(source, vfs, expected, &std::env::temp_dir())
}
/// Import using the embedding's private temporary directory. Android apps cannot
/// write the process default /data/local/tmp; no process environment is changed.
pub fn install_in(
    source: &Path,
    vfs: &mut Vfs,
    expected: Option<&str>,
    temporary_directory: &Path,
) -> Result<String> {
    let capacity = vfs.capacity();
    let limit = capacity
        .budget_bytes
        .saturating_add((capacity.node_limit as u64).saturating_mul(MAX_PATH as u64 + 1024));
    let mut snapshot = temporary_in(temporary_directory)?;
    if source.is_dir() {
        if expected.is_some() {
            return Err("--sha256 applies to archive bytes, not a directory".into());
        }
        snapshot_directory(source, &mut snapshot, limit)?;
        snapshot.seek(SeekFrom::Start(0))?;
    } else {
        copy_bounded(&mut File::open(source)?, &mut snapshot, limit)?;
    }
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let n = snapshot.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    let digest = format!("{:x}", hash.finalize());
    if expected.is_some_and(|e| !e.eq_ignore_ascii_case(&digest)) {
        return Err("rootfs SHA-256 mismatch".into());
    }
    snapshot.seek(SeekFrom::Start(0))?;
    let mut magic = [0u8; 2];
    snapshot.read_exact(&mut magic)?;
    snapshot.seek(SeekFrom::Start(0))?;
    if magic == [0x1f, 0x8b] {
        let mut tar = temporary_in(temporary_directory)?;
        copy_bounded(
            &mut flate2::read::MultiGzDecoder::new(snapshot),
            &mut tar,
            limit,
        )?;
        import_tar(&mut tar, vfs)?;
    } else {
        import_tar(&mut snapshot, vfs)?;
    }
    Ok(digest)
}
struct LimitedWriter<'a> {
    file: &'a mut File,
    remaining: u64,
}
impl Write for LimitedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(io::Error::other(
                "rootfs directory exceeds storage capacity",
            ));
        }
        let n = self.file.write(bytes)?;
        self.remaining -= n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}
fn snapshot_directory(source: &Path, file: &mut File, limit: u64) -> Result<()> {
    let mut builder = tar::Builder::new(LimitedWriter {
        file,
        remaining: limit,
    });
    builder.follow_symlinks(false);
    // import_tar uses contiguous file offsets. The tar builder defaults to
    // GNU sparse output, even for ordinary linker-produced sparse ELF files.
    builder.sparse(false);
    let mut pending = vec![(source.to_path_buf(), std::path::PathBuf::from("."))];
    let mut files = BTreeMap::new();
    while let Some((host, guest)) = pending.pop() {
        let metadata = fs::symlink_metadata(&host)?;
        if metadata.is_dir() {
            builder.append_dir(&guest, &host)?;
            let mut children: Vec<_> = fs::read_dir(&host)?.collect::<io::Result<_>>()?;
            children.sort_by_key(|entry| entry.file_name());
            for child in children.into_iter().rev() {
                pending.push((child.path(), guest.join(child.file_name())));
            }
        } else if metadata.is_file() {
            let (device, inode, links) = crate::host_fs::identity(&host, &metadata)?;
            if let Some(target) = (links > 1).then(|| files.get(&(device, inode))).flatten() {
                let mut header = tar::Header::new_gnu();
                header.set_metadata(&metadata);
                header.set_entry_type(tar::EntryType::Link);
                header.set_size(0);
                builder.append_link(&mut header, &guest, target)?;
            } else {
                builder.append_path_with_name(&host, &guest)?;
                if links > 1 {
                    files.insert((device, inode), guest);
                }
            }
        } else {
            builder.append_path_with_name(&host, &guest)?;
        }
    }
    builder.finish()?;
    Ok(())
}
fn import_tar(input: &mut File, vfs: &mut Vfs) -> Result<()> {
    let length = input.metadata()?.len();
    let mut archive = tar::Archive::new(&mut *input);
    let mut index = Index::new(vfs, length);
    for item in archive.entries_with_seek()? {
        let item = item?;
        let path = item.path_bytes().into_owned();
        let header = item.header();
        let mode = header.mode()? & 0o7777;
        let kind = match header.entry_type() {
            tar::EntryType::Directory => Kind::Directory,
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                let size = item.size(); let offset = item.raw_file_position();
                Kind::File { offset, size }
            }
            tar::EntryType::Symlink => {
                let target = item.link_name_bytes().ok_or("missing rootfs symlink target")?.into_owned();
                Kind::Symlink(target)
            }
            tar::EntryType::Link => Kind::Hardlink(item.link_name_bytes().ok_or("missing rootfs hardlink target")?.into_owned()),
            tar::EntryType::Fifo => Kind::Device(0o10000, 0),
            kind @ (tar::EntryType::Char | tar::EntryType::Block) => {
                let major = header.device_major()?.ok_or("missing device major")?;
                let minor = header.device_minor()?.ok_or("missing device minor")?;
                if major > 0xfff || minor > 0xfffff { return Err("rootfs device number exceeds Linux ABI".into()); }
                Kind::Device(if kind==tar::EntryType::Char {0o20000} else {0o60000}, ((major << 8) | (minor & 255) | ((minor & !255) << 12)) as u64)
            }
            _ => return Err("unsupported rootfs entry type (use an ordinary rootfs tar, not an OCI image archive or sparse tar)".into()),
        };
        index.push(Entry {
            path,
            kind,
            mode,
            uid: header.uid()?.try_into()?,
            gid: header.gid()?.try_into()?,
            mtime: header.mtime()?.try_into()?,
        })?;
    }
    index.install(input, vfs)
}

/// Validate only the selected entrypoint, not every image binary. Execution
/// still uses the common ELF loader and normal guest permissions.
pub fn validate_command(vfs: &mut Vfs, argv: &[String]) -> Result<()> {
    validate_command_for::<crate::SelectedAbi>(vfs, argv)
}
pub fn validate_command_for<A: trames_elf::GuestAbi>(vfs: &mut Vfs, argv: &[String]) -> Result<()> {
    let mut path = argv
        .first()
        .ok_or("missing Linux command")?
        .as_bytes()
        .to_vec();
    for _ in 0..5 {
        let stat = vfs.stat_at(AT_FDCWD, &path)?;
        if u32::from_le_bytes(stat[16..20].try_into()?) & 0o111 == 0 {
            return Err("Linux command is not executable".into());
        }
        let fd = vfs.open_at(AT_FDCWD, &path, 0, 0)?;
        let bytes = vfs.read(fd, 4096);
        vfs.close(fd)?;
        let bytes = bytes?;
        if let Some((interpreter, _)) = trames_vfs::script_interpreter(&bytes)? {
            path = interpreter;
            continue;
        }
        if bytes.get(..4) == Some(b"\x7fELF")
            && bytes.get(4..6) == Some(&[2, 1])
            && matches!(bytes.get(7), Some(0 | 3))
            && bytes.get(18..20) == Some(&A::ELF_MACHINE.to_le_bytes())
        {
            return Ok(());
        }
        return Err(format!("rootfs command must be a Linux {} ELF or script", A::NAME).into());
    }
    Err("rootfs command interpreter loop".into())
}

#[cfg(test)]
mod directory_tests {
    use super::*;
    #[test]
    fn entry_validation_uses_the_selected_elf_architecture_through_scripts() {
        let mut vfs = Vfs::default();
        for (path, machine) in [(b"/arm".as_slice(), 183u16), (b"/amd".as_slice(), 62u16)] {
            let mut elf = vec![0; 64];
            elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
            elf[18..20].copy_from_slice(&machine.to_le_bytes());
            vfs.import_executable(path, elf).unwrap();
        }
        vfs.import_executable(b"/script", b"#!/amd\n".to_vec())
            .unwrap();
        assert_eq!(
            validate_command(&mut vfs, &["/arm".into()]).is_ok(),
            !cfg!(feature = "guest-amd64")
        );
        assert_eq!(
            validate_command(&mut vfs, &["/amd".into()]).is_ok(),
            cfg!(feature = "guest-amd64")
        );
        assert!(validate_command_for::<trames_elf::X86_64Abi>(&mut vfs, &["/amd".into()]).is_ok());
        assert!(validate_command_for::<trames_elf::X86_64Abi>(&mut vfs, &["/arm".into()]).is_err());
        assert!(
            validate_command_for::<trames_elf::X86_64Abi>(&mut vfs, &["/script".into()]).is_ok()
        );
        assert_eq!(
            validate_command(&mut vfs, &["/script".into()]).is_ok(),
            cfg!(feature = "guest-amd64")
        );
    }
    #[test]
    fn private_import_directory_is_required_and_does_not_change_process_tmpdir() {
        let base = std::env::temp_dir().join(format!(
            "trames-import-cache-{}",
            crate::environment::uuid().unwrap()
        ));
        fs::create_dir(&base).unwrap();
        let source = base.join("image.tar");
        let mut builder = tar::Builder::new(File::create(&source).unwrap());
        let payload = b"original guest data";
        let mut header = tar::Header::new_gnu();
        header.set_size(payload.len() as u64);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        builder
            .append_data(&mut header, "payload", &payload[..])
            .unwrap();
        builder.finish().unwrap();
        drop(builder);
        let cache = base.join("private-cache");
        let mut vfs = Vfs::default();
        assert!(install_in(&source, &mut vfs, None, &cache).is_err());
        assert!(vfs.stat_at(AT_FDCWD, b"/payload").is_err());
        fs::create_dir(&cache).unwrap();
        let before = std::env::var_os("TMPDIR");
        install_in(&source, &mut vfs, None, &cache).unwrap();
        assert_eq!(std::env::var_os("TMPDIR"), before);
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 0);
        let fd = vfs.open_at(AT_FDCWD, b"/payload", 0, 0).unwrap();
        assert_eq!(vfs.read(fd, 64).unwrap(), payload);
        fs::remove_dir_all(base).unwrap();
    }
    #[test]
    fn directory_snapshot_imports_sparse_files_as_contiguous_payloads() {
        let path =
            std::env::temp_dir().join(format!("trames-rootfs-sparse-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        let mut source = File::create(path.join("sparse")).unwrap();
        source.set_len(65536).unwrap();
        source.seek(SeekFrom::Start(65535)).unwrap();
        source.write_all(b"x").unwrap();
        drop(source);
        let mut vfs = Vfs::default();
        install(&path, &mut vfs, None).unwrap();
        let fd = vfs.open_at(AT_FDCWD, b"/sparse", 0, 0).unwrap();
        let bytes = vfs.read(fd, 65536).unwrap();
        assert_eq!(bytes.len(), 65536);
        assert!(bytes[..65535].iter().all(|b| *b == 0));
        assert_eq!(bytes[65535], b'x');
        fs::remove_dir_all(path).unwrap();
    }
}
