// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold product selection, independent of the CPU executor and Linux session mounts.
use serde::{Deserialize, Serialize};
#[cfg(test)]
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

#[path = "shell_boot.rs"]
pub(crate) mod shell;
pub use shell::{prepare_hostname, prepare_runtime_mounts, prepare_shared_memory};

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
