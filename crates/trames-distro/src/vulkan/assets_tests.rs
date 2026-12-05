// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::guest_assets::{exists, BUNDLE_ARCH, GLIBC_LOADER};
use std::{fs, path::PathBuf};
use trames_elf::GuestAbi;
struct Bundle(PathBuf);
impl Bundle {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "trames-vulkan-assets-{}-{}",
            std::process::id(),
            NEXT_STAGING.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn path(&self, libc: &str) -> PathBuf {
        self.0
            .join(BUNDLE_ARCH)
            .join(libc)
            .join("libtrames_vulkan_icd.so")
    }
    fn put(&self, libc: &str, bytes: &[u8]) {
        let path = self.path(libc);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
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
fn read(vfs: &mut Vfs, path: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    vfs.export_writer(path, &mut bytes).unwrap();
    bytes
}
#[test]
fn selects_both_libcs_and_reuses_installed_icd_without_replacing_inode() {
    let bundle = Bundle::new();
    for (libc, loader) in [("glibc", GLIBC_LOADER), ("musl", crate::MUSL_LOADER)] {
        let mut bytes = library();
        bytes.extend_from_slice(libc.as_bytes());
        bundle.put(libc, &bytes);
        let mut vfs = Vfs::default();
        vfs.import_file(loader, b"loader".to_vec()).unwrap();
        vfs.import_file(b"/etc/vulkan/custom.json", b"user".to_vec())
            .unwrap();
        assert!(prepare_vulkan_icd(&bundle.0, &mut vfs).unwrap());
        assert_eq!(read(&mut vfs, LIBRARY), bytes);
        let inode = vfs.stat_at(AT_FDCWD, LIBRARY).unwrap();
        assert!(!prepare_vulkan_icd(&bundle.0, &mut vfs).unwrap());
        fs::remove_file(bundle.path(libc)).unwrap();
        assert!(!prepare_vulkan_icd(&bundle.0, &mut vfs).unwrap());
        vfs.unlink_at(AT_FDCWD, MANIFEST, false).unwrap();
        assert!(prepare_vulkan_icd(&bundle.0, &mut vfs).unwrap());
        assert_eq!(read(&mut vfs, MANIFEST), JSON);
        assert_eq!(
            &inode[8..16],
            &vfs.stat_at(AT_FDCWD, LIBRARY).unwrap()[8..16]
        );
        assert_eq!(read(&mut vfs, b"/etc/vulkan/custom.json"), b"user");
    }
}
#[test]
fn missing_wrong_libc_and_wrong_isa_bundles_do_not_grant_or_replace_assets() {
    let bundle = Bundle::new();
    let mut vfs = Vfs::default();
    vfs.import_file(GLIBC_LOADER, b"loader".to_vec()).unwrap();
    bundle.put("musl", &library());
    assert!(prepare_vulkan_icd(&bundle.0, &mut vfs)
        .unwrap_err()
        .to_string()
        .contains("missing guest Vulkan ICD"));
    assert!(!exists(&mut vfs, MANIFEST).unwrap());
    let bytes = library();
    vfs.import_file(LIBRARY, bytes.clone()).unwrap();
    let mut wrong = bytes.clone();
    let other: u16 = if crate::SelectedAbi::ELF_MACHINE == 62 {
        183
    } else {
        62
    };
    wrong[18..20].copy_from_slice(&other.to_le_bytes());
    bundle.put("glibc", &wrong);
    assert!(prepare_vulkan_icd(&bundle.0, &mut vfs).is_err());
    assert_eq!(read(&mut vfs, LIBRARY), bytes);
    assert!(!exists(&mut vfs, MANIFEST).unwrap());
}
#[test]
fn ambiguous_loaders_and_oversized_installed_icds_fail_without_leaking_descriptors() {
    let bundle = Bundle::new();
    let mut vfs = Vfs::default();
    assert!(prepare_vulkan_icd(&bundle.0, &mut vfs).is_err());
    vfs.import_file(GLIBC_LOADER, b"loader".to_vec()).unwrap();
    vfs.import_file(crate::MUSL_LOADER, b"loader".to_vec())
        .unwrap();
    assert!(prepare_vulkan_icd(&bundle.0, &mut vfs).is_err());
    vfs.unlink_at(AT_FDCWD, crate::MUSL_LOADER, false).unwrap();
    vfs.import_file(LIBRARY, vec![0; LIMIT + 1]).unwrap();
    let first = vfs.open_at(AT_FDCWD, LIBRARY, 0, 0).unwrap();
    vfs.close(first).unwrap();
    for _ in 0..2 {
        assert!(prepare_vulkan_icd(&bundle.0, &mut vfs)
            .unwrap_err()
            .to_string()
            .contains("size limit"));
        let fd = vfs.open_at(AT_FDCWD, LIBRARY, 0, 0).unwrap();
        assert_eq!(fd, first);
        vfs.close(fd).unwrap();
    }
    assert!(!exists(&mut vfs, MANIFEST).unwrap());
}
