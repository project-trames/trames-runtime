// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold product selection, independent of the CPU executor and Linux session mounts.
use serde::{Deserialize, Serialize};
use trames_vfs::{Errno, Vfs, AT_FDCWD};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    #[default]
    Linux,
    Android,
}
impl Target {
    pub fn parse(value: &str) -> Result<Self, &'static str> {
        match value {
            "linux" => Ok(Self::Linux),
            "android" => Ok(Self::Android),
            _ => Err("target must be linux or android"),
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Android => "android",
        }
    }
}

/// A shell boot has no init to import the image's static hostname. Apply the
/// existing guest configuration to its original UTS namespace before starting
/// tasks; do not rewrite hosts/hostname or manufacture a host resolver alias.
/// Missing or invalid optional configuration retains the namespace default.
pub fn prepare_hostname(vfs: &mut Vfs) -> Result<bool, Errno> {
    let fd = match vfs.open_at(AT_FDCWD, b"/etc/hostname", 0, 0) {
        Ok(fd) => fd,
        Err(Errno(2 | 20)) => return Ok(false),
        Err(error) => return Err(error),
    };
    let bytes = vfs.read(fd, 4097);
    let closed = vfs.close(fd);
    let bytes = bytes?;
    closed?;
    if bytes.len() > 4096 {
        return Ok(false);
    }
    let Some(name) = bytes
        .split(|&b| b == b'\n')
        .map(|line| line.trim_ascii())
        .find(|line| !line.is_empty() && !line.starts_with(b"#"))
    else {
        return Ok(false);
    };
    if name.len() > 64 || name.iter().any(|&b| b == 0 || b.is_ascii_whitespace()) {
        return Ok(false);
    }
    if vfs.uts_name(false) == name {
        return Ok(false);
    }
    vfs.set_uts_name(false, name)?;
    Ok(true)
}

fn ensure_directory(vfs: &mut Vfs, path: &[u8], mode: u32) -> Result<(), Errno> {
    match vfs.mkdir_at(AT_FDCWD, path, mode) {
        Ok(()) | Err(Errno(17)) => Ok(()),
        Err(error) => Err(error),
    }
}

fn ensure_tmpfs(
    vfs: &mut Vfs,
    path: &[u8],
    parent: &[u8],
    mode: u32,
    options: &[u8],
) -> Result<(), Errno> {
    ensure_directory(vfs, path, mode)?;
    let (stat, mount) = vfs.stat_at_with_mount(AT_FDCWD, path, true)?;
    let kind = u32::from_le_bytes(stat[16..20].try_into().unwrap()) & 0o170000;
    // A custom image can redirect this path. Preserve the image's choice
    // without mounting over the symlink target elsewhere in the namespace.
    if kind == 0o120000 {
        return Ok(());
    }
    if kind != 0o040000 {
        return Err(Errno(20));
    }
    if mount == vfs.mount_id_at(AT_FDCWD, parent, false)? {
        vfs.mount(Some(b"tmpfs"), path, Some(b"tmpfs"), 0, Some(options))?;
    }
    Ok(())
}

/// Session-local POSIX shared memory for Linux shell boots.
pub fn prepare_shared_memory(vfs: &mut Vfs) -> Result<(), Errno> {
    ensure_directory(vfs, b"/dev", 0o755)?;
    ensure_tmpfs(vfs, b"/dev/shm", b"/dev", 0o1777, b"size=64m,mode=1777")
}

/// The iPad session also keeps its runtime sockets and state in volatile /run.
pub fn prepare_runtime_mounts(vfs: &mut Vfs) -> Result<(), Errno> {
    ensure_tmpfs(vfs, b"/run", b"/", 0o755, b"mode=755")?;
    prepare_shared_memory(vfs)
}

#[cfg(test)]
mod hostname_tests {
    use super::*;

    #[test]
    fn hostname_uses_image_configuration_through_guest_aliases_without_rewriting_it() {
        let mut vfs = Vfs::default();
        let contents = b"# static guest configuration\n\n localhost \n".to_vec();
        vfs.import_file(b"/config/hostname", contents.clone())
            .unwrap();
        vfs.symlink_at(b"/config", AT_FDCWD, b"/etc").unwrap();
        assert_eq!(vfs.uts_name(false), b"trames");
        assert!(prepare_hostname(&mut vfs).unwrap());
        assert_eq!(vfs.uts_name(false), b"localhost");
        assert!(!prepare_hostname(&mut vfs).unwrap());
        let fd = vfs.open_at(AT_FDCWD, b"/config/hostname", 0, 0).unwrap();
        assert_eq!(vfs.read(fd, 4096).unwrap(), contents);
        vfs.close(fd).unwrap();
    }

    #[test]
    fn hostname_missing_or_invalid_keeps_the_original_namespace_name() {
        for contents in [
            None,
            Some(vec![]),
            Some(vec![b'a'; 65]),
            Some(b"bad\0name\n".to_vec()),
            Some(b"bad name\n".to_vec()),
        ] {
            let mut vfs = Vfs::default();
            if let Some(contents) = contents {
                vfs.import_file(b"/etc/hostname", contents).unwrap();
            }
            assert!(!prepare_hostname(&mut vfs).unwrap());
            assert_eq!(vfs.uts_name(false), b"trames");
        }
    }

    #[test]
    fn hostname_retains_original_namespace_mutation_authority() {
        let mut vfs = Vfs::default();
        vfs.import_file(b"/etc/hostname", b"localhost\n".to_vec())
            .unwrap();
        vfs.credentials = trames_vfs::Credentials::user(1000, 1000);
        assert_eq!(prepare_hostname(&mut vfs), Err(Errno(1)));
        assert_eq!(vfs.uts_name(false), b"trames");
    }
}
