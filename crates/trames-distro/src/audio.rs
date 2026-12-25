// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold, opt-in ALSA resource preparation before any guest process starts.
pub use crate::guest_assets::BUNDLE_ARCH;
use crate::{Error, Vfs};
use std::path::Path;
pub const PLUGIN: &str = "libasound_module_pcm_trames.so";

/// Static rootfs images can use the native ABI without an ALSA loader.
/// A missing optional SDK must not make a default environment unbootable.
pub fn prepare_available(bundle: &Path, vfs: &mut Vfs) -> Result<bool, Error> {
    use crate::guest_assets::{exists, GLIBC_LOADER};
    let (libc, installed) = match (exists(vfs, GLIBC_LOADER)?, exists(vfs, crate::MUSL_LOADER)?) {
        (true, false) => ("glibc", crate::vulkan::ALSA_PLUGIN_GLIBC),
        (false, true) => ("musl", crate::vulkan::ALSA_PLUGIN_MUSL),
        _ => return Ok(false),
    };
    if !bundle.join(BUNDLE_ARCH).join(libc).join(PLUGIN).is_file() && !exists(vfs, installed)? {
        return Ok(false);
    }
    prepare(bundle, vfs)
}

/// The bundle contains `<ISA>/<glibc|musl>/libasound_module_pcm_trames.so`.
/// A manually installed plugin is retained when no bundled replacement exists.
pub fn prepare(bundle: &Path, vfs: &mut Vfs) -> Result<bool, Error> {
    crate::guest_assets::prepare(
        bundle,
        vfs,
        PLUGIN,
        [
            crate::vulkan::ALSA_PLUGIN_MUSL,
            crate::vulkan::ALSA_PLUGIN_GLIBC,
        ],
        "audio plugin",
        crate::install_alsa_plugin,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        guest_assets::{exists, GLIBC_LOADER},
        AT_FDCWD,
    };
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };
    use trames_elf::GuestAbi;
    struct Bundle(PathBuf);
    impl Bundle {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "trames-audio-assets-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn put(&self, libc: &str, bytes: &[u8]) {
            let path = self.0.join(BUNDLE_ARCH).join(libc);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join(PLUGIN), bytes).unwrap();
        }
    }
    impl Drop for Bundle {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn library() -> Vec<u8> {
        let mut bytes = vec![0; 64];
        bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
        bytes[18..20].copy_from_slice(&crate::SelectedAbi::ELF_MACHINE.to_le_bytes());
        bytes
    }
    #[test]
    fn selects_libc_retains_custom_config_and_reuses_installed_plugin() {
        let bundle = Bundle::new();
        let mut bytes = library();
        for (glibc, loader, path) in [
            (true, GLIBC_LOADER, crate::vulkan::ALSA_PLUGIN_GLIBC),
            (false, crate::MUSL_LOADER, crate::vulkan::ALSA_PLUGIN_MUSL),
        ] {
            let libc = if glibc { "glibc" } else { "musl" };
            bundle.put(libc, &bytes);
            let mut vfs = Vfs::default();
            vfs.import_file(loader, b"loader".to_vec()).unwrap();
            vfs.import_file(b"/etc/asound.conf", b"custom".to_vec())
                .unwrap();
            assert!(prepare(&bundle.0, &mut vfs).unwrap());
            let first = vfs.stat_at(AT_FDCWD, path).unwrap();
            assert!(!prepare(&bundle.0, &mut vfs).unwrap());
            fs::remove_file(bundle.0.join(BUNDLE_ARCH).join(libc).join(PLUGIN)).unwrap();
            assert!(!prepare(&bundle.0, &mut vfs).unwrap());
            assert_eq!(&first[8..16], &vfs.stat_at(AT_FDCWD, path).unwrap()[8..16]);
            let fd = vfs.open_at(AT_FDCWD, b"/etc/asound.conf", 0, 0).unwrap();
            assert_eq!(vfs.read(fd, 64).unwrap(), b"custom");
            vfs.close(fd).unwrap();
            bytes.push(1);
        }
    }
    #[test]
    fn missing_or_wrong_architecture_assets_fail_before_config_changes() {
        let bundle = Bundle::new();
        let mut vfs = Vfs::default();
        vfs.import_file(GLIBC_LOADER, b"loader".to_vec()).unwrap();
        assert!(prepare(&bundle.0, &mut vfs)
            .unwrap_err()
            .to_string()
            .contains("missing guest audio plugin"));
        let mut wrong = library();
        let other: u16 = if crate::SelectedAbi::ELF_MACHINE == 62 {
            183
        } else {
            62
        };
        wrong[18..20].copy_from_slice(&other.to_le_bytes());
        bundle.put("glibc", &wrong);
        assert!(prepare(&bundle.0, &mut vfs).is_err());
        assert!(!exists(&mut vfs, b"/etc/asound.conf").unwrap());
        assert!(!exists(&mut vfs, crate::vulkan::ALSA_PLUGIN_GLIBC).unwrap());
    }
    #[test]
    fn unknown_or_mixed_libc_is_not_guessed() {
        let bundle = Bundle::new();
        let mut vfs = Vfs::default();
        assert!(prepare(&bundle.0, &mut vfs).is_err());
        vfs.import_file(GLIBC_LOADER, b"loader".to_vec()).unwrap();
        vfs.import_file(crate::MUSL_LOADER, b"loader".to_vec())
            .unwrap();
        assert!(prepare(&bundle.0, &mut vfs).is_err());
    }
}
